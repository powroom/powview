//! Changing and dropping whole databases.
//!
//! Port of `src/server/database-admin.server.ts` and the database parts of
//! `src/lib/ddl.ts` (`alterDatabaseSql`, `createDatabaseProblem`,
//! `createDatabaseSql`, `dropDatabaseSql`, `nameProblem`,
//! `settingNameProblem`, `settingsSql`). The client sends the wanted state,
//! never SQL: this module reads the current state from the catalog and builds
//! every statement itself.
//!
//! The statement builders are byte-compatible with the reference, including
//! the order of the `CREATE DATABASE` options, the version gates that drop
//! options a server cannot take, and `quoteLiteral`'s escape-string form for
//! values containing a backslash. Identifiers use [`quote_ident`]; values use
//! [`quote_literal`], the exact port of the reference's helper.
//! Dollar-quoted literals ([`crate::literal::string_literal`]) are not used
//! here because they would change the statement text the dialogs show and
//! `DatabaseAdminResult.statements` returns.
//!
//! SQL errors are values (`DatabaseAdminResult`), while refusals and invalid
//! input are [`DbAdminError::Message`], like the reference's `throw new
//! Error(...)`. Driver errors that abort an operation (reading the catalog,
//! opening a maintenance database, acquiring a client) are thrown too, exactly
//! where the reference's helper functions throw.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use sqlx::{AssertSqlSafe, PgPool, raw_sql};

use crate::introspect::{
    DatabaseInfo, DatabaseSetting, DbError, list_databases, server_version_num,
};
use crate::literal::{quote_ident, quote_literal};
use crate::pg_error::{PgErrorInfo, is_pg_error, pg_error_info, to_error_message};
use crate::pool::{PoolError, PoolRegistry};
use crate::text::javascript_trim;
use crate::types::ConnectionConfig;

/// SQLSTATE for "database is being accessed by other users".
const OTHER_SESSIONS_STATE: &str = "55006";
/// The message shown when a change would cut pow/view off its default database.
const DEFAULT_DATABASE_MESSAGE: &str =
    "This is the connection's default database. Change the connection's database first.";
/// The message shown for SQLSTATE 55006 on `DROP DATABASE`.
const OTHER_SESSIONS_MESSAGE: &str = "Other sessions are connected to this database. Turn on \"Disconnect active sessions\" or close them first.";
/// The refusal for a read-only connection.
const READ_ONLY_MESSAGE: &str = "This connection is read-only.";
/// The largest OID `CREATE DATABASE` accepts.
const MAX_OID: i64 = 4_294_967_295;
/// The first PostgreSQL version that has `STRATEGY`, provider options and OID.
const VERSION_15: i32 = 150_000;
/// The first version with `ICU_RULES`.
const VERSION_16: i32 = 160_000;
/// The first version with the `builtin` provider and its locale.
const VERSION_17: i32 = 170_000;
/// The first version with `PG_UNICODE_FAST`.
const VERSION_18: i32 = 180_000;

/// Changing a database failed before any statement ran.
#[derive(Debug)]
pub enum DbAdminError {
    /// A refusal or a validation problem, matching `throw new Error(message)`.
    Message(String),
    /// A database driver error while reading state or acquiring a client.
    Sql(sqlx::Error),
    /// Building a pool for a maintenance database failed.
    Pool(PoolError),
    /// A catalog read failed.
    Db(DbError),
}

impl std::fmt::Display for DbAdminError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Message(message) => formatter.write_str(message),
            Self::Sql(error) => formatter.write_str(&to_error_message(error)),
            Self::Pool(error) => error.fmt(formatter),
            Self::Db(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for DbAdminError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Message(_) => None,
            Self::Sql(error) => Some(error),
            Self::Pool(error) => Some(error),
            Self::Db(error) => Some(error),
        }
    }
}

impl From<sqlx::Error> for DbAdminError {
    fn from(error: sqlx::Error) -> Self {
        Self::Sql(error)
    }
}

impl From<PoolError> for DbAdminError {
    fn from(error: PoolError) -> Self {
        Self::Pool(error)
    }
}

impl From<DbError> for DbAdminError {
    fn from(error: DbError) -> Self {
        Self::Db(error)
    }
}

/// The outcome of an ALTER or DROP DATABASE run, like `DatabaseAdminResult`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseAdminResult {
    /// Whether every planned statement finished.
    pub ok: bool,
    /// Every statement that was planned, in the order they run.
    pub statements: Vec<String>,
    /// How many statements finished before the end or the error.
    pub ran: usize,
    /// The statement that failed, or `null`.
    pub failed_statement: Option<String>,
    /// The error of the failed statement, or `null`.
    pub error: Option<PgErrorInfo>,
}

impl DatabaseAdminResult {
    /// A result where every statement ran.
    fn success(statements: &[String], ran: usize) -> Self {
        Self {
            ok: true,
            statements: statements.to_vec(),
            ran,
            failed_statement: None,
            error: None,
        }
    }

    /// A result that stopped at `failed` with `error`.
    fn failure(
        statements: &[String],
        ran: usize,
        failed: impl Into<String>,
        error: sqlx::Error,
    ) -> Self {
        Self {
            ok: false,
            statements: statements.to_vec(),
            ran,
            failed_statement: Some(failed.into()),
            error: Some(pg_error_info(&error)),
        }
    }
}

/// The database fields that `ALTER DATABASE` can change.
///
/// [`DatabaseInfo`] has all of them; use [`DatabaseFields::from`] to take the
/// current state from the catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseFields {
    /// Current name, exactly as PostgreSQL stores it.
    pub name: String,
    /// Owning role.
    pub owner: String,
    /// The database comment, or `null`.
    pub comment: Option<String>,
    /// Connection limit, or `null` for no limit (PostgreSQL stores -1).
    pub connection_limit: Option<i32>,
    /// Whether connections are allowed.
    pub allow_connections: bool,
    /// Database-level settings.
    pub settings: Vec<DatabaseSetting>,
}

impl From<&DatabaseInfo> for DatabaseFields {
    fn from(info: &DatabaseInfo) -> Self {
        Self {
            name: info.name.clone(),
            owner: info.owner.clone(),
            comment: info.comment.clone(),
            connection_limit: info.connection_limit,
            allow_connections: info.allow_connections,
            settings: info.settings.clone(),
        }
    }
}

/// The wanted state of a database, like `DatabaseDraft`.
///
/// `settings` left out means "do not touch the settings"; an empty list means
/// "remove every setting the database has".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseDraft {
    /// The wanted name, trimmed only for the comparisons and the RENAME.
    pub name: String,
    /// The wanted owner.
    pub owner: String,
    /// The wanted comment, or `null` to clear it.
    pub comment: Option<String>,
    /// Connection limit, or `null` for no limit.
    pub connection_limit: Option<i32>,
    /// Whether connections are allowed.
    pub allow_connections: bool,
    /// All wanted settings, or `null`/missing to leave them alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<Vec<DatabaseSetting>>,
}

