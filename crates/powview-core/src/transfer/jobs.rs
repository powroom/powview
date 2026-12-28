//! Background backups and restores: the job records and the on-disk store.
//!
//! A job owns its child process and its files; closing the browser only stops watching it. Its
//! record lives in `$POWVIEW_DATA_DIR/jobs/<id>/meta.json`, so the jobs panel lists the job after a
//! reload of the page and after a restart of the server.
//!
//! The store is polling based: the HTTP routes list and read jobs instead of streaming progress.
//! Each job runs in one task on a [`TaskTracker`]. The tasks share a [`Semaphore`] with one permit
//! per running tool. Each job has a [`CancellationToken`] that is a child of the store's token, so
//! cancelling a job, or stopping the store, ends its tool.
//!
//! Every write of `meta.json` runs under one lock and reads the job's state at the time of the
//! write. The file therefore always holds the newest state, even when writes race.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use chrono::{Local, TimeDelta, Utc};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinError;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::error;
use uuid::Uuid;

use crate::connections::pool::PoolRegistry;
use crate::connections::types::ConnectionConfig;
use crate::json_file::{self, FileError};
use crate::postgres::ConnectOptions;
use crate::time::Timestamp;
use crate::transfer::dump::{
    DatabaseExportRequest, ExportContent, build_dump_plan, export_filename, run_dump,
};
use crate::transfer::format::BackupFormat;
use crate::transfer::log_tail::{SharedTally, new_shared_tally};
use crate::transfer::pg_target::Target;
use crate::transfer::restore::{
    RestoreParams, RestoreRunPlan, build_restore_plan, build_script_restore_plan, run_restore,
    tidy_log,
};

// ---------------------------------------------------------------------------
// Shared types and constants
// ---------------------------------------------------------------------------

/// What a job does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobKind {
    /// A `pg_dump` backup.
    Export,
    /// A restore of an uploaded file.
    Restore,
}

/// Where a job is in its lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobStatus {
    /// The restore file is still arriving.
    Uploading,
    /// Waiting for a free running slot.
    Queued,
    /// The tool is running.
    Running,
    /// The job finished successfully.
    Done,
    /// The job failed.
    Failed,
    /// The job was cancelled.
    Cancelled,
    /// The server stopped before the job finished.
    Interrupted,
}

/// One job record. `meta.json` stores it, and the API returns it.
///
/// A field that is not set is left out of the JSON. A `null` in the stored file counts as not set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    /// The UUID of the job.
    pub id: String,
    /// The job kind.
    pub kind: JobKind,
    /// Where the job is in its lifecycle.
    pub status: JobStatus,
    /// The connection id.
    pub connection_id: String,
    /// The connection name when the job was created; it may be renamed later.
    pub connection_name: String,
    /// The database name.
    pub database: String,
    /// The dump format: `sql`, `sql-gz` or `custom`.
    pub format: BackupFormat,
    /// Exports only: what the backup holds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<ExportContent>,
    /// Restores only: one transaction, so an error undoes everything.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub atomic: Option<bool>,
    /// Restores only: `pg_restore --clean --if-exists`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clean: Option<bool>,
    /// Creation time, as an RFC 3339 UTC string with milliseconds.
    pub created_at: Timestamp,
    /// The download name of a finished export.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    /// When the tool started, in the same format.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<Timestamp>,
    /// Bytes written by `pg_dump`, or the uploaded file size.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// Error lines in the tool's stderr, for a restore.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub errors: Option<u64>,
    /// The tool's exit code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    /// Why the job failed, was cancelled or was interrupted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// When the job finished, in the same format.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<Timestamp>,
    /// The end of the tool's stderr.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log: Option<String>,
}

impl Job {
    /// The record of a new job: queued now, with nothing to report yet.
    fn new(
        id: String,
        kind: JobKind,
        connection: &ConnectionConfig,
        database: &str,
        format: BackupFormat,
    ) -> Self {
        Self {
            id,
            kind,
            status: JobStatus::Queued,
            connection_id: connection.id.clone(),
            connection_name: connection.name.clone(),
            database: database.to_owned(),
            format,
            content: None,
            atomic: None,
            clean: None,
            created_at: Timestamp::now(),
            filename: None,
            started_at: None,
            finished_at: None,
            bytes: None,
            errors: None,
            exit_code: None,
            message: None,
            log: None,
        }
    }

    /// The record without its log, which can be large. The list and the responses
    /// that do not need the log use it.
    pub fn without_log(mut self) -> Self {
        self.log = None;
        self
    }

    /// The record as it is stored: the end of the log only, and no empty log at all.
    fn for_persist(&self) -> Job {
        let log = self
            .log
            .as_deref()
            .filter(|log| !log.is_empty())
            .map(|log| tail_chars(log, EMBEDDED_LOG_CHARS).to_owned());
        Job {
            log,
            ..self.clone()
        }
    }
}

/// Whether `value` is a job id, so a path can never escape the jobs folder. An id is a
/// lower-case, hyphenated UUID.
pub fn is_job_id(value: &str) -> bool {
    Uuid::parse_str(value).is_ok_and(|id| id.hyphenated().to_string() == value)
}

/// The jobs panel path.
pub(crate) const JOBS_PATH: &str = "/api/jobs";

/// The path of one job.
pub fn job_path(id: &str) -> String {
    format!("{JOBS_PATH}/{id}")
}

/// The path that downloads a finished export.
pub fn job_download_path(id: &str) -> String {
    format!("{}/download", job_path(id))
}

/// Whether the job still has work to do: uploading, queued or running.
pub fn is_active_job(status: JobStatus) -> bool {
    matches!(
        status,
        JobStatus::Uploading | JobStatus::Queued | JobStatus::Running
    )
}

/// Whether the job has finished, whatever the result.
pub fn is_terminal_job(status: JobStatus) -> bool {
    !is_active_job(status)
}

/// The `Content-Disposition` value of a download. The name is sent twice: as an ASCII
/// `filename` with every other character replaced, and as `filename*`, the exact name in UTF-8
/// (RFC 6266 section 4.3, RFC 8187).
pub fn download_disposition(filename: &str) -> String {
    /// The characters RFC 8187 allows in an extended value without escaping.
    const EXTENDED_VALUE: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'!')
        .remove(b'#')
        .remove(b'$')
        .remove(b'&')
        .remove(b'+')
        .remove(b'-')
        .remove(b'.')
        .remove(b'^')
        .remove(b'_')
        .remove(b'`')
        .remove(b'|')
        .remove(b'~');
    let plain: String = filename
        .chars()
        .map(|character| {
            if character.is_ascii_graphic() && character != '"' && character != '\\' {
                character
            } else {
                '_'
            }
        })
        .collect();
    let exact = utf8_percent_encode(filename, EXTENDED_VALUE);
    format!("attachment; filename=\"{plain}\"; filename*=UTF-8''{exact}")
}

