//! Job store tests: lifecycle, persistence, stop/kill, byte ranges,
//! and live export → restore round trips.
//!
//! The live tests need a PostgreSQL server and the client tools of version 17 or newer, not older
//! than the server:
//!
//! ```text
//! docker run -d --name powview-test-jobs-pg -p 127.0.0.1:55460:5432 \
//!   -e POSTGRES_USER=demo -e POSTGRES_PASSWORD=demo -e POSTGRES_DB=shop \
//!   postgres:18-alpine -c shared_preload_libraries=pg_stat_statements
//! POWVIEW_TEST_DATABASE_URL=postgres://demo:demo@127.0.0.1:55460/shop \
//! POWVIEW_TEST_PG_BIN=/usr/lib/postgresql/19/bin \
//!   cargo test -p powview-core --test jobs
//! ```
//!
//! Without `POWVIEW_TEST_DATABASE_URL` the round-trip tests return early, so
//! the default gate needs no Docker. The stop/kill tests use a fake `pg_dump`
//! shell script and always run. Object names carry the process id and a
//! counter; every created database, schema and directory is removed, so a
//! green run leaves zero `powview_test_` objects.

mod common;

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use common::folder::Folder;
use common::program::write_script;
use common::text;
use common::wait::wait_until;
use powview_core::config::DataSettings;
use powview_core::config::{DEFAULT_JOB_RETENTION, DEFAULT_MAX_JOBS};
use powview_core::connections::pool::PoolRegistry;
use powview_core::connections::store::ConnectionStore;
use powview_core::connections::types::{AiAccess, ConnectionColor, ConnectionConfig, SslMode};
use powview_core::query::literal::quote_ident;
use powview_core::time::Timestamp;
use powview_core::transfer::dump::{DatabaseExportRequest, ExportContent};
use powview_core::transfer::format::BackupFormat;
use powview_core::transfer::jobs::{
    DismissOutcome, ExportJobInput, Job, JobKind, JobStatus, JobStore, JobStoreOptions,
    RestoreJobInput, is_active_job, is_job_id,
};
use powview_core::transfer::restore::{RestoreParams, predates_transaction_timeout};
use powview_core::transfer::upload::receive_upload;

fn connection(password_env: Option<&str>) -> ConnectionConfig {
    ConnectionConfig {
        id: "c1".to_owned(),
        name: "Demo".to_owned(),
        color: ConnectionColor::Blue,
        host: "127.0.0.1".to_owned(),
        port: 5432,
        database: "shop".to_owned(),
        user: "demo".to_owned(),
        password: None,
        password_env: password_env.map(str::to_owned),
        ssl: SslMode::Disable,
        read_only: false,
        production: false,
        ai_access: AiAccess::Off,
        ssh: None,
        managed: false,
        created_at: "2026-01-01T00:00:00.000Z".parse().expect("a time"),
        last_used_at: None,
    }
}

/// The one-slot and the default settings the tests use most.
const MAX_RUNNING: NonZeroUsize = DEFAULT_MAX_JOBS;
const ONE: NonZeroUsize = NonZeroUsize::MIN;

fn options(
    pools: Arc<PoolRegistry>,
    max_running: NonZeroUsize,
    retention: Duration,
) -> JobStoreOptions {
    JobStoreOptions {
        pools,
        max_running,
        retention,
    }
}

/// Opens a store whose files live under `root`.
async fn open_store(root: &Path, max_running: NonZeroUsize, retention: Duration) -> JobStore {
    let pools = Arc::new(PoolRegistry::new(ConnectionStore::new(
        DataSettings::in_dir(root.to_path_buf()),
    )));
    JobStore::open(options(pools, max_running, retention))
        .await
        .expect("the job store opens")
}

fn request(content: ExportContent, format: BackupFormat) -> DatabaseExportRequest {
    DatabaseExportRequest {
        connection: "c1".to_owned(),
        database: "shop".to_owned(),
        content,
        format,
        schemas: Vec::new(),
        tables: Vec::new(),
    }
}

fn export_input(pg_dump: &Path) -> ExportJobInput {
    ExportJobInput {
        connection: connection(None),
        request: request(ExportContent::All, BackupFormat::Sql),
        pg_dump: pg_dump.to_path_buf(),
    }
}

fn restore_params(database: &str, atomic: bool) -> RestoreParams {
    RestoreParams {
        connection: "c1".to_owned(),
        database: database.to_owned(),
        format: BackupFormat::Sql,
        atomic,
        clean: false,
    }
}

fn restore_input(binary: &Path, database: &str) -> RestoreJobInput {
    RestoreJobInput {
        connection: connection(None),
        params: restore_params(database, true),
        binary: binary.to_path_buf(),
        psql: None,
    }
}

/// Waits until the job satisfies `done`, and returns it.
async fn wait_for(jobs: &JobStore, id: &str, done: impl Fn(&Job) -> bool) -> Job {
    let mut last = None;
    wait_until(
        &format!("job {id} reaches the state it waits for"),
        async || {
            let job = jobs.get(id).expect("the job exists");
            let ready = done(&job);
            last = Some(job);
            ready
        },
    )
    .await;
    last.expect("the job was read")
}

