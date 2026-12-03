//! Creating, changing and dropping PostgreSQL roles (users and groups).
//!
//! Port of `src/server/role-admin.server.ts` and the role part of
//! `src/lib/ddl.ts` (`roleProblem`, `createRoleSql`, `alterRoleSql`,
//! `dropRoleSql`, `PASSWORD_MASK`). The client sends the wanted state, never
//! SQL: this module reads the current state from the catalog and builds every
//! statement itself with [`crate::literal::quote_ident`] and
//! [`crate::literal::quote_literal`]. A typed password becomes a SCRAM-SHA-256
//! verifier here (see [`crate::scram`]); the plain text never reaches
//! PostgreSQL and the verifier is masked out of every returned statement.
//!
//! Functions take a pool for the connection's default database, like the
//! reference selects it from the connection. The runners, the result shape,
//! the refusal and the name/setting builders are shared with the database
//! changes ([`crate::db_admin`]), like the reference shares them.

use serde::{Deserialize, Serialize};
use sqlx::{AssertSqlSafe, PgPool, Row as _};

use crate::db_admin::{
    DatabaseAdminResult, DbAdminError, comment_sql, name_problem, refuse_read_only, run_statements,
    setting_name_problem, settings_sql,
};
use crate::introspect::{DatabaseSetting, list_roles, parse_settings};
use crate::literal::{quote_ident, quote_literal};
use crate::pg_error::PgErrorInfo;
use crate::scram::scram_sha256_verifier;
use crate::text::javascript_trim;
use crate::types::ConnectionConfig;

/// The literal the UI passes as `passwordSql` to preview a role change, so the
/// password never shows. The server masks the real verifier with this same
/// text before it returns statements.
pub const PASSWORD_MASK: &str = "'********'";

/// pow/view's own user cannot be renamed, turned into a group, or dropped, and
/// its privileges cannot be changed from here.
pub const OWN_USER_MESSAGE: &str =
    "This is the user pow/view connects as. Change it from another connection.";

/// Shown when `DROP ROLE` fails with SQLSTATE 2BP01 (dependent objects).
pub const DEPENDENT_OBJECTS_MESSAGE: &str = "This role still owns objects or has privileges. Choose a role to take over its objects, or turn on \"Remove its privileges\".";

/// A PostgreSQL role (user or group) with what the Roles page shows.
///
/// `has_password` is `Some` only for a superuser: `pg_authid` is not readable
/// otherwise, which the reference reports as `null`.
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
    /// Expiry as `YYYY-MM-DDTHH:MM:SS.ffffffZ`, or `null` for never (the
    /// reference also reports `infinity` as `null`).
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
    /// Whether the role has a password; `null` when the current role may not
    /// read `pg_authid` (not a superuser).
    pub has_password: Option<bool>,
}

/// The wanted state of a role. The server builds the SQL from it; the client
/// never sends SQL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoleDraft {
    /// Role name (the reference trims it before use).
    pub name: String,
    /// Whether the role may log in.
    pub can_login: bool,
    /// `None`: leave the password as it is (edit) or set none (create). An
    /// empty string is refused, like the reference.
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

/// The result of a role change. Same shape as a database change; SQL errors
/// come back here.
pub type RoleAdminResult = DatabaseAdminResult;

/// The boolean attributes of a role, in the reference's `ROLE_FLAGS` order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoleFlag {
    CanLogin,
    Superuser,
    CreateDb,
    CreateRole,
    Inherit,
    Replication,
    BypassRls,
}

const ROLE_FLAGS: [RoleFlag; 7] = [
    RoleFlag::CanLogin,
    RoleFlag::Superuser,
    RoleFlag::CreateDb,
    RoleFlag::CreateRole,
    RoleFlag::Inherit,
    RoleFlag::Replication,
    RoleFlag::BypassRls,
];

