//! Phase 4 B live tests: `pg_dump` into a file, upload, restore, verify.
//!
//! They need PostgreSQL 16 or 17 and pg 17 client tools. `pg_dump` 16
//! refuses servers newer than itself (`aborting because of server version
//! mismatch`), so the host pg 16 tools cannot drive these tests. On 16 the
//! round-trips take the same legacy path the restore route takes (the
//! `transaction_timeout` line is dropped, custom files go through the
//! `pg_restore`/psql script pair).
//!
//! ```text
//! docker run -d --name p4b-pg -p 127.0.0.1:55453:5432 \
//!   -e POSTGRES_USER=demo -e POSTGRES_PASSWORD=demo -e POSTGRES_DB=shop postgres:17-alpine
//! POWVIEW_TEST_DATABASE_URL=postgres://demo:demo@127.0.0.1:55453/shop \
//! POWVIEW_TEST_PG_BIN=/home/pow/.local/pg17-client/bin \
//!   cargo test -p powview-core --test phase4_dump
//! ```
//!
//! `POWVIEW_TEST_PG_BIN` names a directory with `pg_dump`, `psql` and
//! `pg_restore` 17 or newer. Without it the product variables and `PATH`
//! are used (`POWVIEW_PG_DUMP`, `POWVIEW_PG_BIN`). One user-space recipe:
//! download the pgdg `postgresql-client-17` .deb for the release and
//! extract it (`dpkg-deb -x` needs no root); `psql` also needs a libpq
//! 17 or newer next to it. Without `POWVIEW_TEST_DATABASE_URL` every
//! test returns early.
//!
//! Object names carry the process id and a counter; every created database
//! and schema is dropped and every file removed, so a green run leaves
//! zero `p4b_` databases, roles or files.

#[allow(dead_code)]
mod common;

use std::io::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};

use sqlx::postgres::PgPoolOptions;
use sqlx::{AssertSqlSafe, PgPool, Row};
use url::Url;

use powview_core::dump::{
    DatabaseExportRequest, DumpHooks, ExportContent, ExportFormat, build_dump_plan,
    export_filename, locate_pg_dump, pg_dump_version, run_dump,
};
use powview_core::introspect::server_version_num;
use powview_core::literal::quote_ident;
use powview_core::pg_target::PgTarget;
use powview_core::pool::PoolRegistry;
use powview_core::restore::{
    PgTool, RestoreFormat, RestoreHooks, RestoreParams, RestoreRunPlan, build_restore_plan,
    build_script_restore_plan, pool_predates_transaction_timeout, receive_upload, require_tool,
    restore_format_mismatch, run_restore, target_predates_transaction_timeout, tidy_log,
};
use powview_core::run::CancelFlag;
use powview_core::store;
use powview_core::types::{AiAccess, ConnectionColor, ConnectionInput, SshInputUpdate, SslMode};

static NEXT_NAME: AtomicU64 = AtomicU64::new(0);

fn name(tag: &str) -> String {
    let index = NEXT_NAME.fetch_add(1, Ordering::SeqCst);
    format!("p4b_{tag}_{}_{index}", std::process::id())
}

fn url() -> Option<Url> {
    let raw = std::env::var("POWVIEW_TEST_DATABASE_URL").ok()?;
    Some(Url::parse(&raw).expect("POWVIEW_TEST_DATABASE_URL is a URL"))
}

fn scratch_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("p4b-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn target(url: &Url, database: &str) -> PgTarget {
    PgTarget {
        host: url.host_str().expect("the URL has a host").to_owned(),
        port: url.port().unwrap_or(5432),
        user: url.username().to_owned(),
        database: database.to_owned(),
        ssl: SslMode::Disable,
        password: url.password().map(str::to_owned),
        tls_host: None,
    }
}

async fn pool_for(url: &Url, database: &str) -> PgPool {
    let mut direct = url.clone();
    direct.set_path(&format!("/{database}"));
    PgPoolOptions::new()
        .max_connections(4)
        .connect(direct.as_str())
        .await
        .expect("the test database connects")
}