/// Waits until the tool has written its process id to `path`, and returns it.
async fn wait_for_pid(path: &Path) -> u32 {
    let mut pid = None;
    wait_until("the tool writes its process id", async || {
        pid = std::fs::read_to_string(path)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok());
        pid.is_some()
    })
    .await;
    pid.expect("a process id")
}

/// Waits until the process with `pid` is gone.
async fn wait_for_exit(pid: u32) {
    let exists = format!("/proc/{pid}");
    wait_until("the child process ends", async || {
        !Path::new(&exists).exists()
    })
    .await;
}

// ---------------------------------------------------------------------------
// Export jobs
// ---------------------------------------------------------------------------

#[tokio::test]
async fn export_writes_the_dump_to_a_file_and_marks_the_job_done() {
    let folder = Folder::new("export-ok");
    let root = folder.path().to_path_buf();
    let pg_dump = write_script(&root, "pg_dump-ok", "printf 'hello-dump'");
    let jobs = open_store(&root, MAX_RUNNING, DEFAULT_JOB_RETENTION).await;
    let created = jobs
        .create_export(export_input(&pg_dump))
        .await
        .expect("created");
    assert_eq!(created.kind, JobKind::Export);
    // The job starts synchronously, so the returned summary is already
    // running.
    assert_eq!(created.status, JobStatus::Running);
    let job = wait_for(&jobs, &created.id, |job| job.status == JobStatus::Done).await;

    assert_eq!(job.kind, JobKind::Export);
    assert_eq!(job.bytes, Some(10));
    assert_eq!(job.exit_code, Some(0));
    assert!(
        job.filename
            .as_deref()
            .is_some_and(|name| name.starts_with("shop-") && name.ends_with(".sql")),
        "{:?}",
        job.filename
    );
    let download = jobs
        .download(&job.id)
        .await
        .expect("download lookup")
        .expect("a finished export");
    assert_eq!(Some(download.filename.clone()), job.filename);
    assert_eq!(
        std::fs::read_to_string(&download.file).expect("download file"),
        "hello-dump"
    );
    jobs.stop().await;
}

#[tokio::test]
async fn export_failure_keeps_the_stderr_log_and_removes_the_partial_file() {
    let folder = Folder::new("export-fail");
    let root = folder.path().to_path_buf();
    let pg_dump = write_script(
        &root,
        "pg_dump-fail",
        "printf 'partial'\necho 'pg_dump: error: boom' >&2\nexit 3",
    );
    let jobs = open_store(&root, MAX_RUNNING, DEFAULT_JOB_RETENTION).await;
    let created = jobs
        .create_export(export_input(&pg_dump))
        .await
        .expect("created");
    let job = wait_for(&jobs, &created.id, |job| job.status == JobStatus::Failed).await;

    assert_eq!(job.exit_code, Some(3));
    assert_eq!(job.errors, None);
    assert!(
        job.message.as_deref().is_some_and(|message| {
            message == "pg_dump exited with code 3: pg_dump: error: boom"
        }),
        "{:?}",
        job.message
    );
    assert!(
        job.log
            .as_deref()
            .is_some_and(|log| log.contains("pg_dump: error: boom")),
        "{:?}",
        job.log
    );
    assert!(jobs.download(&job.id).await.expect("download").is_none());
    assert!(!root.join("jobs").join(&job.id).join("export.part").exists());
    jobs.stop().await;
}

#[tokio::test]
async fn cancel_stops_a_running_pg_dump_and_removes_its_file() {
    let folder = Folder::new("export-cancel");
    let root = folder.path().to_path_buf();
    let pid_file = root.join("slow.pid");
    let pg_dump = write_script(
        &root,
        "pg_dump-slow",
        &format!(
            "printf 'start'\necho $$ > '{}'\nexec sleep 30",
            pid_file.display()
        ),
    );
    let jobs = open_store(&root, MAX_RUNNING, DEFAULT_JOB_RETENTION).await;
    let created = jobs
        .create_export(export_input(&pg_dump))
        .await
        .expect("created");
    wait_for(&jobs, &created.id, |job| job.status == JobStatus::Running).await;
    let pid = wait_for_pid(&pid_file).await;

    let cancelled = jobs
        .cancel(&created.id)
        .await
        .expect("cancel")
        .expect("the job");
    assert_eq!(cancelled.status, JobStatus::Cancelled);
    // The cancel stops the tool itself, not only the job.
    wait_for_exit(pid).await;
    jobs.stop().await;
    assert!(
        !root
            .join("jobs")
            .join(&created.id)
            .join("export.part")
            .exists()
    );
    let job = jobs.get(&created.id).expect("the job");
    assert_eq!(job.status, JobStatus::Cancelled);
    assert_eq!(job.message.as_deref(), Some("The backup was cancelled."));
}

