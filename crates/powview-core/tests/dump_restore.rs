//! Live dump/restore tests: `pg_dump` into a file, upload, restore, verify.
//!
//! They need PostgreSQL 14 to 19 and the client tools of version 17 or newer.
//! `pg_dump` refuses a server that is newer than itself (`aborting because of
//! server version mismatch`). Below 17 the round-trips take the path the
//! restore route takes for servers that predate `transaction_timeout` (the
//! line is dropped, custom files go through the `pg_restore`/psql script pair).
//!
//! ```text
//! docker run -d --name powview-test-dump-pg -p 127.0.0.1:55453:5432 \
//!   -e POSTGRES_USER=demo -e POSTGRES_PASSWORD=demo -e POSTGRES_DB=shop postgres:19-alpine
//! POWVIEW_TEST_DATABASE_URL=postgres://demo:demo@127.0.0.1:55453/shop \
//! POWVIEW_TEST_PG_BIN=/usr/lib/postgresql/19/bin \
//!   cargo test -p powview-core --test dump_restore
//! ```
//!
//! `POWVIEW_TEST_PG_BIN` names a directory with `pg_dump`, `psql` and
//! `pg_restore` 17 or newer. Without it the product variables and `PATH`
//! are used (`POWVIEW_PG_DUMP`, `POWVIEW_PG_BIN`). One user-space recipe:
//! download the pgdg `postgresql-client-19` .deb for the release and
//! extract it (`dpkg-deb -x` needs no root); `psql` also needs a libpq
//! of that version next to it. Without `POWVIEW_TEST_DATABASE_URL` every
//! test returns early.
//!
//! Object names carry the process id and a counter; every created database
//! and schema is dropped and every file removed, so a green run leaves
//! zero `powview_test_` databases, roles or files.

mod common;

use std::io::Write as _;
use std::path::PathBuf;

use tokio_util::sync::CancellationToken;
use url::Url;

use common::folder::Folder;
use common::text;
use powview_core::config::DataSettings;
use powview_core::config::PgToolPaths;
use powview_core::connections::pool::PoolRegistry;
use powview_core::connections::store::ConnectionStore;
use powview_core::connections::types::{
    AiAccess, ConnectionColor, ConnectionInput, SshInputUpdate, SslMode,
};
use powview_core::postgres::{Cell, ConnectOptions, Pool};
use powview_core::query::literal::quote_ident;
use powview_core::transfer::dump::{
    DatabaseExportRequest, ExportContent, build_dump_plan, export_filename, locate_pg_dump,
    run_dump,
};
use powview_core::transfer::format::BackupFormat;
use powview_core::transfer::log_tail::new_shared_tally;
use powview_core::transfer::pg_target::Target;
use powview_core::transfer::restore::{
    PgTool, RestoreParams, RestoreRunPlan, build_restore_plan, build_script_restore_plan,
    predates_transaction_timeout, require_tool, restore_format_mismatch, run_restore, tidy_log,
};
use powview_core::transfer::run::{Exit, tool_version};
use powview_core::transfer::upload::{UploadError, receive_upload};

/// Whether the test server predates the transaction timeout setting.
async fn server_predates_timeout() -> bool {
    let pool = common::pool().expect("the test database is configured");
    predates_transaction_timeout(&pool)
        .await
        .expect("the server version is read")
}

fn url() -> Option<Url> {
    let raw = std::env::var("POWVIEW_TEST_DATABASE_URL").ok()?;
    Some(Url::parse(&raw).expect("POWVIEW_TEST_DATABASE_URL is a URL"))
}

fn target(url: &Url, database: &str) -> Target {
    Target::open(ConnectOptions {
        host: url.host_str().expect("the URL has a host").to_owned(),
        port: url.port().unwrap_or(5432),
        tunnel: None,
        user: url.username().to_owned(),
        password: url.password().map(str::to_owned),
        database: database.to_owned(),
        ssl: SslMode::Disable,
        read_only: false,
    })
    .expect("a target")
}

struct Tools {
    pg_dump: PathBuf,
    psql: PathBuf,
    pg_restore: PathBuf,
}