/// The character set provider of a new database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LocaleProvider {
    /// The C library provider.
    Libc,
    /// The ICU provider.
    Icu,
    /// The builtin provider (PostgreSQL 17+).
    Builtin,
}

impl LocaleProvider {
    /// The keyword PostgreSQL takes for the provider.
    fn as_str(self) -> &'static str {
        match self {
            Self::Libc => "libc",
            Self::Icu => "icu",
            Self::Builtin => "builtin",
        }
    }
}

/// How `CREATE DATABASE` copies its template (PostgreSQL 15+).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DatabaseStrategy {
    /// Copy the files and WAL-log the result.
    WalLog,
    /// Copy the files without WAL logging.
    FileCopy,
}

impl DatabaseStrategy {
    /// The keyword PostgreSQL takes for the strategy.
    fn as_str(self) -> &'static str {
        match self {
            Self::WalLog => "wal_log",
            Self::FileCopy => "file_copy",
        }
    }
}

/// The wanted state of a new database, like `DatabaseCreateDraft`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseCreateDraft {
    /// The wanted name.
    pub name: String,
    /// The owner, or `null` for the current user (no OWNER clause).
    pub owner: Option<String>,
    /// The template, or `null` for template1.
    pub template: Option<String>,
    /// The encoding; only with template0.
    pub encoding: Option<String>,
    /// The locale provider; only with template0.
    pub locale_provider: Option<LocaleProvider>,
    /// `LOCALE`, which sets both LC_COLLATE and LC_CTYPE for libc.
    pub locale: Option<String>,
    /// LC_COLLATE for the libc provider.
    pub lc_collate: Option<String>,
    /// LC_CTYPE for the libc provider.
    pub lc_ctype: Option<String>,
    /// ICU locale for the ICU provider.
    pub icu_locale: Option<String>,
    /// ICU rules (PostgreSQL 16+ with the ICU provider).
    pub icu_rules: Option<String>,
    /// Builtin locale (PostgreSQL 17+ with the builtin provider).
    pub builtin_locale: Option<String>,
    /// Collation version; only with template0.
    pub collation_version: Option<String>,
    /// Tablespace name.
    pub tablespace: Option<String>,
    /// Copy strategy (PostgreSQL 15+).
    pub strategy: Option<DatabaseStrategy>,
    /// Whether connections are allowed; the default `true` emits no clause.
    pub allow_connections: bool,
    /// Connection limit, or `null` for no clause.
    pub connection_limit: Option<i64>,
    /// Whether the database is a template.
    pub is_template: bool,
    /// An explicit OID (PostgreSQL 15+), or `null`.
    pub oid: Option<i64>,
    /// The database comment.
    pub comment: Option<String>,
    /// Database-level settings.
    pub settings: Vec<DatabaseSetting>,
}

/// The databases to run ALTER and DROP from, in the order to try them.
///
/// The target is never one of them: RENAME and DROP fail while a session is
/// connected to the target.
pub fn maintenance_candidates(default_database: &str, target: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::with_capacity(3);
    for name in [default_database, "postgres", "template1"] {
        if !names.iter().any(|existing| existing == name) {
            names.push(name.to_owned());
        }
    }
    names.retain(|name| name != target);
    names
}

/// Maps SQLSTATE 55006 (other sessions connected) to a message the user can
/// act on. Every other field is kept; other codes are returned unchanged.
pub fn friendly_drop_error(mut info: PgErrorInfo) -> PgErrorInfo {
    if info.code.as_deref() == Some(OTHER_SESSIONS_STATE) {
        info.message = OTHER_SESSIONS_MESSAGE.to_owned();
    }
    info
}

/// Refuses a read-only connection, shared with the role changes.
pub fn refuse_read_only(conn: &ConnectionConfig) -> Result<(), DbAdminError> {
    if conn.read_only {
        return Err(DbAdminError::Message(READ_ONLY_MESSAGE.to_owned()));
    }
    Ok(())
}

/// Runs the statements one by one on one client, stopping at the first error.
///
/// There is no transaction: each statement commits on its own, exactly like
/// `runStatements`. A failure that is not a PostgreSQL error means the client
/// is not reused (`close_on_drop`).
pub async fn run_statements(
    pool: &PgPool,
    statements: &[String],
) -> Result<DatabaseAdminResult, DbAdminError> {
    let mut client = pool.acquire().await?;
    let mut ran = 0_usize;
    for statement in statements {
        match raw_sql(AssertSqlSafe(statement.as_str()))
            .execute(&mut *client)
            .await
        {
            Ok(_) => ran += 1,
            Err(error) => {
                if !is_pg_error(&error) {
                    client.close_on_drop();
                }
                return Ok(DatabaseAdminResult::failure(
                    statements, ran, statement, error,
                ));
            }
        }
    }
    Ok(DatabaseAdminResult::success(statements, ran))
}

/// Runs the statements in one transaction on one client.
///
/// Either all of them commit or none does: on the first error the transaction
/// is rolled back and `ran` is 0, exactly like `runTransaction`.
pub async fn run_transaction(
    pool: &PgPool,
    statements: &[String],
) -> Result<DatabaseAdminResult, DbAdminError> {
    let mut client = pool.acquire().await?;
    let mut broken = false;
    let mut failed = "BEGIN".to_owned();
    let mut failure: Option<sqlx::Error> = None;

    if let Err(error) = raw_sql("BEGIN").execute(&mut *client).await {
        failure = Some(error);
    } else {
        for statement in statements {
            failed = statement.clone();
            if let Err(error) = raw_sql(AssertSqlSafe(statement.as_str()))
                .execute(&mut *client)
                .await
            {
                failure = Some(error);
                break;
            }
        }
        if failure.is_none() {
            failed = "COMMIT".to_owned();
            if let Err(error) = raw_sql("COMMIT").execute(&mut *client).await {
                failure = Some(error);
            }
        }
    }

    let Some(error) = failure else {
        return Ok(DatabaseAdminResult::success(statements, statements.len()));
    };
    if !is_pg_error(&error) {
        broken = true;
    }
    // A failed ROLLBACK leaves the client in an unknown state, whether or not
    // PostgreSQL reported it.
    if raw_sql("ROLLBACK").execute(&mut *client).await.is_err() {
        broken = true;
    }
    let result = DatabaseAdminResult::failure(statements, 0, failed, error);
    if broken {
        client.close_on_drop();
    }
    Ok(result)
}