#[tokio::test]
async fn runs_one_job_at_a_time_when_max_running_is_one() {
    let folder = Folder::new("export-queue");
    let root = folder.path().to_path_buf();
    let pg_dump = write_script(&root, "pg_dump-delay", "sleep 0.2\nprintf 'done'");
    let jobs = open_store(&root, ONE, DEFAULT_JOB_RETENTION).await;
    let first = jobs
        .create_export(export_input(&pg_dump))
        .await
        .expect("first");
    let mut second_input = export_input(&pg_dump);
    second_input.request.database = "two".to_owned();
    let second = jobs.create_export(second_input).await.expect("second");

    assert_eq!(first.status, JobStatus::Running);
    assert_eq!(second.status, JobStatus::Queued);
    let second_now = jobs.get(&second.id).expect("the job");
    assert!(is_active_job(second_now.status));
    wait_for(&jobs, &first.id, |job| job.status == JobStatus::Done).await;
    let second_done = wait_for(&jobs, &second.id, |job| job.status == JobStatus::Done).await;
    assert_eq!(second_done.database, "two");
    jobs.stop().await;
}

// ---------------------------------------------------------------------------
// Restore jobs
// ---------------------------------------------------------------------------

#[tokio::test]
async fn restore_runs_psql_on_the_uploaded_file_then_deletes_the_upload() {
    let folder = Folder::new("restore-ok");
    let root = folder.path().to_path_buf();
    let psql = write_script(&root, "psql-ok", "echo 'restore ok' >&2");
    let jobs = open_store(&root, MAX_RUNNING, DEFAULT_JOB_RETENTION).await;
    let begun = jobs
        .begin_restore(restore_input(&psql, "shop"))
        .await
        .expect("begun");
    assert_eq!(begun.job.status, JobStatus::Uploading);
    assert!(begun.job.atomic.is_some_and(|atomic| atomic));
    std::fs::write(&begun.file, "select 1;").expect("upload file");
    let queued = jobs
        .upload_complete(&begun.job.id, 9)
        .await
        .expect("complete")
        .expect("the job");
    assert_eq!(queued.status, JobStatus::Running);

    let job = wait_for(&jobs, &begun.job.id, |job| job.status == JobStatus::Done).await;
    assert_eq!(job.kind, JobKind::Restore);
    assert_eq!(job.errors, Some(0));
    assert_eq!(job.bytes, Some(9));
    assert!(
        job.log
            .as_deref()
            .is_some_and(|log| log.contains("restore ok")),
        "{:?}",
        job.log
    );
    assert!(!begun.file.exists());
    jobs.stop().await;
}

#[tokio::test]
async fn restore_failure_counts_error_lines_and_keeps_the_tool_log() {
    let folder = Folder::new("restore-fail");
    let root = folder.path().to_path_buf();
    let psql = write_script(
        &root,
        "psql-fail",
        "echo 'ERROR: boom' >&2\necho 'ERROR: more' >&2\nexit 1",
    );
    let jobs = open_store(&root, MAX_RUNNING, DEFAULT_JOB_RETENTION).await;
    let begun = jobs
        .begin_restore(restore_input(&psql, "shop"))
        .await
        .expect("begun");
    std::fs::write(&begun.file, "select 1;").expect("upload file");
    jobs.upload_complete(&begun.job.id, 9)
        .await
        .expect("complete");

    let job = wait_for(&jobs, &begun.job.id, |job| job.status == JobStatus::Failed).await;
    assert_eq!(job.errors, Some(2));
    assert_eq!(job.exit_code, Some(1));
    assert_eq!(
        job.message.as_deref(),
        Some("The restore stopped with an error. Nothing was changed. First error: ERROR: boom")
    );
    assert!(
        job.log
            .as_deref()
            .is_some_and(|log| log.contains("ERROR: boom")),
        "{:?}",
        job.log
    );
    assert!(!begun.file.exists());
    jobs.stop().await;
}

#[tokio::test]
async fn restore_failure_without_atomic_says_the_changes_may_stay() {
    let folder = Folder::new("restore-fail-nonatomic");
    let root = folder.path().to_path_buf();
    let psql = write_script(&root, "psql-fail", "echo 'ERROR: boom' >&2\nexit 1");
    let jobs = open_store(&root, MAX_RUNNING, DEFAULT_JOB_RETENTION).await;
    let begun = jobs
        .begin_restore(RestoreJobInput {
            connection: connection(None),
            params: restore_params("shop", false),
            binary: psql,
            psql: None,
        })
        .await
        .expect("begun");
    std::fs::write(&begun.file, "select 1;").expect("upload file");
    jobs.upload_complete(&begun.job.id, 9)
        .await
        .expect("complete");

    let job = wait_for(&jobs, &begun.job.id, |job| job.status == JobStatus::Failed).await;
    assert_eq!(job.errors, Some(1));
    assert_eq!(
        job.message.as_deref(),
        Some(
            "The restore finished with errors. Some changes may have been applied. First error: ERROR: boom"
        )
    );
    jobs.stop().await;
}