/// The client tools for the live tests, all major version 17 or newer: the tests cover
/// the `transaction_timeout` line that `pg_dump` writes since 17.
async fn tools() -> Tools {
    let tools = if let Ok(dir) = std::env::var("POWVIEW_TEST_PG_BIN") {
        let join = |name: &str| {
            let path = PathBuf::from(&dir).join(name);
            assert!(
                path.exists(),
                "POWVIEW_TEST_PG_BIN has no {name}: {}",
                path.display()
            );
            path
        };
        Tools {
            pg_dump: join("pg_dump"),
            psql: join("psql"),
            pg_restore: join("pg_restore"),
        }
    } else {
        let paths = PgToolPaths::from_values(
            std::env::var("POWVIEW_PG_DUMP").ok().as_deref(),
            std::env::var("POWVIEW_PG_BIN").ok().as_deref(),
        );
        Tools {
            pg_dump: locate_pg_dump(&paths).expect("pg_dump 17+ on PATH or POWVIEW_PG_DUMP"),
            psql: require_tool(PgTool::Psql, &paths).expect("psql 17+ installed"),
            pg_restore: require_tool(PgTool::PgRestore, &paths).expect("pg_restore 17+ installed"),
        }
    };
    for binary in [&tools.pg_dump, &tools.psql, &tools.pg_restore] {
        let version = tool_version(binary).await;
        let major = version
            .as_deref()
            .and_then(|version| version.split('.').next())
            .and_then(|major| major.parse::<u32>().ok());
        assert!(
            major.is_some_and(|major| major >= 17),
            "{} reports {version:?}; these tests need version 17 or newer. \
             Set POWVIEW_TEST_PG_BIN to a directory with pg_dump, psql and pg_restore 17+.",
            binary.display()
        );
    }
    tools
}

fn export_request(schema: &str, format: BackupFormat) -> DatabaseExportRequest {
    DatabaseExportRequest {
        connection: "powview-test".to_owned(),
        database: "shop".to_owned(),
        content: ExportContent::All,
        format,
        schemas: vec![schema.to_owned()],
        tables: Vec::new(),
    }
}

fn restore_params(database: &str, format: BackupFormat) -> RestoreParams {
    RestoreParams {
        connection: "powview-test".to_owned(),
        database: database.to_owned(),
        format,
        atomic: true,
        clean: false,
    }
}

async fn seed_orders(pool: &Pool, schema: &str) {
    let table = format!("{}.{}", quote_ident(schema), quote_ident("orders"));
    common::run(
        pool,
        &format!(
            "CREATE SCHEMA {schema}; CREATE TABLE {table} (id integer PRIMARY KEY, item text NOT NULL); \
             INSERT INTO {table} VALUES (1, 'apples'), (2, 'café'), (3, '😀');",
            schema = quote_ident(schema),
        ),
    )
    .await;
}

/// The rows of the test table, as text.
async fn fetch_orders(pool: &Pool, schema: &str) -> Vec<Vec<Cell>> {
    let sql = format!(
        "SELECT id, item FROM {}.{} ORDER BY id",
        quote_ident(schema),
        quote_ident("orders")
    );
    common::rows(pool, &sql).await
}

