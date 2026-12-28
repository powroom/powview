//! Connections and jobs through OpenSSH, to a PostgreSQL server that uses TLS.
//!
//! `fixtures/ssh/start.sh` starts both servers and prints the environment variables that these
//! tests read. Without the variables every test returns early.

use std::net::SocketAddr;
use std::panic::{AssertUnwindSafe, resume_unwind};
use std::path::PathBuf;

use futures_util::FutureExt;

use powview_core::connections::draft::test_draft_connection;
use powview_core::connections::pool::PoolRegistry;
use powview_core::connections::secret::encrypt_secret;
use powview_core::connections::store::ConnectionStore;
use powview_core::connections::types::{
    AiAccess, ConnectionColor, ConnectionConfig, SshAuth, SshSettings, SslMode,
};
use powview_core::postgres::PooledConnection;
use powview_core::query::literal::quote_ident;
use powview_core::transfer::dump::{DatabaseExportRequest, ExportContent};
use powview_core::transfer::format::BackupFormat;
use powview_core::transfer::jobs::{
    ExportJobInput, Job, JobStatus, JobStore, JobStoreOptions, RestoreJobInput,
};
use powview_core::transfer::restore::RestoreParams;
use powview_core::transfer::upload::receive_upload;

use common::folder::Folder;
use common::wait::wait_until;

mod common;

struct Fixture {
    folder: Folder,
    /// Signs in to OpenSSH with the password. TLS checks the certificate.
    connection: ConnectionConfig,
}

impl Fixture {
    /// The two servers, or `None` when they are not running.
    fn new(name: &str) -> Option<Self> {
        let address = std::env::var("POWVIEW_TEST_SSH_ADDR").ok()?;
        let address: SocketAddr = address.parse().expect("POWVIEW_TEST_SSH_ADDR");
        let folder = Folder::new(name);
        let settings = folder.settings();
        let sealed = |text| Some(encrypt_secret(&settings, text).expect("encrypts"));
        let connection = ConnectionConfig {
            id: "test".to_owned(),
            name: "Test".to_owned(),
            color: ConnectionColor::Blue,
            host: "postgres".to_owned(),
            port: 5432,
            database: "shop".to_owned(),
            user: "demo".to_owned(),
            password: sealed("demo"),
            password_env: None,
            ssl: SslMode::VerifyFull,
            read_only: false,
            production: false,
            ai_access: AiAccess::Read,
            ssh: Some(SshSettings {
                host: address.ip().to_string(),
                port: address.port(),
                user: "tunnel".to_owned(),
                auth: SshAuth::Password,
                password: sealed("test-password"),
                private_key: None,
                passphrase: sealed("test-passphrase"),
                host_key: Some(variable("POWVIEW_TEST_SSH_HOST_KEY")),
                password_env: None,
                private_key_env: None,
                private_key_file: Some(variable("POWVIEW_TEST_SSH_KEY")),
                passphrase_env: None,
            }),
            managed: false,
            created_at: "2026-01-01T00:00:00.000Z".parse().expect("a time"),
            last_used_at: None,
        };
        Some(Self { folder, connection })
    }
}

fn variable(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"))
}

async fn connect(
    registry: &PoolRegistry,
    connection: &ConnectionConfig,
    database: Option<&str>,
) -> PooledConnection {
    let pooled = registry.pool_for_connection(connection, database).await;
    let pool = pooled.expect("the tunnel opens").pool().clone();
    pool.get().await.expect("connects")
}

#[tokio::test]
async fn both_ways_to_sign_in_reach_postgresql_with_a_checked_certificate() {
    let Some(Fixture { folder, connection }) = Fixture::new("openssh-sign-in") else {
        return;
    };
    for auth in [SshAuth::Password, SshAuth::Key] {
        let mut connection = connection.clone();
        connection.ssh.as_mut().expect("SSH settings").auth = auth;
        let registry = PoolRegistry::new(ConnectionStore::new(folder.settings()));
        let mut session = connect(&registry, &connection, None).await;
        let row = session
            .query_one(
                "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
                &[],
            )
            .await
            .expect("a row");
        assert!(row.get::<bool>("ssl").expect("a boolean"), "{auth:?}");
    }
}

#[tokio::test]
async fn a_connection_test_shows_the_host_key_and_a_wrong_certificate_name() {
    let Some(Fixture { folder, connection }) = Fixture::new("openssh-test") else {
        return;
    };
    let settings = folder.settings();
    let mut unknown = connection.clone();
    unknown.ssh.as_mut().expect("SSH settings").host_key = None;
    let result = test_draft_connection(&settings, &unknown).await;
    assert!(result.ok, "{result:?}");
    // `ssh-keygen` printed the variable.
    assert_eq!(result.host_key, Some(variable("POWVIEW_TEST_SSH_HOST_KEY")));

    let other_name = ConnectionConfig {
        host: "other-name".to_owned(),
        ..connection
    };
    let result = test_draft_connection(&settings, &other_name).await;
    let error = result.error.expect("the certificate is for another name");
    assert!(error.contains("other-name"), "{error}");
    let unchecked = ConnectionConfig {
        ssl: SslMode::Require,
        ..other_name
    };
    let result = test_draft_connection(&settings, &unchecked).await;
    assert!(result.ok, "{result:?}");
}