#[tokio::test]
async fn a_failed_upload_keeps_the_job_and_its_reason() {
    let folder = Folder::new("restore-upload-failed");
    let root = folder.path().to_path_buf();
    let psql = write_script(&root, "psql-never", "exit 0");
    let jobs = open_store(&root, MAX_RUNNING, DEFAULT_JOB_RETENTION).await;
    let begun = jobs
        .begin_restore(restore_input(&psql, "shop"))
        .await
        .expect("begun");
    std::fs::write(&begun.file, "partial").expect("upload file");
    jobs.upload_failed(&begun.job.id, "the client went away")
        .await
        .expect("failed");
    let job = jobs.get(&begun.job.id).expect("the job");
    assert_eq!(job.status, JobStatus::Failed);
    assert_eq!(job.message.as_deref(), Some("the client went away"));
    assert!(!begun.file.exists());
    jobs.stop().await;
}

#[tokio::test]
async fn cancel_during_the_upload_marks_the_job_cancelled_and_removes_the_file() {
    let folder = Folder::new("restore-cancel");
    let root = folder.path().to_path_buf();
    let psql = write_script(&root, "psql-never", "exit 0");
    let jobs = open_store(&root, MAX_RUNNING, DEFAULT_JOB_RETENTION).await;
    let begun = jobs
        .begin_restore(restore_input(&psql, "shop"))
        .await
        .expect("begun");
    std::fs::write(&begun.file, "partial upload").expect("upload file");
    let cancelled = jobs
        .cancel(&begun.job.id)
        .await
        .expect("cancel")
        .expect("the job");
    assert_eq!(cancelled.status, JobStatus::Cancelled);
    jobs.upload_failed(&begun.job.id, "the client went away")
        .await
        .expect("failed");
    let job = jobs.get(&begun.job.id).expect("the job");
    assert_eq!(job.status, JobStatus::Cancelled);
    assert!(!begun.file.exists());
    jobs.stop().await;
}

// ---------------------------------------------------------------------------
// Storage
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_job_left_running_becomes_interrupted_and_loses_its_files() {
    let folder = Folder::new("stale");
    let root = folder.path().to_path_buf();
    let id = "11111111-1111-4111-8111-111111111111";
    let dir = root.join("jobs").join(id);
    std::fs::create_dir_all(&dir).expect("job dir");
    std::fs::write(
        dir.join("meta.json"),
        r#"{
  "id": "11111111-1111-4111-8111-111111111111",
  "kind": "export",
  "status": "running",
  "connectionId": "c1",
  "connectionName": "Demo",
  "database": "shop",
  "format": "sql",
  "createdAt": "2026-01-01T00:00:00.000Z",
  "startedAt": "2026-01-01T00:00:01.000Z",
  "filename": "shop.sql"
}"#,
    )
    .expect("meta");
    std::fs::write(dir.join("export.part"), "partial").expect("part");
    let jobs = open_store(&root, MAX_RUNNING, DEFAULT_JOB_RETENTION).await;
    let list = jobs.list();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].status, JobStatus::Interrupted);
    assert_eq!(
        list[0].message.as_deref(),
        Some("pow/view stopped before the job finished.")
    );
    assert!(!dir.join("export.part").exists());
    assert!(dir.join("meta.json").exists());
    jobs.stop().await;
}

#[tokio::test]
async fn an_unreadable_meta_folder_is_removed_and_a_finished_job_survives_a_reload() {
    let folder = Folder::new("reload");
    let root = folder.path().to_path_buf();
    // A directory with no metadata is only a job's temp files.
    std::fs::create_dir_all(
        root.join("jobs")
            .join("22222222-2222-4222-8222-222222222222"),
    )
    .expect("orphan dir");
    let pg_dump = write_script(&root, "pg_dump-reload", "printf 'x'");
    let jobs = open_store(&root, MAX_RUNNING, DEFAULT_JOB_RETENTION).await;
    let created = jobs
        .create_export(export_input(&pg_dump))
        .await
        .expect("created");
    wait_for(&jobs, &created.id, |job| job.status == JobStatus::Done).await;
    jobs.stop().await;
    assert!(
        !root
            .join("jobs")
            .join("22222222-2222-4222-8222-222222222222")
            .exists()
    );

    let reloaded = open_store(&root, MAX_RUNNING, DEFAULT_JOB_RETENTION).await;
    let list = reloaded.list();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, created.id);
    assert_eq!(list[0].status, JobStatus::Done);
    let job = reloaded.get(&created.id).expect("the job");
    assert_eq!(job.bytes, Some(1));
    reloaded.stop().await;
}

