//! Changing and dropping whole databases.
//!
//! The client sends the wanted state, never SQL: this module reads the current state from the
//! catalog and builds every statement itself.
//!
//! Every change plans its statements first. With [`Run::Preview`] it returns the plan and runs
//! nothing, so the statements a preview shows are the ones a run executes. Identifiers use
//! [`quote_ident`]; values use [`quote_literal`].
//!
//! A refusal or invalid input is an [`AdminError`]. A SQL error of a planned statement is a value in
//! the [`AdminResult`].

use serde::{Deserialize, Serialize};

use crate::admin::error::AdminError;
use crate::admin::introspect::{DatabaseInfo, DatabaseSetting, list_databases};
use crate::admin::statements::{
    AdminResult, Run, comment_sql, connection_limit_problem, name_problem, run_statements,
    settings_problems, settings_sql,
};
use crate::connections::pool::PoolRegistry;
use crate::connections::types::ConnectionConfig;
use crate::postgres::{PgError, PooledConnection};
use crate::query::literal::{quote_ident, quote_literal};

/// SQLSTATE for "database is being accessed by other users".
const OTHER_SESSIONS_STATE: &str = "55006";
/// The message shown when a change would cut pow/view off its default database.
const DEFAULT_DATABASE_MESSAGE: &str =
    "This is the connection's default database. Change the connection's database first.";
/// The message shown for SQLSTATE 55006 on `DROP DATABASE`.
const OTHER_SESSIONS_MESSAGE: &str = "Other sessions are connected to this database. Turn on \"Disconnect active sessions\" or close them first.";
/// The largest OID `CREATE DATABASE` accepts.
const MAX_OID: i64 = 4_294_967_295;
/// The first PostgreSQL version with `STRATEGY`, `LOCALE_PROVIDER`, `COLLATION_VERSION` and OID in
/// `CREATE DATABASE`.
pub(crate) const VERSION_15: u32 = 150_000;
/// The first version with `ICU_RULES`.
pub(crate) const VERSION_16: u32 = 160_000;
/// The first version with the `builtin` provider and its locale.
pub(crate) const VERSION_17: u32 = 170_000;
/// The first version with the `PG_UNICODE_FAST` builtin locale.
pub(crate) const VERSION_18: u32 = 180_000;

/// The wanted state of a database.
///
/// `settings` left out means "do not touch the settings"; an empty list means
/// "remove every setting the database has".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseDraft {
    /// The wanted name, used exactly as it is given.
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
    pub connection_limit: Option<i32>,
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
pub(crate) fn maintenance_candidates(default_database: &str, target: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::with_capacity(3);
    for name in [default_database, "postgres", "template1"] {
        if !names.iter().any(|existing| existing == name) {
            names.push(name.to_owned());
        }
    }
    names.retain(|name| name != target);
    names
}

/// The first of [`maintenance_candidates`] that accepts a connection. The connection is the one
/// the changes run on.
///
/// # Errors
/// [`AdminError::NoMaintenanceDatabase`] when none of the candidates can be reached.
async fn maintenance_connection(
    registry: &PoolRegistry,
    conn: &ConnectionConfig,
    target: &str,
) -> Result<PooledConnection, AdminError> {
    let candidates = maintenance_candidates(&conn.database, target);
    let mut last_error = None;
    for name in &candidates {
        match registry.session(conn, Some(name)).await {
            Ok(connection) => return Ok(connection),
            Err(error) => last_error = Some(error),
        }
    }
    // The candidates always hold at least one name, so an error was kept.
    let source = last_error.expect("maintenance_candidates always returns a name");
    Err(AdminError::NoMaintenanceDatabase {
        tried: candidates,
        source,
    })
}

