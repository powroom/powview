//! Integration tests for database administration: ALTER, CREATE and DROP.
//!
//! They need a PostgreSQL superuser. Set `POWVIEW_TEST_DATABASE_URL` (the
//! fixture from the task brief listens on `127.0.0.1:55443`):
//!
//! ```text
//! docker run -d --name p3a-pg -p 127.0.0.1:55443:5432 \
//!   -e POSTGRES_USER=demo -e POSTGRES_PASSWORD=demo -e POSTGRES_DB=shop postgres:17-alpine
//! POWVIEW_TEST_DATABASE_URL=postgres://demo:demo@127.0.0.1:55443/shop \
//!   cargo test -p powview-core --test phase3_db_admin
//! ```
//!
//! Without the variable every test returns early. Object names carry the
//! process id and a counter, and every created database and schema is dropped.

mod common;

use std::str::FromStr;
use std::sync::Once;
use std::sync::atomic::{AtomicU64, Ordering};

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{AssertSqlSafe, PgPool, Row};
use url::Url;

use powview_core::db_admin::{
    DatabaseAdminResult, DatabaseCreateDraft, DatabaseDraft, alter_database, create_database,
    drop_database, run_statements, run_transaction,
};
use powview_core::introspect::DatabaseSetting;
use powview_core::literal::quote_ident;
use powview_core::pool::PoolRegistry;
use powview_core::types::{AiAccess, ConnectionColor, ConnectionConfig, SslMode};

const PASSWORD_ENV: &str = "P3A_TEST_PG_PASSWORD";

static NEXT_NAME: AtomicU64 = AtomicU64::new(0);
static PASSWORD: Once = Once::new();

fn name(tag: &str) -> String {
    let index = NEXT_NAME.fetch_add(1, Ordering::SeqCst);
    format!("p3a_{tag}_{}_{index}", std::process::id())
}

fn setting(name: &str, value: &str) -> DatabaseSetting {
    DatabaseSetting {
        name: name.to_owned(),
        value: value.to_owned(),
    }
}

fn url() -> Option<Url> {
    let raw = std::env::var("POWVIEW_TEST_DATABASE_URL").ok()?;
    Some(Url::parse(&raw).expect("POWVIEW_TEST_DATABASE_URL is a URL"))
}

fn store_password(password: Option<&str>) {
    // SAFETY: the tests in this binary all use the same password and set it
    // once, before any registry resolves it.
    PASSWORD.call_once(|| unsafe {
        std::env::set_var(PASSWORD_ENV, password.unwrap_or(""));
    });
}

/// A saved connection for the test server. Its password comes from
/// [`PASSWORD_ENV`], so no encrypted secret is needed.
fn connection(url: &Url) -> ConnectionConfig {
    store_password(url.password());
    ConnectionConfig {
        id: "p3a-test".to_owned(),
        name: "Phase 3 A".to_owned(),
        color: ConnectionColor::Blue,
        host: url.host_str().expect("the URL has a host").to_owned(),
        port: url.port().unwrap_or(5432),
        database: url.path().trim_start_matches('/').to_owned(),
        user: url.username().to_owned(),
        password: None,
        password_env: Some(PASSWORD_ENV.to_owned()),
        ssl: SslMode::Disable,
        read_only: false,
        production: false,
        ai_access: AiAccess::Read,
        ssh: None,
        managed: None,
        created_at: String::new(),
        last_used_at: None,
    }
}

fn target_options(url: &Url, database: &str) -> PgConnectOptions {
    PgConnectOptions::from_str(url.as_str())
        .expect("the test URL is a PostgreSQL URL")
        .database(database)
}

async fn create_database_direct(pool: &PgPool, database: &str) {
    common::run(pool, &format!("CREATE DATABASE {}", quote_ident(database))).await;
}

async fn drop_database_direct(pool: &PgPool, database: &str) {
    let sql = format!(
        "DROP DATABASE IF EXISTS {} WITH (FORCE)",
        quote_ident(database)
    );
    let _ = sqlx::raw_sql(AssertSqlSafe(sql)).execute(pool).await;
}

async fn database_exists(pool: &PgPool, database: &str) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)")
        .bind(database)
        .fetch_one(pool)
        .await
        .expect("pg_database is readable")
}

struct DatabaseRow {
    connection_limit: Option<i32>,
    allow_connections: bool,
    comment: Option<String>,
}