impl RoleFlag {
    /// The keyword that turns the attribute on.
    fn on(self) -> &'static str {
        match self {
            Self::CanLogin => "LOGIN",
            Self::Superuser => "SUPERUSER",
            Self::CreateDb => "CREATEDB",
            Self::CreateRole => "CREATEROLE",
            Self::Inherit => "INHERIT",
            Self::Replication => "REPLICATION",
            Self::BypassRls => "BYPASSRLS",
        }
    }

    /// The keyword that turns the attribute off.
    fn off(self) -> &'static str {
        match self {
            Self::CanLogin => "NOLOGIN",
            Self::Superuser => "NOSUPERUSER",
            Self::CreateDb => "NOCREATEDB",
            Self::CreateRole => "NOCREATEROLE",
            Self::Inherit => "NOINHERIT",
            Self::Replication => "NOREPLICATION",
            Self::BypassRls => "NOBYPASSRLS",
        }
    }

    /// The value PostgreSQL uses when `CREATE ROLE` gets no keyword.
    fn default_value(self) -> bool {
        matches!(self, Self::Inherit)
    }
}

/// Reads a role attribute from either side of a comparison.
trait RoleFlagValues {
    fn flag(&self, flag: RoleFlag) -> bool;
}

impl RoleFlagValues for RoleDraft {
    fn flag(&self, flag: RoleFlag) -> bool {
        match flag {
            RoleFlag::CanLogin => self.can_login,
            RoleFlag::Superuser => self.superuser,
            RoleFlag::CreateDb => self.create_db,
            RoleFlag::CreateRole => self.create_role,
            RoleFlag::Inherit => self.inherit,
            RoleFlag::Replication => self.replication,
            RoleFlag::BypassRls => self.bypass_rls,
        }
    }
}

impl RoleFlagValues for RoleInfo {
    fn flag(&self, flag: RoleFlag) -> bool {
        match flag {
            RoleFlag::CanLogin => self.can_login,
            RoleFlag::Superuser => self.superuser,
            RoleFlag::CreateDb => self.create_db,
            RoleFlag::CreateRole => self.create_role,
            RoleFlag::Inherit => self.inherit,
            RoleFlag::Replication => self.replication,
            RoleFlag::BypassRls => self.bypass_rls,
        }
    }
}

/// The first problem with a role draft, in plain English, or `None`.
///
/// `taken` lists the other existing role names. This is `roleProblem` from
/// `src/lib/ddl.ts`, including its messages.
pub fn role_problem(draft: &RoleDraft, taken: &[String]) -> Option<String> {
    let name = javascript_trim(&draft.name);
    if let Some(problem) = name_problem(name, taken) {
        return Some(problem.to_owned());
    }
    if name.starts_with("pg_") {
        return Some("Names starting with pg_ are reserved.".to_owned());
    }
    if draft.password.as_deref() == Some("") {
        return Some("Enter a password or leave it unchanged.".to_owned());
    }
    for setting in &draft.settings {
        if let Some(problem) = setting_name_problem(&setting.name) {
            return Some(format!(
                "Setting \"{}\": {problem}",
                javascript_trim(&setting.name)
            ));
        }
    }
    if let Some(limit) = draft.connection_limit
        && limit < 0
    {
        return Some(
            "Connection limit must be a whole number, 0 or more. Leave it empty for no limit."
                .to_owned(),
        );
    }
    if let Some(until) = draft.valid_until.as_deref().map(javascript_trim)
        && !until.is_empty()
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

/// Whether an expiry passes the reference's `VALID_UNTIL` pattern and
/// `Date.parse`.
///
/// The pattern is
/// `YYYY-MM-DD` with optional `[T ]HH:MM[:SS[.fraction]][Z|±HH[:]?MM]`.
/// `Date.parse` is `NaN` for an impossible month or day, an impossible clock
/// time (`24:00` is allowed, `24:00:00.5` is not), and a two-digit offset on a
/// `T`-separated time. Space-separated times take the reference engine's
/// legacy-parser rules for the offset: `+HH` is accepted, a four-digit
/// `±HHMM` is accepted for any digits, and `±HH:MM` needs minutes 00–59.
///
/// Years 0000–0099 are validated with the same calendar rules as every other
/// year. `Date.parse` in Bun (JavaScriptCore) reinterprets some space-separated
/// strings in that range unpredictably (for example `0016-10-09 09:35:11` is
/// `NaN`); such a value cannot describe a real expiry, and the reference either
/// reports a form problem or fails in PostgreSQL.
fn is_valid_expiry(value: &str) -> bool {
    ExpiryParser {
        bytes: value.as_bytes(),
        index: 0,
    }
    .parse()
}

/// A hand-written matcher for the reference's expiry format. A regular
/// expression crate is deliberately not a dependency of `powview-core`.
struct ExpiryParser<'a> {
    bytes: &'a [u8],
    index: usize,
}

