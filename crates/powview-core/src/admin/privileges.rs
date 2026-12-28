//! What a role may do: database switches (`CONNECT`, `CREATE`, `TEMPORARY`) and schema levels
//! (`none`, `read`, `write`).
//!
//! The client sends a draft, never SQL: this module reads the current state from the catalog itself
//! and builds the statements with [`crate::query::literal::quote_ident`]. Only explicit grants count,
//! and `PUBLIC` is reported apart.
//!
//! Schema levels are read from the connection's database and the changes run in it. The database
//! switches read identically from any database (`pg_database` is cluster-wide).
use serde::{Deserialize, Serialize};

use crate::admin::error::AdminError;
use crate::admin::introspect::{USER_SCHEMAS, not_extension_member};
use crate::admin::statements::{AdminResult, Run, run_transaction};
use crate::connections::pool::PoolRegistry;
use crate::connections::types::ConnectionConfig;
use crate::postgres::{Connection, Query};
use crate::query::literal::quote_ident;
use postgres_types::Type;

/// pow/view's own user cannot have its privileges changed from here: that could
/// cut pow/view off from the database.
pub const OWN_PRIVILEGES_MESSAGE: &str =
    "This is the user pow/view connects as. Change its privileges from another connection.";

/// A superuser already has every privilege, so there is nothing to change.
pub const SUPERUSER_MESSAGE: &str =
    "Superusers can already do everything; there is nothing to change.";

/// Privileges that make a schema "write" on tables.
const WRITE_PRIVILEGES: [&str; 4] = ["INSERT", "UPDATE", "DELETE", "TRUNCATE"];

/// What a role may do in one schema: none, read (SELECT only), write (read and
/// change), or custom (anything else).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SchemaAccessLevel {
    /// No USAGE, no table privileges, no default privileges, and no other right.
    None,
    /// USAGE, SELECT on every table, no write privilege, read-only defaults, and
    /// no other right.
    Read,
    /// USAGE, SELECT/INSERT/UPDATE/DELETE on every table and defaults for all four.
    Write,
    /// Anything else, so a partial write is never hidden.
    Custom,
}

/// The counts that decide a schema's level (the fields of a schema privilege
/// object without `name` and `level`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemaAccessCounts {
    /// Whether the role has `USAGE` on the schema.
    pub usage: bool,
    /// Tables, partitioned tables, views, materialized views and foreign tables
    /// (not partitions, not extension members).
    pub tables: i32,
    /// How many of those the role may `SELECT`.
    pub can_read: i32,
    /// How many of those the role may `INSERT`, `UPDATE` and `DELETE` (all three).
    pub can_write: i32,
    /// How many of those the role has at least one of `INSERT`, `UPDATE`,
    /// `DELETE` and `TRUNCATE` on.
    pub any_write: i32,
    /// Default privileges for new tables are exactly read: `SELECT`, and no
    /// `INSERT`, `UPDATE`, `DELETE` or `TRUNCATE`.
    pub future_read: bool,
    /// Default privileges for new tables include `SELECT`, `INSERT`, `UPDATE`
    /// and `DELETE`.
    pub future_write: bool,
    /// Default privileges for new tables include at least one write privilege.
    pub future_any_write: bool,
    /// The role has a right beyond what the read level keeps: `CREATE` on the
    /// schema, `REFERENCES`, `TRIGGER` or `MAINTAIN` on a table, anything but
    /// `SELECT` on a partition, any right on a column, `USAGE` or `UPDATE` on a
    /// sequence, or the same rights in the default privileges that pow/view's
    /// user has set for the schema.
    pub beyond_read: bool,
}

/// One schema of a role's current privileges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemaPrivileges {
    /// Schema name.
    pub name: String,
    /// The level the counts describe.
    pub level: SchemaAccessLevel,
    /// The counts behind the level, flattened into the same JSON object.
    #[serde(flatten)]
    pub counts: SchemaAccessCounts,
}

/// The privileges of one role, from explicit grants only (`PUBLIC` is reported
/// apart). Database switches cover the whole server; schema levels cover the
/// connection's database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RolePrivileges {
    /// The role the privileges belong to.
    pub role: String,
    /// Superusers bypass every privilege check, so the UI shows a note instead
    /// of switches.
    pub superuser: bool,
    /// The user pow/view connects as: default privileges apply to its new
    /// objects.
    pub current_user: String,
    /// One entry per database of the server.
    pub databases: Vec<DatabasePrivileges>,
    /// One entry per user schema of the open database.
    pub schemas: Vec<SchemaPrivileges>,
}

/// What a role may do on one database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabasePrivileges {
    /// Database name.
    pub name: String,
    /// Whether the role may connect.
    pub connect: bool,
    /// Whether the role may create schemas in it.
    pub create: bool,
    /// Whether the role may create temporary tables in it.
    pub temporary: bool,
    /// Whether `PUBLIC` may connect (it can by default).
    pub public_connect: bool,
    /// Whether `PUBLIC` may create temporary tables.
    pub public_temporary: bool,
}

