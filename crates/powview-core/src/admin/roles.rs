//! Creating, changing and dropping PostgreSQL roles (users and groups).
//!
//! The client sends the wanted state, never SQL: this module reads the current state from the
//! catalog and builds every statement itself with [`crate::query::literal::quote_ident`] and
//! [`crate::query::literal::quote_literal`]. A typed password becomes a SCRAM-SHA-256 verifier here
//! ([`scram_sha_256`]); the plain text never reaches PostgreSQL and the verifier is masked
//! out of every returned statement.
//!
//! The changes run on the connection's default database. The runners, the result shape and the
//! name and setting checks are shared with the database changes ([`crate::admin::statements`]).

use chrono::{DateTime, NaiveDate};
use postgres_protocol::password::scram_sha_256;
use serde::{Deserialize, Serialize};

use crate::admin::error::AdminError;
use crate::admin::introspect::{DatabaseSetting, list_roles, parse_settings};
use crate::admin::statements::{
    AdminResult, Run, comment_sql, connection_limit_problem, name_problem, run_statements,
    settings_problems, settings_sql,
};
use crate::connections::pool::PoolRegistry;
use crate::connections::types::ConnectionConfig;
use crate::postgres::{Connection, PgError, Row};
use crate::query::literal::{quote_ident, quote_literal};

/// What a planned statement shows in place of a password's SCRAM verifier, in the statements of a
/// preview and of a run alike, so the password never leaves the server.
pub const PASSWORD_MASK: &str = "'********'";

/// pow/view's own user cannot be renamed, turned into a group, or dropped from here.
pub const OWN_USER_MESSAGE: &str =
    "This is the user pow/view connects as. Change it from another connection.";

/// Shown when `DROP ROLE` fails with SQLSTATE 2BP01 (dependent objects).
pub const DEPENDENT_OBJECTS_MESSAGE: &str = "This role still owns objects or has privileges. Choose a role to take over its objects, or turn on \"Remove its privileges\".";

/// A PostgreSQL role (user or group) with what the Roles page shows.
///
/// `has_password` is `null` when the role of the connection may not read `pg_authid`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RoleInfo {
    /// Role name.
    pub name: String,
    /// Whether the role may log in (`LOGIN`).
    pub can_login: bool,
    /// Whether the role is a superuser.
    pub superuser: bool,
    /// Whether the role may create databases.
    pub create_db: bool,
    /// Whether the role may create roles.
    pub create_role: bool,
    /// Whether the role inherits the privileges of its member roles.
    pub inherit: bool,
    /// Whether the role may start replication connections.
    pub replication: bool,
    /// Whether the role bypasses row-level security.
    pub bypass_rls: bool,
    /// Connection limit, or `null` for no limit (PostgreSQL stores -1).
    pub connection_limit: Option<i32>,
    /// Expiry in RFC 3339 with the offset of the session's time zone, such as
    /// `2030-06-01T07:00:00.000000+07:00`, or `null` for never (`infinity` is reported as `null`
    /// too).
    pub valid_until: Option<String>,
    /// Roles this role is a member of, sorted.
    pub member_of: Vec<String>,
    /// Roles that are members of this one, sorted.
    pub members: Vec<String>,
    /// The role comment.
    pub comment: Option<String>,
    /// `pg_stat_activity` rows for this role.
    pub sessions: i32,
    /// Role-level settings (`ALTER ROLE ... SET`), not tied to a database.
    pub settings: Vec<DatabaseSetting>,
    /// Whether this is the role the connection logs in as.
    pub is_current_user: bool,
    /// Whether the role has a password; `null` when that is not known.
    pub has_password: Option<bool>,
}

/// The wanted state of a role. The server builds the SQL from it; the client
/// never sends SQL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoleDraft {
    /// Role name, used exactly as it is given.
    pub name: String,
    /// Whether the role may log in.
    pub can_login: bool,
    /// `None`: leave the password as it is (edit) or set none (create). An
    /// empty string is refused.
    pub password: Option<String>,
    /// Whether the role is a superuser.
    pub superuser: bool,
    /// Whether the role may create databases.
    pub create_db: bool,
    /// Whether the role may create roles.
    pub create_role: bool,
    /// Whether the role inherits the privileges of its member roles.
    pub inherit: bool,
    /// Whether the role may start replication connections.
    pub replication: bool,
    /// Whether the role bypasses row-level security.
    pub bypass_rls: bool,
    /// Connection limit, or `null` for no limit.
    pub connection_limit: Option<i32>,
    /// Expiry as a date or date and time, or `null` for no expiry.
    pub valid_until: Option<String>,
    /// Roles this role should be a member of.
    pub member_of: Vec<String>,
    /// The role comment.
    pub comment: Option<String>,
    /// Role-level settings.
    pub settings: Vec<DatabaseSetting>,
}

