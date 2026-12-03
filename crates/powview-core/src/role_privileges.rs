//! What a role may do: database switches (`CONNECT`, `CREATE`, `TEMPORARY`) and
//! schema levels (`none`, `read`, `write`).
//!
//! Port of `src/server/role-privileges.server.ts` and the role-privilege part of
//! `src/lib/ddl.ts` (`rolePrivilegesSql`, `schemaAccessLevel`,
//! `SchemaAccessCounts`). The client sends a draft, never SQL: this module reads
//! the current state from the catalog itself and builds the statements with
//! [`crate::literal::quote_ident`]. Only explicit grants count, and `PUBLIC` is
//! reported apart.
//!
//! Functions take a pool for the database that is open in the app: schema
//! levels are read from it and the transaction runs in it. The database
//! switches read identically from any database (`pg_database` is cluster-wide).
//! The runner, the result shape and the refusal are shared with the database
//! changes ([`crate::db_admin`]), like the reference shares them.

use serde::{Deserialize, Serialize};
use sqlx::postgres::types::Oid;
use sqlx::{AssertSqlSafe, PgPool, Row as _};

use crate::db_admin::{DatabaseAdminResult, DbAdminError, refuse_read_only, run_transaction};
use crate::introspect::not_extension_member;
use crate::literal::quote_ident;
use crate::types::ConnectionConfig;

/// pow/view's own user cannot have its privileges changed from here: that could
/// cut pow/view off from the database.
pub const OWN_USER_MESSAGE: &str =
    "This is the user pow/view connects as. Change its privileges from another connection.";

/// A superuser already has every privilege, so there is nothing to change.
pub const SUPERUSER_MESSAGE: &str =
    "Superusers can already do everything; there is nothing to change.";

/// The role's OID as the first bind parameter (the grantee; `0` is `PUBLIC`).
const ROLE_OID: &str = "$1::oid";

/// Privileges that make a schema "write" on tables.
const WRITE_PRIVILEGES: [&str; 4] = ["INSERT", "UPDATE", "DELETE", "TRUNCATE"];

/// The privileges `SELECT`, `INSERT`, `UPDATE` and `DELETE` without `TRUNCATE`.
const ALL_WRITE: [&str; 3] = ["INSERT", "UPDATE", "DELETE"];

/// What a role may do in one schema: none, read (SELECT only), write (read and
/// change), or custom (anything else).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SchemaAccessLevel {
    /// No USAGE, no table privileges and no default privileges that write.
    None,
    /// USAGE, SELECT on every table, no write privilege, read-only defaults.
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
}

/// One schema of a role's current privileges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemaPrivileges {
    /// Schema name.
    pub name: String,
    /// The level the counts describe.
    pub level: SchemaAccessLevel,
    /// The counts behind the level, inlined like the reference's object spread.
    #[serde(flatten)]
    pub counts: SchemaAccessCounts,
}

/// The privileges of one role, from explicit grants only (`PUBLIC` is reported
/// apart). Database switches cover the whole server; schema levels cover the
/// pool's database.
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
    /// USAGE and SELECT on every table and sequence.
    Read,
    /// USAGE, SELECT/INSERT/UPDATE/DELETE on tables and USAGE/SELECT/UPDATE on
    /// sequences.
    Write,
}

impl SchemaLevel {
    /// Whether this wanted level equals a current level. A `custom` current
    /// level never equals a draft level, so it is always changed.
    fn equals(self, level: SchemaAccessLevel) -> bool {
        matches!(
            (self, level),
            (Self::None, SchemaAccessLevel::None)
                | (Self::Read, SchemaAccessLevel::Read)
                | (Self::Write, SchemaAccessLevel::Write)
        )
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
        return Some(OWN_USER_MESSAGE.to_owned());
    }
    if superuser {
        return Some(SUPERUSER_MESSAGE.to_owned());
    }
    None
}

/// The level of a schema from what the role has.
///
/// `none`: no `USAGE`, no table privileges (not even a partial write) and no
/// default privileges that write. `read`: `USAGE`, `SELECT` on every table, no
/// table privilege that writes, and default privileges that are read only.
/// `write`: `USAGE`, `SELECT`, `INSERT`, `UPDATE` and `DELETE` on every table,
/// and default privileges for all four (any extra `TRUNCATE` is fine). Anything
/// else is `custom`, so a partial write is never hidden. A schema with no
/// tables is decided by `USAGE` and the default privileges only.
pub fn schema_access_level(counts: &SchemaAccessCounts) -> SchemaAccessLevel {
    let all_read = counts.can_read == counts.tables;
    if !counts.usage
        && counts.can_read == 0
        && counts.any_write == 0
        && !counts.future_read
        && !counts.future_any_write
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
    {
        return SchemaAccessLevel::Read;
    }
    SchemaAccessLevel::Custom
}