/// A level that can be chosen in the draft. `custom` describes a current state
/// but is never a wanted level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SchemaLevel {
    /// Revoke every privilege.
    None,
    /// USAGE and SELECT on every table and sequence. Every other right is taken
    /// away first.
    Read,
    /// USAGE, SELECT/INSERT/UPDATE/DELETE on tables and USAGE/SELECT/UPDATE on
    /// sequences.
    Write,
}

impl From<SchemaLevel> for SchemaAccessLevel {
    /// The level a wanted level leaves a schema at. A `custom` level is never wanted, so it differs
    /// from every wanted level and is always changed.
    fn from(level: SchemaLevel) -> Self {
        match level {
            SchemaLevel::None => Self::None,
            SchemaLevel::Read => Self::Read,
            SchemaLevel::Write => Self::Write,
        }
    }
}

/// One database switch in a draft.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabasePrivilegesDraft {
    /// Database name.
    pub name: String,
    /// Wanted `CONNECT`.
    pub connect: bool,
    /// Wanted `CREATE`.
    pub create: bool,
    /// Wanted `TEMPORARY`.
    pub temporary: bool,
}

/// One schema level in a draft.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemaPrivilegesDraft {
    /// Schema name.
    pub name: String,
    /// Wanted level.
    pub level: SchemaLevel,
}

/// The wanted privileges of one role. Only the databases and schemas listed are
/// touched: one left out keeps its current privileges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RolePrivilegesDraft {
    /// Wanted database switches.
    pub databases: Vec<DatabasePrivilegesDraft>,
    /// Wanted schema levels.
    pub schemas: Vec<SchemaPrivilegesDraft>,
}

/// Why a privilege change is refused, or `None`. `connection_user` is the user
/// the connection logs in as: changing its own privileges could cut pow/view off
/// from the database.
pub fn privileges_refusal(role: &str, connection_user: &str, superuser: bool) -> Option<String> {
    if role == connection_user {
        return Some(OWN_PRIVILEGES_MESSAGE.to_owned());
    }
    if superuser {
        return Some(SUPERUSER_MESSAGE.to_owned());
    }
    None
}

/// The level of a schema from what the role has.
///
/// `none`: no `USAGE`, no table privileges (not even a partial write), no
/// default privileges, and no other right (`beyond_read`). `read`:
/// `USAGE`, `SELECT` on every table, no table privilege that writes, default
/// privileges that are read only, and no other right. `write`: `USAGE`,
/// `SELECT`, `INSERT`, `UPDATE` and `DELETE` on every table, and default
/// privileges for all four (any extra right is fine, so `beyond_read` is not
/// looked at). Anything else is `custom`, so a partial write is never hidden,
/// and a right beyond `read` is never hidden under `none` or `read`. A schema
/// with no tables is decided by `USAGE`, the default privileges and
/// `beyond_read` only.
pub(crate) fn schema_access_level(counts: &SchemaAccessCounts) -> SchemaAccessLevel {
    let all_read = counts.can_read == counts.tables;
    if !counts.usage
        && counts.can_read == 0
        && counts.any_write == 0
        && !counts.future_read
        && !counts.future_any_write
        && !counts.beyond_read
    {
        return SchemaAccessLevel::None;
    }
    if counts.usage && all_read && counts.can_write == counts.tables && counts.future_write {
        return SchemaAccessLevel::Write;
    }
    if counts.usage
        && all_read
        && counts.any_write == 0
        && counts.future_read
        && !counts.future_any_write
        && !counts.beyond_read
    {
        return SchemaAccessLevel::Read;
    }
    SchemaAccessLevel::Custom
}

/// The statements that take the role's current privileges to the draft, only
/// for what changes. Database switches come first (one `GRANT` or `REVOKE` per
/// database and direction), then schema levels.
///
/// `ALTER DEFAULT PRIVILEGES` has no `FOR ROLE` here, so it changes the defaults for objects
/// created later by the role that runs the statements (pow/view's user).
///
/// # Errors
/// [`AdminError::NotFound`] when the draft names a database or schema that is not in `current`.
pub(crate) fn role_privileges_sql(
    current: &RolePrivileges,
    draft: &RolePrivilegesDraft,
) -> Result<Vec<String>, AdminError> {
    let role = quote_ident(&current.role);
    let mut out = Vec::new();
    for wanted in &draft.databases {
        let before = current
            .databases
            .iter()
            .find(|database| database.name == wanted.name)
            .ok_or_else(|| {
                AdminError::NotFound(format!("Database \"{}\" was not found.", wanted.name))
            })?;
        let mut grant = Vec::new();
        let mut revoke = Vec::new();
        for (after, was, privilege) in [
            (wanted.connect, before.connect, "CONNECT"),
            (wanted.create, before.create, "CREATE"),
            (wanted.temporary, before.temporary, "TEMPORARY"),
        ] {
            if after == was {
                continue;
            }
            if after {
                grant.push(privilege);
            } else {
                revoke.push(privilege);
            }
        }
        let target = format!("DATABASE {}", quote_ident(&wanted.name));
        if !grant.is_empty() {
            out.push(format!("GRANT {} ON {target} TO {role}", grant.join(", ")));
        }
        if !revoke.is_empty() {
            out.push(format!(
                "REVOKE {} ON {target} FROM {role}",
                revoke.join(", ")
            ));
        }
    }
    for wanted in &draft.schemas {
        let before = current
            .schemas
            .iter()
            .find(|schema| schema.name == wanted.name)
            .ok_or_else(|| {
                AdminError::NotFound(format!("Schema \"{}\" was not found.", wanted.name))
            })?;
        if SchemaAccessLevel::from(wanted.level) != before.level {
            out.extend(schema_level_sql(
                &role,
                &quote_ident(&wanted.name),
                wanted.level,
            ));
        }
    }
    Ok(out)
}