// ---------------------------------------------------------------------------
// Store limits and files
// ---------------------------------------------------------------------------

/// How many finished jobs are kept. The oldest finished jobs go first.
const KEEP_FINISHED: usize = 50;
const META_FILE: &str = "meta.json";
const EXPORT_PART: &str = "export.part";
const EMBEDDED_LOG_CHARS: usize = 4_000;
/// The shortest time between two writes of a job's progress.
const PROGRESS_WRITE_INTERVAL: Duration = Duration::from_secs(1);
const CLEANUP_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// The message of a job that a stop of the server left unfinished.
const STOPPED_MESSAGE: &str = "pow/view stopped before the job finished.";

/// The on-disk job store.
///
/// Cloneable: every clone shares the same store.
#[derive(Clone)]
pub struct JobStore {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for JobStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("JobStore")
            .field("dir", &self.inner.dir)
            .finish_non_exhaustive()
    }
}

/// Options for [`JobStore::open`].
#[derive(Debug)]
pub struct JobStoreOptions {
    /// The pools of the process. The jobs live in `jobs` under the data directory of its connection
    /// store, and the tools connect with the connection options the pools give, SSH tunnels included.
    pub pools: Arc<PoolRegistry>,
    /// How many tools may run at once. The server config keeps it from 1 to 10.
    pub max_running: NonZeroUsize,
    /// How long a finished job is kept.
    pub retention: Duration,
}

/// What an export job needs to run.
#[derive(Debug, Clone)]
pub struct ExportJobInput {
    /// The connection the job was created for.
    pub connection: ConnectionConfig,
    /// The parsed export request, which names the database to dump.
    pub request: DatabaseExportRequest,
    /// The `pg_dump` program.
    pub pg_dump: PathBuf,
}

/// What [`JobStore::dismiss`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DismissOutcome {
    /// The job and its folder were removed.
    Removed,
    /// The job is queued or running, so nothing was removed.
    NotFinished,
    /// No job has this id.
    NotFound,
}

/// What a restore job needs to run.
#[derive(Debug, Clone)]
pub struct RestoreJobInput {
    /// The connection the job was created for.
    pub connection: ConnectionConfig,
    /// The parsed restore parameters.
    pub params: RestoreParams,
    /// The `psql` or `pg_restore` program.
    pub binary: PathBuf,
    /// Set for a custom file on a server older than 17, which runs through
    /// `psql`.
    pub psql: Option<PathBuf>,
}

/// A restore job that is ready for its upload.
#[derive(Debug, Clone)]
pub struct BegunRestore {
    /// The new job, in `uploading`.
    pub job: Job,
    /// The file the request body goes into.
    pub file: PathBuf,
    /// Cancelled when the job is cancelled from the jobs panel; pass it to
    /// [`crate::transfer::upload::receive_upload`].
    pub cancel: CancellationToken,
}

/// A finished export ready to download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Download {
    /// The file on disk.
    pub file: PathBuf,
    /// The download name.
    pub filename: String,
}

/// Reading or writing the job store failed.
#[derive(Debug)]
pub enum JobStoreError {
    /// A directory or file operation failed.
    Io {
        /// The path being accessed.
        path: String,
        /// The underlying error.
        error: std::io::Error,
    },
    /// Writing `meta.json` failed.
    Write(FileError),
    /// A blocking task of the store ended unexpectedly.
    Join(JoinError),
    /// The server is stopping, so no job starts.
    Stopping,
}

impl std::fmt::Display for JobStoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io { path, error } => write!(formatter, "{path}: {error}"),
            Self::Write(error) => error.fmt(formatter),
            Self::Join(error) => error.fmt(formatter),
            Self::Stopping => formatter.write_str("pow/view is stopping, so no job can start"),
        }
    }
}

impl std::error::Error for JobStoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { error, .. } => Some(error),
            Self::Write(error) => Some(error),
            Self::Join(error) => Some(error),
            Self::Stopping => None,
        }
    }
}

impl From<FileError> for JobStoreError {
    fn from(error: FileError) -> Self {
        Self::Write(error)
    }
}