#[tokio::test]
async fn dump_plain_sql_roundtrip_into_a_fresh_database() {
    let Some(pool) = common::pool() else {
        return;
    };
    let Some(test_url) = url() else { return };
    let tools = tools().await;
    let folder = Folder::new("plain");
    let dir = folder.path().to_path_buf();
    let schema = common::unique_name("rr1");
    let database = common::database("db1")
        .await
        .expect("the test database is created");
    seed_orders(&pool, &schema).await;

    let request = export_request(&schema, BackupFormat::Sql);
    let plan =
        build_dump_plan(&tools.pg_dump, &target(&test_url, "shop"), &request).expect("a plan");
    assert!(plan.args.iter().any(|arg| arg == "--format=plain"));
    let file = dir.join("powview_test_plain.sql");
    let outcome = run_dump(
        &plan,
        &file,
        &new_shared_tally(),
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .expect("dumped");
    assert_eq!(outcome.exit.code(), Some(0), "log: {}", outcome.log);
    assert_ne!(outcome.exit, Exit::Stopped);
    assert!(outcome.bytes > 0);
    let dumped = std::fs::read_to_string(&file).expect("dump file");
    assert!(dumped.contains("CREATE TABLE"), "schema dumped");
    assert!(dumped.contains(&schema), "our schema dumped");
    assert!(
        dumped.contains("café") && dumped.contains("😀"),
        "rows dumped"
    );

    // The restore route drops the timeout line when the live target predates
    // PostgreSQL 17; the round-trip makes the same choice.
    let predates_timeout = server_predates_timeout().await;
    let upload = dir.join("powview_test_plain_upload.sql");
    let mut reader = tokio::fs::File::open(&file).await.expect("dump opens");
    let received = receive_upload(
        &mut reader,
        &upload,
        BackupFormat::Sql,
        predates_timeout,
        &CancellationToken::new(),
    )
    .await
    .expect("uploaded");
    assert_eq!(received, std::fs::metadata(&upload).expect("size").len());

    let params = restore_params(&database, BackupFormat::Sql);
    let restore = build_restore_plan(&tools.psql, &target(&test_url, &database), &params, &upload);
    let outcome = run_restore(
        &RestoreRunPlan::Single(restore),
        &new_shared_tally(),
        &CancellationToken::new(),
    )
    .await
    .expect("restored");
    assert_eq!(
        outcome.exit.code(),
        Some(0),
        "log: {}",
        tidy_log(&outcome.log, upload.to_str().expect("utf8"))
    );
    assert_ne!(outcome.exit, Exit::Stopped);

    let fresh = common::pool_for(&database).expect("the test database is configured");
    assert_eq!(
        fetch_orders(&fresh, &schema).await,
        vec![
            [text("1"), text("apples")],
            [text("2"), text("café")],
            [text("3"), text("😀")]
        ]
    );
    fresh.close().await;
    common::drop_database(&database).await;
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn dump_gzip_roundtrip_decompresses_on_upload() {
    let Some(pool) = common::pool() else {
        return;
    };
    let Some(test_url) = url() else { return };
    let tools = tools().await;
    let folder = Folder::new("gzip");
    let dir = folder.path().to_path_buf();
    let schema = common::unique_name("rr2");
    let database = common::database("db2")
        .await
        .expect("the test database is created");
    seed_orders(&pool, &schema).await;

    let request = export_request(&schema, BackupFormat::SqlGz);
    let plan =
        build_dump_plan(&tools.pg_dump, &target(&test_url, "shop"), &request).expect("a plan");
    let file = dir.join("powview_test_dump.sql.gz");
    let outcome = run_dump(
        &plan,
        &file,
        &new_shared_tally(),
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .expect("dumped");
    assert_eq!(outcome.exit.code(), Some(0), "log: {}", outcome.log);
    let compressed = std::fs::read(&file).expect("dump file");
    assert_eq!(&compressed[..2], &[0x1f, 0x8b], "gzip magic");

    let predates_timeout = server_predates_timeout().await;
    let upload = dir.join("powview_test_gzip_upload.sql");
    let mut reader = tokio::fs::File::open(&file).await.expect("dump opens");
    let received = receive_upload(
        &mut reader,
        &upload,
        BackupFormat::SqlGz,
        predates_timeout,
        &CancellationToken::new(),
    )
    .await
    .expect("uploaded");
    let plain = std::fs::read_to_string(&upload).expect("decompressed");
    assert_eq!(received, plain.len() as u64, "the size of the file");
    assert!(plain.contains("CREATE TABLE") && plain.contains(&schema));

    let params = restore_params(&database, BackupFormat::SqlGz);
    let restore = build_restore_plan(&tools.psql, &target(&test_url, &database), &params, &upload);
    let outcome = run_restore(
        &RestoreRunPlan::Single(restore),
        &new_shared_tally(),
        &CancellationToken::new(),
    )
    .await
    .expect("restored");
    assert_eq!(outcome.exit.code(), Some(0), "log: {}", outcome.log);

    let fresh = common::pool_for(&database).expect("the test database is configured");
    assert_eq!(fetch_orders(&fresh, &schema).await.len(), 3);
    fresh.close().await;
    common::drop_database(&database).await;
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn dump_custom_roundtrip_through_pg_restore() {
    let Some(pool) = common::pool() else {
        return;
    };
    let Some(test_url) = url() else { return };
    let tools = tools().await;
    let folder = Folder::new("custom");
    let dir = folder.path().to_path_buf();
    let schema = common::unique_name("rr3");
    let database = common::database("db3")
        .await
        .expect("the test database is created");
    seed_orders(&pool, &schema).await;

    let request = export_request(&schema, BackupFormat::Custom);
    let filename = export_filename("shop", BackupFormat::Custom, chrono::Local::now());
    assert!(filename.ends_with(".dump"), "{filename}");
    let plan =
        build_dump_plan(&tools.pg_dump, &target(&test_url, "shop"), &request).expect("a plan");
    let file = dir.join(filename);
    let outcome = run_dump(
        &plan,
        &file,
        &new_shared_tally(),
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .expect("dumped");
    assert_eq!(outcome.exit.code(), Some(0), "log: {}", outcome.log);
    let custom = std::fs::read(&file).expect("dump file");
    assert_eq!(&custom[..5], b"PGDMP", "custom magic");

    let upload = dir.join("powview_test_custom_upload.dump");
    let mut reader = tokio::fs::File::open(&file).await.expect("dump opens");
    receive_upload(
        &mut reader,
        &upload,
        BackupFormat::Custom,
        false,
        &CancellationToken::new(),
    )
    .await
    .expect("uploaded");

    // The route restores a custom file on a pre-17 server through the
    // pg_restore/psql script pair, whose header filter drops the
    // transaction_timeout line pg_restore emits; on 17 it runs pg_restore
    // directly. The round-trip makes the same choice.
    let predates_timeout = server_predates_timeout().await;
    let params = restore_params(&database, BackupFormat::Custom);
    let plan = if predates_timeout {
        RestoreRunPlan::Script(build_script_restore_plan(
            &tools.pg_restore,
            &tools.psql,
            &target(&test_url, &database),
            &params,
            &upload,
        ))
    } else {
        let restore = build_restore_plan(
            &tools.pg_restore,
            &target(&test_url, &database),
            &params,
            &upload,
        );
        assert_eq!(restore.args.last().map(String::as_str), upload.to_str());
        RestoreRunPlan::Single(restore)
    };
    let outcome = run_restore(&plan, &new_shared_tally(), &CancellationToken::new())
        .await
        .expect("restored");
    assert_eq!(outcome.exit.code(), Some(0), "log: {}", outcome.log);

    let fresh = common::pool_for(&database).expect("the test database is configured");
    assert_eq!(
        fetch_orders(&fresh, &schema).await,
        vec![
            [text("1"), text("apples")],
            [text("2"), text("café")],
            [text("3"), text("😀")]
        ]
    );
    fresh.close().await;
    common::drop_database(&database).await;
    common::drop_schema(&pool, &schema).await;
}

/// A custom dump cut short must fail to restore and commit nothing. The script pair
/// gives psql its end of input only after pg_restore has ended with status 0.
#[tokio::test]
async fn a_cut_custom_dump_commits_nothing_through_the_script() {
    let Some(pool) = common::pool() else {
        return;
    };
    let Some(test_url) = url() else { return };
    let tools = tools().await;
    let folder = Folder::new("cut");
    let dir = folder.path().to_path_buf();
    let schema = common::unique_name("cut");
    let database = common::database("cut")
        .await
        .expect("the test database is created");
    seed_orders(&pool, &schema).await;

    let request = export_request(&schema, BackupFormat::Custom);
    let plan =
        build_dump_plan(&tools.pg_dump, &target(&test_url, "shop"), &request).expect("a plan");
    let whole_file = dir.join("whole.dump");
    let outcome = run_dump(
        &plan,
        &whole_file,
        &new_shared_tally(),
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .expect("dumped");
    assert_eq!(outcome.exit.code(), Some(0), "log: {}", outcome.log);
    let whole = std::fs::read(&whole_file).expect("dump file");

    let fresh = common::pool_for(&database).expect("the test database is configured");
    let tables = format!(
        "SELECT count(*)::text FROM information_schema.tables WHERE table_schema = '{schema}'"
    );
    for percent in [50_usize, 60, 70, 80] {
        let cut_file = dir.join(format!("cut-{percent}.dump"));
        std::fs::write(&cut_file, &whole[..whole.len() / 100 * percent]).expect("cut file");
        let upload = dir.join(format!("upload-{percent}.dump"));
        let mut reader = tokio::fs::File::open(&cut_file)
            .await
            .expect("cut file opens");
        receive_upload(
            &mut reader,
            &upload,
            BackupFormat::Custom,
            false,
            &CancellationToken::new(),
        )
        .await
        .expect("uploaded");

        let plan = RestoreRunPlan::Script(build_script_restore_plan(
            &tools.pg_restore,
            &tools.psql,
            &target(&test_url, &database),
            &restore_params(&database, BackupFormat::Custom),
            &upload,
        ));
        let outcome = run_restore(&plan, &new_shared_tally(), &CancellationToken::new())
            .await
            .expect("ran");
        assert!(
            !outcome.exit.succeeded(),
            "{percent}%: a cut dump restored: {}",
            outcome.log
        );
        assert_eq!(
            common::rows(&fresh, &tables).await,
            vec![vec![text("0")]],
            "{percent}%: a part of the dump was committed"
        );
    }
    fresh.close().await;
    common::drop_database(&database).await;
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn restore_format_mismatch_is_refused_before_anything_runs() {
    let Some(pool) = common::pool() else {
        return;
    };
    let Some(test_url) = url() else { return };
    let tools = tools().await;
    let folder = Folder::new("mismatch");
    let dir = folder.path().to_path_buf();
    let schema = common::unique_name("rr4");
    seed_orders(&pool, &schema).await;

    let request = export_request(&schema, BackupFormat::Custom);
    let plan =
        build_dump_plan(&tools.pg_dump, &target(&test_url, "shop"), &request).expect("a plan");
    let file = dir.join("powview_test_real.dump");
    run_dump(
        &plan,
        &file,
        &new_shared_tally(),
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .expect("dumped");

    // A real custom dump received as SQL is refused with the exact message, and nothing is kept.
    let upload = dir.join("powview_test_wrong.sql");
    let mut reader = tokio::fs::File::open(&file).await.expect("dump opens");
    let error = receive_upload(
        &mut reader,
        &upload,
        BackupFormat::Sql,
        false,
        &CancellationToken::new(),
    )
    .await
    .expect_err("mismatch refused");
    assert_eq!(
        error.to_string(),
        "The file looks like pg_dump custom, not SQL."
    );
    assert!(matches!(error, UploadError::Refused(_)), "{error:?}");
    assert!(!upload.exists(), "a refused upload leaves no file");
    assert_eq!(
        restore_format_mismatch(b"PGDMP rest of file", BackupFormat::Sql).as_deref(),
        Some("The file looks like pg_dump custom, not SQL.")
    );

    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn timeout_line_filter_choice_survives_the_upload() {
    let Some(test_url) = url() else { return };
    let tools = tools().await;
    let folder = Folder::new("timeout");
    let dir = folder.path().to_path_buf();
    let schema = common::unique_name("rr5");
    let database = common::database("db5")
        .await
        .expect("the test database is created");
    let quoted = quote_ident(&schema);
    let sql = format!(
        "--\n-- PostgreSQL database dump\n--\n\nSET statement_timeout = 0;\nSET transaction_timeout = 0;\n\
         CREATE SCHEMA {quoted};\nCREATE TABLE {quoted}.t (id integer);\nINSERT INTO {quoted}.t VALUES (7);\n"
    );

    let dropped = dir.join("powview_test_dropped.sql");
    let mut reader: &[u8] = sql.as_bytes();
    receive_upload(
        &mut reader,
        &dropped,
        BackupFormat::Sql,
        true,
        &CancellationToken::new(),
    )
    .await
    .expect("uploaded");
    let filtered = std::fs::read_to_string(&dropped).expect("filtered");
    assert!(!filtered.contains("transaction_timeout"), "{filtered}");
    // The newline stays, so psql's line numbers still match the file.
    assert_eq!(filtered.split('\n').count(), sql.split('\n').count());

    let kept = dir.join("powview_test_kept.sql");
    let mut reader: &[u8] = sql.as_bytes();
    receive_upload(
        &mut reader,
        &kept,
        BackupFormat::Sql,
        false,
        &CancellationToken::new(),
    )
    .await
    .expect("uploaded");
    assert!(
        std::fs::read_to_string(&kept)
            .expect("kept")
            .contains("SET transaction_timeout = 0;")
    );

    // The filtered dump restores cleanly on 17.
    let params = restore_params(&database, BackupFormat::Sql);
    let restore = build_restore_plan(
        &tools.psql,
        &target(&test_url, &database),
        &params,
        &dropped,
    );
    let outcome = run_restore(
        &RestoreRunPlan::Single(restore),
        &new_shared_tally(),
        &CancellationToken::new(),
    )
    .await
    .expect("restored");
    assert_eq!(outcome.exit.code(), Some(0), "log: {}", outcome.log);
    let fresh = common::pool_for(&database).expect("the test database is configured");
    assert_eq!(common::count(&fresh, &schema, "t").await, 1);
    fresh.close().await;
    common::drop_database(&database).await;
}

#[tokio::test]
async fn target_predates_gate_reads_the_live_server() {
    let Some(test_url) = url() else { return };
    // The gate follows the live server: 16 predates it, 17 does not.
    let version = common::connect().await.expect("connects").server_version();
    let predates_timeout = version < 170_000;
    assert_eq!(server_predates_timeout().await, predates_timeout);

    // The registry form resolves the saved connection first and reads the
    // version through the pool the restore route uses.
    let folder = Folder::new("store");
    let dir = folder.path().to_path_buf();
    let settings = DataSettings::in_dir(dir.clone())
        .with_secret(Some("powview-test-secret-0123456789abcdef".to_owned()));
    let password = test_url.password().unwrap_or("").to_owned();
    let connections = ConnectionStore::new(settings.clone());
    let created = connections
        .create(ConnectionInput {
            name: "dump restore test".to_owned(),
            color: ConnectionColor::Blue,
            host: test_url.host_str().expect("host").to_owned(),
            port: test_url.port().unwrap_or(5432),
            database: "shop".to_owned(),
            user: test_url.username().to_owned(),
            password: Some(password),
            clear_password: false,
            ssl: SslMode::Disable,
            read_only: false,
            ai_access: Some(AiAccess::Read),
            production: Some(false),
            ssh: SshInputUpdate::Keep,
        })
        .await
        .expect("connection saved");
    let pools = PoolRegistry::new(connections.clone());
    let pooled = pools
        .pool_for_connection(&created, Some("shop"))
        .await
        .expect("the pool opens");
    assert_eq!(
        predates_transaction_timeout(pooled.pool())
            .await
            .expect("the server version is read"),
        predates_timeout
    );
    drop(pooled);
    pools.close_pools(&created.id).await;
    drop(pools);

    // Without SSH the target is the stored host and port, with the
    // decrypted password kept apart from the connection string.
    let pools = PoolRegistry::new(connections.clone());
    let aim = pools
        .options_for(&created, Some("shop"))
        .await
        .expect("options resolve");
    assert_eq!(aim.host, test_url.host_str().expect("host"));
    assert_eq!(aim.port, test_url.port().unwrap_or(5432));
    assert_eq!(aim.user, test_url.username());
    assert_eq!(aim.database, "shop");
    assert_eq!(aim.password.as_deref(), test_url.password());
    assert_eq!(aim.tunnel, None);
    assert_eq!(
        Target::open(aim).expect("a target").conninfo(),
        format!(
            "host='{}' port='{}' user='{}' dbname='shop'",
            test_url.host_str().expect("host"),
            test_url.port().unwrap_or(5432),
            test_url.username(),
        )
    );
}

#[tokio::test]
async fn dump_multi_member_gzip_restores_every_member() {
    // A gzip file is a series of members (RFC 1952 §2.2), and every member
    // must be decoded. Without `multiple_members` the upload would stop after
    // the first member and the later members' rows would never land.
    let Some(pool) = common::pool() else {
        return;
    };
    let Some(test_url) = url() else { return };
    let tools = tools().await;
    let folder = Folder::new("multigz");
    let dir = folder.path().to_path_buf();
    let schema = common::unique_name("rr6");
    let database = common::database("db6")
        .await
        .expect("the test database is created");
    seed_orders(&pool, &schema).await;

    // First member: a real pg_dump of the schema.
    let request = export_request(&schema, BackupFormat::SqlGz);
    let plan =
        build_dump_plan(&tools.pg_dump, &target(&test_url, "shop"), &request).expect("a plan");
    let file = dir.join("powview_test_multi.sql.gz");
    let outcome = run_dump(
        &plan,
        &file,
        &new_shared_tally(),
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .expect("dumped");
    assert_eq!(outcome.exit.code(), Some(0), "log: {}", outcome.log);

    // Second member: one more row, framed by the system gzip exactly like
    // any tool concatenating dumps would frame it.
    let extra = dir.join("extra.sql");
    std::fs::write(
        &extra,
        format!(
            "INSERT INTO {}.{} VALUES (4, 'member-two');\n",
            quote_ident(&schema),
            quote_ident("orders")
        ),
    )
    .expect("extra sql");
    let member = std::process::Command::new("gzip")
        .arg("-c")
        .arg(&extra)
        .output()
        .expect("gzip runs");
    assert!(member.status.success());
    assert_eq!(&member.stdout[..2], &[0x1f, 0x8b], "gzip magic");
    std::fs::OpenOptions::new()
        .append(true)
        .open(&file)
        .expect("dump reopens")
        .write_all(&member.stdout)
        .expect("member appended");

    let predates_timeout = server_predates_timeout().await;
    let upload = dir.join("powview_test_multi_upload.sql");
    let mut reader = tokio::fs::File::open(&file).await.expect("dump opens");
    receive_upload(
        &mut reader,
        &upload,
        BackupFormat::SqlGz,
        predates_timeout,
        &CancellationToken::new(),
    )
    .await
    .expect("uploaded");

    let params = restore_params(&database, BackupFormat::SqlGz);
    let restore = build_restore_plan(&tools.psql, &target(&test_url, &database), &params, &upload);
    let outcome = run_restore(
        &RestoreRunPlan::Single(restore),
        &new_shared_tally(),
        &CancellationToken::new(),
    )
    .await
    .expect("restored");
    assert_eq!(outcome.exit.code(), Some(0), "log: {}", outcome.log);

    let fresh = common::pool_for(&database).expect("the test database is configured");
    assert_eq!(
        fetch_orders(&fresh, &schema).await,
        vec![
            [text("1"), text("apples")],
            [text("2"), text("café")],
            [text("3"), text("😀")],
            [text("4"), text("member-two")]
        ],
        "the second member's row lands"
    );
    fresh.close().await;
    common::drop_database(&database).await;
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn a_cancelled_restore_ends_the_statement_that_the_server_runs() {
    let Some(test_url) = url() else { return };
    let tools = tools().await;
    let folder = Folder::new("cancel");
    let database = common::database("db7")
        .await
        .expect("the test database is created");
    let file = folder.path().join("slow.sql");
    std::fs::write(
        &file,
        "CREATE TABLE before_it (i int);\nSELECT pg_sleep(60);\nCREATE TABLE after_it (i int);\n",
    )
    .expect("the script is written");
    let mut params = restore_params(&database, BackupFormat::Sql);
    params.atomic = false;
    let restore = RestoreRunPlan::Single(build_restore_plan(
        &tools.psql,
        &target(&test_url, &database),
        &params,
        &file,
    ));
    let tally = new_shared_tally();
    let cancel = CancellationToken::new();
    let pool = common::pool_for(&database).expect("the test database is configured");
    let sleepers = "SELECT count(*) AS n FROM pg_stat_activity
                     WHERE datname = current_database() AND wait_event = 'PgSleep'";

    let (outcome, ()) = tokio::join!(run_restore(&restore, &tally, &cancel), async {
        common::wait::wait_until("the statement runs", async || {
            common::rows(&pool, sleepers).await == vec![[text("1")]]
        })
        .await;
        cancel.cancel();
    });

    let outcome = outcome.expect("the run ends");
    assert_eq!(outcome.exit, Exit::Stopped, "log: {}", outcome.log);
    // psql ends after the server has ended the statement, so nothing is left to wait for.
    assert_eq!(common::rows(&pool, sleepers).await, vec![[text("0")]]);
    assert_eq!(
        common::rows(
            &pool,
            "SELECT relname FROM pg_class WHERE relname IN ('before_it', 'after_it')"
        )
        .await,
        vec![[text("before_it")]],
        "no statement after the cancelled one runs"
    );
    pool.close().await;
    common::drop_database(&database).await;
}