/// The first maintenance candidate that accepts a connection, like
/// `maintenanceDatabase`.
async fn maintenance_database(
    registry: &PoolRegistry,
    conn: &ConnectionConfig,
    target: &str,
) -> Result<String, DbAdminError> {
    let candidates = maintenance_candidates(&conn.database, target);
    let mut failure: Option<String> = None;
    for name in &candidates {
        let attempt = async {
            let pooled = registry.pool_for_connection(conn, Some(name)).await?;
            let mut client = pooled.pool.acquire().await?;
            sqlx::query("SELECT 1").execute(&mut *client).await?;
            Ok::<(), DbAdminError>(())
        }
        .await;
        match attempt {
            Ok(()) => return Ok(name.clone()),
            Err(error) => failure = Some(error.to_string()),
        }
    }
    Err(DbAdminError::Message(format!(
        "Could not connect to {} to run this change. {}",
        candidates.join(" or "),
        failure.unwrap_or_default()
    )))
}

/// Applies the wanted state to a database: owner, limits, comment, settings
/// and name. Only what differs from the current state runs.
///
/// `pool` is the pool of the connection's default database (the reference's
/// `listDatabases(connectionId, { all: true })` runs there); `registry` builds
/// the maintenance pools and closes the target's idle pool before a rename.
/// Refusals and invalid input are errors; SQL errors come back in the result.
pub async fn alter_database(
    pool: &PgPool,
    registry: &PoolRegistry,
    conn: &ConnectionConfig,
    database: &str,
    desired: &DatabaseDraft,
) -> Result<DatabaseAdminResult, DbAdminError> {
    refuse_read_only(conn)?;
    let current = list_databases(pool, true)
        .await?
        .into_iter()
        .find(|info| info.name == database);
    let Some(current) = current else {
        return Err(DbAdminError::Message(format!(
            "Database \"{database}\" was not found, or it cannot be changed."
        )));
    };
    if let Some(problem) = name_problem(&desired.name, &[]) {
        return Err(DbAdminError::Message(format!("Database name: {problem}")));
    }

    // The connection points at its default database by name. Renaming it, or
    // closing it to new sessions, would leave the connection unable to reach
    // the server.
    let renames = javascript_trim(&desired.name) != database;
    let closes = current.allow_connections && !desired.allow_connections;
    if database == conn.database && (renames || closes) {
        return Err(DbAdminError::Message(DEFAULT_DATABASE_MESSAGE.to_owned()));
    }

    let statements = alter_database_sql(&DatabaseFields::from(&current), desired)?;
    if statements.is_empty() {
        return Ok(DatabaseAdminResult::success(&statements, 0));
    }
    // RENAME needs no sessions on the old name, so our own idle pool for it
    // must go first.
    if renames {
        registry.close_database_pool(&conn.id, database).await;
    }
    let from = maintenance_database(registry, conn, database).await?;
    let pooled = registry.pool_for_connection(conn, Some(&from)).await?;
    run_statements(&pooled.pool, &statements).await
}

/// Creates a database from the maintenance database, with the options of the
/// draft.
///
/// A copied database (not template0 or template1) must have no sessions, so
/// the source's idle pool closes first. Refusals and invalid input are errors;
/// SQL errors come back in the result. The first statement is the CREATE:
/// SQLSTATE 55006 there means the source has sessions, and its message is
/// replaced with the reference's explanation.
pub async fn create_database(
    pool: &PgPool,
    registry: &PoolRegistry,
    conn: &ConnectionConfig,
    draft: &DatabaseCreateDraft,
) -> Result<DatabaseAdminResult, DbAdminError> {
    refuse_read_only(conn)?;
    let version_num = server_version_num(pool).await?;
    let taken_names: Vec<String> = list_databases(pool, true)
        .await?
        .into_iter()
        .map(|info| info.name)
        .collect();
    if let Some(problem) = create_database_problem(draft, version_num, &taken_names) {
        return Err(DbAdminError::Message(problem));
    }
    let statements = create_database_sql(draft, version_num)?;

    // Without a TEMPLATE clause PostgreSQL copies template1, so that is the
    // database to keep free.
    let template = draft
        .template
        .as_deref()
        .map(javascript_trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    let source = template.as_deref().unwrap_or("template1").to_owned();
    if let Some(template) = template.as_deref()
        && template != "template0"
        && template != "template1"
    {
        registry.close_database_pool(&conn.id, template).await;
    }
    let from = maintenance_database(registry, conn, &source).await?;
    let pooled = registry.pool_for_connection(conn, Some(&from)).await?;
    let result = run_statements(&pooled.pool, &statements).await?;
    let mut result = result;
    if result.ran == 0
        && result
            .error
            .as_ref()
            .and_then(|error| error.code.as_deref())
            == Some(OTHER_SESSIONS_STATE)
    {
        let message = format!(
            "Someone is connected to {source}, so it cannot be copied right now. Close those sessions and try again."
        );
        if let Some(error) = result.error.as_mut() {
            error.message = message;
        }
    }
    Ok(result)
}

/// Drops a database from the maintenance database.
///
/// With `force`, PostgreSQL ends the sessions connected to it. Refusals are
/// errors; SQL errors come back in the result, with SQLSTATE 55006 mapped by
/// [`friendly_drop_error`].
pub async fn drop_database(
    registry: &PoolRegistry,
    conn: &ConnectionConfig,
    database: &str,
    force: bool,
) -> Result<DatabaseAdminResult, DbAdminError> {
    refuse_read_only(conn)?;
    if database == conn.database {
        return Err(DbAdminError::Message(DEFAULT_DATABASE_MESSAGE.to_owned()));
    }
    let statements = vec![drop_database_sql(database, force)];
    registry.close_database_pool(&conn.id, database).await;
    let from = maintenance_database(registry, conn, database).await?;
    let pooled = registry.pool_for_connection(conn, Some(&from)).await?;
    let result = run_statements(&pooled.pool, &statements).await?;
    Ok(DatabaseAdminResult {
        error: result.error.map(friendly_drop_error),
        ..result
    })
}

/// The SQL keyword for a missing value.
const NULL_LITERAL: &str = "NULL";

/// Why a database name cannot be used, or `null`. `taken` lists the existing
/// names; the comparison is exact after the JavaScript trim.
pub fn name_problem(name: &str, taken: &[String]) -> Option<&'static str> {
    let name = javascript_trim(name);
    if name.is_empty() {
        return Some("Required");
    }
    if name.len() > 63 {
        return Some("At most 63 bytes");
    }
    if taken.iter().any(|taken| taken == name) {
        return Some("Already used");
    }
    None
}

/// Why a database setting name cannot be used, or `null`.
pub fn setting_name_problem(name: &str) -> Option<&'static str> {
    let name = javascript_trim(name);
    if name.is_empty() {
        return Some("Required");
    }
    let mut characters = name.chars();
    let first = characters
        .next()
        .expect("a non-empty name has a first character");
    if !(first.is_ascii_alphabetic() || first == '_') {
        return Some(
            "Use letters, digits, underscores and dots, starting with a letter or underscore",
        );
    }
    if !characters
        .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '.'))
    {
        return Some(
            "Use letters, digits, underscores and dots, starting with a letter or underscore",
        );
    }
    None
}