/// Waits for the end of a job, and returns it. The job must be done, not failed.
async fn finished(jobs: &JobStore, id: &str) -> Job {
    let mut last = None;
    wait_until("the job ends", async || {
        let job = jobs.get(id).expect("the job exists");
        let ended = matches!(job.status, JobStatus::Done | JobStatus::Failed);
        last = Some(job);
        ended
    })
    .await;
    let job = last.expect("the job was read");
    assert_eq!(
        job.status,
        JobStatus::Done,
        "{:?}: {:?}",
        job.message,
        job.log
    );
    job
}

#[tokio::test]
async fn an_export_and_a_restore_go_through_the_tunnel() {
    let Some(Fixture { folder, connection }) = Fixture::new("openssh-jobs") else {
        return;
    };
    let Ok(programs) = std::env::var("POWVIEW_TEST_PG_BIN") else {
        return;
    };
    // The connection stays verify-full. pg_dump and psql check the server certificate
    // against the system roots, which the fixture sets with SSL_CERT_FILE.
    let settings = folder.settings();
    let registry = PoolRegistry::new(ConnectionStore::new(settings.clone()));
    let mut admin = connect(&registry, &connection, None).await;
    let databases = ["source", "copy"].map(common::unique_name);
    // The databases are dropped also when a check fails, so none of them stays on the server.
    let checks = AssertUnwindSafe(async {
        for database in &databases {
            let create = format!(
                "CREATE DATABASE {} TEMPLATE template0",
                quote_ident(database)
            );
            admin.execute(create.as_str()).await.expect("creates");
        }
        let [source, copy] = &databases;
        let mut session = connect(&registry, &connection, Some(source)).await;
        session
            .execute(
                "CREATE TABLE orders AS SELECT * FROM (VALUES (1, 'café'), (2, '😀')) AS v (id, item)",
            )
            .await
            .expect("creates");

        let jobs = JobStore::open(JobStoreOptions {
            pools: std::sync::Arc::new(PoolRegistry::new(ConnectionStore::new(settings))),
            max_running: powview_core::config::DEFAULT_MAX_JOBS,
            retention: powview_core::config::DEFAULT_JOB_RETENTION,
        })
        .await
        .expect("the job store opens");
        let export = jobs
            .create_export(ExportJobInput {
                connection: connection.clone(),
                request: DatabaseExportRequest {
                    connection: connection.id.clone(),
                    database: source.clone(),
                    content: ExportContent::All,
                    format: BackupFormat::Sql,
                    schemas: Vec::new(),
                    tables: Vec::new(),
                },
                pg_dump: PathBuf::from(format!("{programs}/pg_dump")),
            })
            .await
            .expect("the export starts");
        let export = finished(&jobs, &export.id).await;
        let backup = jobs.download(&export.id).await.expect("reads");
        let backup = backup.expect("a finished export").file;

        let restore = jobs
            .begin_restore(RestoreJobInput {
                connection: connection.clone(),
                params: RestoreParams {
                    connection: connection.id.clone(),
                    database: copy.clone(),
                    format: BackupFormat::Sql,
                    atomic: true,
                    clean: false,
                },
                binary: PathBuf::from(format!("{programs}/psql")),
                psql: None,
            })
            .await
            .expect("the restore starts");
        let mut backup = tokio::fs::File::open(backup).await.expect("opens");
        let received = receive_upload(
            &mut backup,
            &restore.file,
            BackupFormat::Sql,
            false,
            &restore.cancel,
        )
        .await
        .expect("receives");
        assert_eq!(export.bytes, Some(received));
        jobs.upload_complete(&restore.job.id, received)
            .await
            .expect("the restore goes on");
        assert_eq!(finished(&jobs, &restore.job.id).await.bytes, Some(received));

        let mut session = connect(&registry, &connection, Some(copy)).await;
        let orders = session
            .query("SELECT id, item FROM orders ORDER BY id", &[])
            .await
            .expect("the restored table")
            .iter()
            .map(|row| {
                (
                    row.get("id").expect("a number"),
                    row.get("item").expect("a text"),
                )
            })
            .collect::<Vec<(i32, String)>>();
        assert_eq!(orders, [(1, "café".to_owned()), (2, "😀".to_owned())]);

        jobs.stop().await;
    })
    .catch_unwind()
    .await;
    for database in &databases {
        let drop = format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            quote_ident(database)
        );
        admin.execute(drop.as_str()).await.expect("drops");
    }
    if let Err(panic) = checks {
        resume_unwind(panic);
    }
}