#[tokio::test]
async fn dismiss_removes_a_finished_job_and_its_folder() {
    let folder = Folder::new("dismiss");
    let root = folder.path().to_path_buf();
    let pg_dump = write_script(&root, "pg_dump-dismiss", "printf 'x'");
    let jobs = open_store(&root, MAX_RUNNING, DEFAULT_JOB_RETENTION).await;
    let created = jobs
        .create_export(export_input(&pg_dump))
        .await
        .expect("created");
    wait_for(&jobs, &created.id, |job| job.status == JobStatus::Done).await;

    assert_eq!(
        jobs.dismiss(&created.id).await.expect("dismiss"),
        DismissOutcome::Removed
    );
    assert!(jobs.get(&created.id).is_none());
    assert!(jobs.list().is_empty());
    assert!(!root.join("jobs").join(&created.id).exists());
    jobs.stop().await;
}

#[tokio::test]
async fn dismiss_tells_an_unknown_job_from_a_running_one() {
    let folder = Folder::new("dismiss-unknown");
    let root = folder.path().to_path_buf();
    let jobs = open_store(&root, MAX_RUNNING, DEFAULT_JOB_RETENTION).await;
    assert_eq!(
        jobs.dismiss("01234567-89ab-cdef-0123-456789abcdef")
            .await
            .expect("dismiss"),
        DismissOutcome::NotFound
    );
    jobs.stop().await;
}

#[tokio::test]
async fn cleanup_removes_jobs_past_their_retention_time() {
    let folder = Folder::new("cleanup");
    let root = folder.path().to_path_buf();
    let pg_dump = write_script(&root, "pg_dump-clean", "printf 'x'");
    let jobs = open_store(&root, MAX_RUNNING, Duration::ZERO).await;
    let created = jobs
        .create_export(export_input(&pg_dump))
        .await
        .expect("created");
    wait_for(&jobs, &created.id, |job| job.status == JobStatus::Done).await;

    jobs.cleanup().await;
    assert!(jobs.get(&created.id).is_none());
    jobs.stop().await;
}

#[tokio::test]
async fn a_running_job_cannot_be_dismissed() {
    let folder = Folder::new("dismiss-running");
    let root = folder.path().to_path_buf();
    let pg_dump = write_script(&root, "pg_dump-hold", "sleep 5");
    let jobs = open_store(&root, MAX_RUNNING, DEFAULT_JOB_RETENTION).await;
    let created = jobs
        .create_export(export_input(&pg_dump))
        .await
        .expect("created");
    wait_for(&jobs, &created.id, |job| job.status == JobStatus::Running).await;
    assert_eq!(
        jobs.dismiss(&created.id).await.expect("dismiss"),
        DismissOutcome::NotFinished
    );
    jobs.cancel(&created.id).await.expect("cancel");
    jobs.stop().await;
}

// ---------------------------------------------------------------------------
// Stop and kill
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stop_marks_the_job_interrupted_and_kills_the_child() {
    let folder = Folder::new("stop-interrupts");
    let root = folder.path().to_path_buf();
    let pid_file = root.join("slow.pid");
    let pg_dump = write_script(
        &root,
        "pg_dump-slow",
        &format!(
            "printf 'start'\necho $$ > '{}'\nexec sleep 30",
            pid_file.display()
        ),
    );
    let jobs = open_store(&root, MAX_RUNNING, DEFAULT_JOB_RETENTION).await;
    let created = jobs
        .create_export(export_input(&pg_dump))
        .await
        .expect("created");
    wait_for(&jobs, &created.id, |job| job.status == JobStatus::Running).await;
    let pid = wait_for_pid(&pid_file).await;

    jobs.stop().await;
    wait_for_exit(pid).await;
    // A stop is not a cancel: the job says it was interrupted by the shutdown.
    let job = jobs.get(&created.id).expect("the job");
    assert_eq!(job.status, JobStatus::Interrupted);
    assert_eq!(
        job.message.as_deref(),
        Some("pow/view stopped before the job finished.")
    );
    assert!(
        !root
            .join("jobs")
            .join(&created.id)
            .join("export.part")
            .exists()
    );
    assert_eq!(
        read_stored(&root, &created.id).status,
        JobStatus::Interrupted
    );
}

// ---------------------------------------------------------------------------
// Records and start-up
// ---------------------------------------------------------------------------

#[test]
fn job_ids_and_records_keep_their_wire_shape() {
    assert!(is_job_id("11111111-1111-4111-8111-111111111111"));
    assert!(!is_job_id("../../etc/passwd"));
    let job = Job {
        id: "11111111-1111-4111-8111-111111111111".to_owned(),
        kind: JobKind::Export,
        status: JobStatus::Done,
        connection_id: "c1".to_owned(),
        connection_name: "Demo".to_owned(),
        database: "shop".to_owned(),
        format: BackupFormat::Sql,
        content: Some(ExportContent::All),
        atomic: None,
        clean: None,
        created_at: "2026-01-01T00:00:00.000Z".parse().expect("a time"),
        started_at: None,
        finished_at: None,
        bytes: Some(10),
        errors: None,
        exit_code: Some(0),
        message: None,
        filename: Some("shop-20260101-0000.sql".to_owned()),
        log: Some("hidden".to_owned()),
    };
    let value = serde_json::to_value(job.clone().without_log()).expect("json");
    assert_eq!(value["connectionId"], "c1");
    assert_eq!(value["exitCode"], 0);
    assert_eq!(value["content"], "all");
    assert!(value.get("log").is_none());
    assert!(value.get("startedAt").is_none());
    assert_eq!(serde_json::to_value(&job).expect("json")["log"], "hidden");
}