impl ExpiryParser<'_> {
    fn parse(mut self) -> bool {
        let Some(_year) = self.digits(4) else {
            return false;
        };
        if !self.take(b'-') {
            return false;
        }
        let Some(month) = self.digits(2) else {
            return false;
        };
        if !self.take(b'-') {
            return false;
        }
        let Some(day) = self.digits(2) else {
            return false;
        };
        if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
            return false;
        }
        if self.index == self.bytes.len() {
            return true;
        }
        let separator = self.bytes[self.index];
        if separator != b'T' && separator != b' ' {
            return false;
        }
        self.index += 1;
        let Some(hour) = self.digits(2) else {
            return false;
        };
        if !self.take(b':') {
            return false;
        }
        let Some(minute) = self.digits(2) else {
            return false;
        };
        if minute > 59 {
            return false;
        }
        let mut second = None;
        let mut fraction_is_zero = true;
        if self.peek(b':') {
            self.index += 1;
            let Some(value) = self.digits(2) else {
                return false;
            };
            if value > 59 {
                return false;
            }
            second = Some(value);
            if self.peek(b'.') {
                self.index += 1;
                let start = self.index;
                while self.index < self.bytes.len() && self.bytes[self.index].is_ascii_digit() {
                    if self.bytes[self.index] != b'0' {
                        fraction_is_zero = false;
                    }
                    self.index += 1;
                }
                if self.index == start {
                    return false;
                }
            }
        }
        if hour > 23 {
            if hour != 24 || minute != 0 {
                return false;
            }
            if second.is_some_and(|value| value != 0) {
                return false;
            }
            if !fraction_is_zero {
                return false;
            }
        }
        if self.index == self.bytes.len() {
            return true;
        }
        let sign = self.bytes[self.index];
        if sign == b'Z' {
            return self.index + 1 == self.bytes.len();
        }
        if sign != b'+' && sign != b'-' {
            return false;
        }
        self.index += 1;
        let Some(hours) = self.digits(2) else {
            return false;
        };
        let minutes = if self.peek(b':') {
            self.index += 1;
            let Some(value) = self.digits(2) else {
                return false;
            };
            Some((value, true))
        } else {
            let start = self.index;
            match self.digits(2) {
                Some(value) => Some((value, false)),
                None => {
                    self.index = start;
                    None
                }
            }
        };
        let zone_ok = match minutes {
            // A two-digit offset is a legacy-parser form (space separator only).
            None => separator == b' ',
            Some((value, colon)) => {
                if separator == b'T' {
                    hours <= 23 && value <= 59
                } else if colon {
                    value <= 59
                } else {
                    true
                }
            }
        };
        zone_ok && self.index == self.bytes.len()
    }

    fn digits(&mut self, count: usize) -> Option<u32> {
        let mut value = 0_u32;
        for _ in 0..count {
            let byte = *self.bytes.get(self.index)?;
            if !byte.is_ascii_digit() {
                return None;
            }
            value = value * 10 + u32::from(byte - b'0');
            self.index += 1;
        }
        Some(value)
    }

    fn take(&mut self, byte: u8) -> bool {
        if self.bytes.get(self.index) == Some(&byte) {
            self.index += 1;
            true
        } else {
            false
        }
    }

    fn peek(&self, byte: u8) -> bool {
        self.bytes.get(self.index) == Some(&byte)
    }
}