/// One `COMMENT ON <target> IS ...` statement. Shared with the role changes.
pub(crate) fn comment_sql(target: &str, comment: &str) -> String {
    let comment = javascript_trim(comment);
    let value = if comment.is_empty() {
        NULL_LITERAL.to_owned()
    } else {
        quote_literal(comment)
    };
    format!("COMMENT ON {target} IS {value}")
}

/// `SET` for new or changed settings, `RESET` for removed ones. Shared with
/// the role changes (`ALTER ROLE ...`).
pub(crate) fn settings_sql(
    head: &str,
    before: &[DatabaseSetting],
    after: &[DatabaseSetting],
) -> Result<Vec<String>, DbAdminError> {
    let mut was: IndexMap<String, String> = IndexMap::new();
    for setting in before {
        was.insert(setting.name.clone(), setting.value.clone());
    }
    let mut now: IndexMap<String, String> = IndexMap::new();
    for setting in after {
        let name = javascript_trim(&setting.name).to_owned();
        if let Some(problem) = setting_name_problem(&name) {
            return Err(DbAdminError::Message(format!(
                "Setting \"{name}\": {problem}"
            )));
        }
        now.insert(name, setting.value.clone());
    }

    let mut statements = Vec::new();
    for (name, value) in &now {
        if was.get(name).map(String::as_str) != Some(value.as_str()) {
            statements.push(format!("{head} SET {name} = {}", quote_literal(value)));
        }
    }
    for name in was.keys() {
        if !now.contains_key(name) {
            statements.push(format!("{head} RESET {name}"));
        }
    }
    Ok(statements)
}

/// The ALTER DATABASE statements that take `before` to `after`, only for what
/// changed.
///
/// Every statement uses the current name; RENAME comes last, so the statements
/// before it still work. The settings are only touched when the draft has
/// them. An invalid setting name is an error naming the setting.
pub fn alter_database_sql(
    before: &DatabaseFields,
    after: &DatabaseDraft,
) -> Result<Vec<String>, DbAdminError> {
    let from = quote_ident(&before.name);
    let mut statements = Vec::new();
    if after.owner != before.owner {
        statements.push(format!(
            "ALTER DATABASE {from} OWNER TO {}",
            quote_ident(&after.owner)
        ));
    }
    let limit_before = before.connection_limit.unwrap_or(-1);
    let limit_after = after.connection_limit.unwrap_or(-1);
    if limit_after != limit_before {
        statements.push(format!(
            "ALTER DATABASE {from} CONNECTION LIMIT {limit_after}"
        ));
    }
    if after.allow_connections != before.allow_connections {
        statements.push(format!(
            "ALTER DATABASE {from} WITH ALLOW_CONNECTIONS {}",
            if after.allow_connections {
                "true"
            } else {
                "false"
            }
        ));
    }
    let comment_after = javascript_trim(after.comment.as_deref().unwrap_or("")).to_owned();
    let comment_before = javascript_trim(before.comment.as_deref().unwrap_or(""));
    if comment_after != comment_before {
        statements.push(comment_sql(&format!("DATABASE {from}"), &comment_after));
    }
    if let Some(settings) = &after.settings {
        statements.extend(settings_sql(
            &format!("ALTER DATABASE {from}"),
            &before.settings,
            settings,
        )?);
    }
    let next = javascript_trim(&after.name);
    if next != before.name {
        statements.push(format!(
            "ALTER DATABASE {from} RENAME TO {}",
            quote_ident(next)
        ));
    }
    Ok(statements)
}

/// DROP DATABASE. `name` is the exact current name (not trimmed).
/// `WITH (FORCE)` also ends the sessions connected to it.
pub fn drop_database_sql(name: &str, force: bool) -> String {
    if force {
        format!("DROP DATABASE {} WITH (FORCE)", quote_ident(name))
    } else {
        format!("DROP DATABASE {}", quote_ident(name))
    }
}