/// The statements that give a role one schema level. `role` and `schema` are
/// already quoted.
///
/// `none` takes away every right the role has in the schema. `read` starts with
/// the same statements, so no right survives, and then grants what reading needs.
/// `write` only grants: a right beyond it stays.
fn schema_level_sql(role: &str, schema: &str, level: SchemaLevel) -> Vec<String> {
    let tables = format!("ALL TABLES IN SCHEMA {schema}");
    let sequences = format!("ALL SEQUENCES IN SCHEMA {schema}");
    // Default privileges apply to objects that the role running these
    // statements creates later.
    let defaults = format!("ALTER DEFAULT PRIVILEGES IN SCHEMA {schema}");
    let none = vec![
        format!("REVOKE ALL ON {tables} FROM {role}"),
        format!("REVOKE ALL ON {sequences} FROM {role}"),
        format!("REVOKE ALL ON SCHEMA {schema} FROM {role}"),
        format!("{defaults} REVOKE ALL ON TABLES FROM {role}"),
        format!("{defaults} REVOKE ALL ON SEQUENCES FROM {role}"),
    ];
    match level {
        SchemaLevel::None => none,
        SchemaLevel::Read => {
            let mut statements = none;
            statements.extend([
                format!("GRANT USAGE ON SCHEMA {schema} TO {role}"),
                format!("GRANT SELECT ON {tables} TO {role}"),
                format!("GRANT SELECT ON {sequences} TO {role}"),
                format!("{defaults} GRANT SELECT ON TABLES TO {role}"),
                format!("{defaults} GRANT SELECT ON SEQUENCES TO {role}"),
            ]);
            statements
        }
        SchemaLevel::Write => vec![
            format!("GRANT USAGE ON SCHEMA {schema} TO {role}"),
            format!("GRANT SELECT, INSERT, UPDATE, DELETE ON {tables} TO {role}"),
            format!("GRANT USAGE, SELECT, UPDATE ON {sequences} TO {role}"),
            format!("{defaults} GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO {role}"),
            format!("{defaults} GRANT USAGE, SELECT, UPDATE ON SEQUENCES TO {role}"),
        ],
    }
}

/// The SQL that reads, for each database of the server, whether the grantee (`$1`, the role's OID)
/// has `CONNECT`, `CREATE` and `TEMPORARY`, and whether `PUBLIC` has `CONNECT` and `TEMPORARY`.
/// A null ACL means PostgreSQL's defaults, as `acldefault` gives them for the owner. The grantee `0`
/// is `PUBLIC`.
const DATABASES_SQL: &str = r#"SELECT d.datname AS name, g.*
  FROM pg_database d
 CROSS JOIN LATERAL (
       SELECT count(*) FILTER (WHERE a.grantee = $1 AND a.privilege_type = 'CONNECT') > 0 AS connect,
              count(*) FILTER (WHERE a.grantee = $1 AND a.privilege_type = 'CREATE') > 0 AS create,
              count(*) FILTER (WHERE a.grantee = $1 AND a.privilege_type = 'TEMPORARY') > 0 AS temporary,
              count(*) FILTER (WHERE a.grantee = 0 AND a.privilege_type = 'CONNECT') > 0 AS public_connect,
              count(*) FILTER (WHERE a.grantee = 0 AND a.privilege_type = 'TEMPORARY') > 0 AS public_temporary
         FROM aclexplode(coalesce(d.datacl, acldefault('d', d.datdba))) a) g
 ORDER BY d.datname"#;