/// The options of [`drop_role`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DropRoleOptions {
    /// A role that takes over the dropped role's objects (`REASSIGN OWNED BY`),
    /// or `null` to skip reassignment.
    pub reassign_to: Option<String>,
    /// Whether to run `DROP OWNED BY` first.
    pub drop_owned: bool,
}

/// A boolean attribute of a role.
struct RoleFlag {
    /// The keyword that turns the attribute on.
    on: &'static str,
    /// The keyword that turns the attribute off.
    off: &'static str,
    /// The value that `CREATE ROLE` has without a keyword, which is then left out. `None` writes the
    /// keyword for both values.
    unwritten: Option<bool>,
    /// The value in a draft.
    wanted: fn(&RoleDraft) -> bool,
    /// The value that a role has now.
    current: fn(&RoleInfo) -> bool,
}

impl RoleFlag {
    /// The keyword for a value of the attribute.
    fn keyword(&self, value: bool) -> &'static str {
        if value { self.on } else { self.off }
    }
}

/// Every boolean attribute of a role, in the order that the statements name them.
const ROLE_FLAGS: [RoleFlag; 7] = [
    RoleFlag {
        on: "LOGIN",
        off: "NOLOGIN",
        unwritten: None,
        wanted: |draft| draft.can_login,
        current: |role| role.can_login,
    },
    RoleFlag {
        on: "SUPERUSER",
        off: "NOSUPERUSER",
        unwritten: Some(false),
        wanted: |draft| draft.superuser,
        current: |role| role.superuser,
    },
    RoleFlag {
        on: "CREATEDB",
        off: "NOCREATEDB",
        unwritten: Some(false),
        wanted: |draft| draft.create_db,
        current: |role| role.create_db,
    },
    RoleFlag {
        on: "CREATEROLE",
        off: "NOCREATEROLE",
        unwritten: Some(false),
        wanted: |draft| draft.create_role,
        current: |role| role.create_role,
    },
    RoleFlag {
        on: "INHERIT",
        off: "NOINHERIT",
        unwritten: Some(true),
        wanted: |draft| draft.inherit,
        current: |role| role.inherit,
    },
    RoleFlag {
        on: "REPLICATION",
        off: "NOREPLICATION",
        unwritten: Some(false),
        wanted: |draft| draft.replication,
        current: |role| role.replication,
    },
    RoleFlag {
        on: "BYPASSRLS",
        off: "NOBYPASSRLS",
        unwritten: Some(false),
        wanted: |draft| draft.bypass_rls,
        current: |role| role.bypass_rls,
    },
];

/// The first problem with a role draft, in plain English, or `None`.
///
/// `taken` lists the other existing role names.
pub(crate) fn role_problem(draft: &RoleDraft, taken: &[String]) -> Option<String> {
    let name = draft.name.as_str();
    if let Some(problem) = name_problem(name, taken) {
        return Some(problem.to_owned());
    }
    if name.starts_with("pg_") {
        return Some("Names starting with pg_ are reserved.".to_owned());
    }
    if draft.password.as_deref() == Some("") {
        return Some("Enter a password or leave it unchanged.".to_owned());
    }
    if let Some(problem) = settings_problems(&draft.settings).into_iter().next() {
        return Some(problem);
    }
    if let Some(problem) = connection_limit_problem(draft.connection_limit) {
        return Some(problem.to_owned());
    }
    if let Some(until) = draft.valid_until.as_deref()
        && !is_valid_expiry(until)
    {
        return Some(
            "Expiry must be a date or a date and time, such as 2030-12-31 or 2030-12-31T23:59:00Z."
                .to_owned(),
        );
    }
    if draft.member_of.iter().any(|member| member == name) {
        return Some("A role cannot be a member of itself.".to_owned());
    }
    None
}

/// Whether an expiry is a date (`2030-12-31`) or a date and time with a zone, as RFC 3339 writes
/// it (`2030-12-31T23:59:00Z`, `2030-12-31T23:59:00.5+07:00`), and the date and time exist.
fn is_valid_expiry(value: &str) -> bool {
    NaiveDate::parse_from_str(value, "%Y-%m-%d").is_ok()
        || DateTime::parse_from_rfc3339(value).is_ok()
}