fn io_error(path: &Path, error: std::io::Error) -> JobStoreError {
    JobStoreError::Io {
        path: path.to_string_lossy().into_owned(),
        error,
    }
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

/// Keeps the last `limit` characters, cut on a char boundary.
fn tail_chars(value: &str, limit: usize) -> &str {
    match value.char_indices().rev().nth(limit) {
        Some((index, character)) => &value[index + character.len_utf8()..],
        None => value,
    }
}

/// The text, capped at 2,000 characters with an ellipsis.
fn message_of(message: &str) -> String {
    match message.char_indices().nth(2_000) {
        None => message.to_owned(),
        Some((index, _)) => format!("{}...", &message[..index]),
    }
}

/// A new job id: a random (version 4) UUID, lower-case and hyphenated.
fn new_job_id() -> String {
    Uuid::new_v4().to_string()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------------------
// Store internals
// ---------------------------------------------------------------------------

struct Inner {
    pools: Arc<PoolRegistry>,
    dir: PathBuf,
    retention: Duration,
    /// One permit per tool that may run. Tokio hands permits to waiting tasks in order.
    slots: Arc<Semaphore>,
    /// Every job task. Closed and waited for when the store stops.
    tasks: TaskTracker,
    /// The parent of every job's token: cancelled when the store stops.
    stop: CancellationToken,
    state: Mutex<State>,
    /// Serializes the writes of `meta.json` and the removal of job folders.
    writes: Mutex<()>,
}

struct State {
    jobs: HashMap<String, Job>,
    /// The running part of the jobs that are not finished yet.
    live: HashMap<String, Live>,
}

/// The running part of one job.
struct Live {
    cancel: CancellationToken,
    tally: SharedTally,
    /// A restore's upload, from `begin_restore` until `upload_complete` takes it.
    upload: Option<Upload>,
}

/// A restore's upload file and what its tool needs.
struct Upload {
    file: PathBuf,
    input: RestoreJobInput,
}

/// What a job task runs.
enum Work {
    Export {
        input: ExportJobInput,
        filename: String,
    },
    Restore(Upload),
}

/// How a run ended. `result` is `Ok` when the program ended by itself with status 0, and the
/// reason otherwise. The log is stored with either.
struct Outcome {
    result: Result<(), String>,
    log: Option<String>,
}

/// What a cancelled job says, from its record alone: a restore that has changed nothing says so.
fn cancelled_message(job: &Job) -> &'static str {
    match job.kind {
        JobKind::Export => "The backup was cancelled.",
        JobKind::Restore
            if matches!(job.status, JobStatus::Queued | JobStatus::Uploading)
                || job.atomic == Some(true) =>
        {
            "The restore was cancelled. Nothing was changed."
        }
        JobKind::Restore => "The restore was cancelled. Some changes may have been applied.",
    }
}

impl JobStore {
    /// Opens the store and loads its jobs. A job that a previous process left unfinished is marked
    /// interrupted, and the retention timer starts.
    ///
    /// # Errors
    /// [`JobStoreError`] when the jobs folder cannot be created or read.
    pub async fn open(options: JobStoreOptions) -> Result<Self, JobStoreError> {
        let dir = options.pools.store().settings().data_dir().join("jobs");
        let inner = Arc::new(Inner {
            pools: options.pools,
            dir,
            retention: options.retention,
            slots: Arc::new(Semaphore::new(options.max_running.get())),
            tasks: TaskTracker::new(),
            stop: CancellationToken::new(),
            state: Mutex::new(State {
                jobs: HashMap::new(),
                live: HashMap::new(),
            }),
            writes: Mutex::new(()),
        });
        load(&inner).await?;
        spawn_cleanup_timer(&inner);
        Ok(Self { inner })
    }

    /// The jobs directory.
    pub fn dir(&self) -> &Path {
        &self.inner.dir
    }

    /// The jobs, newest first, without their logs.
    pub fn list(&self) -> Vec<Job> {
        let state = lock(&self.inner.state);
        let mut jobs: Vec<Job> = state
            .jobs
            .values()
            .map(|job| job.clone().without_log())
            .collect();
        jobs.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        jobs
    }

    /// One job with its log. A running job's log comes from its live tally
    /// when no final log was stored yet.
    pub fn get(&self, id: &str) -> Option<Job> {
        let state = lock(&self.inner.state);
        let mut job = state.jobs.get(id)?.clone();
        if job.log.is_none()
            && let Some(live) = state.live.get(id)
        {
            job.log = Some(lock(&live.tally).log());
        }
        Some(job)
    }

    /// Creates an export job and starts it. The returned job already says `running`
    /// when a slot is free.
    ///
    /// The job is in memory before its record is saved, and its task starts only after the save.
    /// Callers must run this to its end, for example in a task of its own: a future dropped in
    /// between would leave a job that no task ever ends.
    ///
    /// # Errors
    /// [`JobStoreError::Stopping`] while the server stops; otherwise a failure to write the job.
    pub async fn create_export(&self, input: ExportJobInput) -> Result<Job, JobStoreError> {
        self.ensure_running()?;
        let id = new_job_id();
        let dir = job_dir(&self.inner, &id);
        let cancel = self.inner.stop.child_token();
        let tally = new_shared_tally();
        // Tokio hands released permits to the tasks already waiting, so a new job
        // cannot overtake them here.
        let permit = Arc::clone(&self.inner.slots).try_acquire_owned().ok();
        let filename = export_filename(&input.request.database, input.request.format, Local::now());
        let job = Job {
            status: if permit.is_some() {
                JobStatus::Running
            } else {
                JobStatus::Queued
            },
            started_at: permit.is_some().then(Timestamp::now),
            content: Some(input.request.content),
            filename: Some(filename.clone()),
            ..Job::new(
                id.clone(),
                JobKind::Export,
                &input.connection,
                &input.request.database,
                input.request.format,
            )
        };
        create_dir_0700(&dir).await?;
        insert(
            &self.inner,
            job.clone(),
            cancel.clone(),
            tally.clone(),
            None,
        );
        if let Err(error) = persist(&self.inner, &id).await {
            forget(&self.inner, &id).await;
            return Err(error);
        }
        spawn_run(
            &self.inner,
            id,
            cancel,
            tally,
            permit,
            Work::Export { input, filename },
        );
        Ok(job)
    }

    /// Creates a restore job and the file its upload goes into. The route
    /// writes the body, then calls [`JobStore::upload_complete`].
    ///
    /// The job is in memory before its record is saved, so the caller must run this and the
    /// upload to their end, in one task of their own. A future dropped in between would leave an
    /// `uploading` job that no task ever ends.
    ///
    /// # Errors
    /// [`JobStoreError::Stopping`] while the server stops; otherwise a failure to write the job.
    pub async fn begin_restore(
        &self,
        input: RestoreJobInput,
    ) -> Result<BegunRestore, JobStoreError> {
        self.ensure_running()?;
        let id = new_job_id();
        let dir = job_dir(&self.inner, &id);
        let file = dir.join(match input.params.format {
            BackupFormat::Custom => "dump.dump",
            _ => "dump.sql",
        });
        let cancel = self.inner.stop.child_token();
        let job = Job {
            status: JobStatus::Uploading,
            atomic: Some(input.params.atomic),
            clean: Some(input.params.clean),
            ..Job::new(
                id.clone(),
                JobKind::Restore,
                &input.connection,
                &input.params.database,
                input.params.format,
            )
        };
        create_dir_0700(&dir).await?;
        let upload = Upload {
            file: file.clone(),
            input,
        };
        insert(
            &self.inner,
            job.clone(),
            cancel.clone(),
            new_shared_tally(),
            Some(upload),
        );
        if let Err(error) = persist(&self.inner, &id).await {
            forget(&self.inner, &id).await;
            return Err(error);
        }
        Ok(BegunRestore { job, file, cancel })
    }

    /// The upload is on disk; start the restore when a slot is free.
    ///
    /// Callers must run this to its end, in a task of their own, as for [`JobStore::create_export`]:
    /// a future dropped while the record is saved would leave a queued job that never starts.
    ///
    /// # Errors
    /// [`JobStoreError::Stopping`] while the server stops, or a failure to remove the file of a
    /// job that ended during its upload.
    pub async fn upload_complete(
        &self,
        id: &str,
        bytes: u64,
    ) -> Result<Option<Job>, JobStoreError> {
        self.ensure_running()?;
        let (cancel, tally, upload) = match arrive(&self.inner, id, bytes) {
            Arrival::Ready {
                cancel,
                tally,
                upload,
            } => (cancel, tally, upload),
            Arrival::Ended(stale) => {
                if let Some(upload) = stale {
                    remove_path_force(&upload.file)
                        .await
                        .map_err(|error| io_error(&upload.file, error))?;
                }
                return Ok(self.get(id).map(Job::without_log));
            }
        };
        let permit = Arc::clone(&self.inner.slots).try_acquire_owned().ok();
        if permit.is_some() {
            set_running(&self.inner, id);
        }
        // The job is in memory already, so a failed write is logged and the next write
        // of this job carries the same state.
        save(&self.inner, id).await;
        let job = lock(&self.inner.state)
            .jobs
            .get(id)
            .map(|job| job.clone().without_log());
        spawn_run(
            &self.inner,
            id.to_owned(),
            cancel,
            tally,
            permit,
            Work::Restore(upload),
        );
        Ok(job)
    }

    /// The upload failed or was aborted. The job stays in the list so the
    /// reason is visible, and its partial file is removed.
    ///
    /// # Errors
    /// [`JobStoreError`] when the partial file or the job record cannot be written.
    pub async fn upload_failed(&self, id: &str, message: &str) -> Result<(), JobStoreError> {
        let (file, changed) = {
            let mut state = lock(&self.inner.state);
            let State { jobs, live } = &mut *state;
            // Once the upload is complete, the job's task owns the file.
            if !live.get(id).is_some_and(|entry| entry.upload.is_some()) {
                return Ok(());
            }
            let file = live
                .remove(id)
                .and_then(|entry| entry.upload)
                .map(|upload| upload.file);
            let mut changed = false;
            if let Some(job) = jobs.get_mut(id)
                && job.status == JobStatus::Uploading
            {
                job.status = JobStatus::Failed;
                job.message = Some(message_of(message));
                job.finished_at = Some(Timestamp::now());
                changed = true;
            }
            (file, changed)
        };
        let removed = match file {
            Some(file) => remove_path_force(&file)
                .await
                .map_err(|error| io_error(&file, error)),
            None => Ok(()),
        };
        if changed {
            persist(&self.inner, id).await?;
        }
        removed
    }

    /// Stops a queued, uploading or running job. The files of a running job are removed when its
    /// task ends.
    ///
    /// # Errors
    /// [`JobStoreError`] when the job record cannot be written.
    pub async fn cancel(&self, id: &str) -> Result<Option<Job>, JobStoreError> {
        {
            let mut state = lock(&self.inner.state);
            let State { jobs, live } = &mut *state;
            let Some(job) = jobs.get_mut(id) else {
                return Ok(None);
            };
            if is_terminal_job(job.status) {
                return Ok(Some(job.clone().without_log()));
            }
            // The message is decided from the record before its status changes.
            job.message = Some(cancelled_message(job).to_owned());
            job.status = JobStatus::Cancelled;
            job.finished_at = Some(Timestamp::now());
            if let Some(live) = live.get(id) {
                live.cancel.cancel();
            }
        }
        persist(&self.inner, id).await?;
        // Read again: the ending run can have recorded its bytes and exit code meanwhile.
        Ok(self.get(id).map(Job::without_log))
    }

    /// Removes a finished job and its files. A job that is queued or running is kept. The outcome
    /// says what happened, also when no job has the id.
    ///
    /// # Errors
    /// [`JobStoreError::Io`] when the job folder cannot be removed.
    pub async fn dismiss(&self, id: &str) -> Result<DismissOutcome, JobStoreError> {
        remove_finished(&self.inner, id).await
    }

    /// The finished export file, or `None` when the job is not a finished
    /// export or the file is gone.
    ///
    /// # Errors
    /// [`JobStoreError::Io`] when the file cannot be inspected for a reason other than its absence.
    pub async fn download(&self, id: &str) -> Result<Option<Download>, JobStoreError> {
        let Some(job) = lock(&self.inner.state).jobs.get(id).cloned() else {
            return Ok(None);
        };
        if job.kind != JobKind::Export || job.status != JobStatus::Done {
            return Ok(None);
        }
        let Some(filename) = job.filename else {
            return Ok(None);
        };
        let file = job_dir(&self.inner, id).join(&filename);
        match tokio::fs::metadata(&file).await {
            Ok(_) => Ok(Some(Download { file, filename })),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(io_error(&file, error)),
        }
    }

    /// Removes the finished jobs past the retention time, and the ones over the keep count.
    pub async fn cleanup(&self) {
        remove_expired(&self.inner).await;
    }

    /// Stops the store: every unfinished job becomes `interrupted` and its tool is stopped. Then it
    /// waits for the job tasks to end. Callers bound the wait with a time limit; a task still
    /// running when the limit ends is dropped, and its child process is killed on drop.
    pub async fn stop(&self) {
        let interrupted: Vec<String> = {
            let mut state = lock(&self.inner.state);
            let ids = state
                .jobs
                .values_mut()
                .filter(|job| !is_terminal_job(job.status))
                .map(|job| {
                    job.status = JobStatus::Interrupted;
                    job.message = Some(STOPPED_MESSAGE.to_owned());
                    job.finished_at = Some(Timestamp::now());
                    job.id.clone()
                })
                .collect();
            // Cancelled under the lock, after the records say interrupted: no program is stopped
            // while its record still says running.
            self.inner.stop.cancel();
            ids
        };
        for id in interrupted {
            save(&self.inner, &id).await;
        }
        self.inner.tasks.close();
        self.inner.tasks.wait().await;
    }

    fn ensure_running(&self) -> Result<(), JobStoreError> {
        if self.inner.stop.is_cancelled() {
            return Err(JobStoreError::Stopping);
        }
        Ok(())
    }
}

/// The jobs directory of the store, one folder per job.
fn job_dir(inner: &Inner, id: &str) -> PathBuf {
    inner.dir.join(id)
}

fn meta_file(inner: &Inner, id: &str) -> PathBuf {
    job_dir(inner, id).join(META_FILE)
}

/// What an arriving upload found under the lock.
enum Arrival {
    /// The job is queued, and its run can start.
    Ready {
        cancel: CancellationToken,
        tally: SharedTally,
        upload: Upload,
    },
    /// The job ended while the file arrived, or no job has this id. The upload is here when its
    /// file is still to be removed.
    Ended(Option<Upload>),
}

/// Queues an arrived upload, unless the job has ended or has no upload waiting.
fn arrive(inner: &Inner, id: &str, bytes: u64) -> Arrival {
    let mut state = lock(&inner.state);
    let State { jobs, live } = &mut *state;
    let (Some(job), Some(entry)) = (jobs.get_mut(id), live.get_mut(id)) else {
        return Arrival::Ended(None);
    };
    if job.status != JobStatus::Uploading {
        return Arrival::Ended(live.remove(id).and_then(|entry| entry.upload));
    }
    let Some(upload) = entry.upload.take() else {
        return Arrival::Ended(None);
    };
    job.bytes = Some(bytes);
    job.status = JobStatus::Queued;
    Arrival::Ready {
        cancel: entry.cancel.clone(),
        tally: Arc::clone(&entry.tally),
        upload,
    }
}

/// Adds a new job and its live part to the state.
fn insert(
    inner: &Inner,
    job: Job,
    cancel: CancellationToken,
    tally: SharedTally,
    upload: Option<Upload>,
) {
    let mut state = lock(&inner.state);
    let id = job.id.clone();
    state.jobs.insert(id.clone(), job);
    state.live.insert(
        id,
        Live {
            cancel,
            tally,
            upload,
        },
    );
}

/// Removes a job whose first write failed, so nothing is left behind.
async fn forget(inner: &Inner, id: &str) {
    {
        let mut state = lock(&inner.state);
        state.jobs.remove(id);
        state.live.remove(id);
    }
    if let Err(error) = remove_dir_all_force(&job_dir(inner, id)).await {
        error!("[powview] could not remove job {id}: {error}");
    }
}

// ---------------------------------------------------------------------------
// Running
// ---------------------------------------------------------------------------

fn spawn_run(
    inner: &Arc<Inner>,
    id: String,
    cancel: CancellationToken,
    tally: SharedTally,
    permit: Option<OwnedSemaphorePermit>,
    work: Work,
) {
    inner
        .tasks
        .spawn(run_job(Arc::clone(inner), id, cancel, tally, permit, work));
}

/// Marks a queued job as running. False when the job already left the queue,
/// for example through a cancel.
fn set_running(inner: &Inner, id: &str) -> bool {
    let mut state = lock(&inner.state);
    let Some(job) = state.jobs.get_mut(id) else {
        return false;
    };
    if job.status != JobStatus::Queued {
        return false;
    }
    job.status = JobStatus::Running;
    job.started_at = Some(Timestamp::now());
    true
}

/// One job, from its slot to its final status. A cancel or a stop ends a queued
/// job without a tool.
async fn run_job(
    inner: Arc<Inner>,
    id: String,
    cancel: CancellationToken,
    tally: SharedTally,
    permit: Option<OwnedSemaphorePermit>,
    work: Work,
) {
    let permit = match permit {
        Some(permit) => permit,
        None => {
            // A cancel or a stop wins over a free slot.
            let slot = tokio::select! {
                biased;
                () = cancel.cancelled() => None,
                slot = Arc::clone(&inner.slots).acquire_owned() => Some(slot.expect(
                    "the slots semaphore is never closed, so waiting for a slot cannot fail",
                )),
            };
            match slot {
                None => {
                    abandon(&inner, &id, work).await;
                    return;
                }
                Some(permit) => {
                    if !set_running(&inner, &id) {
                        abandon(&inner, &id, work).await;
                        return;
                    }
                    save(&inner, &id).await;
                    permit
                }
            }
        }
    };
    if cancel.is_cancelled() {
        abandon(&inner, &id, work).await;
        return;
    }
    let outcome = match work {
        Work::Export { input, filename } => {
            export_outcome(&inner, &id, &cancel, &tally, &input, &filename).await
        }
        Work::Restore(upload) => restore_outcome(&inner, &id, &cancel, &tally, upload).await,
    };
    settle(&inner, &id, &tally, outcome);
    save(&inner, &id).await;
    drop(permit);
}

/// Ends a job that never got to run. A job that a stop left unfinished becomes
/// interrupted, and a restore removes its upload file.
async fn abandon(inner: &Arc<Inner>, id: &str, work: Work) {
    let changed = {
        let mut state = lock(&inner.state);
        state.live.remove(id);
        match state.jobs.get_mut(id) {
            Some(job) if !is_terminal_job(job.status) => {
                job.status = JobStatus::Interrupted;
                job.message = Some(STOPPED_MESSAGE.to_owned());
                job.finished_at = Some(Timestamp::now());
                true
            }
            _ => false,
        }
    };
    if changed && let Err(error) = persist(inner, id).await {
        error!("[powview] could not save job {id}: {error}");
    }
    if let Work::Restore(upload) = work
        && let Err(error) = remove_path_force(&upload.file).await
    {
        error!("[powview] job {id}: could not remove the upload: {error}");
    }
}

async fn export_outcome(
    inner: &Arc<Inner>,
    id: &str,
    cancel: &CancellationToken,
    tally: &SharedTally,
    input: &ExportJobInput,
    filename: &str,
) -> Outcome {
    let part = job_dir(inner, id).join(EXPORT_PART);
    let outcome = match dump_to(inner, id, cancel, tally, input, filename, &part).await {
        Ok(outcome) => outcome,
        Err(message) => Outcome {
            result: Err(message),
            log: None,
        },
    };
    // After a finished export the part is gone already, so only a failure
    // or a cancel finds it.
    if let Err(error) = remove_path_force(&part).await {
        error!("[powview] job {id}: could not remove the partial backup: {error}");
    }
    outcome
}

/// The target of a client program. Through an SSH tunnel it listens on a local port, and a failure
/// there is the message of the job.
fn open_target(options: ConnectOptions) -> Result<Target, String> {
    Target::open(options).map_err(|error| format!("Could not listen on 127.0.0.1: {error}"))
}

/// Runs `pg_dump` into the part file and renames it to the download name when it succeeds.
async fn dump_to(
    inner: &Arc<Inner>,
    id: &str,
    cancel: &CancellationToken,
    tally: &SharedTally,
    input: &ExportJobInput,
    filename: &str,
    part: &Path,
) -> Result<Outcome, String> {
    let options = inner
        .pools
        .options_for(&input.connection, Some(&input.request.database))
        .await
        .map_err(|error| error.to_string())?;
    // The target keeps the local port of an SSH tunnel open until this function returns, after
    // pg_dump has ended.
    let target = open_target(options)?;
    target.check_tls_roots(&input.pg_dump, "pg_dump").await?;
    let plan = build_dump_plan(&input.pg_dump, &target, &input.request)
        .map_err(|error| error.message().to_owned())?;
    let mut progress = Progress::new(Arc::clone(inner), id.to_owned());
    let outcome = run_dump(&plan, part, tally, cancel, |bytes| progress.bytes(bytes))
        .await
        .map_err(|error| error.message().to_owned())?;
    with_job(inner, id, |job| {
        job.bytes = Some(outcome.bytes);
        job.exit_code = outcome.exit.code().map(i64::from);
    });
    // A stopped run is not complete, so it is never renamed. Its message is used only when
    // the job is not already cancelled or interrupted.
    let result = if outcome.exit.succeeded() {
        tokio::fs::rename(part, job_dir(inner, id).join(filename))
            .await
            .map_err(|error| error.to_string())?;
        Ok(())
    } else {
        Err(outcome
            .exit
            .message("pg_dump", outcome.first_error.as_deref()))
    };
    Ok(Outcome {
        result,
        log: Some(outcome.log),
    })
}

async fn restore_outcome(
    inner: &Arc<Inner>,
    id: &str,
    cancel: &CancellationToken,
    tally: &SharedTally,
    upload: Upload,
) -> Outcome {
    let Upload { file, input } = upload;
    let outcome = match restore_to(inner, id, cancel, tally, &file, &input).await {
        Ok(outcome) => outcome,
        Err(message) => Outcome {
            result: Err(message),
            log: None,
        },
    };
    // The upload is removed once the tool has settled. A removal error does not change the
    // result: the restore has already run, so the error only goes to the log.
    if let Err(error) = remove_path_force(&file).await {
        error!("[powview] job {id}: could not remove the upload: {error}");
    }
    outcome
}

/// Runs the restore tool or the `pg_restore` and `psql` pair on the uploaded file.
async fn restore_to(
    inner: &Arc<Inner>,
    id: &str,
    cancel: &CancellationToken,
    tally: &SharedTally,
    file: &Path,
    input: &RestoreJobInput,
) -> Result<Outcome, String> {
    let options = inner
        .pools
        .options_for(&input.connection, Some(&input.params.database))
        .await
        .map_err(|error| error.to_string())?;
    // The target keeps the local port of an SSH tunnel open until this function returns, after
    // the restore has ended.
    let target = open_target(options)?;
    let plan = match input.psql.as_deref() {
        Some(psql) => RestoreRunPlan::Script(build_script_restore_plan(
            &input.binary,
            psql,
            &target,
            &input.params,
            file,
        )),
        None => RestoreRunPlan::Single(build_restore_plan(
            &input.binary,
            &target,
            &input.params,
            file,
        )),
    };
    // Only the program that connects needs the system's certificates: pg_restore reads the
    // script of a custom file on its own.
    let (program, name) = match &plan {
        RestoreRunPlan::Single(plan) => (&plan.program, plan.tool.as_str()),
        RestoreRunPlan::Script(plan) => (&plan.psql.program, plan.psql.tool.as_str()),
    };
    target.check_tls_roots(program, name).await?;
    let outcome = run_restore(&plan, tally, cancel)
        .await
        .map_err(|error| error.message().to_owned())?;
    let file_text = file.to_string_lossy().into_owned();
    let log = tidy_log(&outcome.log, &file_text);
    let first_error = outcome
        .first_error
        .as_deref()
        .map(|line| tidy_log(line, &file_text));
    with_job(inner, id, |job| {
        job.errors = Some(outcome.errors);
        job.exit_code = outcome.exit.code().map(i64::from);
    });
    let atomic = input.params.atomic;
    let undone = if atomic {
        "Nothing was changed."
    } else {
        "Some changes may have been applied."
    };
    let result = if let Some(reason) = outcome.pipe_error {
        Err(format!(
            "The restore stopped before the script was complete. {undone} {reason}"
        ))
    } else if outcome.exit.succeeded() {
        Ok(())
    } else if outcome.exit.code().is_none() {
        // Stopped by pow/view, or by a signal: the program's sentence says what happened.
        Err(format!(
            "{} {undone}",
            outcome.exit.message(outcome.program.as_str(), None)
        ))
    } else {
        let headline = if atomic {
            "The restore stopped with an error."
        } else {
            "The restore finished with errors."
        };
        Err(match first_error {
            Some(line) => format!("{headline} {undone} First error: {line}"),
            None => format!("{headline} {undone}"),
        })
    };
    Ok(Outcome {
        result,
        log: Some(log),
    })
}

/// Applies the outcome of a run to its job and drops the live part. `Ok` makes the job done, also
/// when a cancel or a stop has changed the record meanwhile: the program ended with status 0 first.
/// An `Err` changes a record that is cancelled or interrupted only in its log.
fn settle(inner: &Inner, id: &str, tally: &SharedTally, outcome: Outcome) {
    let mut state = lock(&inner.state);
    state.live.remove(id);
    let Some(job) = state.jobs.get_mut(id) else {
        return;
    };
    match outcome.result {
        Ok(()) => {
            job.status = JobStatus::Done;
            job.message = None;
            job.finished_at = Some(Timestamp::now());
        }
        Err(reason) if !matches!(job.status, JobStatus::Cancelled | JobStatus::Interrupted) => {
            job.status = JobStatus::Failed;
            job.message = Some(message_of(&reason));
            job.finished_at = Some(Timestamp::now());
        }
        Err(_) => {}
    }
    job.log = Some(outcome.log.unwrap_or_else(|| lock(tally).log()));
}

/// Applies a change to one job record, ignoring a job that is gone.
fn with_job(inner: &Inner, id: &str, change: impl FnOnce(&mut Job)) {
    if let Some(job) = lock(&inner.state).jobs.get_mut(id) {
        change(job);
    }
}

/// Records the bytes of a running backup. The file is written at most once per
/// [`PROGRESS_WRITE_INTERVAL`].
struct Progress {
    inner: Arc<Inner>,
    id: String,
    last_write: Option<Instant>,
}

impl Progress {
    fn new(inner: Arc<Inner>, id: String) -> Self {
        Self {
            inner,
            id,
            last_write: None,
        }
    }

    fn bytes(&mut self, bytes: u64) {
        with_job(&self.inner, &self.id, |job| job.bytes = Some(bytes));
        if self
            .last_write
            .is_some_and(|at| at.elapsed() < PROGRESS_WRITE_INTERVAL)
        {
            return;
        }
        self.last_write = Some(Instant::now());
        let inner = Arc::clone(&self.inner);
        let id = self.id.clone();
        // A failed write is logged. The next write carries the newest state anyway. The task
        // tracker waits for it, so a stop does not end while the record is being written.
        drop(self.inner.tasks.spawn_blocking(move || {
            if let Err(error) = write_meta(&inner, &id) {
                error!("[powview] could not save job {id}: {error}");
            }
        }));
    }
}

// ---------------------------------------------------------------------------
// Storage
// ---------------------------------------------------------------------------

/// Creates a folder with mode 0700 and its parents, on a blocking thread.
async fn create_dir_0700(dir: &Path) -> Result<(), JobStoreError> {
    let owned = dir.to_owned();
    tokio::task::spawn_blocking(move || json_file::create_dir_0700(&owned))
        .await
        .map_err(JobStoreError::Join)?
        .map_err(|error| io_error(dir, error))
}

/// Removes a folder and everything in it. A folder that is already gone is not an error.
async fn remove_dir_all_force(path: &Path) -> std::io::Result<()> {
    match tokio::fs::remove_dir_all(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Removes a file or a folder. A path that is already gone is not an error.
async fn remove_path_force(path: &Path) -> std::io::Result<()> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) if metadata.is_dir() => remove_dir_all_force(path).await,
        Ok(_) => match tokio::fs::remove_file(path).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Reads the record of one job folder. `Ok(None)` means the folder has no `meta.json`: it never
/// became a job. An error names the file and the reason.
async fn read_meta(dir: &Path, id: &str) -> Result<Option<Job>, String> {
    let file = dir.join(id).join(META_FILE);
    let raw = match tokio::fs::read_to_string(&file).await {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("{}: {error}", file.display())),
    };
    let job: Job =
        serde_json::from_str(&raw).map_err(|error| format!("{}: {error}", file.display()))?;
    if job.id != id {
        return Err(format!(
            "{}: the record names job {}, not {id}",
            file.display(),
            job.id
        ));
    }
    if let Some(filename) = &job.filename
        && Path::new(filename).file_name() != Some(filename.as_ref())
    {
        return Err(format!(
            "{}: the download name is not a plain file name",
            file.display()
        ));
    }
    Ok(Some(job))
}

/// Removes the files of a job folder except its record. Every file is tried; the first error is
/// returned.
async fn remove_job_files(dir: &Path, id: &str) -> std::io::Result<()> {
    let dir = dir.join(id);
    let mut entries = tokio::fs::read_dir(&dir).await?;
    let mut first_error = None;
    while let Some(entry) = entries.next_entry().await? {
        if entry.file_name() == META_FILE {
            continue;
        }
        if let Err(error) = remove_path_force(&entry.path()).await {
            first_error.get_or_insert(error);
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// Loads the job folders. A folder without `meta.json` is removed. A folder whose record cannot be
/// read is kept and logged, and it is not listed. A job that a previous process left unfinished
/// becomes interrupted.
async fn load(inner: &Arc<Inner>) -> Result<(), JobStoreError> {
    create_dir_0700(&inner.dir).await?;
    let mut entries = tokio::fs::read_dir(&inner.dir)
        .await
        .map_err(|error| io_error(&inner.dir, error))?;
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|error| io_error(&inner.dir, error))?
    {
        let file_type = entry
            .file_type()
            .await
            .map_err(|error| io_error(&entry.path(), error))?;
        if !file_type.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_job_id(&name) {
            continue;
        }
        match read_meta(&inner.dir, &name).await {
            Err(reason) => {
                error!("[powview] job {name} is not listed: {reason}. Its folder is kept.");
            }
            Ok(None) => {
                if let Err(error) = remove_dir_all_force(&inner.dir.join(&name)).await {
                    error!("[powview] job {name}: could not remove the folder: {error}");
                }
            }
            Ok(Some(mut job)) => {
                let unfinished = !is_terminal_job(job.status);
                if unfinished {
                    job.status = JobStatus::Interrupted;
                    job.message = Some(STOPPED_MESSAGE.to_owned());
                    job.finished_at = Some(Timestamp::now());
                }
                let id = job.id.clone();
                lock(&inner.state).jobs.insert(id.clone(), job.clone());
                if job.status == JobStatus::Interrupted {
                    // An interrupted job has no use for its upload or partial backup.
                    if let Err(error) = remove_job_files(&inner.dir, &id).await {
                        error!("[powview] job {id}: could not remove its files: {error}");
                    }
                }
                if unfinished && let Err(error) = persist(inner, &id).await {
                    error!("[powview] could not save job {id}: {error}");
                }
            }
        }
    }
    remove_expired(inner).await;
    Ok(())
}

/// Starts the retention timer. It stops when the store stops.
fn spawn_cleanup_timer(inner: &Arc<Inner>) {
    let stop = inner.stop.clone();
    let weak = Arc::downgrade(inner);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = stop.cancelled() => break,
                () = tokio::time::sleep(CLEANUP_INTERVAL) => {}
            }
            let Some(inner) = weak.upgrade() else {
                break;
            };
            remove_expired(&inner).await;
        }
    });
}