/// The SQL that reads, for each user schema of the connection's database, what the role (`$1`, the
/// role's OID) gets on it: `USAGE`, the counts of tables that it may read and write, the privileges
/// that the default ACL gives it on tables that the current user creates later, and whether it has
/// any right that the read level does not keep.
///
/// The counts leave partitions out, so that a partitioned table counts once. Objects that belong to
/// an extension count nowhere. The sequences of identity columns are included. A null ACL
/// means PostgreSQL's defaults, as `acldefault` gives them for the owner.
fn schemas_sql() -> String {
    format!(
        r#"SELECT n.nspname AS name,
       EXISTS (SELECT FROM aclexplode(coalesce(n.nspacl, acldefault('n', n.nspowner))) a
                WHERE a.grantee = $1 AND a.privilege_type = 'USAGE') AS usage,
       t.tables, t.can_read, t.can_write, t.any_write,
       -- what the role gets on tables that the current user creates later
       ARRAY(SELECT DISTINCT a.privilege_type FROM pg_default_acl d CROSS JOIN aclexplode(d.defaclacl) a
              WHERE d.defaclnamespace = n.oid AND d.defaclobjtype = 'r' AND a.grantee = $1
                AND d.defaclrole = (SELECT r.oid FROM pg_roles r WHERE r.rolname = current_user)
              ORDER BY a.privilege_type) AS future,
       -- a right that the read level does not keep: CREATE on the schema, REFERENCES, TRIGGER or
       -- MAINTAIN on a table, anything but SELECT on a partition (the counts leave partitions out),
       -- any right on a column, USAGE or UPDATE on a sequence, or the same rights in the default
       -- ACL that the current user set for the schema
       (EXISTS (SELECT FROM aclexplode(coalesce(n.nspacl, acldefault('n', n.nspowner))) a
                 WHERE a.grantee = $1 AND a.privilege_type = 'CREATE')
        OR EXISTS (SELECT FROM pg_class c
                    CROSS JOIN LATERAL aclexplode(coalesce(c.relacl, acldefault('r', c.relowner))) a
                    WHERE c.relnamespace = n.oid AND c.relkind IN ('r', 'p', 'v', 'm', 'f') AND {relation_extension}
                      AND a.grantee = $1 AND (a.privilege_type IN ('REFERENCES', 'TRIGGER', 'MAINTAIN')
                                              OR c.relispartition AND a.privilege_type <> 'SELECT'))
        OR EXISTS (SELECT FROM pg_attribute att
                    JOIN pg_class c ON c.oid = att.attrelid
                    CROSS JOIN LATERAL aclexplode(att.attacl) a
                    WHERE c.relnamespace = n.oid AND c.relkind IN ('r', 'p', 'v', 'm', 'f') AND {relation_extension}
                      AND att.attnum > 0 AND NOT att.attisdropped AND a.grantee = $1)
        OR EXISTS (SELECT FROM pg_class c
                    CROSS JOIN LATERAL aclexplode(coalesce(c.relacl, acldefault('S', c.relowner))) a
                    WHERE c.relnamespace = n.oid AND c.relkind = 'S' AND {relation_extension}
                      AND a.grantee = $1 AND a.privilege_type IN ('USAGE', 'UPDATE'))
        OR EXISTS (SELECT FROM pg_default_acl d CROSS JOIN LATERAL aclexplode(d.defaclacl) a
                    WHERE d.defaclnamespace = n.oid AND a.grantee = $1
                      AND d.defaclrole = (SELECT r.oid FROM pg_roles r WHERE r.rolname = current_user)
                      AND ((d.defaclobjtype = 'r' AND a.privilege_type IN ('REFERENCES', 'TRIGGER', 'MAINTAIN'))
                        OR (d.defaclobjtype = 'S' AND a.privilege_type IN ('USAGE', 'UPDATE'))))) AS beyond_read
  FROM pg_namespace n
 CROSS JOIN LATERAL (
       SELECT count(*)::int AS tables,
              count(*) FILTER (WHERE 'SELECT' = ANY(g.privileges))::int AS can_read,
              count(*) FILTER (WHERE g.privileges @> ARRAY['INSERT', 'UPDATE', 'DELETE'])::int AS can_write,
              count(*) FILTER (WHERE g.privileges && ARRAY['INSERT', 'UPDATE', 'DELETE', 'TRUNCATE'])::int AS any_write
         FROM pg_class c
        CROSS JOIN LATERAL (
              SELECT ARRAY(SELECT a.privilege_type FROM aclexplode(coalesce(c.relacl, acldefault('r', c.relowner))) a
                            WHERE a.grantee = $1) AS privileges) g
        WHERE c.relnamespace = n.oid AND c.relkind IN ('r', 'p', 'v', 'm', 'f') AND NOT c.relispartition
          AND {relation_extension}) t
 WHERE {USER_SCHEMAS} AND {namespace_extension}
 ORDER BY n.nspname"#,
        relation_extension = not_extension_member("c.oid", "pg_class"),
        USER_SCHEMAS = USER_SCHEMAS,
        namespace_extension = not_extension_member("n.oid", "pg_namespace"),
    )
}

