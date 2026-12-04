//! Phase 6 verification: export and restore jobs through an SSH tunnel, live.
//!
//! `pg_target` over a real SSH tunnel was never exercised live (see
//! `docs/rust-rewrite-decisions.md`): the no-SSH path and the tunnel manager
//! were covered separately, but no test ran `pg_dump`/`psql` through
//! `TunnelManager::ensure_tunnel`. This test closes the gap: it exports a
//! schema through the tunnel, restores the bytes into a fresh database through
//! the same tunnel, and proves the rows round-trip and both job records
//! complete.
//!
//! The fixture is the Spike C pair (PostgreSQL without a host port, behind an
//! Alpine OpenSSH bastion), on this task's own ports so it never collides with
//! the spike's `127.0.0.1:2222`:
//!
//! ```text
//! mkdir -p /tmp/p6-ssh
//! cp crates/powview-server/tests/fixtures/ssh-spike/Dockerfile /tmp/p6-ssh/
//! sed -e 's/name: powview-ssh-spike/name: p6-ssh/' \
//!     -e "s/'127.0.0.1:2222:22'/'127.0.0.1:55475:22'/" \
//!   crates/powview-server/tests/fixtures/ssh-spike/compose.yaml > /tmp/p6-ssh/compose.yaml
//! docker compose -f /tmp/p6-ssh/compose.yaml up -d --build
//! FINGERPRINT=$(docker compose -f /tmp/p6-ssh/compose.yaml exec sshd \
//!   ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub | awk '{print $2}')
//! P6_SSH_ADDR=127.0.0.1:55475 P6_SSH_HOST_KEY="$FINGERPRINT" \
//! P6_SSH_SSH_PASSWORD=spike-password P6_SSH_PG_PASSWORD=demo \
//! POWVIEW_TEST_PG_BIN=/home/pow/.local/pg17-client/bin \
//!   cargo test -p powview-core --test phase6_ssh_jobs -- --nocapture
//! ```
//!
//! Without the `P6_SSH_*` variables the test returns early, so the default
//! gate needs no Docker. Object names carry the process id; every created
//! database, schema and directory is removed, so a green run leaves zero
//! `p6ssh_` objects. Because PostgreSQL has no host port, a successful dump
//! can only have travelled through the SSH channel.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use sqlx::postgres::PgPoolOptions;
use sqlx::{AssertSqlSafe, PgPool, Row};

use powview_core::dump::{DatabaseExportRequest, ExportContent, ExportFormat};
use powview_core::jobs::{
    ExportJobInput, Job, JobStatus, JobStore, JobStoreOptions, RestoreJobInput,
};
use powview_core::literal::quote_ident;
use powview_core::pool::client_config;
use powview_core::restore::{RestoreFormat, RestoreParams, receive_upload, restore_limit_mb};
use powview_core::tunnel::TunnelManager;
use powview_core::types::{
    AiAccess, ConnectionColor, ConnectionConfig, SshAuth, SshSettings, SslMode,
};

static NEXT_NAME: AtomicU64 = AtomicU64::new(0);