/// Applies the wanted state to a database: owner, limits, comment, settings
/// and name. Only what differs from the current state runs.
///
/// The current state is read on the connection's default database. RENAME runs from another
/// database, and the target's own idle pool is closed before it. With [`Run::Preview`] the planned
/// statements are returned and nothing runs.
///
/// # Errors
/// [`AdminError`] when the connection is read-only, the database does not exist, the draft is
/// invalid, or no maintenance database can be reached. SQL errors come back in the result.
pub async fn alter_database(
    registry: &PoolRegistry,
    conn: &ConnectionConfig,
    database: &str,
    desired: &DatabaseDraft,
    run: Run,
) -> Result<AdminResult, AdminError> {
    conn.require_writable()?;
    let databases = {
        let mut connection = registry.session(conn, None).await?;
        list_databases(&mut connection, true).await?
    };
    let (current, others): (Vec<_>, Vec<_>) = databases
        .into_iter()
        .partition(|info| info.name == database);
    let Some(current) = current.first() else {
        return Err(AdminError::NotFound(format!(
            "Database \"{database}\" was not found, or it cannot be changed."
        )));
    };
    let taken: Vec<String> = others.into_iter().map(|info| info.name).collect();
    let problem = name_problem(&desired.name, &taken)
        .or_else(|| connection_limit_problem(desired.connection_limit));
    if let Some(problem) = problem {
        return Err(AdminError::Refused(problem.to_owned()));
    }

    // The connection points at its default database by name. Renaming it, or
    // closing it to new sessions, would leave the connection unable to reach
    // the server.
    let renames = desired.name != database;
    let closes = current.allow_connections && !desired.allow_connections;
    if database == conn.database && (renames || closes) {
        return Err(AdminError::Refused(DEFAULT_DATABASE_MESSAGE.to_owned()));
    }

    let statements = alter_database_sql(current, desired)?;
    if statements.is_empty() || run == Run::Preview {
        return Ok(AdminResult::success(&statements, 0));
    }
    // RENAME needs no sessions on the old name, so our own idle pool for it
    // must go first.
    if renames {
        registry.close_database_pool(&conn.id, database).await;
    }
    let mut connection = maintenance_connection(registry, conn, database).await?;
    Ok(run_statements(&mut connection, statements).await)
}

/// Creates a database from the maintenance database, with the options of the
/// draft.
///
/// The source of the copy must have no sessions, so our own idle pool of the source closes first,
/// whatever the source is: the pool of `template0` never exists, and a pool of `template1` would
/// block every new database. The first statement is the CREATE: SQLSTATE 55006 there means the
/// source has sessions, and its message names the source.
///
/// # Errors
/// [`AdminError`] when the connection is read-only, the draft is invalid, or no maintenance
/// database can be reached. SQL errors come back in the result.
pub async fn create_database(
    registry: &PoolRegistry,
    conn: &ConnectionConfig,
    draft: &DatabaseCreateDraft,
    run: Run,
) -> Result<AdminResult, AdminError> {
    conn.require_writable()?;
    let (version_num, taken_names) = {
        let mut connection = registry.session(conn, None).await?;
        let version_num = connection.server_version();
        let taken_names = connection
            .query("SELECT datname AS name FROM pg_database", &[])
            .await?
            .iter()
            .map(|row| row.get("name"))
            .collect::<Result<Vec<String>, PgError>>()?;
        (version_num, taken_names)
    };
    let problems = create_database_problems(draft, version_num, &taken_names);
    if !problems.is_empty() {
        return Err(AdminError::Refused(problems.join(" ")));
    }
    let statements = create_database_sql(draft, version_num)?;
    if run == Run::Preview {
        return Ok(AdminResult::success(&statements, 0));
    }

    // Without a TEMPLATE clause PostgreSQL copies template1, so that is the
    // database to keep free.
    let source = draft
        .template
        .clone()
        .unwrap_or_else(|| "template1".to_owned());
    registry.close_database_pool(&conn.id, &source).await;
    let mut connection = maintenance_connection(registry, conn, &source).await?;
    let mut result = run_statements(&mut connection, statements).await;
    if result.ran == 0 {
        result.explain(
            OTHER_SESSIONS_STATE,
            &format!(
                "Someone is connected to {source}, so it cannot be copied right now. Close those sessions and try again."
            ),
        );
    }
    Ok(result)
}