/// When a finished job ended, or when it was created if its end is not known.
fn ended_at(job: &Job) -> Timestamp {
    job.finished_at.unwrap_or(job.created_at)
}

/// The time before which a finished job is past the retention time.
/// `None` when the retention time reaches back further than a date can.
fn retention_cutoff(retention: Duration) -> Option<Timestamp> {
    let retention = TimeDelta::from_std(retention).ok()?;
    Utc::now()
        .checked_sub_signed(retention)
        .map(Timestamp::from)
}

/// Deletes finished jobs past the retention time or over the keep count. A job that cannot be
/// removed is kept and logged, and the next cleanup tries again.
async fn remove_expired(inner: &Arc<Inner>) {
    let remove: Vec<String> = {
        let state = lock(&inner.state);
        let mut finished: Vec<&Job> = state
            .jobs
            .values()
            .filter(|job| is_terminal_job(job.status))
            .collect();
        finished.sort_by_key(|job| std::cmp::Reverse(ended_at(job)));
        let cutoff = retention_cutoff(inner.retention);
        finished
            .iter()
            .enumerate()
            .filter(|(index, job)| {
                *index >= KEEP_FINISHED || cutoff.is_some_and(|cutoff| ended_at(job) < cutoff)
            })
            .map(|(_, job)| job.id.clone())
            .collect()
    };
    for id in remove {
        if let Err(error) = remove_finished(inner, &id).await {
            error!("[powview] could not remove job {id}: {error}");
        }
    }
}