struct Tools {
    pg_dump: String,
    psql: String,
    pg_restore: String,
}

/// The client tools for the live tests, all major version 17 or newer.
/// Anything older fails loudly with the recipe; a silent pg 16 would only
/// abort every dump with a version mismatch.
async fn tools() -> Tools {
    let tools = if let Ok(dir) = std::env::var("POWVIEW_TEST_PG_BIN") {
        let join = |name: &str| {
            let path = format!("{dir}/{name}");
            assert!(
                std::path::Path::new(&path).exists(),
                "POWVIEW_TEST_PG_BIN has no {name}: {path}"
            );
            path
        };
        Tools {
            pg_dump: join("pg_dump"),
            psql: join("psql"),
            pg_restore: join("pg_restore"),
        }
    } else {
        Tools {
            pg_dump: locate_pg_dump()
                .expect("pg_dump 17+ on PATH or POWVIEW_PG_DUMP (pg_dump 16 aborts on server 17)"),
            psql: require_tool(PgTool::Psql).expect("psql 17+ installed"),
            pg_restore: require_tool(PgTool::PgRestore).expect("pg_restore 17+ installed"),
        }
    };
    for binary in [&tools.pg_dump, &tools.psql, &tools.pg_restore] {
        let version = pg_dump_version(binary).await;
        let major = version
            .as_deref()
            .and_then(|version| version.split('.').next())
            .and_then(|major| major.parse::<u32>().ok());
        assert!(
            major.is_some_and(|major| major >= 17),
            "{binary} reports {version:?}; pg 17+ is required (pg_dump 16 aborts on server 17). \
             Set POWVIEW_TEST_PG_BIN to a directory with pg_dump, psql and pg_restore 17+."
        );
    }
    tools
}

fn export_request(schema: &str, format: ExportFormat) -> DatabaseExportRequest {
    DatabaseExportRequest {
        connection: "p4b-test".to_owned(),
        database: "shop".to_owned(),
        content: ExportContent::All,
        format,
        schemas: vec![schema.to_owned()],
        tables: Vec::new(),
    }
}

fn restore_params(database: &str, format: RestoreFormat) -> RestoreParams {
    RestoreParams {
        connection: "p4b-test".to_owned(),
        database: database.to_owned(),
        format,
        atomic: true,
        clean: false,
    }
}