/// Drops a database from the maintenance database.
///
/// With `force`, PostgreSQL ends the sessions connected to it. SQLSTATE 55006 gets a message that
/// tells the user what to do.
///
/// # Errors
/// [`AdminError`] when the connection is read-only, the database is the connection's default
/// database, or no maintenance database can be reached. SQL errors come back in the result.
pub async fn drop_database(
    registry: &PoolRegistry,
    conn: &ConnectionConfig,
    database: &str,
    force: bool,
    run: Run,
) -> Result<AdminResult, AdminError> {
    conn.require_writable()?;
    if database == conn.database {
        return Err(AdminError::Refused(DEFAULT_DATABASE_MESSAGE.to_owned()));
    }
    let statements = vec![drop_database_sql(database, force)];
    if run == Run::Preview {
        return Ok(AdminResult::success(&statements, 0));
    }
    registry.close_database_pool(&conn.id, database).await;
    let mut connection = maintenance_connection(registry, conn, database).await?;
    let mut result = run_statements(&mut connection, statements).await;
    result.explain(OTHER_SESSIONS_STATE, OTHER_SESSIONS_MESSAGE);
    Ok(result)
}

/// The ALTER DATABASE statements that take `before` to `after`, only for what
/// changed.
///
/// Every statement uses the current name; RENAME comes last, so the statements
/// before it still work. The settings are only touched when the draft has
/// them. An invalid setting name is an error naming the setting.
pub(crate) fn alter_database_sql(
    before: &DatabaseInfo,
    after: &DatabaseDraft,
) -> Result<Vec<String>, AdminError> {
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
    if after.comment != before.comment {
        statements.push(comment_sql(
            &format!("DATABASE {from}"),
            after.comment.as_deref(),
        ));
    }
    if let Some(settings) = &after.settings {
        statements.extend(settings_sql(
            &format!("ALTER DATABASE {from}"),
            &before.settings,
            settings,
        )?);
    }
    if after.name != before.name {
        statements.push(format!(
            "ALTER DATABASE {from} RENAME TO {}",
            quote_ident(&after.name)
        ));
    }
    Ok(statements)
}

/// DROP DATABASE. `name` is the exact current name.
/// `WITH (FORCE)` also ends the sessions connected to it.
pub(crate) fn drop_database_sql(name: &str, force: bool) -> String {
    if force {
        format!("DROP DATABASE {} WITH (FORCE)", quote_ident(name))
    } else {
        format!("DROP DATABASE {}", quote_ident(name))
    }
}