/// Removes a finished job and its folder, on the blocking pool.
async fn remove_finished(inner: &Arc<Inner>, id: &str) -> Result<DismissOutcome, JobStoreError> {
    let inner = Arc::clone(inner);
    let id = id.to_owned();
    tokio::task::spawn_blocking(move || remove_finished_now(&inner, &id))
        .await
        .map_err(JobStoreError::Join)?
}

/// Holds the write lock, so a write of this job cannot land after its folder is gone. The status
/// is read once, under the state lock, so the answer is about the job as it was at that moment.
fn remove_finished_now(inner: &Inner, id: &str) -> Result<DismissOutcome, JobStoreError> {
    let _writes = lock(&inner.writes);
    let status = lock(&inner.state).jobs.get(id).map(|job| job.status);
    match status {
        None => return Ok(DismissOutcome::NotFound),
        Some(status) if !is_terminal_job(status) => return Ok(DismissOutcome::NotFinished),
        Some(_) => {}
    }
    let dir = job_dir(inner, id);
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error(&dir, error)),
    }
    lock(&inner.state).jobs.remove(id);
    Ok(DismissOutcome::Removed)
}

// ---------------------------------------------------------------------------
// Serialized metadata writes
// ---------------------------------------------------------------------------

/// Writes the current state of one job to its `meta.json`. The write lock serializes it with the
/// other writes, so the file always gets the newest state. A job that is gone is not written.
fn write_meta(inner: &Inner, id: &str) -> Result<(), JobStoreError> {
    let _writes = lock(&inner.writes);
    let Some(job) = lock(&inner.state).jobs.get(id).map(Job::for_persist) else {
        return Ok(());
    };
    json_file::write_json_file(&meta_file(inner, id), &job)?;
    Ok(())
}