/// The privileges of a role on the server's databases and on the schemas of the connection's
/// database.
///
/// # Errors
/// [`AdminError::NotFound`] for a role that does not exist, [`AdminError::Postgres`] when PostgreSQL
/// refuses a query.
pub async fn read_role_privileges(
    connection: &mut Connection,
    role: &str,
) -> Result<RolePrivileges, AdminError> {
    let found = connection
        .query(
            r#"SELECT r.oid AS oid, r.rolsuper AS superuser, current_user::text AS current_name
       FROM pg_roles r WHERE r.rolname = $1"#,
            &[(&role, Type::TEXT)],
        )
        .await?;
    let Some(found) = found.first() else {
        return Err(AdminError::NotFound(format!(
            "Role \"{role}\" was not found."
        )));
    };
    let role_oid: u32 = found.get("oid")?;
    let superuser: bool = found.get("superuser")?;
    let current_user: String = found.get("current_name")?;

    let schemas_sql = schemas_sql();
    let [databases, schemas] = connection
        .query_all([
            Query {
                sql: DATABASES_SQL,
                params: &[(&role_oid, Type::OID)],
            },
            Query {
                sql: &schemas_sql,
                params: &[(&role_oid, Type::OID)],
            },
        ])
        .await?;

    let mut database_privileges = Vec::with_capacity(databases.len());
    for row in &databases {
        database_privileges.push(DatabasePrivileges {
            name: row.get("name")?,
            connect: row.get("connect")?,
            create: row.get("create")?,
            temporary: row.get("temporary")?,
            public_connect: row.get("public_connect")?,
            public_temporary: row.get("public_temporary")?,
        });
    }

    let mut schema_privileges = Vec::with_capacity(schemas.len());
    for row in &schemas {
        let future_grants: Vec<String> = row.get("future")?;
        let has = |privilege: &str| future_grants.iter().any(|grant| grant == privilege);
        let future_any_write = WRITE_PRIVILEGES.iter().copied().any(has);
        let counts = SchemaAccessCounts {
            usage: row.get("usage")?,
            tables: row.get("tables")?,
            can_read: row.get("can_read")?,
            can_write: row.get("can_write")?,
            any_write: row.get("any_write")?,
            future_read: has("SELECT") && !future_any_write,
            future_write: ["SELECT", "INSERT", "UPDATE", "DELETE"]
                .into_iter()
                .all(has),
            future_any_write,
            beyond_read: row.get("beyond_read")?,
        };
        schema_privileges.push(SchemaPrivileges {
            name: row.get("name")?,
            level: schema_access_level(&counts),
            counts,
        });
    }

    Ok(RolePrivileges {
        role: role.to_owned(),
        superuser,
        current_user,
        databases: database_privileges,
        schemas: schema_privileges,
    })
}