async fn database_row(pool: &PgPool, database: &str) -> Option<DatabaseRow> {
    sqlx::query(
        r#"SELECT CASE WHEN datconnlimit = -1 THEN NULL ELSE datconnlimit END AS connection_limit,
                  datallowconn AS allow_connections,
                  shobj_description(oid, 'pg_database') AS comment
             FROM pg_database
            WHERE datname = $1"#,
    )
    .bind(database)
    .fetch_optional(pool)
    .await
    .expect("pg_database is readable")
    .map(|row| DatabaseRow {
        connection_limit: row.get("connection_limit"),
        allow_connections: row.get("allow_connections"),
        comment: row.get("comment"),
    })
}

async fn database_settings(pool: &PgPool, database: &str) -> Vec<String> {
    sqlx::query_scalar(
        r#"SELECT s.setconfig
             FROM pg_db_role_setting s
             JOIN pg_database d ON d.oid = s.setdatabase
            WHERE d.datname = $1 AND s.setrole = 0"#,
    )
    .bind(database)
    .fetch_optional(pool)
    .await
    .expect("pg_db_role_setting is readable")
    .unwrap_or_default()
}

async fn relation_exists(pool: &PgPool, schema: &str, relation: &str) -> bool {
    sqlx::query_scalar(
        r#"SELECT EXISTS (
             SELECT 1
               FROM pg_class c
               JOIN pg_namespace n ON n.oid = c.relnamespace
              WHERE n.nspname = $1 AND c.relname = $2)"#,
    )
    .bind(schema)
    .bind(relation)
    .fetch_one(pool)
    .await
    .expect("pg_class is readable")
}

fn assert_ok(result: &DatabaseAdminResult) {
    assert!(result.ok, "{result:?}");
    assert_eq!(result.failed_statement, None);
    assert_eq!(result.error, None);
}

#[tokio::test]
async fn alter_database_renames_and_updates_only_what_changed() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let Some(url) = url() else {
        return;
    };
    let registry = PoolRegistry::new();
    let conn = connection(&url);
    let original = name("alter");
    let renamed = format!("{original}_renamed");
    create_database_direct(&pool, &original).await;

    // An idle pool of our own for the target: RENAME needs it closed first.
    let target_pool = registry
        .pool_for_connection(&conn, Some(&original))
        .await
        .expect("the target pool is built")
        .pool;
    sqlx::query("SELECT 1")
        .execute(&target_pool)
        .await
        .expect("the target pool has an idle session");

    let desired = DatabaseDraft {
        name: renamed.clone(),
        owner: "demo".to_owned(),
        comment: Some("A renamed shop".to_owned()),
        connection_limit: Some(7),
        allow_connections: true,
        settings: Some(vec![setting("work_mem", "64MB")]),
    };
    let result = alter_database(&pool, &registry, &conn, &original, &desired)
        .await
        .expect("alter starts");
    assert_ok(&result);
    assert_eq!(
        result.statements,
        [
            format!(
                "ALTER DATABASE {} CONNECTION LIMIT 7",
                quote_ident(&original)
            ),
            format!(
                "COMMENT ON DATABASE {} IS 'A renamed shop'",
                quote_ident(&original)
            ),
            format!(
                "ALTER DATABASE {} SET work_mem = '64MB'",
                quote_ident(&original)
            ),
            format!(
                "ALTER DATABASE {} RENAME TO {}",
                quote_ident(&original),
                quote_ident(&renamed)
            ),
        ]
    );
    assert_eq!(result.ran, 4);
    assert!(!database_exists(&pool, &original).await);
    let row = database_row(&pool, &renamed)
        .await
        .expect("the renamed database exists");
    assert_eq!(row.connection_limit, Some(7));
    assert!(row.allow_connections);
    assert_eq!(row.comment.as_deref(), Some("A renamed shop"));
    assert_eq!(database_settings(&pool, &renamed).await, ["work_mem=64MB"]);

    // The same wanted state changes nothing.
    let unchanged = alter_database(&pool, &registry, &conn, &renamed, &desired)
        .await
        .expect("alter starts");
    assert_ok(&unchanged);
    assert!(unchanged.statements.is_empty(), "{unchanged:?}");
    assert_eq!(unchanged.ran, 0);

    // An unknown database is refused before any maintenance work.
    let missing = alter_database(&pool, &registry, &conn, "p3a_missing_database", &desired)
        .await
        .expect_err("the database does not exist");
    assert_eq!(
        missing.to_string(),
        "Database \"p3a_missing_database\" was not found, or it cannot be changed."
    );

    registry.close_database_pool(&conn.id, &renamed).await;
    drop_database_direct(&pool, &renamed).await;
    assert!(!database_exists(&pool, &renamed).await);
}