/// Writes a job's record. A failed write is logged: the next write of the job carries the newest
/// state anyway.
async fn save(inner: &Arc<Inner>, id: &str) {
    if let Err(error) = persist(inner, id).await {
        error!("[powview] could not save job {id}: {error}");
    }
}

/// Writes the current state of one job on the blocking pool.
async fn persist(inner: &Arc<Inner>, id: &str) -> Result<(), JobStoreError> {
    let inner = Arc::clone(inner);
    let id = id.to_owned();
    tokio::task::spawn_blocking(move || write_meta(&inner, &id))
        .await
        .map_err(JobStoreError::Join)?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::transfer::run::Exit;

    /// Every job status, in wire order.
    const JOB_STATUSES: [JobStatus; 7] = [
        JobStatus::Uploading,
        JobStatus::Queued,
        JobStatus::Running,
        JobStatus::Done,
        JobStatus::Failed,
        JobStatus::Cancelled,
        JobStatus::Interrupted,
    ];

    fn job(patch: impl FnOnce(&mut Job)) -> Job {
        let mut job = Job {
            id: "11111111-1111-4111-8111-111111111111".to_owned(),
            kind: JobKind::Export,
            status: JobStatus::Running,
            connection_id: "c1".to_owned(),
            connection_name: "Demo".to_owned(),
            database: "shop".to_owned(),
            format: BackupFormat::Sql,
            content: Some(ExportContent::All),
            atomic: None,
            clean: None,
            created_at: "2026-01-01T00:00:00.000Z".parse().expect("a time"),
            filename: None,
            started_at: Some("2026-01-01T00:00:00.000Z".parse().expect("a time")),
            finished_at: None,
            bytes: None,
            errors: None,
            exit_code: None,
            message: None,
            log: None,
        };
        patch(&mut job);
        job
    }

    #[test]
    fn job_ids_are_lowercase_uuids() {
        assert!(is_job_id("11111111-1111-4111-8111-111111111111"));
        assert!(is_job_id(&new_job_id()));
        for value in [
            "",
            "..",
            "../../etc/passwd",
            "11111111-1111-4111-8111-11111111111Z",
            "11111111111141118111111111111111",
            "AAAAAAAA-1111-4111-8111-111111111111",
            "{11111111-1111-4111-8111-111111111111}",
        ] {
            assert!(!is_job_id(value), "{value}");
        }
    }

    #[test]
    fn new_ids_are_version_4() {
        let id = new_job_id();
        assert_eq!(Uuid::parse_str(&id).expect("a UUID").get_version_num(), 4);
        assert_eq!(id.len(), 36);
    }

    #[test]
    fn statuses_split_into_active_and_terminal() {
        for status in JOB_STATUSES {
            let active = matches!(
                status,
                JobStatus::Uploading | JobStatus::Queued | JobStatus::Running
            );
            assert_eq!(is_active_job(status), active);
            assert_eq!(is_terminal_job(status), !active);
        }
    }

    #[test]
    fn job_wire_shape_uses_camel_case_and_omits_absent_fields() {
        let value = serde_json::to_value(job(|job| {
            job.status = JobStatus::Done;
            job.bytes = Some(10);
            job.exit_code = Some(0);
            job.finished_at = Some("2026-01-01T00:00:01.000Z".parse().expect("a time"));
            job.log = Some("ok".to_owned());
        }))
        .expect("json");
        assert_eq!(value["connectionId"], "c1");
        assert_eq!(value["connectionName"], "Demo");
        assert_eq!(value["createdAt"], "2026-01-01T00:00:00.000Z");
        assert_eq!(value["exitCode"], 0);
        assert_eq!(value["content"], "all");
        assert!(value.get("atomic").is_none());
        assert!(value.get("clean").is_none());
        assert!(value.get("errors").is_none());
        assert!(value.get("message").is_none());
        assert!(value.get("filename").is_none());
    }

    #[test]
    fn a_stored_record_reads_back() {
        let raw = r#"{
          "id": "11111111-1111-4111-8111-111111111111",
          "kind": "restore",
          "status": "failed",
          "connectionId": "c1",
          "connectionName": "Demo",
          "database": "shop",
          "format": "sql",
          "atomic": true,
          "clean": false,
          "createdAt": "2026-01-01T00:00:00.000Z",
          "bytes": 9,
          "startedAt": "2026-01-01T00:00:01.000Z",
          "errors": 2,
          "exitCode": 1,
          "message": "boom",
          "finishedAt": "2026-01-01T00:00:02.000Z",
          "log": "ERROR: boom",
          "unknown": "ignored"
        }"#;
        let job: Job = serde_json::from_str(raw).expect("a record");
        assert_eq!(job.kind, JobKind::Restore);
        assert_eq!(job.status, JobStatus::Failed);
        assert_eq!(job.bytes, Some(9));
        assert_eq!(job.errors, Some(2));
        assert_eq!(job.exit_code, Some(1));
        assert_eq!(job.atomic, Some(true));
        assert_eq!(job.clean, Some(false));
    }

    #[test]
    fn a_null_optional_field_counts_as_missing() {
        let raw = r#"{
          "id": "11111111-1111-4111-8111-111111111111",
          "kind": "export",
          "status": "done",
          "connectionId": "c1",
          "connectionName": "Demo",
          "database": "shop",
          "format": "sql",
          "content": null,
          "createdAt": "2026-01-01T00:00:00.000Z"
        }"#;
        let job: Job = serde_json::from_str(raw).expect("a record");
        assert_eq!(job.content, None);
    }

    #[test]
    fn persist_keeps_the_end_of_the_log_and_drops_an_empty_one() {
        let long = "x".repeat(EMBEDDED_LOG_CHARS + 100);
        let stored = job(|job| job.log = Some(long)).for_persist();
        assert_eq!(
            stored.log.as_deref().map(|log| log.len()),
            Some(EMBEDDED_LOG_CHARS)
        );
        assert!(
            job(|job| job.log = Some(String::new()))
                .for_persist()
                .log
                .is_none()
        );
        assert!(job(|job| job.log = None).for_persist().log.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn exit_failures_name_the_code_or_the_signal_and_the_first_error_line() {
        use std::os::unix::process::ExitStatusExt;
        let coded = Exit::Ended(std::process::ExitStatus::from_raw(1 << 8));
        assert_eq!(
            coded.message("pg_dump", Some("pg_dump: error: boom")),
            "pg_dump exited with code 1: pg_dump: error: boom"
        );
        assert_eq!(
            coded.message("pg_dump", None),
            "pg_dump exited with code 1."
        );
        let killed = Exit::Ended(std::process::ExitStatus::from_raw(9));
        assert_eq!(
            killed.message("pg_dump", None),
            "pg_dump was stopped by signal 9."
        );
        assert_eq!(
            Exit::Stopped.message("pg_dump", None),
            "pg_dump was stopped."
        );
    }

    #[test]
    fn messages_are_capped_at_2000_characters() {
        let short = message_of("boom");
        assert_eq!(short, "boom");
        let long = message_of(&"é".repeat(2_001));
        assert!(long.ends_with("..."));
        assert_eq!(long.trim_end_matches('.').chars().count(), 2_000);
    }

    #[test]
    fn a_listed_job_has_no_log() {
        let value =
            serde_json::to_value(job(|job| job.log = Some("hidden".to_owned())).without_log())
                .expect("json");
        assert!(value.get("log").is_none());
        assert_eq!(value["id"], "11111111-1111-4111-8111-111111111111");
    }

    #[test]
    fn download_names_keep_the_exact_name_in_filename_star() {
        assert_eq!(
            download_disposition("shop-20260101-1200.sql"),
            "attachment; filename=\"shop-20260101-1200.sql\"; filename*=UTF-8''shop-20260101-1200.sql"
        );
        assert_eq!(
            download_disposition("a\"b\\c é\r\n.sql"),
            "attachment; filename=\"a_b_c____.sql\"; filename*=UTF-8''a%22b%5Cc%20%C3%A9%0D%0A.sql"
        );
    }
}