/// Trimmed text, or `null` when blank.
fn text(value: Option<&str>) -> Option<String> {
    value
        .map(javascript_trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// The draft with every option that this server version, or this template,
/// cannot take set to `null`.
///
/// Encoding and locale options need template0. Each version gate is written
/// once, here.
fn applicable_draft(draft: &DatabaseCreateDraft, version_num: i32) -> DatabaseCreateDraft {
    let template = text(draft.template.as_deref());
    let clean = template.as_deref() == Some("template0");
    let modern = version_num >= VERSION_15;
    let provider = if clean
        && modern
        && (draft.locale_provider != Some(LocaleProvider::Builtin) || version_num >= VERSION_17)
    {
        draft.locale_provider
    } else {
        None
    };
    let libc = clean && (provider.is_none() || provider == Some(LocaleProvider::Libc));
    DatabaseCreateDraft {
        name: draft.name.clone(),
        owner: text(draft.owner.as_deref()),
        template,
        encoding: if clean {
            text(draft.encoding.as_deref())
        } else {
            None
        },
        locale_provider: provider,
        locale: if libc {
            text(draft.locale.as_deref())
        } else {
            None
        },
        lc_collate: if libc {
            text(draft.lc_collate.as_deref())
        } else {
            None
        },
        lc_ctype: if libc {
            text(draft.lc_ctype.as_deref())
        } else {
            None
        },
        icu_locale: if provider == Some(LocaleProvider::Icu) {
            text(draft.icu_locale.as_deref())
        } else {
            None
        },
        icu_rules: if provider == Some(LocaleProvider::Icu) && version_num >= VERSION_16 {
            text(draft.icu_rules.as_deref())
        } else {
            None
        },
        builtin_locale: if provider == Some(LocaleProvider::Builtin) {
            text(draft.builtin_locale.as_deref())
        } else {
            None
        },
        collation_version: if clean && modern {
            text(draft.collation_version.as_deref())
        } else {
            None
        },
        tablespace: text(draft.tablespace.as_deref()),
        strategy: if modern { draft.strategy } else { None },
        allow_connections: draft.allow_connections,
        connection_limit: draft.connection_limit,
        is_template: draft.is_template,
        oid: if modern { draft.oid } else { None },
        comment: text(draft.comment.as_deref()),
        settings: draft.settings.clone(),
    }
}

/// The first problem with a new database draft, or `null`.
///
/// `taken` lists the existing names; the builder called after this check does
/// not compare names, like the reference.
fn draft_problem(
    draft: &DatabaseCreateDraft,
    version_num: i32,
    taken: Option<&[String]>,
) -> Option<String> {
    if let Some(problem) = name_problem(&draft.name, taken.unwrap_or(&[])) {
        return Some(problem.to_owned());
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
    if let Some(oid) = draft.oid
        && !(1..=MAX_OID).contains(&oid)
    {
        return Some(format!("OID must be a whole number from 1 to {MAX_OID}."));
    }
    let applied = applicable_draft(draft, version_num);
    if applied.locale_provider == Some(LocaleProvider::Icu) && applied.icu_locale.is_none() {
        return Some("The ICU provider needs an ICU locale.".to_owned());
    }
    if applied.locale_provider == Some(LocaleProvider::Builtin) && applied.builtin_locale.is_none()
    {
        return Some("The builtin provider needs a builtin locale.".to_owned());
    }
    if applied.builtin_locale.as_deref() == Some("PG_UNICODE_FAST") && version_num < VERSION_18 {
        return Some("PG_UNICODE_FAST needs PostgreSQL 18 or newer.".to_owned());
    }
    None
}

/// The first problem with a new database draft, in plain English, for the
/// dialog. `taken_names` are the databases that already exist. Agrees with
/// [`create_database_sql`].
pub fn create_database_problem(
    draft: &DatabaseCreateDraft,
    version_num: i32,
    taken_names: &[String],
) -> Option<String> {
    draft_problem(draft, version_num, Some(taken_names))
}

/// CREATE DATABASE with its WITH options, then COMMENT ON DATABASE and one
/// ALTER DATABASE ... SET per setting.
///
/// Options the version or template cannot take are left out. An invalid draft
/// is an error prefixed with `CREATE DATABASE: `, like the reference's
/// builder; the name is not checked against existing names here.
pub fn create_database_sql(
    draft: &DatabaseCreateDraft,
    version_num: i32,
) -> Result<Vec<String>, DbAdminError> {
    if let Some(problem) = draft_problem(draft, version_num, None) {
        return Err(DbAdminError::Message(format!("CREATE DATABASE: {problem}")));
    }
    let applied = applicable_draft(draft, version_num);
    let target = quote_ident(javascript_trim(&draft.name));
    let mut clauses: Vec<String> = Vec::new();
    if let Some(owner) = &applied.owner {
        clauses.push(format!("OWNER = {}", quote_ident(owner)));
    }
    if let Some(template) = &applied.template {
        clauses.push(format!("TEMPLATE = {}", quote_ident(template)));
    }
    if let Some(encoding) = &applied.encoding {
        clauses.push(format!("ENCODING = {}", quote_literal(encoding)));
    }
    if let Some(strategy) = applied.strategy {
        clauses.push(format!("STRATEGY = {}", strategy.as_str()));
    }
    if let Some(locale) = &applied.locale {
        clauses.push(format!("LOCALE = {}", quote_literal(locale)));
    }
    if let Some(collate) = &applied.lc_collate {
        clauses.push(format!("LC_COLLATE = {}", quote_literal(collate)));
    }
    if let Some(ctype) = &applied.lc_ctype {
        clauses.push(format!("LC_CTYPE = {}", quote_literal(ctype)));
    }
    if let Some(icu_locale) = &applied.icu_locale {
        clauses.push(format!("ICU_LOCALE = {}", quote_literal(icu_locale)));
    }
    if let Some(icu_rules) = &applied.icu_rules {
        clauses.push(format!("ICU_RULES = {}", quote_literal(icu_rules)));
    }
    if let Some(builtin_locale) = &applied.builtin_locale {
        clauses.push(format!(
            "BUILTIN_LOCALE = {}",
            quote_literal(builtin_locale)
        ));
    }
    if let Some(provider) = applied.locale_provider {
        clauses.push(format!("LOCALE_PROVIDER = {}", provider.as_str()));
    }
    if let Some(version) = &applied.collation_version {
        clauses.push(format!("COLLATION_VERSION = {}", quote_literal(version)));
    }
    if let Some(tablespace) = &applied.tablespace {
        clauses.push(format!("TABLESPACE = {}", quote_ident(tablespace)));
    }
    if !applied.allow_connections {
        clauses.push("ALLOW_CONNECTIONS = false".to_owned());
    }
    if let Some(limit) = applied.connection_limit {
        clauses.push(format!("CONNECTION LIMIT = {limit}"));
    }
    if applied.is_template {
        clauses.push("IS_TEMPLATE = true".to_owned());
    }
    if let Some(oid) = applied.oid {
        clauses.push(format!("OID = {oid}"));
    }

    let mut statements = Vec::new();
    if clauses.is_empty() {
        statements.push(format!("CREATE DATABASE {target}"));
    } else {
        statements.push(format!(
            "CREATE DATABASE {target} WITH {}",
            clauses.join(" ")
        ));
    }
    if let Some(comment) = &applied.comment {
        statements.push(comment_sql(&format!("DATABASE {target}"), comment));
    }
    for setting in &applied.settings {
        statements.push(format!(
            "ALTER DATABASE {target} SET {} = {}",
            javascript_trim(&setting.name),
            quote_literal(&setting.value)
        ));
    }
    Ok(statements)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setting(name: &str, value: &str) -> DatabaseSetting {
        DatabaseSetting {
            name: name.to_owned(),
            value: value.to_owned(),
        }
    }

    fn fields() -> DatabaseFields {
        DatabaseFields {
            name: "shop".to_owned(),
            owner: "app".to_owned(),
            comment: None,
            connection_limit: None,
            allow_connections: true,
            settings: Vec::new(),
        }
    }

    fn draft() -> DatabaseDraft {
        DatabaseDraft {
            name: "shop".to_owned(),
            owner: "app".to_owned(),
            comment: None,
            connection_limit: None,
            allow_connections: true,
            settings: None,
        }
    }

    fn create_draft() -> DatabaseCreateDraft {
        DatabaseCreateDraft {
            name: "analytics".to_owned(),
            owner: None,
            template: None,
            encoding: None,
            locale_provider: None,
            locale: None,
            lc_collate: None,
            lc_ctype: None,
            icu_locale: None,
            icu_rules: None,
            builtin_locale: None,
            collation_version: None,
            tablespace: None,
            strategy: None,
            allow_connections: true,
            connection_limit: None,
            is_template: false,
            oid: None,
            comment: None,
            settings: Vec::new(),
        }
    }

    #[test]
    fn maintenance_candidates_follow_the_reference_order() {
        assert_eq!(
            maintenance_candidates("app", "shop"),
            ["app", "postgres", "template1"]
        );
        assert_eq!(
            maintenance_candidates("shop", "shop"),
            ["postgres", "template1"]
        );
        assert_eq!(
            maintenance_candidates("app", "postgres"),
            ["app", "template1"]
        );
        assert_eq!(
            maintenance_candidates("postgres", "template1"),
            ["postgres"]
        );
        assert_eq!(
            maintenance_candidates("postgres", "shop"),
            ["postgres", "template1"]
        );
    }

    #[test]
    fn friendly_drop_error_replaces_only_the_message_for_55006() {
        let info = PgErrorInfo {
            message: "database \"shop\" is being accessed by other users".to_owned(),
            code: Some("55006".to_owned()),
            detail: Some("x".to_owned()),
            ..PgErrorInfo::default()
        };
        let friendly = friendly_drop_error(info);
        assert_eq!(friendly.message, OTHER_SESSIONS_MESSAGE);
        assert_eq!(friendly.code.as_deref(), Some("55006"));
        assert_eq!(friendly.detail.as_deref(), Some("x"));

        let other = PgErrorInfo {
            message: "database \"shop\" does not exist".to_owned(),
            code: Some("3D000".to_owned()),
            ..PgErrorInfo::default()
        };
        assert_eq!(friendly_drop_error(other.clone()), other);
    }

    #[test]
    fn name_problem_counts_utf8_bytes_and_trims_like_javascript() {
        assert_eq!(name_problem("  ", &[]), Some("Required"));
        assert_eq!(name_problem(&"x".repeat(63), &[]), None);
        assert_eq!(name_problem(&"x".repeat(64), &[]), Some("At most 63 bytes"));
        assert_eq!(name_problem(&"é".repeat(32), &[]), Some("At most 63 bytes"));
        assert_eq!(
            name_problem("  shop  ", &["shop".to_owned()]),
            Some("Already used")
        );
        assert_eq!(
            name_problem("\u{00a0}shop\u{00a0}", &["shop".to_owned()]),
            Some("Already used")
        );
        assert_eq!(name_problem("shop", &[]), None);
    }

    #[test]
    fn setting_name_problem_matches_the_reference_pattern() {
        assert_eq!(setting_name_problem("  "), Some("Required"));
        assert_eq!(setting_name_problem("work_mem"), None);
        assert_eq!(setting_name_problem(" app.tenant_id "), None);
        assert_eq!(setting_name_problem("_x1"), None);
        assert!(setting_name_problem("1abc").is_some());
        assert!(setting_name_problem("a-b").is_some());
        assert!(setting_name_problem("a; DROP").is_some());
    }

    #[test]
    fn alter_only_emits_what_changed() {
        let shop = fields();
        assert_eq!(
            alter_database_sql(&shop, &draft()).unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            alter_database_sql(
                &shop,
                &DatabaseDraft {
                    settings: Some(Vec::new()),
                    ..draft()
                }
            )
            .unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            alter_database_sql(
                &shop,
                &DatabaseDraft {
                    owner: "billing_admin".to_owned(),
                    ..draft()
                }
            )
            .unwrap(),
            ["ALTER DATABASE \"shop\" OWNER TO \"billing_admin\""]
        );
        assert_eq!(
            alter_database_sql(
                &shop,
                &DatabaseDraft {
                    connection_limit: Some(10),
                    ..draft()
                }
            )
            .unwrap(),
            ["ALTER DATABASE \"shop\" CONNECTION LIMIT 10"]
        );
        assert_eq!(
            alter_database_sql(
                &DatabaseFields {
                    connection_limit: Some(5),
                    ..shop.clone()
                },
                &DatabaseDraft {
                    connection_limit: None,
                    ..draft()
                }
            )
            .unwrap(),
            ["ALTER DATABASE \"shop\" CONNECTION LIMIT -1"]
        );
        assert_eq!(
            alter_database_sql(
                &shop,
                &DatabaseDraft {
                    allow_connections: false,
                    ..draft()
                }
            )
            .unwrap(),
            ["ALTER DATABASE \"shop\" WITH ALLOW_CONNECTIONS false"]
        );
        assert_eq!(
            alter_database_sql(
                &DatabaseFields {
                    allow_connections: false,
                    ..shop.clone()
                },
                &draft()
            )
            .unwrap(),
            ["ALTER DATABASE \"shop\" WITH ALLOW_CONNECTIONS true"]
        );
    }

    #[test]
    fn alter_comments_use_the_reference_quoting_and_trimming() {
        let shop = fields();
        assert_eq!(
            alter_database_sql(
                &shop,
                &DatabaseDraft {
                    comment: Some("Owner's shop".to_owned()),
                    ..draft()
                }
            )
            .unwrap(),
            ["COMMENT ON DATABASE \"shop\" IS 'Owner''s shop'"]
        );
        assert_eq!(
            alter_database_sql(
                &DatabaseFields {
                    comment: Some("old".to_owned()),
                    ..shop.clone()
                },
                &DatabaseDraft {
                    comment: Some("  ".to_owned()),
                    ..draft()
                }
            )
            .unwrap(),
            ["COMMENT ON DATABASE \"shop\" IS NULL"]
        );
        assert_eq!(
            alter_database_sql(
                &DatabaseFields {
                    comment: Some("same".to_owned()),
                    ..shop.clone()
                },
                &DatabaseDraft {
                    comment: Some("  same  ".to_owned()),
                    ..draft()
                }
            )
            .unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            alter_database_sql(
                &shop,
                &DatabaseDraft {
                    comment: Some("C:\\data".to_owned()),
                    ..draft()
                }
            )
            .unwrap(),
            ["COMMENT ON DATABASE \"shop\" IS E'C:\\\\data'"]
        );
    }

    #[test]
    fn alter_settings_set_reset_and_skip_unchanged_values() {
        let before = DatabaseFields {
            settings: vec![
                setting("work_mem", "4MB"),
                setting("statement_timeout", "5s"),
                setting("search_path", "app"),
            ],
            ..fields()
        };
        let output = alter_database_sql(
            &before,
            &DatabaseDraft {
                settings: Some(vec![
                    setting("work_mem", "64MB"),
                    setting("search_path", "app"),
                    setting("app.tenant", "it's"),
                ]),
                ..draft()
            },
        )
        .unwrap();
        assert_eq!(
            output,
            [
                "ALTER DATABASE \"shop\" SET work_mem = '64MB'",
                "ALTER DATABASE \"shop\" SET app.tenant = 'it''s'",
                "ALTER DATABASE \"shop\" RESET statement_timeout",
            ]
        );

        let untouched = DatabaseFields {
            settings: vec![setting("work_mem", "4MB")],
            ..fields()
        };
        assert_eq!(
            alter_database_sql(&untouched, &draft()).unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            alter_database_sql(
                &untouched,
                &DatabaseDraft {
                    settings: Some(Vec::new()),
                    ..draft()
                }
            )
            .unwrap(),
            ["ALTER DATABASE \"shop\" RESET work_mem"]
        );
    }

    #[test]
    fn settings_duplicates_keep_first_position_and_last_value() {
        let output = settings_sql(
            "ALTER DATABASE \"shop\"",
            &[setting("a", "1"), setting("b", "2")],
            &[
                setting("b", "2"),
                setting(" a ", "1"),
                setting("c", "3"),
                setting("c", "4"),
            ],
        )
        .expect("valid");
        assert_eq!(output, ["ALTER DATABASE \"shop\" SET c = '4'"]);
    }

    #[test]
    fn alter_rename_comes_last_and_trims_the_new_name() {
        let odd = DatabaseFields {
            name: "My \"Shop\"".to_owned(),
            settings: vec![setting("work_mem", "4MB")],
            ..fields()
        };
        let output = alter_database_sql(
            &odd,
            &DatabaseDraft {
                name: "  Sales 2026  ".to_owned(),
                owner: "billing".to_owned(),
                connection_limit: Some(3),
                allow_connections: false,
                comment: Some("New".to_owned()),
                settings: Some(vec![setting("work_mem", "8MB")]),
            },
        )
        .unwrap();
        assert_eq!(
            output,
            [
                "ALTER DATABASE \"My \"\"Shop\"\"\" OWNER TO \"billing\"",
                "ALTER DATABASE \"My \"\"Shop\"\"\" CONNECTION LIMIT 3",
                "ALTER DATABASE \"My \"\"Shop\"\"\" WITH ALLOW_CONNECTIONS false",
                "COMMENT ON DATABASE \"My \"\"Shop\"\"\" IS 'New'",
                "ALTER DATABASE \"My \"\"Shop\"\"\" SET work_mem = '8MB'",
                "ALTER DATABASE \"My \"\"Shop\"\"\" RENAME TO \"Sales 2026\"",
            ]
        );
    }

    #[test]
    fn alter_rejects_an_invalid_setting_name() {
        let error = alter_database_sql(
            &fields(),
            &DatabaseDraft {
                settings: Some(vec![setting("bad name", "x")]),
                ..draft()
            },
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Setting \"bad name\": Use letters, digits, underscores and dots, starting with a letter or underscore"
        );
    }

    #[test]
    fn drop_database_quotes_the_exact_name() {
        assert_eq!(drop_database_sql("shop", false), "DROP DATABASE \"shop\"");
        assert_eq!(
            drop_database_sql("My \"Shop\"", false),
            "DROP DATABASE \"My \"\"Shop\"\"\""
        );
        assert_eq!(
            drop_database_sql("shop", true),
            "DROP DATABASE \"shop\" WITH (FORCE)"
        );
    }

    fn with_options(clauses: &str) -> String {
        format!("CREATE DATABASE \"analytics\" WITH {clauses}")
    }

    #[test]
    fn create_simple_and_name_quoting() {
        assert_eq!(
            create_database_sql(&create_draft(), VERSION_17).unwrap(),
            ["CREATE DATABASE \"analytics\""]
        );
        assert_eq!(
            create_database_sql(
                &DatabaseCreateDraft {
                    name: "  My \"Shop\"  ".to_owned(),
                    ..create_draft()
                },
                VERSION_17
            )
            .unwrap(),
            ["CREATE DATABASE \"My \"\"Shop\"\"\""]
        );
        assert_eq!(
            create_database_sql(
                &DatabaseCreateDraft {
                    owner: Some("  ".to_owned()),
                    tablespace: Some(String::new()),
                    comment: Some(" ".to_owned()),
                    ..create_draft()
                },
                VERSION_17
            )
            .unwrap(),
            ["CREATE DATABASE \"analytics\""]
        );
    }

    #[test]
    fn create_clauses_follow_the_synopsis_order() {
        let all = DatabaseCreateDraft {
            owner: Some("app".to_owned()),
            template: Some("template0".to_owned()),
            encoding: Some("UTF8".to_owned()),
            strategy: Some(DatabaseStrategy::WalLog),
            locale: Some("C".to_owned()),
            tablespace: Some("fast".to_owned()),
            allow_connections: false,
            connection_limit: Some(5),
            is_template: true,
            oid: Some(20_000),
            ..create_draft()
        };
        assert_eq!(
            create_database_sql(&all, VERSION_18).unwrap(),
            [with_options(
                "OWNER = \"app\" TEMPLATE = \"template0\" ENCODING = 'UTF8' STRATEGY = wal_log LOCALE = 'C' TABLESPACE = \"fast\" ALLOW_CONNECTIONS = false CONNECTION LIMIT = 5 IS_TEMPLATE = true OID = 20000"
            )]
        );
    }

    #[test]
    fn create_version_gates_drop_options_a_server_cannot_take() {
        let newer = DatabaseCreateDraft {
            template: Some("template0".to_owned()),
            strategy: Some(DatabaseStrategy::WalLog),
            locale_provider: Some(LocaleProvider::Icu),
            icu_locale: Some("und".to_owned()),
            icu_rules: Some("&a<b".to_owned()),
            oid: Some(20_000),
            ..create_draft()
        };
        assert_eq!(
            create_database_sql(&newer, 140_008).unwrap(),
            [with_options("TEMPLATE = \"template0\"")]
        );
        assert_eq!(
            create_database_sql(
                &DatabaseCreateDraft {
                    template: Some("template0".to_owned()),
                    locale_provider: Some(LocaleProvider::Builtin),
                    builtin_locale: Some("C".to_owned()),
                    ..create_draft()
                },
                VERSION_16
            )
            .unwrap(),
            [with_options("TEMPLATE = \"template0\"")]
        );
        assert_eq!(
            create_database_sql(
                &DatabaseCreateDraft {
                    template: Some("template0".to_owned()),
                    locale_provider: Some(LocaleProvider::Builtin),
                    builtin_locale: Some("C".to_owned()),
                    ..create_draft()
                },
                VERSION_17
            )
            .unwrap(),
            [with_options(
                "TEMPLATE = \"template0\" BUILTIN_LOCALE = 'C' LOCALE_PROVIDER = builtin"
            )]
        );
    }

    #[test]
    fn create_encoding_and_locales_need_template0() {
        let copy = DatabaseCreateDraft {
            template: Some("shop".to_owned()),
            encoding: Some("UTF8".to_owned()),
            locale_provider: Some(LocaleProvider::Libc),
            locale: Some("C".to_owned()),
            lc_collate: Some("C".to_owned()),
            lc_ctype: Some("C".to_owned()),
            collation_version: Some("1".to_owned()),
            ..create_draft()
        };
        assert_eq!(
            create_database_sql(&copy, VERSION_17).unwrap(),
            [with_options("TEMPLATE = \"shop\"")]
        );
        assert_eq!(
            create_database_sql(
                &DatabaseCreateDraft {
                    locale_provider: Some(LocaleProvider::Icu),
                    ..create_draft()
                },
                VERSION_17
            )
            .unwrap(),
            ["CREATE DATABASE \"analytics\""]
        );
    }

    #[test]
    fn create_icu_rules_need_version_16() {
        let icu = DatabaseCreateDraft {
            template: Some("template0".to_owned()),
            locale_provider: Some(LocaleProvider::Icu),
            icu_locale: Some("und-u-kn-true".to_owned()),
            icu_rules: Some("&a<b".to_owned()),
            ..create_draft()
        };
        assert_eq!(
            create_database_sql(&icu, VERSION_15).unwrap(),
            [with_options(
                "TEMPLATE = \"template0\" ICU_LOCALE = 'und-u-kn-true' LOCALE_PROVIDER = icu"
            )]
        );
        assert_eq!(
            create_database_sql(&icu, VERSION_16).unwrap(),
            [with_options(
                "TEMPLATE = \"template0\" ICU_LOCALE = 'und-u-kn-true' ICU_RULES = '&a<b' LOCALE_PROVIDER = icu"
            )]
        );
    }

    #[test]
    fn create_comment_settings_and_backslashes() {
        let output = create_database_sql(
            &DatabaseCreateDraft {
                comment: Some("Owner's shop".to_owned()),
                settings: vec![setting("work_mem", "64MB"), setting(" app.tenant ", "it's")],
                ..create_draft()
            },
            VERSION_17,
        )
        .unwrap();
        assert_eq!(
            output,
            [
                "CREATE DATABASE \"analytics\"",
                "COMMENT ON DATABASE \"analytics\" IS 'Owner''s shop'",
                "ALTER DATABASE \"analytics\" SET work_mem = '64MB'",
                "ALTER DATABASE \"analytics\" SET app.tenant = 'it''s'",
            ]
        );
        assert_eq!(
            create_database_sql(
                &DatabaseCreateDraft {
                    template: Some("template0".to_owned()),
                    locale: Some("C:\\data".to_owned()),
                    ..create_draft()
                },
                VERSION_17
            )
            .unwrap(),
            [with_options(
                "TEMPLATE = \"template0\" LOCALE = E'C:\\\\data'"
            )]
        );
    }

    #[test]
    fn create_problems_are_the_reference_messages() {
        let options = ["shop".to_owned()];
        assert_eq!(
            create_database_problem(
                &DatabaseCreateDraft {
                    name: "shop".to_owned(),
                    ..create_draft()
                },
                VERSION_17,
                &options
            )
            .as_deref(),
            Some("Already used")
        );
        assert_eq!(
            create_database_problem(
                &DatabaseCreateDraft {
                    name: "  ".to_owned(),
                    ..create_draft()
                },
                VERSION_17,
                &[]
            )
            .as_deref(),
            Some("Required")
        );
        assert_eq!(
            create_database_problem(&create_draft(), VERSION_17, &options),
            None
        );
        assert_eq!(
            create_database_problem(
                &DatabaseCreateDraft {
                    connection_limit: Some(-1),
                    ..create_draft()
                },
                VERSION_17,
                &[]
            )
            .as_deref(),
            Some(
                "Connection limit must be a whole number, 0 or more. Leave it empty for no limit."
            )
        );
        assert_eq!(
            create_database_problem(
                &DatabaseCreateDraft {
                    oid: Some(0),
                    ..create_draft()
                },
                VERSION_17,
                &[]
            )
            .as_deref(),
            Some("OID must be a whole number from 1 to 4294967295.")
        );
        assert_eq!(
            create_database_sql(
                &DatabaseCreateDraft {
                    name: "  ".to_owned(),
                    ..create_draft()
                },
                VERSION_17
            )
            .unwrap_err()
            .to_string(),
            "CREATE DATABASE: Required"
        );
    }

    #[test]
    fn create_problem_and_builder_agree_on_dropped_options() {
        // Without template0 the provider is not sent, so a missing ICU locale
        // does not block the create.
        let dropped = DatabaseCreateDraft {
            locale_provider: Some(LocaleProvider::Icu),
            ..create_draft()
        };
        assert_eq!(create_database_problem(&dropped, VERSION_17, &[]), None);
        assert_eq!(
            create_database_sql(&dropped, VERSION_17).unwrap(),
            ["CREATE DATABASE \"analytics\""]
        );
    }

    #[test]
    fn create_provider_locale_problems_match_the_builder() {
        let icu = DatabaseCreateDraft {
            template: Some("template0".to_owned()),
            locale_provider: Some(LocaleProvider::Icu),
            ..create_draft()
        };
        assert_eq!(
            create_database_problem(&icu, VERSION_17, &[]).as_deref(),
            Some("The ICU provider needs an ICU locale.")
        );
        let builtin = DatabaseCreateDraft {
            template: Some("template0".to_owned()),
            locale_provider: Some(LocaleProvider::Builtin),
            ..create_draft()
        };
        assert_eq!(
            create_database_problem(&builtin, VERSION_17, &[]).as_deref(),
            Some("The builtin provider needs a builtin locale.")
        );
        let fast = DatabaseCreateDraft {
            template: Some("template0".to_owned()),
            locale_provider: Some(LocaleProvider::Builtin),
            builtin_locale: Some("PG_UNICODE_FAST".to_owned()),
            ..create_draft()
        };
        assert_eq!(
            create_database_problem(&fast, VERSION_17, &[]).as_deref(),
            Some("PG_UNICODE_FAST needs PostgreSQL 18 or newer.")
        );
        assert_eq!(create_database_problem(&fast, VERSION_18, &[]), None);
    }

    #[test]
    fn drafts_deserialize_from_the_validator_shapes() {
        let draft: DatabaseDraft = serde_json::from_value(serde_json::json!({
            "name": "shop_2026",
            "owner": "app",
            "comment": null,
            "connectionLimit": 5,
            "allowConnections": true,
            "settings": [{ "name": "work_mem", "value": "4MB" }]
        }))
        .expect("the draft parses");
        assert_eq!(draft.connection_limit, Some(5));
        assert_eq!(draft.settings, Some(vec![setting("work_mem", "4MB")]));
        let without: DatabaseDraft = serde_json::from_value(serde_json::json!({
            "name": "shop",
            "owner": "app",
            "comment": null,
            "connectionLimit": null,
            "allowConnections": true
        }))
        .expect("the draft parses");
        assert_eq!(without.settings, None);

        let create: DatabaseCreateDraft = serde_json::from_value(serde_json::json!({
            "name": "analytics",
            "owner": null,
            "template": "template0",
            "encoding": "UTF8",
            "localeProvider": "builtin",
            "locale": null,
            "lcCollate": null,
            "lcCtype": null,
            "icuLocale": null,
            "icuRules": null,
            "builtinLocale": "C.UTF-8",
            "collationVersion": null,
            "tablespace": null,
            "strategy": "file_copy",
            "allowConnections": true,
            "connectionLimit": null,
            "isTemplate": false,
            "oid": null,
            "comment": null,
            "settings": [{ "name": "work_mem", "value": "64MB" }]
        }))
        .expect("the create draft parses");
        assert_eq!(create.locale_provider, Some(LocaleProvider::Builtin));
        assert_eq!(create.strategy, Some(DatabaseStrategy::FileCopy));
        assert_eq!(create.settings, [setting("work_mem", "64MB")]);
    }

    #[test]
    fn result_serializes_with_the_reference_field_names() {
        let result = DatabaseAdminResult {
            ok: false,
            statements: vec!["SELECT 1".to_owned()],
            ran: 0,
            failed_statement: Some("SELECT 1".to_owned()),
            error: Some(PgErrorInfo {
                message: "boom".to_owned(),
                code: Some("42P01".to_owned()),
                ..PgErrorInfo::default()
            }),
        };
        assert_eq!(
            serde_json::to_value(&result).unwrap(),
            serde_json::json!({
                "ok": false,
                "statements": ["SELECT 1"],
                "ran": 0,
                "failedStatement": "SELECT 1",
                "error": { "message": "boom", "code": "42P01" }
            })
        );
    }
}