#[tokio::test]
async fn alter_database_refuses_the_default_database_and_read_only_connections() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let Some(url) = url() else {
        return;
    };
    let registry = PoolRegistry::new();
    let conn = connection(&url);
    let default = conn.database.clone();
    let renamed = format!("{default}_p3a_rename");
    let desired = DatabaseDraft {
        name: renamed,
        owner: "demo".to_owned(),
        comment: None,
        connection_limit: None,
        allow_connections: true,
        settings: None,
    };
    let refusal = alter_database(&pool, &registry, &conn, &default, &desired)
        .await
        .expect_err("renaming the default database is refused");
    assert_eq!(
        refusal.to_string(),
        "This is the connection's default database. Change the connection's database first."
    );

    let closes = DatabaseDraft {
        name: default.clone(),
        owner: "demo".to_owned(),
        comment: None,
        connection_limit: None,
        allow_connections: false,
        settings: None,
    };
    let refusal = alter_database(&pool, &registry, &conn, &default, &closes)
        .await
        .expect_err("closing the default database is refused");
    assert_eq!(
        refusal.to_string(),
        "This is the connection's default database. Change the connection's database first."
    );

    let read_only = ConnectionConfig {
        read_only: true,
        ..connection(&url)
    };
    let refusal = alter_database(&pool, &registry, &read_only, &default, &desired)
        .await
        .expect_err("a read-only connection is refused");
    assert_eq!(refusal.to_string(), "This connection is read-only.");

    let refusal = drop_database(&registry, &read_only, "p3a_never_dropped", false)
        .await
        .expect_err("a read-only connection is refused");
    assert_eq!(refusal.to_string(), "This connection is read-only.");
}

#[tokio::test]
async fn alter_database_uses_another_maintenance_database_when_the_target_is_the_default() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let Some(url) = url() else {
        return;
    };
    let target = name("maint");
    create_database_direct(&pool, &target).await;

    let registry = PoolRegistry::new();
    let conn = ConnectionConfig {
        database: target.clone(),
        ..connection(&url)
    };
    let target_pool = registry
        .pool_for_connection(&conn, None)
        .await
        .expect("the target pool is built")
        .pool;
    sqlx::query("SELECT 1")
        .execute(&target_pool)
        .await
        .expect("the target database is reachable");

    let desired = DatabaseDraft {
        name: target.clone(),
        owner: "demo".to_owned(),
        comment: None,
        connection_limit: None,
        allow_connections: true,
        settings: Some(vec![setting("work_mem", "16MB")]),
    };
    let result = alter_database(&target_pool, &registry, &conn, &target, &desired)
        .await
        .expect("alter starts");
    assert_ok(&result);
    assert_eq!(
        result.statements,
        [format!(
            "ALTER DATABASE {} SET work_mem = '16MB'",
            quote_ident(&target)
        )]
    );
    assert_eq!(result.ran, 1);
    assert_eq!(database_settings(&pool, &target).await, ["work_mem=16MB"]);

    registry.close_database_pool(&conn.id, &target).await;
    drop_database_direct(&pool, &target).await;
}

