//! Phase 4 D job store tests: lifecycle, persistence, stop/kill, byte ranges,
//! and live export → restore round trips.
//!
//! The live tests need PostgreSQL 17 and the pg 17 client tools:
//!
//! ```text
//! docker run -d --name p4d-pg -p 127.0.0.1:55460:5432 \
//!   -e POSTGRES_USER=demo -e POSTGRES_PASSWORD=demo -e POSTGRES_DB=shop \
//!   postgres:17-alpine -c shared_preload_libraries=pg_stat_statements
//! POWVIEW_TEST_DATABASE_URL=postgres://demo:demo@127.0.0.1:55460/shop \
//! POWVIEW_TEST_PG_BIN=/home/pow/.local/pg17-client/bin \
//! P4D_TEST_PG_PASSWORD=demo \
//!   cargo test -p powview-core --test phase4_jobs
//! ```
//!
//! Without `POWVIEW_TEST_DATABASE_URL` the round-trip tests return early, so
//! the default gate needs no Docker. The stop/kill tests use a fake `pg_dump`
//! shell script and always run. Object names carry the process id and a
//! counter; every created database, schema and directory is removed, so a
//! green run leaves zero `p4d_` objects.

#[allow(dead_code)]
mod common;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use sqlx::postgres::PgPoolOptions;
use sqlx::{AssertSqlSafe, PgPool, Row};
use url::Url;

use powview_core::dump::{DatabaseExportRequest, ExportContent, ExportFormat};
use powview_core::jobs::{
    ExportJobInput, Job, JobKind, JobStatus, JobStore, JobStoreOptions, JobSummary,
    RestoreJobInput, is_active_job, is_job_id,
};
use powview_core::literal::quote_ident;
use powview_core::restore::{RestoreFormat, RestoreParams, receive_upload, restore_limit_mb};
use powview_core::types::{AiAccess, ConnectionColor, ConnectionConfig, SslMode};

static NEXT_NAME: AtomicU64 = AtomicU64::new(0);

fn name(tag: &str) -> String {
    let index = NEXT_NAME.fetch_add(1, Ordering::SeqCst);
    format!("p4d_{tag}_{}_{index}", std::process::id())
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("p4d-jobs-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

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
        managed: None,
        created_at: "2026-01-01T00:00:00.000Z".to_owned(),
        last_used_at: None,
    }
}

fn store(root: &Path, options: JobStoreOptions) -> JobStore {
    JobStore::new(JobStoreOptions {
        dir: Some(root.join("jobs")),
        ..options
    })
}

fn request(content: ExportContent, format: ExportFormat) -> DatabaseExportRequest {
    DatabaseExportRequest {
        connection: "c1".to_owned(),
        database: "shop".to_owned(),
        content,
        format,
        schemas: Vec::new(),
        tables: Vec::new(),
    }
}

fn export_input(pg_dump: &str) -> ExportJobInput {
    ExportJobInput {
        connection: connection(None),
        database: "shop".to_owned(),
        request: request(ExportContent::All, ExportFormat::Sql),
        pg_dump: pg_dump.to_owned(),
    }
}

fn restore_params(database: &str, atomic: bool) -> RestoreParams {
    RestoreParams {
        connection: "c1".to_owned(),
        database: database.to_owned(),
        format: RestoreFormat::Sql,
        atomic,
        clean: false,
    }
}

fn restore_input(binary: &str, database: &str) -> RestoreJobInput {
    RestoreJobInput {
        connection: connection(None),
        params: restore_params(database, true),
        binary: binary.to_owned(),
        psql: None,
    }
}