/// `CREATE ROLE` with the draft's attributes, memberships, comment and settings. `password_sql` is
/// a quoted literal (a SCRAM verifier) or `None`. [`role_problem`] has checked the draft.
///
/// # Errors
/// [`AdminError::Refused`] for a setting that cannot be used.
pub(crate) fn create_role_sql(
    draft: &RoleDraft,
    password_sql: Option<&str>,
) -> Result<Vec<String>, AdminError> {
    let target = quote_ident(&draft.name);
    let mut clauses = Vec::new();
    for flag in &ROLE_FLAGS {
        let value = (flag.wanted)(draft);
        if Some(value) != flag.unwritten {
            clauses.push(flag.keyword(value).to_owned());
        }
    }
    if let Some(limit) = draft.connection_limit {
        clauses.push(format!("CONNECTION LIMIT {limit}"));
    }
    if let Some(until) = &draft.valid_until {
        clauses.push(format!("VALID UNTIL {}", quote_literal(until)));
    }
    if let Some(password) = password_sql {
        clauses.push(format!("PASSWORD {password}"));
    }

    let mut out = vec![format!("CREATE ROLE {target} WITH {}", clauses.join(" "))];
    let mut seen: Vec<&str> = Vec::new();
    for group in &draft.member_of {
        if !seen.contains(&group.as_str()) {
            seen.push(group);
            out.push(format!("GRANT {} TO {target}", quote_ident(group)));
        }
    }
    if let Some(comment) = &draft.comment {
        out.push(comment_sql(&format!("ROLE {target}"), Some(comment)));
    }
    out.extend(settings_sql(
        &format!("ALTER ROLE {target}"),
        &[],
        &draft.settings,
    )?);
    Ok(out)
}

/// The `ALTER ROLE` statements that take `before` to `after`, only for what
/// changed, in this order: attributes, password, membership, comment,
/// settings, then `RENAME` last (so the earlier statements still use the current
/// name). `password_sql` is `None` to leave the password alone.
pub(crate) fn alter_role_sql(
    before: &RoleInfo,
    after: &RoleDraft,
    password_sql: Option<&str>,
) -> Result<Vec<String>, AdminError> {
    let from = quote_ident(&before.name);
    let mut out = Vec::new();
    let mut attributes = Vec::new();
    for flag in &ROLE_FLAGS {
        let value = (flag.wanted)(after);
        if value != (flag.current)(before) {
            attributes.push(flag.keyword(value).to_owned());
        }
    }
    let limit_before = before.connection_limit.unwrap_or(-1);
    let limit_after = after.connection_limit.unwrap_or(-1);
    if limit_after != limit_before {
        attributes.push(format!("CONNECTION LIMIT {limit_after}"));
    }
    if after.valid_until.as_deref() != before.valid_until.as_deref() {
        attributes.push(match &after.valid_until {
            Some(until) => format!("VALID UNTIL {}", quote_literal(until)),
            None => "VALID UNTIL 'infinity'".to_owned(),
        });
    }
    if !attributes.is_empty() {
        out.push(format!("ALTER ROLE {from} WITH {}", attributes.join(" ")));
    }
    if let Some(password) = password_sql {
        out.push(format!("ALTER ROLE {from} WITH PASSWORD {password}"));
    }

    let mut added: Vec<&String> = after
        .member_of
        .iter()
        .filter(|group| !before.member_of.contains(group))
        .collect();
    added.sort();
    for group in added {
        out.push(format!("GRANT {} TO {from}", quote_ident(group)));
    }
    let mut removed: Vec<&String> = before
        .member_of
        .iter()
        .filter(|group| !after.member_of.contains(group))
        .collect();
    removed.sort();
    for group in removed {
        out.push(format!("REVOKE {} FROM {from}", quote_ident(group)));
    }

    if after.comment != before.comment {
        out.push(comment_sql(
            &format!("ROLE {from}"),
            after.comment.as_deref(),
        ));
    }
    out.extend(settings_sql(
        &format!("ALTER ROLE {from}"),
        &before.settings,
        &after.settings,
    )?);

    if after.name != before.name {
        out.push(format!(
            "ALTER ROLE {from} RENAME TO {}",
            quote_ident(&after.name)
        ));
    }
    Ok(out)
}