/// Every problem with a new database draft, in plain English, one sentence each, in the order the
/// checks run: name, settings, limits, OID, the options that the server version cannot take, the
/// options that need `template0`, and the fit of the locale options with their provider. An empty
/// list means the draft can be created. `taken` lists the existing databases.
pub(crate) fn create_database_problems(
    draft: &DatabaseCreateDraft,
    version_num: u32,
    taken: &[String],
) -> Vec<String> {
    let mut problems = Vec::new();
    problems.extend(name_problem(&draft.name, taken).map(str::to_owned));
    problems.extend(settings_problems(&draft.settings));
    problems.extend(connection_limit_problem(draft.connection_limit).map(str::to_owned));
    if let Some(oid) = draft.oid
        && !(1..=MAX_OID).contains(&oid)
    {
        problems.push(format!("OID must be a whole number from 1 to {MAX_OID}."));
    }

    // Options that this server version cannot take.
    if version_num < VERSION_15 {
        if draft.strategy.is_some() {
            problems.push("A copy strategy needs PostgreSQL 15 or newer.".to_owned());
        }
        if draft.oid.is_some() {
            problems.push("An OID needs PostgreSQL 15 or newer.".to_owned());
        }
        if draft.collation_version.is_some() {
            problems.push("A collation version needs PostgreSQL 15 or newer.".to_owned());
        }
        if draft.locale_provider == Some(LocaleProvider::Icu) {
            problems.push("A locale provider needs PostgreSQL 15 or newer.".to_owned());
        }
    }
    if version_num < VERSION_16 && draft.icu_rules.is_some() {
        problems.push("ICU rules need PostgreSQL 16 or newer.".to_owned());
    }
    if version_num < VERSION_17 && draft.locale_provider == Some(LocaleProvider::Builtin) {
        problems.push("The builtin provider needs PostgreSQL 17 or newer.".to_owned());
    }
    if version_num < VERSION_18 && draft.builtin_locale.as_deref() == Some("PG_UNICODE_FAST") {
        problems.push("PG_UNICODE_FAST needs PostgreSQL 18 or newer.".to_owned());
    }

    // Options that need a database copied from template0.
    if draft.template.as_deref() != Some("template0") {
        if draft.encoding.is_some() {
            problems.push(
                "An encoding can only be chosen for a database that starts from template0."
                    .to_owned(),
            );
        }
        if draft.locale_provider.is_some()
            || draft.locale.is_some()
            || draft.lc_collate.is_some()
            || draft.lc_ctype.is_some()
            || draft.icu_locale.is_some()
            || draft.icu_rules.is_some()
            || draft.builtin_locale.is_some()
        {
            problems.push(
                "A locale setting can only be chosen for a database that starts from template0."
                    .to_owned(),
            );
        }
        if draft.collation_version.is_some() {
            problems.push(
                "A collation version can only be chosen for a database that starts from template0."
                    .to_owned(),
            );
        }
    }

    // Locale options that do not fit the chosen provider. `LOCALE`, `LC_COLLATE` and `LC_CTYPE` fit
    // every provider, and PostgreSQL also takes `LOCALE` for the locale of the provider itself.
    let provider = draft.locale_provider;
    if provider == Some(LocaleProvider::Icu) && draft.icu_locale.is_none() && draft.locale.is_none()
    {
        problems.push("The ICU provider needs an ICU locale.".to_owned());
    }
    if provider == Some(LocaleProvider::Builtin)
        && draft.builtin_locale.is_none()
        && draft.locale.is_none()
    {
        problems.push("The builtin provider needs a builtin locale.".to_owned());
    }
    if provider != Some(LocaleProvider::Icu) {
        if draft.icu_locale.is_some() {
            problems.push("An ICU locale needs the ICU provider.".to_owned());
        }
        if draft.icu_rules.is_some() {
            problems.push("ICU rules need the ICU provider.".to_owned());
        }
    }
    if provider != Some(LocaleProvider::Builtin) && draft.builtin_locale.is_some() {
        problems.push("A builtin locale needs the builtin provider.".to_owned());
    }
    problems
}