/// Reads the record a store wrote to disk.
fn read_stored(root: &Path, id: &str) -> Job {
    let meta =
        std::fs::read_to_string(root.join("jobs").join(id).join("meta.json")).expect("meta file");
    serde_json::from_str(&meta).expect("stored meta")
}

/// A finished export record, as a previous process would have written it.
fn finished_meta(id: &str, filename: &str) -> String {
    format!(
        r#"{{
  "id": "{id}",
  "kind": "export",
  "status": "done",
  "connectionId": "c1",
  "connectionName": "Demo",
  "database": "shop",
  "format": "sql",
  "content": "all",
  "createdAt": "2026-01-01T00:00:00.000Z",
  "startedAt": "2026-01-01T00:00:01.000Z",
  "finishedAt": "2026-01-01T00:00:02.000Z",
  "filename": "{filename}",
  "bytes": 4,
  "exitCode": 0
}}"#
    )
}

#[tokio::test]
async fn a_broken_meta_file_keeps_its_folder_and_the_other_jobs_load() {
    let folder = Folder::new("broken-meta");
    let root = folder.path().to_path_buf();
    let broken = "33333333-3333-4333-8333-333333333333";
    let good = "44444444-4444-4444-8444-444444444444";
    let broken_dir = root.join("jobs").join(broken);
    std::fs::create_dir_all(&broken_dir).expect("job folder");
    std::fs::write(broken_dir.join("meta.json"), "{ not json").expect("meta");
    std::fs::write(broken_dir.join("dump.sql"), "a backup").expect("backup");
    let good_dir = root.join("jobs").join(good);
    std::fs::create_dir_all(&good_dir).expect("job folder");
    std::fs::write(good_dir.join("meta.json"), finished_meta(good, "shop.sql")).expect("meta");
    std::fs::write(good_dir.join("shop.sql"), "dump").expect("backup");

    // Every finished job is kept, so the old record stays in the list.
    let jobs = open_store(&root, MAX_RUNNING, Duration::MAX).await;
    let listed: Vec<String> = jobs.list().into_iter().map(|job| job.id).collect();
    assert_eq!(listed, [good]);
    assert_eq!(
        std::fs::read_to_string(broken_dir.join("meta.json")).expect("the record is kept"),
        "{ not json"
    );
    assert!(broken_dir.join("dump.sql").exists(), "the backup is kept");
    assert!(jobs.get(broken).is_none());
    jobs.stop().await;
}