/// `CREATE ROLE` with the draft's attributes, memberships, comment and
/// settings. Throws (`Err`) on a problem that [`role_problem`] reports with no
/// taken names; `password_sql` is a quoted literal (a SCRAM verifier) or `None`.
pub fn create_role_sql(
    draft: &RoleDraft,
    password_sql: Option<&str>,
) -> Result<Vec<String>, DbAdminError> {
    if let Some(problem) = role_problem(draft, &[]) {
        return Err(DbAdminError::Message(format!("CREATE ROLE: {problem}")));
    }
    let target = quote_ident(javascript_trim(&draft.name));
    let mut clauses = Vec::new();
    for flag in ROLE_FLAGS {
        let value = draft.flag(flag);
        // LOGIN or NOLOGIN is always written; other attributes only when they
        // differ from PostgreSQL's default.
        if flag == RoleFlag::CanLogin || value != flag.default_value() {
            clauses.push(if value { flag.on() } else { flag.off() }.to_owned());
        }
    }
    if let Some(limit) = draft.connection_limit {
        clauses.push(format!("CONNECTION LIMIT {limit}"));
    }
    let until = draft
        .valid_until
        .as_deref()
        .map(javascript_trim)
        .unwrap_or("");
    if !until.is_empty() {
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
    let comment = draft.comment.as_deref().map(javascript_trim).unwrap_or("");
    if !comment.is_empty() {
        out.push(comment_sql(&format!("ROLE {target}"), comment));
    }
    out.extend(settings_sql(
        &format!("ALTER ROLE {target}"),
        &[],
        &draft.settings,
    )?);
    Ok(out)
}

/// The `ALTER ROLE` statements that take `before` to `after`, only for what
/// changed, in the reference's order: attributes, password, membership, comment,
/// settings, then `RENAME` last (so the earlier statements still use the current
/// name). `password_sql` is `None` to leave the password alone.
pub fn alter_role_sql(
    before: &RoleInfo,
    after: &RoleDraft,
    password_sql: Option<&str>,
) -> Result<Vec<String>, DbAdminError> {
    let from = quote_ident(&before.name);
    let mut out = Vec::new();
    let mut attributes = Vec::new();
    for flag in ROLE_FLAGS {
        let value = after.flag(flag);
        if before.flag(flag) != value {
            attributes.push(if value { flag.on() } else { flag.off() }.to_owned());
        }
    }
    let limit_before = before.connection_limit.unwrap_or(-1);
    let limit_after = after.connection_limit.unwrap_or(-1);
    if limit_after != limit_before {
        attributes.push(format!("CONNECTION LIMIT {limit_after}"));
    }
    let until_after = after
        .valid_until
        .as_deref()
        .map(javascript_trim)
        .filter(|until| !until.is_empty());
    if until_after != before.valid_until.as_deref() {
        attributes.push(match until_after {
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
    javascript_sort(&mut added);
    for group in added {
        out.push(format!("GRANT {} TO {from}", quote_ident(group)));
    }
    let mut removed: Vec<&String> = before
        .member_of
        .iter()
        .filter(|group| !after.member_of.contains(group))
        .collect();
    javascript_sort(&mut removed);
    for group in removed {
        out.push(format!("REVOKE {} FROM {from}", quote_ident(group)));
    }

    let comment_after = after.comment.as_deref().map(javascript_trim).unwrap_or("");
    let comment_before = before.comment.as_deref().map(javascript_trim).unwrap_or("");
    if comment_after != comment_before {
        out.push(comment_sql(&format!("ROLE {from}"), comment_after));
    }
    out.extend(settings_sql(
        &format!("ALTER ROLE {from}"),
        &before.settings,
        &after.settings,
    )?);

    let next = javascript_trim(&after.name);
    if next != before.name {
        out.push(format!("ALTER ROLE {from} RENAME TO {}", quote_ident(next)));
    }
    Ok(out)
}

/// `DROP ROLE`, preceded by `REASSIGN OWNED BY` (when `reassign_to` is set) and
/// `DROP OWNED BY` (when `drop_owned` is set). Both owned-object statements act
/// only on the database they run in.
pub fn drop_role_sql(name: &str, reassign_to: Option<&str>, drop_owned: bool) -> Vec<String> {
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

/// `Array#sort`'s default order: UTF-16 code units, stable.
fn javascript_sort(values: &mut [&String]) {
    values.sort_by(|left, right| left.encode_utf16().cmp(right.encode_utf16()));
}

/// Every role except the built-in `pg_` roles, with its attributes,
/// memberships, settings and open sessions.
pub async fn list_role_details(pool: &PgPool) -> Result<Vec<RoleInfo>, DbAdminError> {
    let is_super: Option<bool> = sqlx::query_scalar(
        "SELECT rolsuper AS is_super FROM pg_roles WHERE rolname = current_user",
    )
    .fetch_optional(pool)
    .await?;
    // Checked in Rust, not with a CASE: PostgreSQL checks table privileges
    // before it runs a query, so a pg_authid reference in an unused branch
    // would still fail for a non-superuser.
    let has_password = if is_super.unwrap_or(false) {
        "EXISTS (SELECT 1 FROM pg_authid a WHERE a.oid = r.oid AND a.rolpassword IS NOT NULL)"
    } else {
        "NULL::boolean"
    };
    let sql = format!(
        r#"SELECT r.rolname AS name,
            r.rolcanlogin AS can_login,
            r.rolsuper AS superuser,
            r.rolcreatedb AS create_db,
            r.rolcreaterole AS create_role,
            r.rolinherit AS inherit,
            r.rolreplication AS replication,
            r.rolbypassrls AS bypass_rls,
            CASE WHEN r.rolconnlimit = -1 THEN NULL ELSE r.rolconnlimit END AS connection_limit,
            CASE WHEN r.rolvaliduntil IS NULL OR r.rolvaliduntil = 'infinity'::timestamptz THEN NULL
                 ELSE to_char(r.rolvaliduntil AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') END AS valid_until,
            (SELECT coalesce(array_agg(g.rolname ORDER BY g.rolname)::text[], '{{}}')
               FROM pg_auth_members m JOIN pg_roles g ON g.oid = m.roleid WHERE m.member = r.oid) AS member_of,
            (SELECT coalesce(array_agg(u.rolname ORDER BY u.rolname)::text[], '{{}}')
               FROM pg_auth_members m JOIN pg_roles u ON u.oid = m.member WHERE m.roleid = r.oid) AS members,
            shobj_description(r.oid, 'pg_authid') AS comment,
            (SELECT count(*)::int FROM pg_stat_activity a WHERE a.usename = r.rolname) AS sessions,
            (SELECT s.setconfig FROM pg_db_role_setting s WHERE s.setrole = r.oid AND s.setdatabase = 0) AS settings,
            r.rolname = current_user AS is_current_user,
            {has_password} AS has_password
       FROM pg_roles r
      WHERE r.rolname !~ '^pg_'
      ORDER BY r.rolname"#
    );
    let rows = sqlx::query(AssertSqlSafe(sql.as_str()))
        .fetch_all(pool)
        .await?;
    let mut roles = Vec::with_capacity(rows.len());
    for row in &rows {
        let settings: Option<Vec<String>> = row.try_get("settings")?;
        roles.push(RoleInfo {
            name: row.try_get("name")?,
            can_login: row.try_get("can_login")?,
            superuser: row.try_get("superuser")?,
            create_db: row.try_get("create_db")?,
            create_role: row.try_get("create_role")?,
            inherit: row.try_get("inherit")?,
            replication: row.try_get("replication")?,
            bypass_rls: row.try_get("bypass_rls")?,
            connection_limit: row.try_get("connection_limit")?,
            valid_until: row.try_get("valid_until")?,
            member_of: row.try_get("member_of")?,
            members: row.try_get("members")?,
            comment: row.try_get("comment")?,
            sessions: row.try_get("sessions")?,
            settings: parse_settings(settings.as_deref()),
            is_current_user: row.try_get("is_current_user")?,
            has_password: row.try_get("has_password")?,
        });
    }
    Ok(roles)
}

/// `CREATE ROLE` with the draft's attributes, memberships, comment and settings.
///
/// Throws for a read-only connection and for a draft [`role_problem`] reports;
/// SQL errors come back in the result.
pub async fn create_role(
    pool: &PgPool,
    conn: &ConnectionConfig,
    draft: &RoleDraft,
) -> Result<RoleAdminResult, DbAdminError> {
    refuse_read_only(conn)?;
    let taken = list_roles(pool).await?;
    if let Some(problem) = role_problem(draft, &taken) {
        return Err(DbAdminError::Message(problem));
    }
    let password_sql = password_literal(draft.password.as_deref())?;
    let statements = create_role_sql(draft, password_sql.as_deref())?;
    let result = run_statements(pool, &statements).await?;
    Ok(hide_password(result, password_sql.as_deref()))
}

/// Applies the wanted state to a role: only what differs from the current state
/// runs.
///
/// Throws for a read-only connection, pow/view's own user when the change would
/// cut the connection, and a draft [`role_problem`] reports; SQL errors come
/// back in the result.
pub async fn alter_role(
    pool: &PgPool,
    conn: &ConnectionConfig,
    name: &str,
    draft: &RoleDraft,
) -> Result<RoleAdminResult, DbAdminError> {
    refuse_read_only(conn)?;
    let roles = list_role_details(pool).await?;
    let current = roles.iter().find(|role| role.name == name).ok_or_else(|| {
        DbAdminError::Message(format!(
            "Role \"{name}\" was not found, or it cannot be changed."
        ))
    })?;

    // pow/view connects as this role. Renaming it or taking its login away
    // would cut the connection.
    let own_user = name == conn.user;
    if own_user && (javascript_trim(&draft.name) != name || (current.can_login && !draft.can_login))
    {
        return Err(DbAdminError::Message(OWN_USER_MESSAGE.to_owned()));
    }
    let taken: Vec<String> = roles
        .iter()
        .filter(|role| role.name != name)
        .map(|role| role.name.clone())
        .collect();
    if let Some(problem) = role_problem(draft, &taken) {
        return Err(DbAdminError::Message(problem));
    }

    let password_sql = password_literal(draft.password.as_deref())?;
    let statements = alter_role_sql(current, draft, password_sql.as_deref())?;
    if statements.is_empty() {
        return Ok(DatabaseAdminResult {
            ok: true,
            statements,
            ran: 0,
            failed_statement: None,
            error: None,
        });
    }
    let result = run_statements(pool, &statements).await?;
    Ok(hide_password(result, password_sql.as_deref()))
}

/// `DROP ROLE`, optionally after `REASSIGN OWNED BY` and `DROP OWNED BY`.
///
/// Those owned-object statements act only on the database they run in: this
/// runs them on the pool's database, so objects in other databases still block
/// the `DROP ROLE`. Throws for a read-only connection and for refusals; SQL
/// errors come back in the result. SQLSTATE 2BP01 is replaced with the
/// dependent-objects message.
pub async fn drop_role(
    pool: &PgPool,
    conn: &ConnectionConfig,
    name: &str,
    options: &DropRoleOptions,
) -> Result<RoleAdminResult, DbAdminError> {
    refuse_read_only(conn)?;
    if name == conn.user {
        return Err(DbAdminError::Message(OWN_USER_MESSAGE.to_owned()));
    }
    let roles = list_role_details(pool).await?;
    let current = roles.iter().find(|role| role.name == name).ok_or_else(|| {
        DbAdminError::Message(format!(
            "Role \"{name}\" was not found, or it cannot be changed."
        ))
    })?;
    if current.sessions > 0 {
        let sessions = current.sessions;
        return Err(DbAdminError::Message(if sessions == 1 {
            "1 session is logged in as this role. End it first.".to_owned()
        } else {
            format!("{sessions} sessions are logged in as this role. End them first.")
        }));
    }
    let reassign_to = options
        .reassign_to
        .as_deref()
        .map(javascript_trim)
        .filter(|target| !target.is_empty());
    if let Some(target) = reassign_to
        && (target == name || !roles.iter().any(|role| role.name == target))
    {
        return Err(DbAdminError::Message(
            "Choose another existing role to take over its objects.".to_owned(),
        ));
    }

    let mut result =
        run_statements(pool, &drop_role_sql(name, reassign_to, options.drop_owned)).await?;
    if result
        .error
        .as_ref()
        .and_then(|error| error.code.as_deref())
        == Some("2BP01")
        && let Some(error) = result.error.as_mut()
    {
        error.message = DEPENDENT_OBJECTS_MESSAGE.to_owned();
    }
    Ok(result)
}

/// The quoted SCRAM verifier literal for a typed password, or `None` when no
/// password was given (the reference's `passwordLiteral`).
fn password_literal(password: Option<&str>) -> Result<Option<String>, DbAdminError> {
    match password {
        None => Ok(None),
        Some(password) => {
            let verifier = scram_sha256_verifier(password)
                .map_err(|error| DbAdminError::Message(error.to_string()))?;
            Ok(Some(quote_literal(&verifier)))
        }
    }
}

/// Replaces the verifier literal with [`PASSWORD_MASK`] in every string of a
/// result, so it is never returned (the reference's `hidePassword`).
fn hide_password(
    mut result: DatabaseAdminResult,
    password_sql: Option<&str>,
) -> DatabaseAdminResult {
    let Some(password_sql) = password_sql else {
        return result;
    };
    let hide = |text: &str| text.replace(password_sql, PASSWORD_MASK);
    result.statements = result.statements.iter().map(|text| hide(text)).collect();
    result.failed_statement = result.failed_statement.as_deref().map(hide);
    if let Some(error) = result.error.take() {
        result.error = Some(PgErrorInfo {
            message: hide(&error.message),
            code: error.code.map(|value| hide(&value)),
            detail: error.detail.map(|value| hide(&value)),
            hint: error.hint.map(|value| hide(&value)),
            where_: error.where_.map(|value| hide(&value)),
            severity: error.severity.map(|value| hide(&value)),
            position: error.position,
            column: error.column.map(|value| hide(&value)),
            constraint: error.constraint.map(|value| hide(&value)),
        });
    }
    result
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
            Some("Already used".to_owned())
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
                "Setting \"1x\": Use letters, digits, underscores and dots, starting with a letter or underscore"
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
            Some("At most 63 bytes".to_owned())
        );
        assert_eq!(name_problem("  ", &[]), Some("Required"));
    }

    #[test]
    fn expiry_accepts_and_rejects_the_reference_forms() {
        for valid in [
            "2030-12-31",
            "2030-12-31T23:59",
            "2030-12-31 23:59",
            "2030-12-31T23:59:00",
            "2030-12-31T23:59:00.5Z",
            "2030-12-31T23:59Z",
            "2030-12-31T23:59+0730",
            "2030-12-31T23:59+07:30",
            "2030-02-31",
            "2030-12-31T24:00",
            "2030-12-31T24:00:00.000Z",
            "9999-12-31T23:59:59.999999Z",
            // Space-separated times take the legacy parser's offset rules.
            "2030-12-31 23:59+07",
            "2030-12-31 23:59+9999",
            "2030-12-31 23:59+99:59",
            "2030-12-31 24:00:00.000+07",
        ] {
            assert!(is_valid_expiry(valid), "{valid} should be valid");
        }
        for invalid in [
            "2030-12-31T23:59+07",
            "2030-12-31T23:59-00",
            "2030-13-01",
            "2030-00-10",
            "2030-12-00",
            "2030-12-32",
            "2030-12-31T24:01",
            "2030-12-31T23:60",
            "2030-12-31T23:59:60",
            "2030-12-31T24:00:00.5",
            "2030-12-31T24:00:01",
            "2030-12-31T24:00:00.0001",
            "2030-12-31T23:59+2400",
            "2030-12-31T23:59+2360",
            "2030-12-31 23:59+99:60",
            "2030-12-31t23:59",
            "2030-12-31T23:59:00z",
            "2030-1-1",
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
    fn create_throws_on_a_problem() {
        let error = create_role_sql(
            &RoleDraft {
                name: "pg_x".to_owned(),
                ..role_draft()
            },
            None,
        )
        .expect_err("reserved name");
        assert_eq!(
            error.to_string(),
            "CREATE ROLE: Names starting with pg_ are reserved."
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
    fn alter_sorts_membership_changes_by_utf16_code_units() {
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
        // The astral character's first UTF-16 code unit (D83D) sorts before
        // U+FFFD (FFFD) in JavaScript's default sort, although its code point
        // is larger.
        assert_eq!(
            &sql[..3],
            [
                "GRANT \"b\" TO \"app\"",
                "GRANT \"😀\" TO \"app\"",
                "GRANT \"�\" TO \"app\"",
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
            "Setting \"1x\": Use letters, digits, underscores and dots, starting with a letter or underscore"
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