/// CREATE DATABASE with its WITH options, then COMMENT ON DATABASE and one
/// ALTER DATABASE ... SET per setting. [`create_database_problems`] has checked the draft.
///
/// # Errors
/// [`AdminError::Refused`] for a setting that cannot be used.
pub(crate) fn create_database_sql(
    draft: &DatabaseCreateDraft,
    version_num: u32,
) -> Result<Vec<String>, AdminError> {
    let target = quote_ident(&draft.name);
    let mut clauses: Vec<String> = Vec::new();
    if let Some(owner) = &draft.owner {
        clauses.push(format!("OWNER = {}", quote_ident(owner)));
    }
    if let Some(template) = &draft.template {
        clauses.push(format!("TEMPLATE = {}", quote_ident(template)));
    }
    if let Some(encoding) = &draft.encoding {
        clauses.push(format!("ENCODING = {}", quote_literal(encoding)));
    }
    if let Some(strategy) = draft.strategy {
        clauses.push(format!("STRATEGY = {}", strategy.as_str()));
    }
    if let Some(locale) = &draft.locale {
        clauses.push(format!("LOCALE = {}", quote_literal(locale)));
    }
    if let Some(collate) = &draft.lc_collate {
        clauses.push(format!("LC_COLLATE = {}", quote_literal(collate)));
    }
    if let Some(ctype) = &draft.lc_ctype {
        clauses.push(format!("LC_CTYPE = {}", quote_literal(ctype)));
    }
    if let Some(icu_locale) = &draft.icu_locale {
        clauses.push(format!("ICU_LOCALE = {}", quote_literal(icu_locale)));
    }
    if let Some(icu_rules) = &draft.icu_rules {
        clauses.push(format!("ICU_RULES = {}", quote_literal(icu_rules)));
    }
    if let Some(builtin_locale) = &draft.builtin_locale {
        clauses.push(format!(
            "BUILTIN_LOCALE = {}",
            quote_literal(builtin_locale)
        ));
    }
    // Before PostgreSQL 15 libc is the only provider, and the clause does not exist there.
    if let Some(provider) = draft.locale_provider
        && version_num >= VERSION_15
    {
        clauses.push(format!("LOCALE_PROVIDER = {}", provider.as_str()));
    }
    if let Some(version) = &draft.collation_version {
        clauses.push(format!("COLLATION_VERSION = {}", quote_literal(version)));
    }
    if let Some(tablespace) = &draft.tablespace {
        clauses.push(format!("TABLESPACE = {}", quote_ident(tablespace)));
    }
    if !draft.allow_connections {
        clauses.push("ALLOW_CONNECTIONS = false".to_owned());
    }
    if let Some(limit) = draft.connection_limit {
        clauses.push(format!("CONNECTION LIMIT = {limit}"));
    }
    if draft.is_template {
        clauses.push("IS_TEMPLATE = true".to_owned());
    }
    if let Some(oid) = draft.oid {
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
    if let Some(comment) = &draft.comment {
        statements.push(comment_sql(&format!("DATABASE {target}"), Some(comment)));
    }
    statements.extend(settings_sql(
        &format!("ALTER DATABASE {target}"),
        &[],
        &draft.settings,
    )?);
    Ok(statements)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::pg_error::PgErrorInfo;

    fn setting(name: &str, value: &str) -> DatabaseSetting {
        DatabaseSetting {
            name: name.to_owned(),
            value: value.to_owned(),
        }
    }

    fn fields() -> DatabaseInfo {
        DatabaseInfo {
            name: "shop".to_owned(),
            size: None,
            owner: "app".to_owned(),
            is_current: false,
            encoding: "UTF8".to_owned(),
            collate: "C".to_owned(),
            ctype: "C".to_owned(),
            tablespace: "pg_default".to_owned(),
            connection_limit: None,
            allow_connections: true,
            is_template: false,
            comment: None,
            sessions: 0,
            can_manage: true,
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
    fn maintenance_candidates_try_default_then_postgres_then_template1() {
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
                &DatabaseInfo {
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
                &DatabaseInfo {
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
    fn alter_comments_are_kept_as_given_and_quoted() {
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
                &DatabaseInfo {
                    comment: Some("old".to_owned()),
                    ..shop.clone()
                },
                &DatabaseDraft {
                    comment: Some("  ".to_owned()),
                    ..draft()
                }
            )
            .unwrap(),
            ["COMMENT ON DATABASE \"shop\" IS '  '"]
        );
        assert_eq!(
            alter_database_sql(
                &DatabaseInfo {
                    comment: Some("same".to_owned()),
                    ..shop.clone()
                },
                &DatabaseDraft {
                    comment: Some("same".to_owned()),
                    ..draft()
                }
            )
            .unwrap(),
            Vec::<String>::new()
        );
        // A space is a comment of its own: it is not the same as the comment "same".
        assert_eq!(
            alter_database_sql(
                &DatabaseInfo {
                    comment: Some("same".to_owned()),
                    ..shop.clone()
                },
                &DatabaseDraft {
                    comment: Some("same ".to_owned()),
                    ..draft()
                }
            )
            .unwrap(),
            ["COMMENT ON DATABASE \"shop\" IS 'same '"]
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
        let before = DatabaseInfo {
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

        let untouched = DatabaseInfo {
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
    fn alter_rename_comes_last_and_keeps_the_new_name_as_given() {
        let odd = DatabaseInfo {
            name: "My \"Shop\"".to_owned(),
            settings: vec![setting("work_mem", "4MB")],
            ..fields()
        };
        let output = alter_database_sql(
            &odd,
            &DatabaseDraft {
                name: "Sales 2026 ".to_owned(),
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
                "ALTER DATABASE \"My \"\"Shop\"\"\" RENAME TO \"Sales 2026 \"",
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
            "Setting \"bad name\": Use letters, digits, underscores and dots, starting with a letter or underscore."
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
                    name: "My \"Shop\"".to_owned(),
                    ..create_draft()
                },
                VERSION_17
            )
            .unwrap(),
            ["CREATE DATABASE \"My \"\"Shop\"\"\""]
        );
        // A space is a name or a comment of its own.
        assert_eq!(
            create_database_sql(
                &DatabaseCreateDraft {
                    owner: Some("  ".to_owned()),
                    comment: Some(" ".to_owned()),
                    ..create_draft()
                },
                VERSION_17
            )
            .unwrap(),
            [
                "CREATE DATABASE \"analytics\" WITH OWNER = \"  \"",
                "COMMENT ON DATABASE \"analytics\" IS ' '",
            ]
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
    fn create_version_gates_refuse_options_a_server_cannot_take() {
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
            create_database_problems(&newer, 140_008, &[]),
            [
                "A copy strategy needs PostgreSQL 15 or newer.",
                "An OID needs PostgreSQL 15 or newer.",
                "A locale provider needs PostgreSQL 15 or newer.",
                "ICU rules need PostgreSQL 16 or newer.",
            ]
        );
        let builtin = DatabaseCreateDraft {
            template: Some("template0".to_owned()),
            locale_provider: Some(LocaleProvider::Builtin),
            builtin_locale: Some("C".to_owned()),
            ..create_draft()
        };
        assert_eq!(
            create_database_problems(&builtin, VERSION_16, &[]),
            ["The builtin provider needs PostgreSQL 17 or newer."]
        );
        assert_eq!(
            create_database_sql(&builtin, VERSION_17).unwrap(),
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
            create_database_problems(&copy, VERSION_17, &[]),
            [
                "An encoding can only be chosen for a database that starts from template0.",
                "A locale setting can only be chosen for a database that starts from template0.",
                "A collation version can only be chosen for a database that starts from template0.",
            ]
        );
        // A copy from another database keeps no option of its own: the draft without them builds.
        assert_eq!(
            create_database_sql(
                &DatabaseCreateDraft {
                    template: Some("shop".to_owned()),
                    ..create_draft()
                },
                VERSION_17
            )
            .unwrap(),
            [with_options("TEMPLATE = \"shop\"")]
        );
        assert_eq!(
            create_database_problems(
                &DatabaseCreateDraft {
                    locale_provider: Some(LocaleProvider::Icu),
                    ..create_draft()
                },
                VERSION_17,
                &[]
            ),
            [
                "A locale setting can only be chosen for a database that starts from template0.",
                "The ICU provider needs an ICU locale.",
            ]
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
            create_database_problems(&icu, VERSION_15, &[]),
            ["ICU rules need PostgreSQL 16 or newer."]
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
                settings: vec![setting("work_mem", "64MB"), setting("app.tenant", "it's")],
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
    fn create_problems_use_the_wire_messages() {
        let options = ["shop".to_owned()];
        assert_eq!(
            create_database_problems(
                &DatabaseCreateDraft {
                    name: "shop".to_owned(),
                    ..create_draft()
                },
                VERSION_17,
                &options
            ),
            ["The name is already used."]
        );
        assert_eq!(
            create_database_problems(
                &DatabaseCreateDraft {
                    name: String::new(),
                    ..create_draft()
                },
                VERSION_17,
                &[]
            ),
            ["The name is required."]
        );
        assert!(create_database_problems(&create_draft(), VERSION_17, &options).is_empty());
        assert_eq!(
            create_database_problems(
                &DatabaseCreateDraft {
                    connection_limit: Some(-1),
                    ..create_draft()
                },
                VERSION_17,
                &[]
            ),
            ["Connection limit must be a whole number, 0 or more. Leave it empty for no limit."]
        );
        assert_eq!(
            create_database_problems(
                &DatabaseCreateDraft {
                    oid: Some(0),
                    ..create_draft()
                },
                VERSION_17,
                &[]
            ),
            ["OID must be a whole number from 1 to 4294967295."]
        );
        // Every problem is listed, in the order the checks run.
        assert_eq!(
            create_database_problems(
                &DatabaseCreateDraft {
                    name: String::new(),
                    oid: Some(0),
                    ..create_draft()
                },
                VERSION_17,
                &[]
            ),
            [
                "The name is required.",
                "OID must be a whole number from 1 to 4294967295.",
            ]
        );
    }

    #[test]
    fn create_refuses_options_that_need_a_provider_or_template0() {
        // An ICU locale without the ICU provider is refused, not left out of the statement.
        let loose_icu = DatabaseCreateDraft {
            template: Some("template0".to_owned()),
            icu_locale: Some("und".to_owned()),
            ..create_draft()
        };
        assert_eq!(
            create_database_problems(&loose_icu, VERSION_17, &[]),
            ["An ICU locale needs the ICU provider."]
        );
        assert_eq!(
            create_database_problems(
                &DatabaseCreateDraft {
                    template: Some("template0".to_owned()),
                    locale_provider: Some(LocaleProvider::Icu),
                    icu_locale: Some("und".to_owned()),
                    builtin_locale: Some("C".to_owned()),
                    ..create_draft()
                },
                VERSION_17,
                &[]
            ),
            ["A builtin locale needs the builtin provider."]
        );
    }

    #[test]
    fn create_takes_the_operating_system_locale_with_every_provider() {
        let builtin = DatabaseCreateDraft {
            template: Some("template0".to_owned()),
            locale_provider: Some(LocaleProvider::Builtin),
            builtin_locale: Some("C.UTF-8".to_owned()),
            lc_collate: Some("C".to_owned()),
            ..create_draft()
        };
        assert!(create_database_problems(&builtin, VERSION_17, &[]).is_empty());
        assert_eq!(
            create_database_sql(&builtin, VERSION_17).unwrap(),
            [with_options(
                "TEMPLATE = \"template0\" LC_COLLATE = 'C' BUILTIN_LOCALE = 'C.UTF-8' LOCALE_PROVIDER = builtin"
            )]
        );
        let icu = DatabaseCreateDraft {
            locale_provider: Some(LocaleProvider::Icu),
            builtin_locale: None,
            locale: Some("en".to_owned()),
            ..builtin
        };
        assert!(create_database_problems(&icu, VERSION_16, &[]).is_empty());
    }

    #[test]
    fn create_provider_locale_problems_match_the_builder() {
        let icu = DatabaseCreateDraft {
            template: Some("template0".to_owned()),
            locale_provider: Some(LocaleProvider::Icu),
            ..create_draft()
        };
        assert_eq!(
            create_database_problems(&icu, VERSION_17, &[]),
            ["The ICU provider needs an ICU locale."]
        );
        let builtin = DatabaseCreateDraft {
            template: Some("template0".to_owned()),
            locale_provider: Some(LocaleProvider::Builtin),
            ..create_draft()
        };
        assert_eq!(
            create_database_problems(&builtin, VERSION_17, &[]),
            ["The builtin provider needs a builtin locale."]
        );
        let fast = DatabaseCreateDraft {
            template: Some("template0".to_owned()),
            locale_provider: Some(LocaleProvider::Builtin),
            builtin_locale: Some("PG_UNICODE_FAST".to_owned()),
            ..create_draft()
        };
        assert_eq!(
            create_database_problems(&fast, VERSION_17, &[]),
            ["PG_UNICODE_FAST needs PostgreSQL 18 or newer."]
        );
        assert!(create_database_problems(&fast, VERSION_18, &[]).is_empty());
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
    fn result_serializes_with_camel_case_field_names() {
        let result = AdminResult {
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