/// `DROP ROLE`, preceded by `REASSIGN OWNED BY` (when `reassign_to` is set) and
/// `DROP OWNED BY` (when `drop_owned` is set). Both owned-object statements act
/// only on the database they run in.
pub(crate) fn drop_role_sql(
    name: &str,
    reassign_to: Option<&str>,
    drop_owned: bool,
) -> Vec<String> {
    let from = quote_ident(name);
    let mut out = Vec::new();
    if let Some(target) = reassign_to {
        out.push(format!(
            "REASSIGN OWNED BY {from} TO {}",
            quote_ident(target)
        ));
    }
    if drop_owned {
        out.push(format!("DROP OWNED BY {from}"));
    }
    out.push(format!("DROP ROLE {from}"));
    out
}

/// Every role except the built-in `pg_` roles, with its attributes, memberships, settings and open
/// sessions.
///
/// # Errors
/// [`AdminError::Postgres`] when PostgreSQL refuses a query.
pub async fn list_role_details(connection: &mut Connection) -> Result<Vec<RoleInfo>, AdminError> {
    // Checked in Rust, not with a CASE: PostgreSQL checks table privileges before it runs a query,
    // so a pg_authid reference in an unused branch would still fail for a role that may not read
    // it. Members of pg_read_all_data may read it too, not only superusers.
    let readable = connection
        .query_one(
            "SELECT has_table_privilege('pg_authid', 'SELECT') AS allowed",
            &[],
        )
        .await?
        .get::<bool>("allowed")?;
    let has_password = if readable {
        "(SELECT a.rolpassword IS NOT NULL FROM pg_authid a WHERE a.oid = r.oid)"
    } else {
        "NULL::boolean"
    };
    let sql = format!(
        r#"SELECT r.rolname AS name, r.rolcanlogin AS can_login, r.rolsuper AS superuser, r.rolcreatedb AS create_db, r.rolcreaterole AS create_role,
       r.rolinherit AS inherit, r.rolreplication AS replication, r.rolbypassrls AS bypass_rls,
       CASE WHEN r.rolconnlimit >= 0 THEN r.rolconnlimit END AS connection_limit,
       to_char(r.rolvaliduntil, 'YYYY-MM-DD"T"HH24:MI:SS.USTZH:TZM') AS valid_until,
       ARRAY(SELECT DISTINCT g.rolname::text FROM pg_auth_members m JOIN pg_roles g ON g.oid = m.roleid WHERE m.member = r.oid ORDER BY 1) AS member_of,
       ARRAY(SELECT DISTINCT u.rolname::text FROM pg_auth_members m JOIN pg_roles u ON u.oid = m.member WHERE m.roleid = r.oid ORDER BY 1) AS members,
       shobj_description(r.oid, 'pg_authid') AS comment,
       (SELECT count(*)::int FROM pg_stat_activity a
         WHERE a.usesysid = r.oid AND (a.backend_type IS NULL OR a.backend_type IN ('client backend', 'walsender'))) AS sessions,
       (SELECT s.setconfig FROM pg_db_role_setting s WHERE s.setrole = r.oid AND s.setdatabase = 0) AS settings,
       r.rolname = current_user AS is_current_user, {has_password} AS has_password
  FROM pg_roles r WHERE r.rolname !~ '^pg_' ORDER BY r.rolname"#
    );
    let rows = connection.query(&sql, &[]).await?;
    let roles = rows
        .iter()
        .map(role_info)
        .collect::<Result<Vec<_>, PgError>>()?;
    Ok(roles)
}

/// Reads one row of [`list_role_details`].
fn role_info(row: &Row) -> Result<RoleInfo, PgError> {
    let settings: Option<Vec<String>> = row.get("settings")?;
    Ok(RoleInfo {
        name: row.get("name")?,
        can_login: row.get("can_login")?,
        superuser: row.get("superuser")?,
        create_db: row.get("create_db")?,
        create_role: row.get("create_role")?,
        inherit: row.get("inherit")?,
        replication: row.get("replication")?,
        bypass_rls: row.get("bypass_rls")?,
        connection_limit: row.get("connection_limit")?,
        valid_until: row.get("valid_until")?,
        member_of: row.get("member_of")?,
        members: row.get("members")?,
        comment: row.get("comment")?,
        sessions: row.get("sessions")?,
        settings: parse_settings(settings.as_deref()),
        is_current_user: row.get("is_current_user")?,
        has_password: row.get("has_password")?,
    })
}

/// The role with this name.
///
/// # Errors
/// [`AdminError::NotFound`] when there is no such role.
fn find_role<'a>(roles: &'a [RoleInfo], name: &str) -> Result<&'a RoleInfo, AdminError> {
    roles.iter().find(|role| role.name == name).ok_or_else(|| {
        AdminError::NotFound(format!(
            "Role \"{name}\" was not found, or it cannot be changed."
        ))
    })
}