#[tokio::test]
async fn create_database_builds_the_options_and_rejects_invalid_drafts() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let Some(url) = url() else {
        return;
    };
    let registry = PoolRegistry::new();
    let conn = connection(&url);
    let created = name("create");
    let draft = DatabaseCreateDraft {
        name: created.clone(),
        owner: Some("demo".to_owned()),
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
        connection_limit: Some(3),
        is_template: false,
        oid: None,
        comment: Some("Created by the Phase 3 A test".to_owned()),
        settings: vec![
            setting("work_mem", "32MB"),
            setting("search_path", "public"),
        ],
    };
    let result = create_database(&pool, &registry, &conn, &draft)
        .await
        .expect("create starts");
    assert_ok(&result);
    assert_eq!(
        result.statements,
        [
            format!(
                "CREATE DATABASE {} WITH OWNER = \"demo\" CONNECTION LIMIT = 3",
                quote_ident(&created)
            ),
            format!(
                "COMMENT ON DATABASE {} IS 'Created by the Phase 3 A test'",
                quote_ident(&created)
            ),
            format!(
                "ALTER DATABASE {} SET work_mem = '32MB'",
                quote_ident(&created)
            ),
            format!(
                "ALTER DATABASE {} SET search_path = 'public'",
                quote_ident(&created)
            ),
        ]
    );
    assert!(database_exists(&pool, &created).await);
    let row = database_row(&pool, &created)
        .await
        .expect("the created database exists");
    assert_eq!(row.connection_limit, Some(3));
    assert!(row.allow_connections);
    assert_eq!(
        row.comment.as_deref(),
        Some("Created by the Phase 3 A test")
    );
    let settings = database_settings(&pool, &created).await;
    assert!(
        settings.contains(&"work_mem=32MB".to_owned()),
        "{settings:?}"
    );
    assert!(
        settings.contains(&"search_path=public".to_owned()),
        "{settings:?}"
    );

    // The name check uses the server's database list.
    let duplicate = create_database(&pool, &registry, &conn, &draft)
        .await
        .expect_err("the name is already used");
    assert_eq!(duplicate.to_string(), "Already used");

    let blank = DatabaseCreateDraft {
        name: "   ".to_owned(),
        ..draft.clone()
    };
    let refusal = create_database(&pool, &registry, &conn, &blank)
        .await
        .expect_err("the name is required");
    assert_eq!(refusal.to_string(), "Required");

    let negative_limit = DatabaseCreateDraft {
        name: name("limit"),
        connection_limit: Some(-1),
        ..draft.clone()
    };
    let refusal = create_database(&pool, &registry, &conn, &negative_limit)
        .await
        .expect_err("the limit is invalid");
    assert_eq!(
        refusal.to_string(),
        "Connection limit must be a whole number, 0 or more. Leave it empty for no limit."
    );

    let invalid_setting = DatabaseCreateDraft {
        name: name("setting"),
        settings: vec![setting("bad name", "x")],
        ..draft.clone()
    };
    let refusal = create_database(&pool, &registry, &conn, &invalid_setting)
        .await
        .expect_err("the setting name is invalid");
    assert_eq!(
        refusal.to_string(),
        "Setting \"bad name\": Use letters, digits, underscores and dots, starting with a letter or underscore"
    );

    let read_only = ConnectionConfig {
        read_only: true,
        ..connection(&url)
    };
    let refusal = create_database(&pool, &registry, &read_only, &draft)
        .await
        .expect_err("a read-only connection is refused");
    assert_eq!(refusal.to_string(), "This connection is read-only.");

    registry.close_database_pool(&conn.id, &created).await;
    drop_database_direct(&pool, &created).await;
}

#[tokio::test]
async fn create_database_explains_that_a_copied_source_has_sessions() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let Some(url) = url() else {
        return;
    };
    let registry = PoolRegistry::new();
    let conn = connection(&url);
    let source = name("source");
    let copy = name("copy");
    create_database_direct(&pool, &source).await;

    let source_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(target_options(&url, &source))
        .await
        .expect("the source database connects");
    sqlx::query("SELECT 1")
        .execute(&source_pool)
        .await
        .expect("the source session stays open");

    let draft = DatabaseCreateDraft {
        name: copy.clone(),
        owner: None,
        template: Some(source.clone()),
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
    };
    let result = create_database(&pool, &registry, &conn, &draft)
        .await
        .expect("create returns the SQL error");
    assert!(!result.ok, "{result:?}");
    assert_eq!(result.ran, 0);
    assert_eq!(result.failed_statement, Some(result.statements[0].clone()));
    let error = result.error.as_ref().expect("the create failed");
    assert_eq!(error.code.as_deref(), Some("55006"));
    assert_eq!(
        error.message,
        format!(
            "Someone is connected to {source}, so it cannot be copied right now. Close those sessions and try again."
        )
    );
    assert!(!database_exists(&pool, &copy).await);

    source_pool.close().await;
    let result = create_database(&pool, &registry, &conn, &draft)
        .await
        .expect("the copy starts");
    assert_ok(&result);
    assert!(database_exists(&pool, &copy).await);
    registry.close_database_pool(&conn.id, &copy).await;
    drop_database_direct(&pool, &copy).await;
    drop_database_direct(&pool, &source).await;
}