fn name(tag: &str) -> String {
    let index = NEXT_NAME.fetch_add(1, Ordering::SeqCst);
    format!("p6ssh_{tag}_{}_{index}", std::process::id())
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("p6ssh-jobs-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// The SSH-tunneled connection, or `None` when the fixture variables are
/// absent (the test then returns early).
fn ssh_connection() -> Option<ConnectionConfig> {
    let addr = std::env::var("P6_SSH_ADDR").ok()?;
    let host_key = std::env::var("P6_SSH_HOST_KEY").ok()?;
    let (host, port) = addr.rsplit_once(':')?;
    Some(ConnectionConfig {
        id: "p6ssh-jobs".to_owned(),
        name: "SSH jobs".to_owned(),
        color: ConnectionColor::Blue,
        host: "postgres".to_owned(),
        port: 5432,
        database: "shop".to_owned(),
        user: "demo".to_owned(),
        password: None,
        password_env: Some("P6_SSH_PG_PASSWORD".to_owned()),
        ssl: SslMode::Disable,
        read_only: false,
        production: false,
        ai_access: AiAccess::Off,
        ssh: Some(SshSettings {
            host: host.to_owned(),
            port: port.parse().ok()?,
            user: "tunnel".to_owned(),
            auth: SshAuth::Password,
            password: None,
            private_key: None,
            passphrase: None,
            host_key: Some(host_key),
            password_env: Some("P6_SSH_SSH_PASSWORD".to_owned()),
            private_key_env: None,
            private_key_file: None,
            passphrase_env: None,
        }),
        managed: None,
        created_at: "2026-01-01T00:00:00.000Z".to_owned(),
        last_used_at: None,
    })
}

fn pg_bin(name: &str) -> Option<String> {
    let dir = std::env::var("POWVIEW_TEST_PG_BIN").ok()?;
    let path = format!("{dir}/{name}");
    Path::new(&path).exists().then_some(path)
}

/// A pool to `database` through the connection's SSH tunnel.
async fn tunneled_pool(
    tunnels: &TunnelManager,
    connection: &ConnectionConfig,
    database: &str,
) -> PgPool {
    let endpoint = tunnels
        .ensure_tunnel(connection)
        .await
        .expect("the test tunnel opens");
    let config = client_config(connection, Some(database), Some(endpoint)).expect("pool config");
    PgPoolOptions::new()
        .max_connections(4)
        .connect_with(config.options)
        .await
        .expect("the test database connects through the tunnel")
}

async fn run(pool: &PgPool, sql: &str) {
    sqlx::query(AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .expect("setup SQL runs");
}

async fn drop_schema(pool: &PgPool, schema: &str) {
    run(
        pool,
        &format!("DROP SCHEMA IF EXISTS {} CASCADE", quote_ident(schema)),
    )
    .await;
}

async fn drop_database(pool: &PgPool, database: &str) {
    run(
        pool,
        &format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            quote_ident(database)
        ),
    )
    .await;
}

async fn wait_for(
    jobs: &JobStore,
    id: &str,
    done: impl Fn(&Job) -> bool,
    timeout: Duration,
) -> Job {
    let end = Instant::now() + timeout;
    loop {
        let job = jobs
            .get(id)
            .await
            .expect("job read")
            .expect("the job exists");
        if done(&job) {
            return job;
        }
        assert!(
            Instant::now() < end,
            "the job stayed {:?}: {job:?}",
            job.status
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn live_export_and_restore_jobs_run_through_an_ssh_tunnel() {
    let Some(connection) = ssh_connection() else {
        eprintln!("skipping: set P6_SSH_ADDR and P6_SSH_HOST_KEY (see the module comment)");
        return;
    };
    if std::env::var("P6_SSH_SSH_PASSWORD").is_err() || std::env::var("P6_SSH_PG_PASSWORD").is_err()
    {
        eprintln!("skipping: set P6_SSH_SSH_PASSWORD and P6_SSH_PG_PASSWORD");
        return;
    }
    let (Some(pg_dump), Some(psql)) = (pg_bin("pg_dump"), pg_bin("psql")) else {
        eprintln!("skipping: set POWVIEW_TEST_PG_BIN to a directory with pg_dump and psql 17+");
        return;
    };

    let tunnels = TunnelManager::new();
    let pool = tunneled_pool(&tunnels, &connection, "shop").await;
    let root = scratch("tunnel-roundtrip");
    let schema = name("rr");
    let database = name("db");
    drop_schema(&pool, &schema).await;
    drop_database(&pool, &database).await;
    run(&pool, &format!("CREATE SCHEMA {}", quote_ident(&schema))).await;
    run(
        &pool,
        &format!(
            "CREATE TABLE {}.orders (id integer PRIMARY KEY, item text NOT NULL)",
            quote_ident(&schema)
        ),
    )
    .await;
    run(
        &pool,
        &format!(
            "INSERT INTO {}.orders VALUES (1, 'apples'), (2, 'café'), (3, '😀')",
            quote_ident(&schema)
        ),
    )
    .await;

    // The job store opens its own tunnel for the connection (its
    // `TunnelManager` is separate from the test's): `pg_dump` below connects
    // to the tunnel's local end, which is the only route to the database.
    let jobs = JobStore::new(JobStoreOptions {
        dir: Some(root.join("jobs")),
        ..JobStoreOptions::default()
    });
    let created = jobs
        .create_export(ExportJobInput {
            connection: connection.clone(),
            database: "shop".to_owned(),
            request: DatabaseExportRequest {
                connection: connection.id.clone(),
                database: "shop".to_owned(),
                content: ExportContent::All,
                format: ExportFormat::Sql,
                schemas: vec![schema.clone()],
                tables: Vec::new(),
            },
            pg_dump: pg_dump.clone(),
        })
        .await
        .expect("export job");
    let export = wait_for(
        &jobs,
        &created.id,
        |job| job.status == JobStatus::Done || job.status == JobStatus::Failed,
        Duration::from_secs(120),
    )
    .await;
    assert_eq!(
        export.status,
        JobStatus::Done,
        "export failed: {:?} log: {:?}",
        export.message,
        export.log
    );
    let download = jobs
        .download(&export.id)
        .await
        .expect("download")
        .expect("a finished export");
    let dumped = std::fs::read_to_string(&download.file).expect("dump file");
    assert!(dumped.contains("CREATE TABLE"), "schema dumped");
    assert!(dumped.contains(&schema), "our schema dumped");
    assert!(
        dumped.contains("café") && dumped.contains("😀"),
        "rows dumped"
    );
    let dump_len = std::fs::metadata(&download.file).expect("size").len();
    assert_eq!(
        export.bytes,
        Some(dump_len),
        "the job record counts the bytes"
    );

    run(
        &pool,
        &format!("CREATE DATABASE {}", quote_ident(&database)),
    )
    .await;
    let begun = jobs
        .begin_restore(RestoreJobInput {
            connection: connection.clone(),
            params: RestoreParams {
                connection: connection.id.clone(),
                database: database.clone(),
                format: RestoreFormat::Sql,
                atomic: true,
                clean: false,
            },
            binary: psql,
            psql: None,
        })
        .await
        .expect("restore job");
    let mut reader = tokio::fs::File::open(&download.file)
        .await
        .expect("dump opens");
    let received = receive_upload(
        &mut reader,
        &begun.file,
        RestoreFormat::Sql,
        restore_limit_mb(),
        false,
        &begun.cancel,
    )
    .await
    .expect("upload received");
    assert_eq!(received, dump_len, "every dumped byte is uploaded");
    jobs.upload_complete(&begun.job.id, received)
        .await
        .expect("upload complete");
    let restore = wait_for(
        &jobs,
        &begun.job.id,
        |job| job.status == JobStatus::Done || job.status == JobStatus::Failed,
        Duration::from_secs(120),
    )
    .await;
    assert_eq!(
        restore.status,
        JobStatus::Done,
        "restore failed: {:?} log: {:?}",
        restore.message,
        restore.log
    );
    assert_eq!(
        restore.bytes,
        Some(dump_len),
        "the restore record counts the bytes"
    );

    let restored_pool = tunneled_pool(&tunnels, &connection, &database).await;
    let sql = format!(
        "SELECT id, item FROM {}.orders ORDER BY id",
        quote_ident(&schema)
    );
    let rows: Vec<(i32, String)> = sqlx::query(AssertSqlSafe(sql))
        .fetch_all(&restored_pool)
        .await
        .expect("restored rows read")
        .iter()
        .map(|row| (row.get::<i32, _>("id"), row.get::<String, _>("item")))
        .collect();
    assert_eq!(
        rows,
        vec![
            (1, "apples".to_owned()),
            (2, "café".to_owned()),
            (3, "😀".to_owned())
        ]
    );
    drop(restored_pool);

    drop_database(&pool, &database).await;
    drop_schema(&pool, &schema).await;
    jobs.stop().await;
    tunnels.close_all().await;
    let _ = std::fs::remove_dir_all(&root);
}