/// Applies the draft to a role on the server and on the schemas of `database`: only what differs
/// from the current state runs, all in one transaction on `database`. With [`Run::Preview`] the
/// planned statements are returned and nothing runs.
///
/// All or nothing: on an error everything is rolled back and `ran` is 0.
///
/// # Errors
/// [`AdminError`] when the connection is read-only, the role is pow/view's own user or a superuser,
/// the role, the database or a schema does not exist, or the connection cannot be opened. SQL
/// errors come back in the result.
pub async fn apply_role_privileges(
    registry: &PoolRegistry,
    conn: &ConnectionConfig,
    database: &str,
    role: &str,
    draft: &RolePrivilegesDraft,
    run: Run,
) -> Result<AdminResult, AdminError> {
    conn.require_writable()?;
    let mut connection = registry.session(conn, Some(database)).await?;
    let current = read_role_privileges(&mut connection, role).await?;
    if let Some(refusal) = privileges_refusal(role, &conn.user, current.superuser) {
        return Err(AdminError::Refused(refusal));
    }
    let statements = role_privileges_sql(&current, draft)?;
    if statements.is_empty() || run == Run::Preview {
        return Ok(AdminResult::success(&statements, 0));
    }
    Ok(run_transaction(&mut connection, statements).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn role_privileges() -> RolePrivileges {
        RolePrivileges {
            role: "app".to_owned(),
            superuser: false,
            current_user: "powview".to_owned(),
            databases: vec![DatabasePrivileges {
                name: "shop".to_owned(),
                connect: false,
                create: false,
                temporary: false,
                public_connect: true,
                public_temporary: true,
            }],
            schemas: vec![SchemaPrivileges {
                name: "public".to_owned(),
                level: SchemaAccessLevel::None,
                counts: counts(),
            }],
        }
    }

    fn counts() -> SchemaAccessCounts {
        SchemaAccessCounts {
            usage: true,
            tables: 3,
            can_read: 3,
            can_write: 0,
            any_write: 0,
            future_read: true,
            future_write: false,
            future_any_write: false,
            beyond_read: false,
        }
    }

    fn empty_draft() -> RolePrivilegesDraft {
        RolePrivilegesDraft {
            databases: Vec::new(),
            schemas: Vec::new(),
        }
    }

    fn read_statements(schema: &str) -> Vec<String> {
        let mut statements = none_statements(schema);
        statements.extend([
            format!("GRANT USAGE ON SCHEMA {schema} TO \"app\""),
            format!("GRANT SELECT ON ALL TABLES IN SCHEMA {schema} TO \"app\""),
            format!("GRANT SELECT ON ALL SEQUENCES IN SCHEMA {schema} TO \"app\""),
            format!(
                "ALTER DEFAULT PRIVILEGES IN SCHEMA {schema} GRANT SELECT ON TABLES TO \"app\""
            ),
            format!(
                "ALTER DEFAULT PRIVILEGES IN SCHEMA {schema} GRANT SELECT ON SEQUENCES TO \"app\""
            ),
        ]);
        statements
    }

    fn write_statements(schema: &str) -> Vec<String> {
        vec![
            format!("GRANT USAGE ON SCHEMA {schema} TO \"app\""),
            format!(
                "GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA {schema} TO \"app\""
            ),
            format!("GRANT USAGE, SELECT, UPDATE ON ALL SEQUENCES IN SCHEMA {schema} TO \"app\""),
            format!(
                "ALTER DEFAULT PRIVILEGES IN SCHEMA {schema} GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO \"app\""
            ),
            format!(
                "ALTER DEFAULT PRIVILEGES IN SCHEMA {schema} GRANT USAGE, SELECT, UPDATE ON SEQUENCES TO \"app\""
            ),
        ]
    }

    fn none_statements(schema: &str) -> Vec<String> {
        vec![
            format!("REVOKE ALL ON ALL TABLES IN SCHEMA {schema} FROM \"app\""),
            format!("REVOKE ALL ON ALL SEQUENCES IN SCHEMA {schema} FROM \"app\""),
            format!("REVOKE ALL ON SCHEMA {schema} FROM \"app\""),
            format!(
                "ALTER DEFAULT PRIVILEGES IN SCHEMA {schema} REVOKE ALL ON TABLES FROM \"app\""
            ),
            format!(
                "ALTER DEFAULT PRIVILEGES IN SCHEMA {schema} REVOKE ALL ON SEQUENCES FROM \"app\""
            ),
        ]
    }

    #[test]
    fn refusal_checks_the_connection_user_first() {
        assert_eq!(
            privileges_refusal("powview", "powview", false).as_deref(),
            Some(
                "This is the user pow/view connects as. Change its privileges from another connection."
            )
        );
        assert_eq!(
            privileges_refusal("admin", "powview", true).as_deref(),
            Some("Superusers can already do everything; there is nothing to change.")
        );
        assert_eq!(privileges_refusal("app", "powview", false), None);
        assert_eq!(
            privileges_refusal("powview", "powview", true).as_deref(),
            Some(
                "This is the user pow/view connects as. Change its privileges from another connection."
            )
        );
    }

    #[test]
    fn schema_levels_are_none_read_write_or_custom() {
        let bare = SchemaAccessCounts {
            usage: false,
            tables: 3,
            can_read: 0,
            can_write: 0,
            any_write: 0,
            future_read: false,
            future_write: false,
            future_any_write: false,
            beyond_read: false,
        };
        assert_eq!(schema_access_level(&bare), SchemaAccessLevel::None);
        assert_eq!(
            schema_access_level(&SchemaAccessCounts {
                usage: true,
                ..bare
            }),
            SchemaAccessLevel::Custom
        );
        assert_eq!(
            schema_access_level(&SchemaAccessCounts {
                can_read: 1,
                ..bare
            }),
            SchemaAccessLevel::Custom
        );
        assert_eq!(
            schema_access_level(&SchemaAccessCounts {
                can_write: 1,
                any_write: 1,
                ..bare
            }),
            SchemaAccessLevel::Custom
        );
        assert_eq!(
            schema_access_level(&SchemaAccessCounts {
                future_read: true,
                ..bare
            }),
            SchemaAccessLevel::Custom
        );

        assert_eq!(schema_access_level(&counts()), SchemaAccessLevel::Read);
        assert_eq!(
            schema_access_level(&SchemaAccessCounts {
                usage: false,
                ..counts()
            }),
            SchemaAccessLevel::Custom
        );
        assert_eq!(
            schema_access_level(&SchemaAccessCounts {
                can_read: 2,
                ..counts()
            }),
            SchemaAccessLevel::Custom
        );
        assert_eq!(
            schema_access_level(&SchemaAccessCounts {
                future_write: true,
                future_any_write: true,
                ..counts()
            }),
            SchemaAccessLevel::Custom
        );
        assert_eq!(
            schema_access_level(&SchemaAccessCounts {
                future_read: false,
                ..counts()
            }),
            SchemaAccessLevel::Custom
        );
        assert_eq!(
            schema_access_level(&SchemaAccessCounts {
                can_write: 3,
                any_write: 3,
                future_write: true,
                future_any_write: true,
                ..counts()
            }),
            SchemaAccessLevel::Write
        );
        // A write level may carry an extra TRUNCATE.
        assert_eq!(
            schema_access_level(&SchemaAccessCounts {
                can_write: 3,
                any_write: 3,
                future_read: false,
                future_write: true,
                future_any_write: true,
                ..counts()
            }),
            SchemaAccessLevel::Write
        );
        // SELECT and INSERT on every table is custom, not read.
        assert_eq!(
            schema_access_level(&SchemaAccessCounts {
                can_write: 0,
                any_write: 3,
                ..counts()
            }),
            SchemaAccessLevel::Custom
        );
        // TRUNCATE only on every table is custom, not none.
        assert_eq!(
            schema_access_level(&SchemaAccessCounts {
                usage: false,
                can_read: 0,
                can_write: 0,
                any_write: 3,
                future_read: false,
                ..counts()
            }),
            SchemaAccessLevel::Custom
        );
        // An empty schema is decided by usage and the defaults only.
        let empty = SchemaAccessCounts {
            tables: 0,
            can_read: 0,
            can_write: 0,
            ..counts()
        };
        assert_eq!(schema_access_level(&empty), SchemaAccessLevel::Read);
        assert_eq!(
            schema_access_level(&SchemaAccessCounts {
                future_write: true,
                future_any_write: true,
                ..empty
            }),
            SchemaAccessLevel::Write
        );
        assert_eq!(
            schema_access_level(&SchemaAccessCounts {
                usage: false,
                ..empty
            }),
            SchemaAccessLevel::Custom
        );
    }

    #[test]
    fn a_right_beyond_read_makes_none_and_read_custom_but_not_write() {
        let beyond = |counts: SchemaAccessCounts| SchemaAccessCounts {
            beyond_read: true,
            ..counts
        };
        // Given alone, a right beyond read turns read into custom.
        assert_eq!(
            schema_access_level(&beyond(counts())),
            SchemaAccessLevel::Custom
        );
        // And a schema that has nothing else is custom, not none.
        assert_eq!(
            schema_access_level(&beyond(SchemaAccessCounts {
                usage: false,
                can_read: 0,
                future_read: false,
                ..counts()
            })),
            SchemaAccessLevel::Custom
        );
        // Write promises a minimum, so a right beyond it stays write.
        assert_eq!(
            schema_access_level(&beyond(SchemaAccessCounts {
                can_write: 3,
                any_write: 3,
                future_write: true,
                future_any_write: true,
                ..counts()
            })),
            SchemaAccessLevel::Write
        );
    }

    #[test]
    fn the_schema_json_carries_beyond_read() {
        let json = serde_json::to_value(SchemaAccessCounts {
            beyond_read: true,
            ..counts()
        })
        .expect("serializes");
        assert_eq!(json["beyondRead"], serde_json::json!(true));
    }

    #[test]
    fn database_switches_grant_and_revoke_per_direction() {
        assert_eq!(
            role_privileges_sql(
                &role_privileges(),
                &RolePrivilegesDraft {
                    databases: vec![DatabasePrivilegesDraft {
                        name: "shop".to_owned(),
                        connect: true,
                        create: false,
                        temporary: false,
                    }],
                    ..empty_draft()
                }
            )
            .expect("known database"),
            ["GRANT CONNECT ON DATABASE \"shop\" TO \"app\""]
        );
        let current = RolePrivileges {
            databases: vec![DatabasePrivileges {
                connect: true,
                create: true,
                ..role_privileges().databases[0].clone()
            }],
            ..role_privileges()
        };
        assert_eq!(
            role_privileges_sql(
                &current,
                &RolePrivilegesDraft {
                    databases: vec![DatabasePrivilegesDraft {
                        name: "shop".to_owned(),
                        connect: false,
                        create: false,
                        temporary: false,
                    }],
                    ..empty_draft()
                }
            )
            .expect("known database"),
            ["REVOKE CONNECT, CREATE ON DATABASE \"shop\" FROM \"app\""]
        );
        let current = RolePrivileges {
            databases: vec![DatabasePrivileges {
                temporary: true,
                ..role_privileges().databases[0].clone()
            }],
            ..role_privileges()
        };
        assert_eq!(
            role_privileges_sql(
                &current,
                &RolePrivilegesDraft {
                    databases: vec![DatabasePrivilegesDraft {
                        name: "shop".to_owned(),
                        connect: true,
                        create: true,
                        temporary: false,
                    }],
                    ..empty_draft()
                }
            )
            .expect("known database"),
            [
                "GRANT CONNECT, CREATE ON DATABASE \"shop\" TO \"app\"",
                "REVOKE TEMPORARY ON DATABASE \"shop\" FROM \"app\"",
            ]
        );
    }

    #[test]
    fn matching_drafts_produce_no_statements() {
        assert_eq!(
            role_privileges_sql(&role_privileges(), &empty_draft()).expect("valid"),
            Vec::<String>::new()
        );
        assert_eq!(
            role_privileges_sql(
                &role_privileges(),
                &RolePrivilegesDraft {
                    databases: vec![DatabasePrivilegesDraft {
                        name: "shop".to_owned(),
                        connect: false,
                        create: false,
                        temporary: false,
                    }],
                    schemas: vec![SchemaPrivilegesDraft {
                        name: "public".to_owned(),
                        level: SchemaLevel::None,
                    }],
                }
            )
            .expect("valid"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn odd_names_are_quoted() {
        let current = RolePrivileges {
            role: "Ann's \"role\"".to_owned(),
            databases: vec![DatabasePrivileges {
                name: "my \"odd\" db".to_owned(),
                connect: false,
                create: false,
                temporary: false,
                public_connect: true,
                public_temporary: true,
            }],
            schemas: vec![SchemaPrivileges {
                name: "weird name".to_owned(),
                level: SchemaAccessLevel::None,
                counts: counts(),
            }],
            ..role_privileges()
        };
        assert_eq!(
            role_privileges_sql(
                &current,
                &RolePrivilegesDraft {
                    databases: vec![DatabasePrivilegesDraft {
                        name: "my \"odd\" db".to_owned(),
                        connect: true,
                        create: false,
                        temporary: false,
                    }],
                    ..empty_draft()
                }
            )
            .expect("known database"),
            ["GRANT CONNECT ON DATABASE \"my \"\"odd\"\" db\" TO \"Ann's \"\"role\"\"\""]
        );
        assert_eq!(
            role_privileges_sql(
                &current,
                &RolePrivilegesDraft {
                    schemas: vec![SchemaPrivilegesDraft {
                        name: "weird name".to_owned(),
                        level: SchemaLevel::Read,
                    }],
                    ..empty_draft()
                }
            )
            .expect("known schema")[5],
            "GRANT USAGE ON SCHEMA \"weird name\" TO \"Ann's \"\"role\"\"\""
        );
    }

    #[test]
    fn unknown_databases_and_schemas_throw() {
        let error = role_privileges_sql(
            &role_privileges(),
            &RolePrivilegesDraft {
                databases: vec![DatabasePrivilegesDraft {
                    name: "other".to_owned(),
                    connect: true,
                    create: false,
                    temporary: false,
                }],
                ..empty_draft()
            },
        )
        .expect_err("unknown database");
        assert_eq!(error.to_string(), "Database \"other\" was not found.");

        let error = role_privileges_sql(
            &role_privileges(),
            &RolePrivilegesDraft {
                schemas: vec![SchemaPrivilegesDraft {
                    name: "nope".to_owned(),
                    level: SchemaLevel::Read,
                }],
                ..empty_draft()
            },
        )
        .expect_err("unknown schema");
        assert_eq!(error.to_string(), "Schema \"nope\" was not found.");
    }

    #[test]
    fn every_level_change_uses_the_exact_statements() {
        let at = |level: SchemaAccessLevel| RolePrivileges {
            schemas: vec![SchemaPrivileges {
                name: "public".to_owned(),
                level,
                counts: counts(),
            }],
            ..role_privileges()
        };
        let expected = [
            (SchemaLevel::None, none_statements("\"public\"")),
            (SchemaLevel::Read, read_statements("\"public\"")),
            (SchemaLevel::Write, write_statements("\"public\"")),
        ];
        for from in [
            SchemaAccessLevel::None,
            SchemaAccessLevel::Read,
            SchemaAccessLevel::Write,
            SchemaAccessLevel::Custom,
        ] {
            for (to, statements) in &expected {
                let sql = role_privileges_sql(
                    &at(from),
                    &RolePrivilegesDraft {
                        schemas: vec![SchemaPrivilegesDraft {
                            name: "public".to_owned(),
                            level: *to,
                        }],
                        ..empty_draft()
                    },
                )
                .expect("known schema");
                let unchanged = matches!(
                    (from, *to),
                    (SchemaAccessLevel::None, SchemaLevel::None)
                        | (SchemaAccessLevel::Read, SchemaLevel::Read)
                        | (SchemaAccessLevel::Write, SchemaLevel::Write)
                );
                if unchanged {
                    assert_eq!(sql, Vec::<String>::new(), "{from:?} to {to:?}");
                } else {
                    assert_eq!(&sql, statements, "{from:?} to {to:?}");
                }
            }
        }
    }

    #[test]
    fn schemas_left_out_are_not_touched_and_databases_come_first() {
        let current = RolePrivileges {
            schemas: vec![
                SchemaPrivileges {
                    name: "a".to_owned(),
                    level: SchemaAccessLevel::None,
                    counts: counts(),
                },
                SchemaPrivileges {
                    name: "b".to_owned(),
                    level: SchemaAccessLevel::None,
                    counts: counts(),
                },
            ],
            ..role_privileges()
        };
        let sql = role_privileges_sql(
            &current,
            &RolePrivilegesDraft {
                databases: vec![DatabasePrivilegesDraft {
                    name: "shop".to_owned(),
                    connect: true,
                    create: false,
                    temporary: false,
                }],
                schemas: vec![SchemaPrivilegesDraft {
                    name: "b".to_owned(),
                    level: SchemaLevel::Read,
                }],
            },
        )
        .expect("valid");
        assert_eq!(sql[0], "GRANT CONNECT ON DATABASE \"shop\" TO \"app\"");
        assert_eq!(sql[1..], read_statements("\"b\"")[..]);
    }

    #[test]
    fn schema_json_has_the_flat_wire_shape() {
        let json = serde_json::to_value(SchemaPrivileges {
            name: "public".to_owned(),
            level: SchemaAccessLevel::Custom,
            counts: counts(),
        })
        .expect("serializes");
        assert_eq!(
            json,
            serde_json::json!({
                "name": "public",
                "level": "custom",
                "usage": true,
                "tables": 3,
                "canRead": 3,
                "canWrite": 0,
                "anyWrite": 0,
                "futureRead": true,
                "futureWrite": false,
                "futureAnyWrite": false,
                "beyondRead": false
            })
        );
    }
}