/// Creates a role with the draft's attributes, memberships, comment and settings.
///
/// The existing roles are read on the connection's default database, and the statements run on the
/// same connection.
///
/// # Errors
/// [`AdminError`] when the connection is read-only, the draft is invalid, or the connection cannot
/// be opened. SQL errors come back in the result.
pub async fn create_role(
    registry: &PoolRegistry,
    conn: &ConnectionConfig,
    draft: &RoleDraft,
    run: Run,
) -> Result<AdminResult, AdminError> {
    conn.require_writable()?;
    let mut connection = registry.session(conn, None).await?;
    let taken = list_roles(&mut connection).await?;
    if let Some(problem) = role_problem(draft, &taken) {
        return Err(AdminError::Refused(problem));
    }
    let password_sql = draft.password.as_deref().map(password_literal);
    let statements = create_role_sql(draft, password_sql.as_deref())?;
    let mut result = match run {
        Run::Preview => AdminResult::success(&statements, 0),
        Run::Execute => run_statements(&mut connection, statements).await,
    };
    hide_password(&mut result, password_sql.as_deref());
    Ok(result)
}

/// Applies the wanted state to a role: only what differs from the current state runs.
///
/// # Errors
/// [`AdminError`] when the connection is read-only, the role does not exist, the change would cut
/// pow/view's own connection, the draft is invalid, or the connection cannot be opened. SQL errors
/// come back in the result.
pub async fn alter_role(
    registry: &PoolRegistry,
    conn: &ConnectionConfig,
    name: &str,
    draft: &RoleDraft,
    run: Run,
) -> Result<AdminResult, AdminError> {
    conn.require_writable()?;
    let mut connection = registry.session(conn, None).await?;
    let roles = list_role_details(&mut connection).await?;
    let current = find_role(&roles, name)?;

    // pow/view connects as this role. Renaming it or taking its login away
    // would cut the connection.
    let own_user = name == conn.user;
    if own_user && (draft.name != name || (current.can_login && !draft.can_login)) {
        return Err(AdminError::Refused(OWN_USER_MESSAGE.to_owned()));
    }
    let taken: Vec<String> = roles
        .iter()
        .filter(|role| role.name != name)
        .map(|role| role.name.clone())
        .collect();
    if let Some(problem) = role_problem(draft, &taken) {
        return Err(AdminError::Refused(problem));
    }

    let password_sql = draft.password.as_deref().map(password_literal);
    let statements = alter_role_sql(current, draft, password_sql.as_deref())?;
    let mut result = if statements.is_empty() || run == Run::Preview {
        AdminResult::success(&statements, 0)
    } else {
        run_statements(&mut connection, statements).await
    };
    hide_password(&mut result, password_sql.as_deref());
    Ok(result)
}

/// `DROP ROLE`, optionally after `REASSIGN OWNED BY` and `DROP OWNED BY`.
///
/// Those owned-object statements act only on the database they run in: this runs them on the
/// connection's default database, so objects in other databases still block the `DROP ROLE`.
/// SQLSTATE 2BP01 is replaced with the dependent-objects message.
///
/// # Errors
/// [`AdminError`] when the connection is read-only, the role does not exist or is pow/view's own
/// user, sessions are logged in as it, or the connection cannot be opened. SQL errors come back in
/// the result.
pub async fn drop_role(
    registry: &PoolRegistry,
    conn: &ConnectionConfig,
    name: &str,
    options: &DropRoleOptions,
    run: Run,
) -> Result<AdminResult, AdminError> {
    conn.require_writable()?;
    if name == conn.user {
        return Err(AdminError::Refused(OWN_USER_MESSAGE.to_owned()));
    }
    let mut connection = registry.session(conn, None).await?;
    let roles = list_role_details(&mut connection).await?;
    let current = find_role(&roles, name)?;
    if current.sessions > 0 {
        let sessions = current.sessions;
        return Err(AdminError::Refused(if sessions == 1 {
            "1 session is logged in as this role. End it first.".to_owned()
        } else {
            format!("{sessions} sessions are logged in as this role. End them first.")
        }));
    }
    let reassign_to = options.reassign_to.as_deref();
    if let Some(target) = reassign_to
        && (target == name || !roles.iter().any(|role| role.name == target))
    {
        return Err(AdminError::Refused(
            "Choose another existing role to take over its objects.".to_owned(),
        ));
    }

    let statements = drop_role_sql(name, reassign_to, options.drop_owned);
    if run == Run::Preview {
        return Ok(AdminResult::success(&statements, 0));
    }
    let mut result = run_statements(&mut connection, statements).await;
    result.explain("2BP01", DEPENDENT_OBJECTS_MESSAGE);
    Ok(result)
}