async fn seed_orders(pool: &PgPool, schema: &str) {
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

async fn fetch_orders(pool: &PgPool, schema: &str) -> Vec<(i32, String)> {
    let sql = format!(
        "SELECT id, item FROM {}.{} ORDER BY id",
        quote_ident(schema),
        quote_ident("orders")
    );
    sqlx::query(AssertSqlSafe(sql))
        .fetch_all(pool)
        .await
        .expect("orders read back")
        .iter()
        .map(|row| (row.get::<i32, _>("id"), row.get::<String, _>("item")))
        .collect()
}

async fn drop_schema(pool: &PgPool, schema: &str) {
    common::drop_schema(pool, schema).await;
}

async fn create_database(pool: &PgPool, database: &str) {
    common::run(pool, &format!("CREATE DATABASE {}", quote_ident(database))).await;
}

async fn drop_database(pool: &PgPool, database: &str) {
    let sql = format!(
        "DROP DATABASE IF EXISTS {} WITH (FORCE)",
        quote_ident(database)
    );
    let _ = sqlx::query(AssertSqlSafe(sql)).execute(pool).await;
}

#[tokio::test]
async fn dump_plain_sql_roundtrip_into_a_fresh_database() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let Some(test_url) = url() else { return };
    let tools = tools().await;
    let dir = scratch_dir("plain");
    let schema = name("rr1");
    let database = name("db1");
    seed_orders(&pool, &schema).await;

    let request = export_request(&schema, ExportFormat::Sql);
    let plan =
        build_dump_plan(&tools.pg_dump, &target(&test_url, "shop"), &request).expect("a plan");
    assert!(plan.args.iter().any(|arg| arg == "--format=plain"));
    let file = dir.join("p4b_plain.sql");
    let outcome = run_dump(&plan, &file, &mut DumpHooks::default())
        .await
        .expect("dumped");
    assert_eq!(outcome.exit_code, 0, "log: {}", outcome.log);
    assert!(!outcome.cancelled);
    assert!(outcome.bytes > 0);
    let dumped = std::fs::read_to_string(&file).expect("dump file");
    assert!(dumped.contains("CREATE TABLE"), "schema dumped");
    assert!(dumped.contains(&schema), "our schema dumped");
    assert!(
        dumped.contains("café") && dumped.contains("😀"),
        "rows dumped"
    );

    create_database(&pool, &database).await;
    // The restore route drops the timeout line when the live target predates
    // PostgreSQL 17; the round-trip mirrors that choice.
    let legacy = pool_predates_transaction_timeout(&pool).await;
    let upload = dir.join("p4b_plain_upload.sql");
    let mut reader = tokio::fs::File::open(&file).await.expect("dump opens");
    let received = receive_upload(
        &mut reader,
        &upload,
        RestoreFormat::Sql,
        2048.0,
        legacy,
        &CancelFlag::new(),
    )
    .await
    .expect("uploaded");
    assert_eq!(received, outcome.bytes);

    let params = restore_params(&database, RestoreFormat::Sql);
    let restore = build_restore_plan(
        &tools.psql,
        &target(&test_url, &database),
        &params,
        upload.to_str().expect("utf8"),
    );
    let outcome = run_restore(
        &RestoreRunPlan::Single(restore),
        &mut RestoreHooks::default(),
    )
    .await
    .expect("restored");
    assert_eq!(
        outcome.exit_code,
        0,
        "log: {}",
        tidy_log(&outcome.log, upload.to_str().expect("utf8"))
    );
    assert!(!outcome.cancelled);

    let fresh = pool_for(&test_url, &database).await;
    assert_eq!(
        fetch_orders(&fresh, &schema).await,
        vec![
            (1, "apples".to_owned()),
            (2, "café".to_owned()),
            (3, "😀".to_owned())
        ]
    );
    fresh.close().await;
    drop_database(&pool, &database).await;
    drop_schema(&pool, &schema).await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn dump_gzip_roundtrip_decompresses_on_upload() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let Some(test_url) = url() else { return };
    let tools = tools().await;
    let dir = scratch_dir("gzip");
    let schema = name("rr2");
    let database = name("db2");
    seed_orders(&pool, &schema).await;

    let request = export_request(&schema, ExportFormat::SqlGz);
    let plan =
        build_dump_plan(&tools.pg_dump, &target(&test_url, "shop"), &request).expect("a plan");
    let file = dir.join("p4b_dump.sql.gz");
    let outcome = run_dump(&plan, &file, &mut DumpHooks::default())
        .await
        .expect("dumped");
    assert_eq!(outcome.exit_code, 0, "log: {}", outcome.log);
    let compressed = std::fs::read(&file).expect("dump file");
    assert_eq!(&compressed[..2], &[0x1f, 0x8b], "gzip magic");

    create_database(&pool, &database).await;
    let legacy = pool_predates_transaction_timeout(&pool).await;
    let upload = dir.join("p4b_gzip_upload.sql");
    let mut reader = tokio::fs::File::open(&file).await.expect("dump opens");
    let received = receive_upload(
        &mut reader,
        &upload,
        RestoreFormat::SqlGz,
        2048.0,
        legacy,
        &CancelFlag::new(),
    )
    .await
    .expect("uploaded");
    assert_eq!(received, compressed.len() as u64, "arriving bytes counted");
    let plain = std::fs::read_to_string(&upload).expect("decompressed");
    assert!(plain.contains("CREATE TABLE") && plain.contains(&schema));

    let params = restore_params(&database, RestoreFormat::SqlGz);
    let restore = build_restore_plan(
        &tools.psql,
        &target(&test_url, &database),
        &params,
        upload.to_str().expect("utf8"),
    );
    let outcome = run_restore(
        &RestoreRunPlan::Single(restore),
        &mut RestoreHooks::default(),
    )
    .await
    .expect("restored");
    assert_eq!(outcome.exit_code, 0, "log: {}", outcome.log);

    let fresh = pool_for(&test_url, &database).await;
    assert_eq!(fetch_orders(&fresh, &schema).await.len(), 3);
    fresh.close().await;
    drop_database(&pool, &database).await;
    drop_schema(&pool, &schema).await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn dump_custom_roundtrip_through_pg_restore() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let Some(test_url) = url() else { return };
    let tools = tools().await;
    let dir = scratch_dir("custom");
    let schema = name("rr3");
    let database = name("db3");
    seed_orders(&pool, &schema).await;

    let request = export_request(&schema, ExportFormat::Custom);
    let filename = export_filename("shop", ExportFormat::Custom, chrono::Local::now());
    assert!(filename.ends_with(".dump"), "{filename}");
    let plan =
        build_dump_plan(&tools.pg_dump, &target(&test_url, "shop"), &request).expect("a plan");
    let file = dir.join(filename);
    let outcome = run_dump(&plan, &file, &mut DumpHooks::default())
        .await
        .expect("dumped");
    assert_eq!(outcome.exit_code, 0, "log: {}", outcome.log);
    let custom = std::fs::read(&file).expect("dump file");
    assert_eq!(&custom[..5], b"PGDMP", "custom magic");

    create_database(&pool, &database).await;
    let upload = dir.join("p4b_custom_upload.dump");
    let mut reader = tokio::fs::File::open(&file).await.expect("dump opens");
    receive_upload(
        &mut reader,
        &upload,
        RestoreFormat::Custom,
        2048.0,
        false,
        &CancelFlag::new(),
    )
    .await
    .expect("uploaded");

    // The route restores a custom file on a pre-17 server through the
    // pg_restore/psql script pair, whose header filter drops the
    // transaction_timeout line pg_restore emits; on 17 it runs pg_restore
    // directly. The round-trip mirrors that choice.
    let legacy = pool_predates_transaction_timeout(&pool).await;
    let params = restore_params(&database, RestoreFormat::Custom);
    let plan = if legacy {
        RestoreRunPlan::Script(build_script_restore_plan(
            &tools.pg_restore,
            &tools.psql,
            &target(&test_url, &database),
            &params,
            upload.to_str().expect("utf8"),
        ))
    } else {
        let restore = build_restore_plan(
            &tools.pg_restore,
            &target(&test_url, &database),
            &params,
            upload.to_str().expect("utf8"),
        );
        assert_eq!(restore.args.last().map(String::as_str), upload.to_str());
        RestoreRunPlan::Single(restore)
    };
    let outcome = run_restore(&plan, &mut RestoreHooks::default())
        .await
        .expect("restored");
    assert_eq!(outcome.exit_code, 0, "log: {}", outcome.log);

    let fresh = pool_for(&test_url, &database).await;
    assert_eq!(
        fetch_orders(&fresh, &schema).await,
        vec![
            (1, "apples".to_owned()),
            (2, "café".to_owned()),
            (3, "😀".to_owned())
        ]
    );
    fresh.close().await;
    drop_database(&pool, &database).await;
    drop_schema(&pool, &schema).await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn restore_format_mismatch_is_refused_before_anything_runs() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let Some(test_url) = url() else { return };
    let tools = tools().await;
    let dir = scratch_dir("mismatch");
    let schema = name("rr4");
    seed_orders(&pool, &schema).await;

    let request = export_request(&schema, ExportFormat::Custom);
    let plan =
        build_dump_plan(&tools.pg_dump, &target(&test_url, "shop"), &request).expect("a plan");
    let file = dir.join("p4b_real.dump");
    run_dump(&plan, &file, &mut DumpHooks::default())
        .await
        .expect("dumped");

    // A real custom dump received as SQL is refused with the exact message,
    // and no tool ever starts for it.
    let upload = dir.join("p4b_wrong.sql");
    let mut reader = tokio::fs::File::open(&file).await.expect("dump opens");
    let error = receive_upload(
        &mut reader,
        &upload,
        RestoreFormat::Sql,
        2048.0,
        false,
        &CancelFlag::new(),
    )
    .await
    .expect_err("mismatch refused");
    assert_eq!(
        error.message(),
        "The file looks like pg_dump custom, not SQL."
    );
    assert_eq!(error.code(), "invalid_request");
    assert_eq!(
        restore_format_mismatch(b"PGDMP rest of file", RestoreFormat::Sql).as_deref(),
        Some("The file looks like pg_dump custom, not SQL.")
    );

    drop_schema(&pool, &schema).await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn timeout_line_filter_choice_survives_the_upload() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let Some(test_url) = url() else { return };
    let tools = tools().await;
    let dir = scratch_dir("timeout");
    let schema = name("rr5");
    let database = name("db5");
    let quoted = quote_ident(&schema);
    let sql = format!(
        "--\n-- PostgreSQL database dump\n--\n\nSET statement_timeout = 0;\nSET transaction_timeout = 0;\n\
         CREATE SCHEMA {quoted};\nCREATE TABLE {quoted}.t (id integer);\nINSERT INTO {quoted}.t VALUES (7);\n"
    );

    let dropped = dir.join("p4b_dropped.sql");
    let mut reader: &[u8] = sql.as_bytes();
    receive_upload(
        &mut reader,
        &dropped,
        RestoreFormat::Sql,
        2048.0,
        true,
        &CancelFlag::new(),
    )
    .await
    .expect("uploaded");
    let filtered = std::fs::read_to_string(&dropped).expect("filtered");
    assert!(!filtered.contains("transaction_timeout"), "{filtered}");
    // The newline stays, so psql's line numbers still match the file.
    assert_eq!(filtered.split('\n').count(), sql.split('\n').count());

    let kept = dir.join("p4b_kept.sql");
    let mut reader: &[u8] = sql.as_bytes();
    receive_upload(
        &mut reader,
        &kept,
        RestoreFormat::Sql,
        2048.0,
        false,
        &CancelFlag::new(),
    )
    .await
    .expect("uploaded");
    assert!(
        std::fs::read_to_string(&kept)
            .expect("kept")
            .contains("SET transaction_timeout = 0;")
    );

    // The filtered dump restores cleanly on 17.
    create_database(&pool, &database).await;
    let params = restore_params(&database, RestoreFormat::Sql);
    let restore = build_restore_plan(
        &tools.psql,
        &target(&test_url, &database),
        &params,
        dropped.to_str().expect("utf8"),
    );
    let outcome = run_restore(
        &RestoreRunPlan::Single(restore),
        &mut RestoreHooks::default(),
    )
    .await
    .expect("restored");
    assert_eq!(outcome.exit_code, 0, "log: {}", outcome.log);
    let fresh = pool_for(&test_url, &database).await;
    assert_eq!(common::count(&fresh, &schema, "t").await, 1);
    fresh.close().await;
    drop_database(&pool, &database).await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn target_predates_gate_reads_the_live_server() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let Some(test_url) = url() else { return };
    // The gate follows the live server: 16 predates it, 17 does not.
    let version = server_version_num(&pool).await.expect("version");
    let legacy = version < 170_000;
    assert_eq!(pool_predates_transaction_timeout(&pool).await, legacy);

    // The registry form resolves the saved connection first; an unknown
    // connection or database counts as 17 or newer instead of failing.
    let dir = scratch_dir("store");
    // SAFETY: this test binary touches these variables only here.
    unsafe {
        std::env::set_var("POWVIEW_DATA_DIR", &dir);
        std::env::set_var("POWVIEW_SECRET", "p4b-test-secret-0123456789abcdef");
    }
    let password = test_url.password().unwrap_or("").to_owned();
    let created = store::create_connection(ConnectionInput {
        name: "Phase 4 B".to_owned(),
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
    .expect("connection saved");
    let pools = PoolRegistry::new();
    assert_eq!(
        target_predates_transaction_timeout(&pools, &created.id, "shop").await,
        legacy
    );
    assert!(!target_predates_transaction_timeout(&pools, "missing-for-sure", "shop").await);
    pools.close_pools(&created.id).await;
    drop(pools);

    // Without SSH the target is the stored host and port, with the
    // decrypted password kept apart from the connection string.
    let tunnels = powview_core::tunnel::TunnelManager::new();
    let aim = powview_core::pg_target::pg_target(&tunnels, &created, "shop")
        .await
        .expect("target resolves");
    assert_eq!(aim.host, test_url.host_str().expect("host"));
    assert_eq!(aim.port, test_url.port().unwrap_or(5432));
    assert_eq!(aim.user, test_url.username());
    assert_eq!(aim.database, "shop");
    assert_eq!(aim.password.as_deref(), test_url.password());
    assert_eq!(aim.tls_host, None);
    assert_eq!(
        powview_core::pg_target::conninfo(&aim),
        format!(
            "host='{}' port='{}' user='{}' dbname='shop'",
            test_url.host_str().expect("host"),
            test_url.port().unwrap_or(5432),
            test_url.username(),
        )
    );

    // SAFETY: paired with the sets above.
    unsafe {
        std::env::remove_var("POWVIEW_DATA_DIR");
        std::env::remove_var("POWVIEW_SECRET");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn dump_multi_member_gzip_restores_every_member() {
    // Phase 6 verification: a gzip file is a series of members (RFC 1952
    // §2.2), and the reference's `createGunzip()` decodes them all. Without
    // `multiple_members` the upload stopped after the first member and the
    // later members' rows never landed.
    let Some(pool) = common::pool().await else {
        return;
    };
    let Some(test_url) = url() else { return };
    let tools = tools().await;
    let dir = scratch_dir("multigz");
    let schema = name("rr6");
    let database = name("db6");
    seed_orders(&pool, &schema).await;

    // First member: a real pg_dump of the schema.
    let request = export_request(&schema, ExportFormat::SqlGz);
    let plan =
        build_dump_plan(&tools.pg_dump, &target(&test_url, "shop"), &request).expect("a plan");
    let file = dir.join("p4b_multi.sql.gz");
    let outcome = run_dump(&plan, &file, &mut DumpHooks::default())
        .await
        .expect("dumped");
    assert_eq!(outcome.exit_code, 0, "log: {}", outcome.log);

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
    let len = std::fs::metadata(&file).expect("size").len();

    create_database(&pool, &database).await;
    let legacy = pool_predates_transaction_timeout(&pool).await;
    let upload = dir.join("p4b_multi_upload.sql");
    let mut reader = tokio::fs::File::open(&file).await.expect("dump opens");
    let received = receive_upload(
        &mut reader,
        &upload,
        RestoreFormat::SqlGz,
        2048.0,
        legacy,
        &CancelFlag::new(),
    )
    .await
    .expect("uploaded");
    assert_eq!(received, len, "both members' bytes counted");

    let params = restore_params(&database, RestoreFormat::SqlGz);
    let restore = build_restore_plan(
        &tools.psql,
        &target(&test_url, &database),
        &params,
        upload.to_str().expect("utf8"),
    );
    let outcome = run_restore(
        &RestoreRunPlan::Single(restore),
        &mut RestoreHooks::default(),
    )
    .await
    .expect("restored");
    assert_eq!(outcome.exit_code, 0, "log: {}", outcome.log);

    let fresh = pool_for(&test_url, &database).await;
    assert_eq!(
        fetch_orders(&fresh, &schema).await,
        vec![
            (1, "apples".to_owned()),
            (2, "café".to_owned()),
            (3, "😀".to_owned()),
            (4, "member-two".to_owned())
        ],
        "the second member's row lands"
    );
    fresh.close().await;
    drop_database(&pool, &database).await;
    drop_schema(&pool, &schema).await;
    let _ = std::fs::remove_dir_all(&dir);
}