/// A fake tool with the given body, executable like the reference's `tool()`.
fn tool(root: &Path, name: &str, body: &str) -> String {
    let file = root.join(name);
    std::fs::write(&file, format!("#!/bin/sh\n{body}\n")).expect("tool script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).expect("tool mode");
    }
    file.to_string_lossy().into_owned()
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

async fn wait_for_pid(path: &Path) -> u32 {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            return pid;
        }
        assert!(Instant::now() < end, "the tool never wrote its pid");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_for_exit(pid: u32) {
    let end = Instant::now() + Duration::from_secs(5);
    while Path::new(&format!("/proc/{pid}")).exists() {
        assert!(Instant::now() < end, "the child process {pid} survived");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// ---------------------------------------------------------------------------
// Export jobs
// ---------------------------------------------------------------------------

#[tokio::test]
async fn export_writes_the_dump_to_a_file_and_marks_the_job_done() {
    let root = scratch("export-ok");
    let pg_dump = tool(&root, "pg_dump-ok", "printf 'hello-dump'");
    let jobs = store(&root, JobStoreOptions::default());
    let created = jobs
        .create_export(export_input(&pg_dump))
        .await
        .expect("created");
    assert_eq!(created.kind, JobKind::Export);
    // The reference starts the job synchronously, so the returned summary is
    // already running.
    assert_eq!(created.status, JobStatus::Running);
    let job = wait_for(
        &jobs,
        &created.id,
        |job| job.status == JobStatus::Done,
        Duration::from_secs(5),
    )
    .await;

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
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn export_failure_keeps_the_stderr_log_and_removes_the_partial_file() {
    let root = scratch("export-fail");
    let pg_dump = tool(
        &root,
        "pg_dump-fail",
        "printf 'partial'\necho 'pg_dump: error: boom' >&2\nexit 3",
    );
    let jobs = store(&root, JobStoreOptions::default());
    let created = jobs
        .create_export(export_input(&pg_dump))
        .await
        .expect("created");
    let job = wait_for(
        &jobs,
        &created.id,
        |job| job.status == JobStatus::Failed,
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(job.exit_code, Some(3));
    assert_eq!(job.errors, None);
    assert!(
        job.message
            .as_deref()
            .is_some_and(|message| message.contains("pg_dump failed (exit 3)")),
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
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn cancel_stops_a_running_pg_dump_and_removes_its_file() {
    let root = scratch("export-cancel");
    let pg_dump = tool(
        &root,
        "pg_dump-slow",
        "printf 'start'\nsleep 5\nprintf 'end'",
    );
    let jobs = store(&root, JobStoreOptions::default());
    let created = jobs
        .create_export(export_input(&pg_dump))
        .await
        .expect("created");
    wait_for(
        &jobs,
        &created.id,
        |job| job.status == JobStatus::Running,
        Duration::from_secs(5),
    )
    .await;

    let cancelled = jobs
        .cancel(&created.id)
        .await
        .expect("cancel")
        .expect("the job");
    assert_eq!(cancelled.status, JobStatus::Cancelled);
    jobs.stop().await;
    assert!(
        !root
            .join("jobs")
            .join(&created.id)
            .join("export.part")
            .exists()
    );
    let job = jobs.get(&created.id).await.expect("read").expect("the job");
    assert_eq!(job.status, JobStatus::Cancelled);
    assert_eq!(job.message.as_deref(), Some("The backup was cancelled."));
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn runs_one_job_at_a_time_when_max_running_is_one() {
    let root = scratch("export-queue");
    let pg_dump = tool(&root, "pg_dump-delay", "sleep 0.2\nprintf 'done'");
    let jobs = store(
        &root,
        JobStoreOptions {
            max_running: Some(1),
            ..JobStoreOptions::default()
        },
    );
    let first = jobs
        .create_export(export_input(&pg_dump))
        .await
        .expect("first");
    let mut second_input = export_input(&pg_dump);
    second_input.database = "two".to_owned();
    second_input.request.database = "two".to_owned();
    let second = jobs.create_export(second_input).await.expect("second");

    assert_eq!(first.status, JobStatus::Running);
    assert_eq!(second.status, JobStatus::Queued);
    let second_now = jobs.get(&second.id).await.expect("read").expect("the job");
    assert!(is_active_job(second_now.status));
    wait_for(
        &jobs,
        &first.id,
        |job| job.status == JobStatus::Done,
        Duration::from_secs(5),
    )
    .await;
    let second_done = wait_for(
        &jobs,
        &second.id,
        |job| job.status == JobStatus::Done,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(second_done.database, "two");
    jobs.stop().await;
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// Restore jobs
// ---------------------------------------------------------------------------

#[tokio::test]
async fn restore_runs_psql_on_the_uploaded_file_then_deletes_the_upload() {
    let root = scratch("restore-ok");
    let psql = tool(&root, "psql-ok", "echo 'restore ok' >&2");
    let jobs = store(&root, JobStoreOptions::default());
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

    let job = wait_for(
        &jobs,
        &begun.job.id,
        |job| job.status == JobStatus::Done,
        Duration::from_secs(5),
    )
    .await;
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
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn restore_failure_counts_error_lines_and_keeps_the_tool_log() {
    let root = scratch("restore-fail");
    let psql = tool(
        &root,
        "psql-fail",
        "echo 'ERROR: boom' >&2\necho 'ERROR: more' >&2\nexit 1",
    );
    let jobs = store(&root, JobStoreOptions::default());
    let begun = jobs
        .begin_restore(restore_input(&psql, "shop"))
        .await
        .expect("begun");
    std::fs::write(&begun.file, "select 1;").expect("upload file");
    jobs.upload_complete(&begun.job.id, 9)
        .await
        .expect("complete");

    let job = wait_for(
        &jobs,
        &begun.job.id,
        |job| job.status == JobStatus::Failed,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(job.errors, Some(2));
    assert_eq!(job.exit_code, Some(1));
    assert_eq!(
        job.message.as_deref(),
        Some("The restore stopped with an error. Nothing was changed.")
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
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn restore_failure_without_atomic_says_the_changes_may_stay() {
    let root = scratch("restore-fail-nonatomic");
    let psql = tool(&root, "psql-fail", "echo 'ERROR: boom' >&2\nexit 1");
    let jobs = store(&root, JobStoreOptions::default());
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

    let job = wait_for(
        &jobs,
        &begun.job.id,
        |job| job.status == JobStatus::Failed,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(job.errors, Some(1));
    assert_eq!(
        job.message.as_deref(),
        Some("The restore finished with errors.")
    );
    jobs.stop().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_failed_upload_keeps_the_job_and_its_reason() {
    let root = scratch("restore-upload-failed");
    let psql = tool(&root, "psql-never", "exit 0");
    let jobs = store(&root, JobStoreOptions::default());
    let begun = jobs
        .begin_restore(restore_input(&psql, "shop"))
        .await
        .expect("begun");
    std::fs::write(&begun.file, "partial").expect("upload file");
    jobs.upload_failed(&begun.job.id, "the client went away")
        .await
        .expect("failed");
    let job = jobs
        .get(&begun.job.id)
        .await
        .expect("read")
        .expect("the job");
    assert_eq!(job.status, JobStatus::Failed);
    assert_eq!(job.message.as_deref(), Some("the client went away"));
    assert!(!begun.file.exists());
    jobs.stop().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn cancel_during_the_upload_marks_the_job_cancelled_and_removes_the_file() {
    let root = scratch("restore-cancel");
    let psql = tool(&root, "psql-never", "exit 0");
    let jobs = store(&root, JobStoreOptions::default());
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
    let job = jobs
        .get(&begun.job.id)
        .await
        .expect("read")
        .expect("the job");
    assert_eq!(job.status, JobStatus::Cancelled);
    assert!(!begun.file.exists());
    jobs.stop().await;
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// Storage
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_job_left_running_becomes_interrupted_and_loses_its_files() {
    let root = scratch("stale");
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
    let jobs = store(&root, JobStoreOptions::default());
    let list = jobs.list().await.expect("list");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].status, JobStatus::Interrupted);
    assert_eq!(
        list[0].message.as_deref(),
        Some("pow/view stopped before the job finished.")
    );
    assert!(!dir.join("export.part").exists());
    assert!(dir.join("meta.json").exists());
    jobs.stop().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn an_unreadable_meta_folder_is_removed_and_a_finished_job_survives_a_reload() {
    let root = scratch("reload");
    // A directory with no metadata is only a job's temp files.
    std::fs::create_dir_all(
        root.join("jobs")
            .join("22222222-2222-4222-8222-222222222222"),
    )
    .expect("orphan dir");
    let pg_dump = tool(&root, "pg_dump-reload", "printf 'x'");
    let jobs = store(&root, JobStoreOptions::default());
    let created = jobs
        .create_export(export_input(&pg_dump))
        .await
        .expect("created");
    wait_for(
        &jobs,
        &created.id,
        |job| job.status == JobStatus::Done,
        Duration::from_secs(5),
    )
    .await;
    jobs.stop().await;
    assert!(
        !root
            .join("jobs")
            .join("22222222-2222-4222-8222-222222222222")
            .exists()
    );

    let reloaded = store(&root, JobStoreOptions::default());
    let list = reloaded.list().await.expect("list");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, created.id);
    assert_eq!(list[0].status, JobStatus::Done);
    let job = reloaded
        .get(&created.id)
        .await
        .expect("get")
        .expect("the job");
    assert_eq!(job.bytes, Some(1));
    reloaded.stop().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn dismiss_removes_a_finished_job_and_its_folder() {
    let root = scratch("dismiss");
    let pg_dump = tool(&root, "pg_dump-dismiss", "printf 'x'");
    let jobs = store(&root, JobStoreOptions::default());
    let created = jobs
        .create_export(export_input(&pg_dump))
        .await
        .expect("created");
    wait_for(
        &jobs,
        &created.id,
        |job| job.status == JobStatus::Done,
        Duration::from_secs(5),
    )
    .await;

    assert!(jobs.dismiss(&created.id).await.expect("dismiss"));
    assert!(jobs.get(&created.id).await.expect("get").is_none());
    assert!(jobs.list().await.expect("list").is_empty());
    assert!(!root.join("jobs").join(&created.id).exists());
    jobs.stop().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn cleanup_removes_jobs_past_their_retention_time() {
    let root = scratch("cleanup");
    let pg_dump = tool(&root, "pg_dump-clean", "printf 'x'");
    let jobs = store(
        &root,
        JobStoreOptions {
            retention_ms: Some(0),
            ..JobStoreOptions::default()
        },
    );
    let created = jobs
        .create_export(export_input(&pg_dump))
        .await
        .expect("created");
    wait_for(
        &jobs,
        &created.id,
        |job| job.status == JobStatus::Done,
        Duration::from_secs(5),
    )
    .await;

    jobs.cleanup().await.expect("cleanup");
    assert!(jobs.get(&created.id).await.expect("get").is_none());
    jobs.stop().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_running_job_cannot_be_dismissed() {
    let root = scratch("dismiss-running");
    let pg_dump = tool(&root, "pg_dump-hold", "sleep 5");
    let jobs = store(&root, JobStoreOptions::default());
    let created = jobs
        .create_export(export_input(&pg_dump))
        .await
        .expect("created");
    wait_for(
        &jobs,
        &created.id,
        |job| job.status == JobStatus::Running,
        Duration::from_secs(5),
    )
    .await;
    assert!(!jobs.dismiss(&created.id).await.expect("dismiss"));
    jobs.cancel(&created.id).await.expect("cancel");
    jobs.stop().await;
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// Stop and kill
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stop_sync_marks_the_job_interrupted_and_kills_the_child() {
    let root = scratch("stop-sync");
    let pid_file = root.join("slow.pid");
    let pg_dump = tool(
        &root,
        "pg_dump-slow",
        &format!(
            "printf 'start'\necho $$ > '{}'\nexec sleep 30",
            pid_file.display()
        ),
    );
    let jobs = store(&root, JobStoreOptions::default());
    let created = jobs
        .create_export(export_input(&pg_dump))
        .await
        .expect("created");
    wait_for(
        &jobs,
        &created.id,
        |job| job.status == JobStatus::Running,
        Duration::from_secs(5),
    )
    .await;
    let pid = wait_for_pid(&pid_file).await;

    jobs.stop_sync();
    let job = jobs.get(&created.id).await.expect("get").expect("the job");
    assert_eq!(job.status, JobStatus::Interrupted);
    assert_eq!(
        job.message.as_deref(),
        Some("pow/view stopped before the job finished.")
    );
    jobs.stop().await;
    wait_for_exit(pid).await;

    assert!(
        !root
            .join("jobs")
            .join(&created.id)
            .join("export.part")
            .exists()
    );
    let meta = std::fs::read_to_string(root.join("jobs").join(&created.id).join("meta.json"))
        .expect("meta file");
    let stored: Job = serde_json::from_str(&meta).expect("stored meta");
    assert_eq!(stored.status, JobStatus::Interrupted);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn stop_cancels_a_running_job_and_kills_the_child() {
    let root = scratch("stop");
    let pid_file = root.join("slow.pid");
    let pg_dump = tool(
        &root,
        "pg_dump-slow",
        &format!(
            "printf 'start'\necho $$ > '{}'\nexec sleep 30",
            pid_file.display()
        ),
    );
    let jobs = store(&root, JobStoreOptions::default());
    let created = jobs
        .create_export(export_input(&pg_dump))
        .await
        .expect("created");
    wait_for(
        &jobs,
        &created.id,
        |job| job.status == JobStatus::Running,
        Duration::from_secs(5),
    )
    .await;
    let pid = wait_for_pid(&pid_file).await;

    jobs.stop().await;
    wait_for_exit(pid).await;
    let job = jobs.get(&created.id).await.expect("get").expect("the job");
    assert_eq!(job.status, JobStatus::Cancelled);
    assert_eq!(job.message.as_deref(), Some("The backup was cancelled."));
    assert!(
        !root
            .join("jobs")
            .join(&created.id)
            .join("export.part")
            .exists()
    );
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// Byte ranges
// ---------------------------------------------------------------------------

#[test]
fn parse_range_matches_the_reference_vectors() {
    use powview_core::jobs_http::{ByteRange, RangeResult, parse_range};
    assert_eq!(parse_range(None, 100), RangeResult::None);
    assert_eq!(
        parse_range(Some("bytes=0-9"), 100),
        RangeResult::Satisfiable(ByteRange { start: 0, end: 9 })
    );
    assert_eq!(
        parse_range(Some("bytes=10-"), 100),
        RangeResult::Satisfiable(ByteRange { start: 10, end: 99 })
    );
    assert_eq!(
        parse_range(Some("bytes=-10"), 100),
        RangeResult::Satisfiable(ByteRange { start: 90, end: 99 })
    );
    assert_eq!(
        parse_range(Some("bytes=0-999"), 100),
        RangeResult::Satisfiable(ByteRange { start: 0, end: 99 })
    );
    assert_eq!(parse_range(Some("bytes=100-"), 100), RangeResult::Invalid);
    assert_eq!(parse_range(Some("bytes=5-4"), 100), RangeResult::Invalid);
    assert_eq!(
        parse_range(Some("bytes=0-1,3-4"), 100),
        RangeResult::Invalid
    );
    assert_eq!(parse_range(Some("bytes=-0"), 100), RangeResult::Invalid);
    assert_eq!(parse_range(Some("bytes=0-"), 0), RangeResult::Invalid);
    assert_eq!(parse_range(Some("items=0-1"), 100), RangeResult::Invalid);
}

#[test]
fn job_ids_and_summaries_keep_their_wire_shape() {
    assert!(is_job_id("11111111-1111-4111-8111-111111111111"));
    assert!(!is_job_id("../../etc/passwd"));
    let summary = JobSummary {
        id: "11111111-1111-4111-8111-111111111111".to_owned(),
        kind: JobKind::Export,
        status: JobStatus::Done,
        connection_id: "c1".to_owned(),
        connection_name: "Demo".to_owned(),
        database: "shop".to_owned(),
        format: "sql".to_owned(),
        content: Some(ExportContent::All),
        atomic: None,
        clean: None,
        created_at: "2026-01-01T00:00:00.000Z".to_owned(),
        started_at: None,
        finished_at: None,
        bytes: Some(10),
        errors: None,
        exit_code: Some(0),
        message: None,
        filename: Some("shop-20260101-0000.sql".to_owned()),
    };
    let value = serde_json::to_value(summary).expect("json");
    assert_eq!(value["connectionId"], "c1");
    assert_eq!(value["exitCode"], 0);
    assert!(value.get("log").is_none());
}

// ---------------------------------------------------------------------------
// Live: a real export job, then a restore job, then verify the rows
// ---------------------------------------------------------------------------

fn database_url() -> Option<Url> {
    let raw = std::env::var("POWVIEW_TEST_DATABASE_URL").ok()?;
    Url::parse(&raw).ok()
}

fn pg_bin(name: &str) -> Option<String> {
    let dir = std::env::var("POWVIEW_TEST_PG_BIN").ok()?;
    let path = format!("{dir}/{name}");
    Path::new(&path).exists().then_some(path)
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

fn live_connection(url: &Url) -> ConnectionConfig {
    ConnectionConfig {
        id: "p4d-live".to_owned(),
        name: "Demo".to_owned(),
        color: ConnectionColor::Blue,
        host: url.host_str().unwrap_or("127.0.0.1").to_owned(),
        port: url.port().unwrap_or(5432),
        database: "shop".to_owned(),
        user: url.username().to_owned(),
        password: None,
        password_env: Some("P4D_TEST_PG_PASSWORD".to_owned()),
        ssl: SslMode::Disable,
        read_only: false,
        production: false,
        ai_access: AiAccess::Off,
        ssh: None,
        managed: None,
        created_at: "2026-01-01T00:00:00.000Z".to_owned(),
        last_used_at: None,
    }
}

async fn create_database(pool: &PgPool, database: &str) {
    let sql = format!("CREATE DATABASE {}", quote_ident(database));
    sqlx::query(AssertSqlSafe(sql))
        .execute(pool)
        .await
        .expect("test database is created");
}

async fn drop_database(pool: &PgPool, database: &str) {
    let sql = format!(
        "DROP DATABASE IF EXISTS {} WITH (FORCE)",
        quote_ident(database)
    );
    let _ = sqlx::query(AssertSqlSafe(sql)).execute(pool).await;
}

#[tokio::test]
async fn live_export_job_round_trips_into_a_restore_job() {
    let Some(url) = database_url() else {
        return;
    };
    let (Some(pg_dump), Some(psql)) = (pg_bin("pg_dump"), pg_bin("psql")) else {
        eprintln!("skipping: set POWVIEW_TEST_PG_BIN to a directory with pg_dump and psql 17+");
        return;
    };
    if std::env::var("P4D_TEST_PG_PASSWORD").is_err() {
        eprintln!("skipping: set P4D_TEST_PG_PASSWORD to the test database password");
        return;
    }
    let Some(pool) = common::pool().await else {
        return;
    };
    let root = scratch("live-roundtrip");
    let schema = name("rr");
    let database = name("db");
    common::drop_schema(&pool, &schema).await;
    drop_database(&pool, &database).await;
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

    let jobs = store(&root, JobStoreOptions::default());
    let connection = live_connection(&url);
    let mut export_request = request(ExportContent::All, ExportFormat::Sql);
    export_request.connection = connection.id.clone();
    export_request.database = "shop".to_owned();
    export_request.schemas = vec![schema.clone()];
    let created = jobs
        .create_export(ExportJobInput {
            connection: connection.clone(),
            database: "shop".to_owned(),
            request: export_request,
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

    create_database(&pool, &database).await;
    let begun = jobs
        .begin_restore(RestoreJobInput {
            connection,
            params: restore_params(&database, true),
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
    assert_eq!(
        received,
        std::fs::metadata(&download.file).expect("size").len()
    );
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

    let restored_pool = pool_for(&url, &database).await;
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
    common::drop_schema(&pool, &schema).await;
    jobs.stop().await;
    let _ = std::fs::remove_dir_all(&root);
}