#[tokio::test]
async fn drop_database_reports_sessions_and_force_ends_them() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let Some(url) = url() else {
        return;
    };
    let registry = PoolRegistry::new();
    let conn = connection(&url);
    let target = name("drop");
    create_database_direct(&pool, &target).await;

    let session = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(target_options(&url, &target))
        .await
        .expect("the target database connects");
    sqlx::query("SELECT 1")
        .execute(&session)
        .await
        .expect("the target session stays open");

    let result = drop_database(&registry, &conn, &target, false)
        .await
        .expect("drop returns the SQL error");
    assert!(!result.ok, "{result:?}");
    assert_eq!(
        result.statements,
        [format!("DROP DATABASE {}", quote_ident(&target))]
    );
    assert_eq!(result.ran, 0);
    assert_eq!(result.failed_statement, Some(result.statements[0].clone()));
    let error = result.error.as_ref().expect("the drop failed");
    assert_eq!(error.code.as_deref(), Some("55006"));
    assert_eq!(
        error.message,
        "Other sessions are connected to this database. Turn on \"Disconnect active sessions\" or close them first."
    );
    assert!(database_exists(&pool, &target).await);

    let result = drop_database(&registry, &conn, &target, true)
        .await
        .expect("the forced drop starts");
    assert_ok(&result);
    assert_eq!(result.ran, 1);
    assert!(!database_exists(&pool, &target).await);
    session.close().await;

    // A missing database is a SQL error in the result, not a refusal.
    let result = drop_database(&registry, &conn, "p3a_missing_database", false)
        .await
        .expect("drop returns the SQL error");
    assert!(!result.ok);
    assert_eq!(result.ran, 0);
    assert_eq!(
        result
            .error
            .as_ref()
            .and_then(|error| error.code.as_deref()),
        Some("3D000")
    );
}

#[tokio::test]
async fn run_statements_stops_at_the_first_error_and_keeps_earlier_commits() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let schema = common::schema(&pool, "stmt").await;
    let table = format!("{}.{}", quote_ident(&schema), quote_ident("t"));
    let statements = vec![
        format!("CREATE TABLE {table} (id int)"),
        format!("INSERT INTO {table} VALUES (1)"),
        format!("INSERT INTO {table} VALUES ('not an integer')"),
        format!("INSERT INTO {table} VALUES (2)"),
    ];
    let result = run_statements(&pool, &statements)
        .await
        .expect("the statements start");
    assert!(!result.ok, "{result:?}");
    assert_eq!(result.ran, 2);
    assert_eq!(result.statements, statements);
    assert_eq!(result.failed_statement, Some(statements[2].clone()));
    assert_eq!(
        result
            .error
            .as_ref()
            .and_then(|error| error.code.as_deref()),
        Some("22P02")
    );
    let count = common::count(&pool, &schema, "t").await;
    assert_eq!(count, 1);

    let second = format!("{}.{}", quote_ident(&schema), quote_ident("t2"));
    let succeeding = vec![
        format!("CREATE TABLE {second} (id int)"),
        format!("INSERT INTO {second} VALUES (1)"),
    ];
    let result = run_statements(&pool, &succeeding)
        .await
        .expect("the statements start");
    assert_ok(&result);
    assert_eq!(result.ran, 2);
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn run_transaction_rolls_back_everything_or_commits_everything() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let schema = common::schema(&pool, "txn").await;
    let table = format!("{}.{}", quote_ident(&schema), quote_ident("t"));
    let failing = vec![
        format!("CREATE TABLE {table} (id int)"),
        format!("INSERT INTO {table} VALUES (1)"),
        format!("INSERT INTO {table} VALUES ('not an integer')"),
    ];
    let result = run_transaction(&pool, &failing)
        .await
        .expect("the transaction starts");
    assert!(!result.ok, "{result:?}");
    assert_eq!(result.ran, 0);
    assert_eq!(result.failed_statement, Some(failing[2].clone()));
    assert_eq!(
        result
            .error
            .as_ref()
            .and_then(|error| error.code.as_deref()),
        Some("22P02")
    );
    assert!(!relation_exists(&pool, &schema, "t").await);

    let succeeding = vec![
        format!("CREATE TABLE {table} (id int)"),
        format!("INSERT INTO {table} VALUES (1)"),
        format!("INSERT INTO {table} VALUES (2)"),
    ];
    let result = run_transaction(&pool, &succeeding)
        .await
        .expect("the transaction starts");
    assert_ok(&result);
    assert_eq!(result.ran, 3);
    let count: i64 = sqlx::query_scalar(AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
        .fetch_one(&pool)
        .await
        .expect("the table exists");
    assert_eq!(count, 2);
    common::drop_schema(&pool, &schema).await;
}