/// The statements that take the role's current privileges to the draft, only
/// for what changes. Database switches come first (one `GRANT` or `REVOKE` per
/// database and direction), then schema levels.
///
/// Throws (`Err`) when the draft names a database or schema that is not in
/// `current`. `ALTER DEFAULT PRIVILEGES` has no `FOR ROLE` here, so it changes
/// the defaults for objects created later by the role that runs the statements
/// (pow/view's user).
pub fn role_privileges_sql(
    current: &RolePrivileges,
    draft: &RolePrivilegesDraft,
) -> Result<Vec<String>, DbAdminError> {
    let role = quote_ident(&current.role);
    let mut out = Vec::new();
    for wanted in &draft.databases {
        let before = current
            .databases
            .iter()
            .find(|database| database.name == wanted.name)
            .ok_or_else(|| {
                DbAdminError::Message(format!("Database \"{}\" was not found.", wanted.name))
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
                DbAdminError::Message(format!("Schema \"{}\" was not found.", wanted.name))
            })?;
        if !wanted.level.equals(before.level) {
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
fn schema_level_sql(role: &str, schema: &str, level: SchemaLevel) -> Vec<String> {
    let tables = format!("ALL TABLES IN SCHEMA {schema}");
    let sequences = format!("ALL SEQUENCES IN SCHEMA {schema}");
    // Default privileges apply to objects that the role running these
    // statements creates later.
    let defaults = format!("ALTER DEFAULT PRIVILEGES IN SCHEMA {schema}");
    match level {
        SchemaLevel::None => vec![
            format!("REVOKE ALL ON {tables} FROM {role}"),
            format!("REVOKE ALL ON {sequences} FROM {role}"),
            format!("REVOKE ALL ON SCHEMA {schema} FROM {role}"),
            format!("{defaults} REVOKE ALL ON TABLES FROM {role}"),
            format!("{defaults} REVOKE ALL ON SEQUENCES FROM {role}"),
        ],
        SchemaLevel::Read => vec![
            format!("GRANT USAGE ON SCHEMA {schema} TO {role}"),
            format!("REVOKE INSERT, UPDATE, DELETE, TRUNCATE ON {tables} FROM {role}"),
            format!("GRANT SELECT ON {tables} TO {role}"),
            format!("GRANT SELECT ON {sequences} TO {role}"),
            format!("{defaults} REVOKE INSERT, UPDATE, DELETE, TRUNCATE ON TABLES FROM {role}"),
            format!("{defaults} GRANT SELECT ON TABLES TO {role}"),
            format!("{defaults} GRANT SELECT ON SEQUENCES TO {role}"),
        ],
        SchemaLevel::Write => vec![
            format!("GRANT USAGE ON SCHEMA {schema} TO {role}"),
            format!("GRANT SELECT, INSERT, UPDATE, DELETE ON {tables} TO {role}"),
            format!("GRANT USAGE, SELECT, UPDATE ON {sequences} TO {role}"),
            format!("{defaults} GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO {role}"),
            format!("{defaults} GRANT USAGE, SELECT, UPDATE ON SEQUENCES TO {role}"),
        ],
    }
}

/// `hasGrant`: whether the grantee (`$1::oid` for the role, `0` for `PUBLIC`)
/// has one of `privileges` in the object's ACL. A null ACL means PostgreSQL's
/// defaults, as `acldefault` gives them for the owner.
fn has_grant(acl: &str, kind: &str, owner: &str, privileges: &[&str], grantee: &str) -> String {
    let list = privileges
        .iter()
        .map(|privilege| format!("'{privilege}'"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "EXISTS (SELECT 1 FROM aclexplode(COALESCE({acl}, acldefault('{kind}', {owner}))) a
                   WHERE a.grantee = {grantee} AND a.privilege_type IN ({list}))"
    )
}

/// One row per database of the server. Only the database's own ACL matters here.
fn databases_sql() -> String {
    format!(
        r#"SELECT d.datname AS name,
       {connect} AS connect,
       {create} AS create,
       {temporary} AS temporary,
       {public_connect} AS public_connect,
       {public_temporary} AS public_temporary
  FROM pg_database d
 ORDER BY d.datname"#,
        connect = has_grant("d.datacl", "d", "d.datdba", &["CONNECT"], ROLE_OID),
        create = has_grant("d.datacl", "d", "d.datdba", &["CREATE"], ROLE_OID),
        temporary = has_grant("d.datacl", "d", "d.datdba", &["TEMPORARY"], ROLE_OID),
        public_connect = has_grant("d.datacl", "d", "d.datdba", &["CONNECT"], "0"),
        public_temporary = has_grant("d.datacl", "d", "d.datdba", &["TEMPORARY"], "0"),
    )
}

/// The tables that count for a schema: not partitions, not extension members.
fn tables_of_schema() -> String {
    format!(
        "c.relnamespace = n.oid AND c.relkind IN ('r', 'p', 'v', 'm', 'f') AND NOT c.relispartition
  AND {}",
        not_extension_member("c.oid", "pg_class")
    )
}

/// One row per user schema of the open database. `future_grants` lists the
/// privileges that the default ACL gives the role on new tables, for tables that
/// the current user creates.
fn schemas_sql() -> String {
    let tables = tables_of_schema();
    let namespace_extension = not_extension_member("n.oid", "pg_namespace");
    format!(
        r#"SELECT n.nspname AS name,
       {usage} AS usage,
       (SELECT count(*)::int FROM pg_class c WHERE {tables}) AS tables,
       (SELECT count(*)::int FROM pg_class c WHERE {tables}
          AND {can_read}) AS can_read,
       (SELECT count(*)::int FROM pg_class c WHERE {tables}
          AND {can_insert}
          AND {can_update}
          AND {can_delete}) AS can_write,
       (SELECT count(*)::int FROM pg_class c WHERE {tables}
          AND {any_write}) AS any_write,
       (SELECT coalesce(array_agg(DISTINCT a.privilege_type::text), '{{}}')
          FROM pg_default_acl d, aclexplode(d.defaclacl) a
         WHERE d.defaclnamespace = n.oid AND d.defaclobjtype = 'r'
           AND d.defaclrole = (SELECT r.oid FROM pg_roles r WHERE r.rolname = current_user)
           AND a.grantee = {role_oid}) AS future_grants
  FROM pg_namespace n
 WHERE n.nspname NOT IN ('pg_catalog', 'information_schema')
   AND n.nspname !~ '^pg_toast' AND n.nspname !~ '^pg_temp_'
   AND {namespace_extension}
 ORDER BY n.nspname"#,
        usage = has_grant("n.nspacl", "n", "n.nspowner", &["USAGE"], ROLE_OID),
        can_read = has_grant("c.relacl", "r", "c.relowner", &["SELECT"], ROLE_OID),
        can_insert = has_grant("c.relacl", "r", "c.relowner", &["INSERT"], ROLE_OID),
        can_update = has_grant("c.relacl", "r", "c.relowner", &["UPDATE"], ROLE_OID),
        can_delete = has_grant("c.relacl", "r", "c.relowner", &["DELETE"], ROLE_OID),
        any_write = has_grant("c.relacl", "r", "c.relowner", &WRITE_PRIVILEGES, ROLE_OID),
        role_oid = ROLE_OID,
    )
}

/// The privileges of a role. Database switches cover the whole server; schema
/// levels cover the pool's database. Throws for an unknown role.
pub async fn read_role_privileges(
    pool: &PgPool,
    role: &str,
) -> Result<RolePrivileges, DbAdminError> {
    let found = sqlx::query(
        r#"SELECT r.oid AS oid, r.rolsuper AS superuser, current_user::text AS current_name
       FROM pg_roles r WHERE r.rolname = $1"#,
    )
    .bind(role)
    .fetch_optional(pool)
    .await?;
    let Some(found) = found else {
        return Err(DbAdminError::Message(format!(
            "Role \"{role}\" was not found."
        )));
    };
    let role_oid: Oid = found.try_get("oid")?;
    let superuser: bool = found.try_get("superuser")?;
    let current_user: String = found.try_get("current_name")?;

    let database_sql = databases_sql();
    let schema_sql = schemas_sql();
    let (databases, schemas) = tokio::try_join!(
        sqlx::query(AssertSqlSafe(database_sql.as_str()))
            .bind(role_oid)
            .fetch_all(pool),
        sqlx::query(AssertSqlSafe(schema_sql.as_str()))
            .bind(role_oid)
            .fetch_all(pool),
    )?;

    let mut database_privileges = Vec::with_capacity(databases.len());
    for row in &databases {
        database_privileges.push(DatabasePrivileges {
            name: row.try_get("name")?,
            connect: row.try_get("connect")?,
            create: row.try_get("create")?,
            temporary: row.try_get("temporary")?,
            public_connect: row.try_get("public_connect")?,
            public_temporary: row.try_get("public_temporary")?,
        });
    }

    let mut schema_privileges = Vec::with_capacity(schemas.len());
    for row in &schemas {
        let future_grants: Vec<String> = row.try_get("future_grants")?;
        let has = |privileges: &[&str]| {
            privileges
                .iter()
                .all(|privilege| future_grants.iter().any(|grant| grant == privilege))
        };
        let has_any_write = WRITE_PRIVILEGES
            .iter()
            .any(|privilege| future_grants.iter().any(|grant| grant == privilege));
        let all_write = ["SELECT", ALL_WRITE[0], ALL_WRITE[1], ALL_WRITE[2]];
        let counts = SchemaAccessCounts {
            usage: row.try_get("usage")?,
            tables: row.try_get("tables")?,
            can_read: row.try_get("can_read")?,
            can_write: row.try_get("can_write")?,
            any_write: row.try_get("any_write")?,
            future_read: has(&["SELECT"]) && !has_any_write,
            future_write: has(&all_write),
            future_any_write: has_any_write,
        };
        schema_privileges.push(SchemaPrivileges {
            name: row.try_get("name")?,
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

/// Applies the draft to a role: only what differs from the current state runs,
/// all in one transaction on the pool's database.
///
/// All or nothing: on an error everything is rolled back and `ran` is 0. Throws
/// for a read-only connection, pow/view's own user, a superuser, and an unknown
/// role, database or schema; SQL errors come back in the result.
pub async fn apply_role_privileges(
    pool: &PgPool,
    conn: &ConnectionConfig,
    role: &str,
    draft: &RolePrivilegesDraft,
) -> Result<DatabaseAdminResult, DbAdminError> {
    refuse_read_only(conn)?;
    let current = read_role_privileges(pool, role).await?;
    if let Some(refusal) = privileges_refusal(role, &conn.user, current.superuser) {
        return Err(DbAdminError::Message(refusal));
    }
    let statements = role_privileges_sql(&current, draft)?;
    if statements.is_empty() {
        return Ok(DatabaseAdminResult {
            ok: true,
            statements,
            ran: 0,
            failed_statement: None,
            error: None,
        });
    }
    run_transaction(pool, &statements).await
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
        }
    }

    fn empty_draft() -> RolePrivilegesDraft {
        RolePrivilegesDraft {
            databases: Vec::new(),
            schemas: Vec::new(),
        }
    }

    fn read_statements(schema: &str) -> Vec<String> {
        vec![
            format!("GRANT USAGE ON SCHEMA {schema} TO \"app\""),
            format!(
                "REVOKE INSERT, UPDATE, DELETE, TRUNCATE ON ALL TABLES IN SCHEMA {schema} FROM \"app\""
            ),
            format!("GRANT SELECT ON ALL TABLES IN SCHEMA {schema} TO \"app\""),
            format!("GRANT SELECT ON ALL SEQUENCES IN SCHEMA {schema} TO \"app\""),
            format!(
                "ALTER DEFAULT PRIVILEGES IN SCHEMA {schema} REVOKE INSERT, UPDATE, DELETE, TRUNCATE ON TABLES FROM \"app\""
            ),
            format!(
                "ALTER DEFAULT PRIVILEGES IN SCHEMA {schema} GRANT SELECT ON TABLES TO \"app\""
            ),
            format!(
                "ALTER DEFAULT PRIVILEGES IN SCHEMA {schema} GRANT SELECT ON SEQUENCES TO \"app\""
            ),
        ]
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
    fn schema_levels_follow_the_reference_rules() {
        let bare = SchemaAccessCounts {
            usage: false,
            tables: 3,
            can_read: 0,
            can_write: 0,
            any_write: 0,
            future_read: false,
            future_write: false,
            future_any_write: false,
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
            .expect("known schema")[0],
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
    fn schema_json_has_the_reference_shape() {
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
                "futureAnyWrite": false
            })
        );
    }
}