/// The quoted SCRAM verifier of a typed password.
fn password_literal(password: &str) -> String {
    quote_literal(&scram_sha_256(password.as_bytes()))
}

/// Replaces the verifier literal with [`PASSWORD_MASK`] in every text of a result, so it is never
/// returned.
fn hide_password(result: &mut AdminResult, password_sql: Option<&str>) {
    let Some(password_sql) = password_sql else {
        return;
    };
    let hide = |text: &mut String| *text = text.replace(password_sql, PASSWORD_MASK);
    for statement in &mut result.statements {
        hide(statement);
    }
    if let Some(failed) = result.failed_statement.as_mut() {
        hide(failed);
    }
    if let Some(error) = result.error.as_mut() {
        hide(&mut error.message);
        for text in [
            &mut error.code,
            &mut error.detail,
            &mut error.hint,
            &mut error.where_,
            &mut error.severity,
            &mut error.column,
            &mut error.constraint,
        ]
        .into_iter()
        .flatten()
        {
            hide(text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The draft that matches a role exactly: editing it changes nothing.
    fn role_info() -> RoleInfo {
        RoleInfo {
            name: "app".to_owned(),
            can_login: true,
            superuser: false,
            create_db: false,
            create_role: false,
            inherit: true,
            replication: false,
            bypass_rls: false,
            connection_limit: None,
            valid_until: None,
            member_of: Vec::new(),
            members: Vec::new(),
            comment: None,
            sessions: 0,
            settings: Vec::new(),
            is_current_user: false,
            has_password: Some(true),
        }
    }

    fn role_draft() -> RoleDraft {
        RoleDraft {
            name: "app".to_owned(),
            can_login: true,
            password: None,
            superuser: false,
            create_db: false,
            create_role: false,
            inherit: true,
            replication: false,
            bypass_rls: false,
            connection_limit: None,
            valid_until: None,
            member_of: Vec::new(),
            comment: None,
            settings: Vec::new(),
        }
    }

    fn as_draft(role: &RoleInfo) -> RoleDraft {
        RoleDraft {
            name: role.name.clone(),
            can_login: role.can_login,
            password: None,
            superuser: role.superuser,
            create_db: role.create_db,
            create_role: role.create_role,
            inherit: role.inherit,
            replication: role.replication,
            bypass_rls: role.bypass_rls,
            connection_limit: role.connection_limit,
            valid_until: role.valid_until.clone(),
            member_of: role.member_of.clone(),
            comment: role.comment.clone(),
            settings: role.settings.clone(),
        }
    }

    fn setting(name: &str, value: &str) -> DatabaseSetting {
        DatabaseSetting {
            name: name.to_owned(),
            value: value.to_owned(),
        }
    }

    #[test]
    fn problems_cover_names_password_settings_limit_expiry_membership() {
        let taken = vec!["other".to_owned()];
        assert_eq!(role_problem(&role_draft(), &taken), None);
        assert_eq!(
            role_problem(
                &RoleDraft {
                    name: "other".to_owned(),
                    ..role_draft()
                },
                &taken
            ),
            Some("The name is already used.".to_owned())
        );
        assert_eq!(
            role_problem(
                &RoleDraft {
                    name: "pg_monitor".to_owned(),
                    ..role_draft()
                },
                &taken
            ),
            Some("Names starting with pg_ are reserved.".to_owned())
        );
        assert_eq!(
            role_problem(
                &RoleDraft {
                    password: Some(String::new()),
                    ..role_draft()
                },
                &taken
            ),
            Some("Enter a password or leave it unchanged.".to_owned())
        );
        assert_eq!(
            role_problem(
                &RoleDraft {
                    connection_limit: Some(-1),
                    ..role_draft()
                },
                &taken
            )
            .as_deref(),
            Some(
                "Connection limit must be a whole number, 0 or more. Leave it empty for no limit."
            )
        );
        assert_eq!(
            role_problem(
                &RoleDraft {
                    valid_until: Some("31/12/2030".to_owned()),
                    ..role_draft()
                },
                &taken
            )
            .as_deref(),
            Some(
                "Expiry must be a date or a date and time, such as 2030-12-31 or 2030-12-31T23:59:00Z."
            )
        );
        assert_eq!(
            role_problem(
                &RoleDraft {
                    valid_until: Some("2030-12-31T23:59:00Z".to_owned()),
                    ..role_draft()
                },
                &taken
            ),
            None
        );
        assert_eq!(
            role_problem(
                &RoleDraft {
                    valid_until: Some("2030-12-31".to_owned()),
                    ..role_draft()
                },
                &taken
            ),
            None
        );
        assert_eq!(
            role_problem(
                &RoleDraft {
                    member_of: vec!["app".to_owned()],
                    ..role_draft()
                },
                &taken
            ),
            Some("A role cannot be a member of itself.".to_owned())
        );
        assert_eq!(
            role_problem(
                &RoleDraft {
                    settings: vec![setting("1x", "v")],
                    ..role_draft()
                },
                &taken
            ),
            Some(
                "Setting \"1x\": Use letters, digits, underscores and dots, starting with a letter or underscore."
                    .to_owned()
            )
        );
        // A name of more than 63 UTF-8 bytes is refused before the taken check.
        let long = "é".repeat(32); // 64 bytes
        assert_eq!(
            role_problem(
                &RoleDraft {
                    name: long,
                    ..role_draft()
                },
                &taken
            ),
            Some("The name can have at most 63 bytes.".to_owned())
        );
    }

    #[test]
    fn expiry_is_a_date_or_a_date_and_time_with_a_zone() {
        for valid in [
            "2030-12-31",
            "2030-02-28",
            "2030-12-31T23:59:00Z",
            "2030-12-31T23:59:00.5Z",
            "2030-12-31T23:59:00.000000+07:30",
            "2030-12-31 23:59:00+07:00",
            "9999-12-31T23:59:59.999999Z",
            "2030-1-1",
            "2030-12-31T23:59:60Z",
            "2030-12-31T23:59:00-00:00",
            "2028-02-29",
        ] {
            assert!(is_valid_expiry(valid), "{valid} should be valid");
        }
        for invalid in [
            "2030-12-31T23:59:00",
            "2030-12-31T23:59",
            "2030-12-31 23:59",
            "2030-02-31",
            "2030-13-01",
            "2030-12-32",
            "2030-12-31T24:00:00Z",
            "2030-12-31T23:59:00+0730",
            "2030-12-31T23:59:00+24:00",
            "2030-12-31T23:59:00 Z",
            "2030-1-1T00:00:00Z",
            "2030-02-29",
            "31/12/2030",
        ] {
            assert!(!is_valid_expiry(invalid), "{invalid} should be invalid");
        }
    }

    #[test]
    fn create_writes_only_non_default_attributes_and_login_always() {
        assert_eq!(
            create_role_sql(&role_draft(), None).expect("valid"),
            ["CREATE ROLE \"app\" WITH LOGIN"]
        );
        assert_eq!(
            create_role_sql(
                &RoleDraft {
                    can_login: false,
                    ..role_draft()
                },
                None
            )
            .expect("valid"),
            ["CREATE ROLE \"app\" WITH NOLOGIN"]
        );
        assert_eq!(
            create_role_sql(
                &RoleDraft {
                    inherit: false,
                    create_db: true,
                    ..role_draft()
                },
                None
            )
            .expect("valid"),
            ["CREATE ROLE \"app\" WITH LOGIN CREATEDB NOINHERIT"]
        );
    }

    #[test]
    fn create_writes_clauses_memberships_comment_settings_and_password() {
        let sql = create_role_sql(
            &RoleDraft {
                can_login: false,
                superuser: true,
                connection_limit: Some(5),
                valid_until: Some("2030-01-01".to_owned()),
                member_of: vec!["readers".to_owned(), "writers".to_owned()],
                comment: Some("App's role".to_owned()),
                settings: vec![setting("work_mem", "64MB")],
                ..role_draft()
            },
            Some(PASSWORD_MASK),
        )
        .expect("valid");
        assert_eq!(
            sql,
            [
                "CREATE ROLE \"app\" WITH NOLOGIN SUPERUSER CONNECTION LIMIT 5 VALID UNTIL '2030-01-01' PASSWORD '********'",
                "GRANT \"readers\" TO \"app\"",
                "GRANT \"writers\" TO \"app\"",
                "COMMENT ON ROLE \"app\" IS 'App''s role'",
                "ALTER ROLE \"app\" SET work_mem = '64MB'",
            ]
        );
    }

    #[test]
    fn alter_does_nothing_when_the_draft_matches() {
        let before = RoleInfo {
            member_of: vec!["readers".to_owned()],
            comment: Some("old".to_owned()),
            settings: vec![setting("work_mem", "1MB")],
            ..role_info()
        };
        assert_eq!(
            alter_role_sql(&before, &as_draft(&before), None).expect("valid"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn alter_writes_only_changes_in_order_and_renames_last() {
        let before = RoleInfo {
            member_of: vec!["readers".to_owned()],
            comment: Some("old".to_owned()),
            settings: vec![setting("work_mem", "64MB"), setting("search_path", "x")],
            ..role_info()
        };
        let after = RoleDraft {
            name: "service".to_owned(),
            can_login: false,
            superuser: true,
            connection_limit: Some(10),
            valid_until: Some("2031-06-01".to_owned()),
            member_of: vec!["writers".to_owned()],
            comment: None,
            settings: vec![setting("work_mem", "128MB")],
            ..role_draft()
        };
        assert_eq!(
            alter_role_sql(&before, &after, Some("'SCRAM-SHA-256$x'")).expect("valid"),
            [
                "ALTER ROLE \"app\" WITH NOLOGIN SUPERUSER CONNECTION LIMIT 10 VALID UNTIL '2031-06-01'",
                "ALTER ROLE \"app\" WITH PASSWORD 'SCRAM-SHA-256$x'",
                "GRANT \"writers\" TO \"app\"",
                "REVOKE \"readers\" FROM \"app\"",
                "COMMENT ON ROLE \"app\" IS NULL",
                "ALTER ROLE \"app\" SET work_mem = '128MB'",
                "ALTER ROLE \"app\" RESET search_path",
                "ALTER ROLE \"app\" RENAME TO \"service\"",
            ]
        );
    }

    #[test]
    fn alter_clears_a_limit_and_an_expiry_with_minus_one_and_infinity() {
        let before = RoleInfo {
            connection_limit: Some(10),
            valid_until: Some("2031-06-01T00:00:00.000000Z".to_owned()),
            ..role_info()
        };
        assert_eq!(
            alter_role_sql(&before, &as_draft(&before), None).expect("valid"),
            Vec::<String>::new()
        );
        let cleared = RoleDraft {
            connection_limit: None,
            valid_until: None,
            ..as_draft(&before)
        };
        assert_eq!(
            alter_role_sql(&before, &cleared, None).expect("valid"),
            ["ALTER ROLE \"app\" WITH CONNECTION LIMIT -1 VALID UNTIL 'infinity'"]
        );
    }

    #[test]
    fn alter_writes_a_flag_that_turns_off_with_its_no_keyword() {
        let before = RoleInfo {
            inherit: false,
            bypass_rls: true,
            ..role_info()
        };
        assert_eq!(
            alter_role_sql(&before, &as_draft(&before), None).expect("valid"),
            Vec::<String>::new()
        );
        assert_eq!(
            alter_role_sql(
                &before,
                &RoleDraft {
                    inherit: true,
                    bypass_rls: false,
                    ..as_draft(&before)
                },
                None
            )
            .expect("valid"),
            ["ALTER ROLE \"app\" WITH INHERIT NOBYPASSRLS"]
        );
    }

    #[test]
    fn alter_sorts_membership_changes_in_string_order() {
        let before = RoleInfo {
            member_of: Vec::new(),
            ..role_info()
        };
        let after = RoleDraft {
            member_of: vec![
                "b".to_owned(),
                "\u{1f600}".to_owned(),
                "\u{fffd}".to_owned(),
            ],
            ..role_draft()
        };
        let sql = alter_role_sql(&before, &after, None).expect("valid");
        // Rust orders strings by their UTF-8 bytes, which is code point order:
        // U+FFFD sorts before U+1F600.
        assert_eq!(
            &sql[..3],
            [
                "GRANT \"b\" TO \"app\"",
                "GRANT \"�\" TO \"app\"",
                "GRANT \"😀\" TO \"app\"",
            ]
        );
    }

    #[test]
    fn alter_throws_for_an_invalid_setting_name() {
        let error = alter_role_sql(
            &role_info(),
            &RoleDraft {
                settings: vec![setting("1x", "v")],
                ..role_draft()
            },
            None,
        )
        .expect_err("invalid setting");
        assert_eq!(
            error.to_string(),
            "Setting \"1x\": Use letters, digits, underscores and dots, starting with a letter or underscore."
        );
    }

    #[test]
    fn drop_has_optional_reassignment_and_privilege_removal() {
        assert_eq!(drop_role_sql("app", None, false), ["DROP ROLE \"app\""]);
        assert_eq!(
            drop_role_sql("app", Some("service"), true),
            [
                "REASSIGN OWNED BY \"app\" TO \"service\"",
                "DROP OWNED BY \"app\"",
                "DROP ROLE \"app\"",
            ]
        );
    }
}