#[tokio::test]
async fn a_record_with_an_unknown_format_is_kept_like_a_broken_one() {
    let folder = Folder::new("unknown-format");
    let root = folder.path().to_path_buf();
    let unknown = "77777777-7777-4777-8777-777777777777";
    let good = "88888888-8888-4888-8888-888888888888";
    let unknown_dir = root.join("jobs").join(unknown);
    std::fs::create_dir_all(&unknown_dir).expect("job folder");
    let record =
        finished_meta(unknown, "shop.sql").replace("\"format\": \"sql\"", "\"format\": \"zip\"");
    assert!(record.contains("\"format\": \"zip\""));
    std::fs::write(unknown_dir.join("meta.json"), &record).expect("meta");
    std::fs::write(unknown_dir.join("shop.sql"), "a backup").expect("backup");
    let good_dir = root.join("jobs").join(good);
    std::fs::create_dir_all(&good_dir).expect("job folder");
    std::fs::write(good_dir.join("meta.json"), finished_meta(good, "shop.sql")).expect("meta");
    std::fs::write(good_dir.join("shop.sql"), "dump").expect("backup");

    let jobs = open_store(&root, MAX_RUNNING, Duration::MAX).await;
    let listed: Vec<String> = jobs.list().into_iter().map(|job| job.id).collect();
    assert_eq!(listed, [good]);
    assert_eq!(
        std::fs::read_to_string(unknown_dir.join("meta.json")).expect("the record is kept"),
        record
    );
    assert!(unknown_dir.join("shop.sql").exists(), "the backup is kept");
    assert!(jobs.get(unknown).is_none());
    jobs.stop().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_record_that_cannot_be_written_at_start_does_not_stop_the_load() {
    use std::os::unix::fs::PermissionsExt;

    let folder = Folder::new("unwritable-meta");
    let root = folder.path().to_path_buf();
    let stuck = "55555555-5555-4555-8555-555555555555";
    let good = "66666666-6666-4666-8666-666666666666";
    let stuck_dir = root.join("jobs").join(stuck);
    std::fs::create_dir_all(&stuck_dir).expect("job folder");
    std::fs::write(
        stuck_dir.join("meta.json"),
        finished_meta(stuck, "shop.sql")
            .replace("\"done\"", "\"running\"")
            .replace("\"finishedAt\": \"2026-01-01T00:00:02.000Z\",", ""),
    )
    .expect("meta");
    let good_dir = root.join("jobs").join(good);
    std::fs::create_dir_all(&good_dir).expect("job folder");
    std::fs::write(good_dir.join("meta.json"), finished_meta(good, "shop.sql")).expect("meta");
    // Read-only: the record can be read, but the write of the interrupted state fails.
    std::fs::set_permissions(&stuck_dir, std::fs::Permissions::from_mode(0o500))
        .expect("read-only folder");

    let jobs = open_store(&root, MAX_RUNNING, Duration::MAX).await;
    std::fs::set_permissions(&stuck_dir, std::fs::Permissions::from_mode(0o700))
        .expect("writable again");
    let mut listed: Vec<String> = jobs.list().into_iter().map(|job| job.id).collect();
    listed.sort();
    assert_eq!(listed, [stuck, good]);
    assert_eq!(
        jobs.get(stuck).expect("the job").status,
        JobStatus::Interrupted
    );
    assert_eq!(jobs.get(good).expect("the job").status, JobStatus::Done);
    jobs.stop().await;
}

#[tokio::test]
async fn queued_jobs_start_in_the_order_they_were_created() {
    let folder = Folder::new("order");
    let root = folder.path().to_path_buf();
    let pg_dump = write_script(&root, "pg_dump-order", "sleep 0.1\nprintf 'x'");
    let jobs = open_store(&root, ONE, DEFAULT_JOB_RETENTION).await;
    let mut ids = Vec::new();
    for (index, database) in ["one", "two", "three"].into_iter().enumerate() {
        let mut input = export_input(&pg_dump);
        input.request.database = database.to_owned();
        let created = jobs.create_export(input).await.expect("created");
        let expected = if index == 0 {
            JobStatus::Running
        } else {
            JobStatus::Queued
        };
        assert_eq!(created.status, expected, "job {index}");
        ids.push(created.id);
    }
    for id in &ids {
        wait_for(&jobs, id, |job| job.status == JobStatus::Done).await;
    }
    let started: Vec<Timestamp> = ids
        .iter()
        .map(|id| jobs.get(id).expect("the job").started_at.expect("started"))
        .collect();
    let mut sorted = started.clone();
    sorted.sort();
    assert_eq!(started, sorted, "the first created job started first");
    jobs.stop().await;
}

#[tokio::test]
async fn a_cancel_during_progress_writes_stays_cancelled_after_a_restart() {
    let folder = Folder::new("cancel-progress");
    let root = folder.path().to_path_buf();
    // Writes 64 KiB chunks for about four seconds, so the progress is written more than once.
    let pg_dump = write_script(
        &root,
        "pg_dump-progress",
        "i=0\nwhile [ $i -lt 200 ]; do head -c 65536 /dev/zero; sleep 0.02; i=$((i+1)); done",
    );
    let jobs = open_store(&root, MAX_RUNNING, DEFAULT_JOB_RETENTION).await;
    let created = jobs
        .create_export(export_input(&pg_dump))
        .await
        .expect("created");
    wait_for(&jobs, &created.id, |job| {
        job.bytes.is_some_and(|bytes| bytes > 0)
    })
    .await;
    // The first progress write is at once, and the next one comes a second later. Wait for that
    // second write, so the cancel lands between two writes of progress.
    let mut first = 0;
    wait_until("the first progress is written", async || {
        first = read_stored(&root, &created.id).bytes.unwrap_or(0);
        first > 0
    })
    .await;
    wait_until("the progress is written again", async || {
        read_stored(&root, &created.id).bytes.unwrap_or(0) > first
    })
    .await;
    let cancelled = jobs
        .cancel(&created.id)
        .await
        .expect("cancel")
        .expect("the job");
    assert_eq!(cancelled.status, JobStatus::Cancelled);
    jobs.stop().await;

    let reopened = open_store(&root, MAX_RUNNING, DEFAULT_JOB_RETENTION).await;
    assert_eq!(
        reopened.get(&created.id).expect("the job").status,
        JobStatus::Cancelled
    );
    assert_eq!(read_stored(&root, &created.id).status, JobStatus::Cancelled);
    reopened.stop().await;
}

#[tokio::test]
async fn a_stop_interrupts_a_running_job_and_a_waiting_one() {
    let folder = Folder::new("stop-two");
    let root = folder.path().to_path_buf();
    let pid_file = root.join("slow.pid");
    let slow = write_script(
        &root,
        "pg_dump-slow",
        &format!(
            "printf 'start'\necho $$ > '{}'\nexec sleep 30",
            pid_file.display()
        ),
    );
    let jobs = open_store(&root, ONE, DEFAULT_JOB_RETENTION).await;
    let running = jobs
        .create_export(export_input(&slow))
        .await
        .expect("running");
    let mut waiting_input = export_input(&slow);
    waiting_input.request.database = "two".to_owned();
    let waiting = jobs.create_export(waiting_input).await.expect("waiting");
    assert_eq!(waiting.status, JobStatus::Queued);
    wait_for(&jobs, &running.id, |job| job.status == JobStatus::Running).await;
    let pid = wait_for_pid(&pid_file).await;

    jobs.stop().await;
    wait_for_exit(pid).await;

    let reopened = open_store(&root, ONE, DEFAULT_JOB_RETENTION).await;
    for id in [&running.id, &waiting.id] {
        assert_eq!(
            reopened.get(id).expect("the job").status,
            JobStatus::Interrupted,
            "{id}"
        );
        assert_eq!(read_stored(&root, id).status, JobStatus::Interrupted);
    }
    reopened.stop().await;
}

// ---------------------------------------------------------------------------
// Live: a real export job, then a restore job, then verify the rows
// ---------------------------------------------------------------------------

fn pg_bin(name: &str) -> Option<PathBuf> {
    let dir = std::env::var("POWVIEW_TEST_PG_BIN").ok()?;
    let path = PathBuf::from(dir).join(name);
    path.exists().then_some(path)
}

#[tokio::test]
async fn live_export_job_round_trips_into_a_restore_job() {
    let Some(pool) = common::pool() else {
        return;
    };
    let (Some(pg_dump), Some(psql)) = (pg_bin("pg_dump"), pg_bin("psql")) else {
        eprintln!("skipping: set POWVIEW_TEST_PG_BIN to a directory with pg_dump and psql 17+");
        return;
    };
    let schema = common::unique_name("rr");
    let database = common::database("db")
        .await
        .expect("the test database is created");
    common::run(
        &pool,
        &format!(
            "CREATE SCHEMA {schema}; CREATE TABLE {}.orders (id integer PRIMARY KEY, item text NOT NULL); \
             INSERT INTO {}.orders VALUES (1, 'apples'), (2, 'café'), (3, '😀');",
            quote_ident(&schema),
            quote_ident(&schema)
        ),
    )
    .await;

    let folder = common::folder::Folder::new("live-roundtrip");
    let settings = folder.settings();
    let connection = common::connection(&settings).expect("the test database is configured");
    let database_name = connection.database.clone();
    let jobs = JobStore::open(options(
        Arc::new(PoolRegistry::new(ConnectionStore::new(settings.clone()))),
        MAX_RUNNING,
        DEFAULT_JOB_RETENTION,
    ))
    .await
    .expect("the job store opens");
    let mut export_request = request(ExportContent::All, BackupFormat::Sql);
    export_request.connection = connection.id.clone();
    export_request.database = database_name.clone();
    export_request.schemas = vec![schema.clone()];
    let created = jobs
        .create_export(ExportJobInput {
            connection: connection.clone(),
            request: export_request,
            pg_dump: pg_dump.clone(),
        })
        .await
        .expect("export job");
    let export = wait_for(&jobs, &created.id, |job| {
        job.status == JobStatus::Done || job.status == JobStatus::Failed
    })
    .await;
    assert_eq!(
        export.status,
        JobStatus::Done,
        "export failed: {:?}",
        export.message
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

    let begun = jobs
        .begin_restore(RestoreJobInput {
            connection,
            params: restore_params(&database, true),
            binary: psql,
            psql: None,
        })
        .await
        .expect("restore job");
    // pg_dump 17 writes a setting that older servers do not know.
    let drop_timeout = predates_transaction_timeout(&pool)
        .await
        .expect("the version is read");
    let mut reader = tokio::fs::File::open(&download.file)
        .await
        .expect("dump opens");
    let received = receive_upload(
        &mut reader,
        &begun.file,
        BackupFormat::Sql,
        drop_timeout,
        &begun.cancel,
    )
    .await
    .expect("upload received");
    assert_eq!(
        received,
        std::fs::metadata(&begun.file).expect("size").len()
    );
    jobs.upload_complete(&begun.job.id, received)
        .await
        .expect("upload complete");
    let restore = wait_for(&jobs, &begun.job.id, |job| {
        job.status == JobStatus::Done || job.status == JobStatus::Failed
    })
    .await;
    assert_eq!(
        restore.status,
        JobStatus::Done,
        "restore failed: {:?} log: {:?}",
        restore.message,
        restore.log
    );

    let restored_pool = common::pool_for(&database).expect("the test database is configured");
    let sql = format!(
        "SELECT id, item FROM {}.orders ORDER BY id",
        quote_ident(&schema)
    );
    let rows = common::rows(&restored_pool, &sql).await;
    assert_eq!(
        rows,
        [
            [text("1"), text("apples")],
            [text("2"), text("café")],
            [text("3"), text("😀")]
        ]
    );
    drop(restored_pool);

    common::drop_database(&database).await;
    common::drop_schema(&pool, &schema).await;
    jobs.stop().await;
}
