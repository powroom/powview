//! Background backups and restores: the shared job records and the on-disk store.
//!
//! Port of `src/lib/jobs.ts` (the shared types, constants and helpers) and
//! `src/server/jobs.server.ts` (the store). A job owns its child process and
//! its files; closing the browser only stops watching it. Metadata lives in
//! `$POWVIEW_DATA_DIR/jobs/<id>/meta.json`, so the jobs panel still lists a
//! job after a reload and an existing data directory keeps working.
//!
//! The store is polling based, like the reference: the HTTP phase lists and
//! reads jobs instead of streaming progress over SSE. Writes of `meta.json`
//! go through one serialized queue per store, like the reference's
//! process-wide write chain, so an older snapshot can never land after a
//! newer one.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Local, SecondsFormat, Utc};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::error;

use crate::dump::{
    DatabaseExportRequest, DumpHooks, ExportContent, build_dump_plan, export_filename, run_dump,
};
use crate::json_file::{self, FileError};
use crate::log_tail::{SharedTally, StderrTally};
use crate::pg_target::pg_target;
use crate::restore::{
    RestoreFormat, RestoreHooks, RestoreParams, RestoreRunPlan, build_restore_plan,
    build_script_restore_plan, run_restore, tidy_log,
};
use crate::run::{CancelFlag, ProcessKiller};
use crate::text::javascript_trim;
use crate::tunnel::TunnelManager;
use crate::types::ConnectionConfig;

// ---------------------------------------------------------------------------
// Shared types and constants (src/lib/jobs.ts)
// ---------------------------------------------------------------------------

/// The job kinds, in wire order.
pub const JOB_KINDS: [JobKind; 2] = [JobKind::Export, JobKind::Restore];

/// The job statuses, in wire order.
pub const JOB_STATUSES: [JobStatus; 7] = [
    JobStatus::Uploading,
    JobStatus::Queued,
    JobStatus::Running,
    JobStatus::Done,
    JobStatus::Failed,
    JobStatus::Cancelled,
    JobStatus::Interrupted,
];

/// What a job does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobKind {
    /// A `pg_dump` backup.
    Export,
    /// A restore of an uploaded file.
    Restore,
}

impl JobKind {
    /// The wire value, as in [`JOB_KINDS`].
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Export => "export",
            Self::Restore => "restore",
        }
    }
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

impl JobStatus {
    /// The wire value, as in [`JOB_STATUSES`].
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Uploading => "uploading",
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }
}

/// One job record, exactly as `meta.json` stores it and the API returns it.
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
    pub format: String,
    /// Exports only: what the backup holds.
    #[serde(
        default,
        deserialize_with = "optional_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub content: Option<ExportContent>,
    /// Restores only: one transaction, so an error undoes everything.
    #[serde(
        default,
        deserialize_with = "optional_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub atomic: Option<bool>,
    /// Restores only: `pg_restore --clean --if-exists`.
    #[serde(
        default,
        deserialize_with = "optional_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub clean: Option<bool>,
    /// Creation time, in the `Date.toISOString()` format.
    pub created_at: String,
    /// The download name of a finished export.
    #[serde(
        default,
        deserialize_with = "optional_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub filename: Option<String>,
    /// When the tool started, in the same format.
    #[serde(
        default,
        deserialize_with = "optional_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub started_at: Option<String>,
    /// Bytes written by `pg_dump`, or the uploaded file size.
    #[serde(
        default,
        deserialize_with = "optional_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub bytes: Option<u64>,
    /// Error lines in the tool's stderr, for a restore.
    #[serde(
        default,
        deserialize_with = "optional_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub errors: Option<u64>,
    /// The tool's exit code.
    #[serde(
        default,
        deserialize_with = "optional_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub exit_code: Option<i64>,
    /// Why the job failed, was cancelled or was interrupted.
    #[serde(
        default,
        deserialize_with = "optional_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub message: Option<String>,
    /// When the job finished, in the same format.
    #[serde(
        default,
        deserialize_with = "optional_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub finished_at: Option<String>,
    /// The end of the tool's stderr.
    #[serde(
        default,
        deserialize_with = "optional_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub log: Option<String>,
}

impl Job {
    /// A public copy without the log, like `jobSummary`.
    pub fn summary(&self) -> JobSummary {
        JobSummary {
            id: self.id.clone(),
            kind: self.kind,
            status: self.status,
            connection_id: self.connection_id.clone(),
            connection_name: self.connection_name.clone(),
            database: self.database.clone(),
            format: self.format.clone(),
            content: self.content,
            atomic: self.atomic,
            clean: self.clean,
            created_at: self.created_at.clone(),
            started_at: self.started_at.clone(),
            finished_at: self.finished_at.clone(),
            bytes: self.bytes,
            errors: self.errors,
            exit_code: self.exit_code,
            message: self.message.clone(),
            filename: self.filename.clone(),
        }
    }

    /// The record as `persist` writes it: the end of the log only, and no
    /// empty log at all (`meta.log ? slice : undefined`).
    fn for_persist(&self) -> Job {
        let log = self
            .log
            .as_deref()
            .filter(|log| !log.is_empty())
            .map(|log| tail_utf16(log, EMBEDDED_LOG_CHARS));
        Job {
            log,
            ..self.clone()
        }
    }
}

/// What the list returns: the same record without the log, which can be large.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobSummary {
    /// The UUID of the job.
    pub id: String,
    /// The job kind.
    pub kind: JobKind,
    /// Where the job is in its lifecycle.
    pub status: JobStatus,
    /// The connection id.
    pub connection_id: String,
    /// The connection name when the job was created.
    pub connection_name: String,
    /// The database name.
    pub database: String,
    /// The dump format: `sql`, `sql-gz` or `custom`.
    pub format: String,
    /// Exports only: what the backup holds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<ExportContent>,
    /// Restores only: one transaction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub atomic: Option<bool>,
    /// Restores only: `pg_restore --clean --if-exists`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clean: Option<bool>,
    /// Creation time, in the `Date.toISOString()` format.
    pub created_at: String,
    /// The download name of a finished export.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    /// When the tool started.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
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
    /// When the job finished.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
}

impl From<&Job> for JobSummary {
    fn from(job: &Job) -> Self {
        job.summary()
    }
}

/// The job id shape: a lowercase UUID.
pub const JOB_ID_PATTERN: &str = "^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$";

/// Whether `value` is a job id, so a path can never escape the jobs folder.
pub fn is_job_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (index, byte) in bytes.iter().enumerate() {
        let ok = match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => matches!(byte, b'0'..=b'9' | b'a'..=b'f'),
        };
        if !ok {
            return false;
        }
    }
    true
}

/// The jobs panel path.
pub const JOBS_PATH: &str = "/api/jobs";
/// How often the browser polls a job, in milliseconds.
pub const JOB_POLL_MS: u64 = 1500;
/// The export route that creates a job.
pub const EXPORT_JOB_PATH: &str = "/api/export/database";

/// The global stop hook key, `Symbol.for('powview.jobs.stop')` in the
/// reference. Rust has no `globalThis`; [`stop_jobs`] is the equivalent.
pub const JOBS_STOP: &str = "powview.jobs.stop";

/// The path of one job.
pub fn job_path(id: &str) -> String {
    format!("{JOBS_PATH}/{id}")
}

/// The path that cancels one job.
pub fn job_cancel_path(id: &str) -> String {
    format!("{}/cancel", job_path(id))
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

/// "Backup shop" or "Restore shop", for the jobs panel, the toasts and the CLI.
pub fn job_title(kind: JobKind, database: &str) -> String {
    let verb = match kind {
        JobKind::Export => "Backup",
        JobKind::Restore => "Restore",
    };
    format!("{verb} {database}")
}

/// The status label the jobs panel shows.
pub fn job_status_label(status: JobStatus) -> &'static str {
    match status {
        JobStatus::Uploading => "Uploading",
        JobStatus::Queued => "Queued",
        JobStatus::Running => "Running",
        JobStatus::Done => "Done",
        JobStatus::Failed => "Failed",
        JobStatus::Cancelled => "Cancelled",
        JobStatus::Interrupted => "Interrupted",
    }
}

/// The format name the dialogs use; an unknown format is returned as is.
pub fn format_job_format(format: &str) -> &str {
    match format {
        "sql" => "SQL",
        "sql-gz" => "Compressed SQL",
        "custom" => "pg_dump custom",
        other => other,
    }
}

/// The time a running job has taken, or the time it took when it finished.
///
/// `now_ms` is the current time in epoch milliseconds, like `Date.now()`.
pub fn job_duration_ms(job: &Job, now_ms: i64) -> Option<i64> {
    let started = job.started_at.as_deref()?;
    let end = match job.finished_at.as_deref() {
        Some(finished) => parse_js_date_ms(finished)?,
        None => now_ms,
    };
    let start = parse_js_date_ms(started)?;
    Some((end - start).max(0))
}

// ---------------------------------------------------------------------------
// Store limits and files
// ---------------------------------------------------------------------------

const DEFAULT_MAX_RUNNING: usize = 3;
const MAX_RUNNING_LIMIT: usize = 10;
const DEFAULT_RETENTION_HOURS: u64 = 24;
const KEEP_FINISHED: usize = 50;
const META_FILE: &str = "meta.json";
const EMBEDDED_LOG_CHARS: usize = 4_000;
const PROGRESS_WRITE_MS: i64 = 1_000;
const HOUR_MS: u64 = 60 * 60 * 1000;

/// The on-disk job store, mirroring `JobStore` in the reference.
///
/// Cloneable: every clone shares the same store, like the reference's
/// process-wide singleton.
#[derive(Clone)]
pub struct JobStore {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for JobStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("JobStore")
            .field("dir", &self.inner.dir)
            .field("max_running", &self.inner.max_running)
            .finish_non_exhaustive()
    }
}

/// Options for [`JobStore::new`], like `JobStoreOptions`.
#[derive(Debug, Default)]
pub struct JobStoreOptions {
    /// The jobs directory; defaults to `$POWVIEW_DATA_DIR/jobs`.
    pub dir: Option<PathBuf>,
    /// How many tools may run at once, clamped to 1..=10; default 3.
    pub max_running: Option<usize>,
    /// How long a finished job is kept, in milliseconds; default 24 hours.
    pub retention_ms: Option<u64>,
    /// How many finished jobs are kept; default 50.
    pub keep: Option<usize>,
    /// The SSH tunnel cache, shared with the pool registry when the server
    /// phase passes it; a private one otherwise.
    pub tunnels: Option<Arc<TunnelManager>>,
}

/// What an export job needs to run.
#[derive(Debug, Clone)]
pub struct ExportJobInput {
    /// The connection the job was created for.
    pub connection: ConnectionConfig,
    /// The database to dump.
    pub database: String,
    /// The parsed export request.
    pub request: DatabaseExportRequest,
    /// The `pg_dump` program.
    pub pg_dump: String,
}

/// What a restore job needs to run.
#[derive(Debug, Clone)]
pub struct RestoreJobInput {
    /// The connection the job was created for.
    pub connection: ConnectionConfig,
    /// The parsed restore parameters.
    pub params: RestoreParams,
    /// The `psql` or `pg_restore` program.
    pub binary: String,
    /// Set for a custom file on a server older than 17, which runs through
    /// `psql`.
    pub psql: Option<String>,
}

/// A restore job that is ready for its upload, like `beginRestore`'s result.
#[derive(Debug, Clone)]
pub struct BegunRestore {
    /// The new job, in `uploading`.
    pub job: JobSummary,
    /// The file the request body goes into.
    pub file: PathBuf,
    /// Cancelled when the job is cancelled from the jobs panel; pass it to
    /// [`crate::restore::receive_upload`].
    pub cancel: CancelFlag,
}

/// A finished export ready to download, like `download`'s result.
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
    /// The serialized writer task ended unexpectedly.
    Join(tokio::task::JoinError),
    /// The random job id could not be generated.
    Random(getrandom::Error),
    /// The serialized writer is gone.
    WriterClosed,
}

impl std::fmt::Display for JobStoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io { path, error } => write!(formatter, "{path}: {error}"),
            Self::Write(error) => error.fmt(formatter),
            Self::Join(error) => error.fmt(formatter),
            Self::Random(error) => write!(formatter, "could not generate a job id: {error}"),
            Self::WriterClosed => formatter.write_str("the job metadata writer stopped"),
        }
    }
}

impl std::error::Error for JobStoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { error, .. } => Some(error),
            Self::Write(error) => Some(error),
            Self::Join(error) => Some(error),
            Self::Random(error) => Some(error),
            Self::WriterClosed => None,
        }
    }
}

impl From<FileError> for JobStoreError {
    fn from(error: FileError) -> Self {
        Self::Write(error)
    }
}

impl From<getrandom::Error> for JobStoreError {
    fn from(error: getrandom::Error) -> Self {
        Self::Random(error)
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

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// `Date.parse` for the ISO timestamps the store writes. A value it cannot
/// read has no retention age, like `NaN` in the reference.
fn parse_js_date_ms(value: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|time| time.timestamp_millis())
}

/// Truncates to the first `limit` UTF-16 code units, never splitting a
/// character. The reference's `slice` can keep half a surrogate; Rust strings
/// cannot, so the whole character is dropped instead.
fn truncate_utf16(value: &str, limit: usize) -> String {
    let mut units = 0;
    let mut out = String::new();
    for character in value.chars() {
        let width = character.len_utf16();
        if units + width > limit {
            break;
        }
        units += width;
        out.push(character);
    }
    out
}

/// Keeps the last `limit` UTF-16 code units, never splitting a character
/// (the same bounded divergence as [`truncate_utf16`]).
fn tail_utf16(value: &str, limit: usize) -> String {
    let total = value.encode_utf16().count();
    if total <= limit {
        return value.to_owned();
    }
    let mut units = 0;
    let mut start = value.len();
    for (index, character) in value.char_indices().rev() {
        units += character.len_utf16();
        if units > limit {
            break;
        }
        start = index;
    }
    value[start..].to_owned()
}

/// `messageOf`: the text, capped at 2,000 code units with an ellipsis.
fn message_of(message: &str) -> String {
    if message.encode_utf16().count() > 2_000 {
        format!("{}...", truncate_utf16(message, 2_000))
    } else {
        message.to_owned()
    }
}

/// Deserializes an optional field that may be missing but may not be `null`,
/// matching the reference's schema (`undefined` passes, `null` does not).
fn optional_present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// `crypto.randomUUID()`: a version 4 UUID in lowercase.
fn new_job_id() -> Result<String, JobStoreError> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut id = String::with_capacity(36);
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            id.push('-');
        }
        id.push_str(&format!("{byte:02x}"));
    }
    Ok(id)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `envInt`: a positive integer from the environment, else the fallback.
fn env_int(name: &str, fallback: i64) -> i64 {
    let Ok(raw) = std::env::var(name) else {
        return fallback;
    };
    let Ok(value) = javascript_trim(&raw).parse::<f64>() else {
        return fallback;
    };
    if value.is_finite() && value.fract() == 0.0 && value > 0.0 && value <= i64::MAX as f64 {
        value as i64
    } else {
        fallback
    }
}

// ---------------------------------------------------------------------------
// Store internals
// ---------------------------------------------------------------------------

struct Inner {
    dir: PathBuf,
    max_running: usize,
    retention_ms: u64,
    keep: usize,
    tunnels: Arc<TunnelManager>,
    state: Mutex<State>,
    init_lock: tokio::sync::Mutex<()>,
    writer: Mutex<Option<mpsc::UnboundedSender<PersistRequest>>>,
    timer: Mutex<Option<JoinHandle<()>>>,
}

struct State {
    jobs: IndexMap<String, Job>,
    active: IndexMap<String, Arc<Runtime>>,
    queue: VecDeque<String>,
    running: usize,
    loaded: bool,
    stopped: bool,
}

/// The running part of one job, like the reference's `Runtime`.
struct Runtime {
    id: String,
    cancel: CancelFlag,
    tally: SharedTally,
    kills: Mutex<Vec<ProcessKiller>>,
    job: RuntimeJob,
    last_persist: AtomicI64,
    done: Mutex<Option<Arc<DoneSignal>>>,
    upload_file: Mutex<Option<PathBuf>>,
}

enum RuntimeJob {
    Export(ExportJobInput),
    Restore(RestoreJobInput),
}

impl Runtime {
    fn new(id: String, job: RuntimeJob) -> Self {
        Self {
            id,
            cancel: CancelFlag::new(),
            tally: Arc::new(Mutex::new(StderrTally::new())),
            kills: Mutex::new(Vec::new()),
            job,
            last_persist: AtomicI64::new(0),
            done: Mutex::new(None),
            upload_file: Mutex::new(None),
        }
    }

    fn register_process(&self, killer: ProcessKiller) {
        lock(&self.kills).push(killer);
    }
}

/// One completion signal, like the `done` promise. It can be awaited from any
/// number of places.
struct DoneSignal {
    complete: std::sync::atomic::AtomicBool,
    notify: tokio::sync::Notify,
}

impl DoneSignal {
    fn new() -> Self {
        Self {
            complete: std::sync::atomic::AtomicBool::new(false),
            notify: tokio::sync::Notify::new(),
        }
    }

    fn complete(&self) {
        self.complete.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    async fn wait(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            let _ = notified.as_mut().enable();
            if self.complete.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }
}

struct PersistRequest {
    job: Job,
    ack: Option<oneshot::Sender<Result<(), JobStoreError>>>,
}

impl JobStore {
    /// Creates the store. Nothing is read or written until [`JobStore::init`].
    pub fn new(options: JobStoreOptions) -> Self {
        let dir = options
            .dir
            .unwrap_or_else(|| crate::dirs::data_dir().join("jobs"));
        let max_running = options
            .max_running
            .unwrap_or(DEFAULT_MAX_RUNNING)
            .clamp(1, MAX_RUNNING_LIMIT);
        let retention_ms = options
            .retention_ms
            .unwrap_or(DEFAULT_RETENTION_HOURS * HOUR_MS);
        let keep = options.keep.unwrap_or(KEEP_FINISHED).max(1);
        let tunnels = options
            .tunnels
            .unwrap_or_else(|| Arc::new(TunnelManager::new()));
        Self {
            inner: Arc::new(Inner {
                dir,
                max_running,
                retention_ms,
                keep,
                tunnels,
                state: Mutex::new(State {
                    jobs: IndexMap::new(),
                    active: IndexMap::new(),
                    queue: VecDeque::new(),
                    running: 0,
                    loaded: false,
                    stopped: false,
                }),
                init_lock: tokio::sync::Mutex::new(()),
                writer: Mutex::new(None),
                timer: Mutex::new(None),
            }),
        }
    }

    /// The jobs directory.
    pub fn dir(&self) -> &Path {
        &self.inner.dir
    }

    /// Loads the finished jobs and marks any job left running by a previous
    /// process as interrupted. Concurrent callers share one load; a failed
    /// load can be retried by the next call.
    pub async fn init(&self) -> Result<(), JobStoreError> {
        if lock(&self.inner.state).loaded {
            return Ok(());
        }
        let _guard = self.inner.init_lock.lock().await;
        if lock(&self.inner.state).loaded {
            return Ok(());
        }
        ensure_writer(&self.inner);
        load(&self.inner).await
    }

    /// The jobs, newest first, without their logs.
    pub async fn list(&self) -> Result<Vec<JobSummary>, JobStoreError> {
        self.init().await?;
        let state = lock(&self.inner.state);
        let mut jobs: Vec<&Job> = state.jobs.values().collect();
        jobs.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(jobs.into_iter().map(Job::summary).collect())
    }

    /// One job with its log. A running job's log comes from its live tally
    /// when no final log was stored yet.
    pub async fn get(&self, id: &str) -> Result<Option<Job>, JobStoreError> {
        self.init().await?;
        let state = lock(&self.inner.state);
        let Some(job) = state.jobs.get(id) else {
            return Ok(None);
        };
        let mut job = job.clone();
        if let Some(runtime) = state.active.get(id)
            && job.log.is_none()
        {
            job.log = Some(lock(&runtime.tally).log());
        }
        Ok(Some(job))
    }

    /// Creates an export job and queues it. The returned summary already says
    /// `running` when a slot is free, like the reference's synchronous pump.
    pub async fn create_export(&self, input: ExportJobInput) -> Result<JobSummary, JobStoreError> {
        self.init().await?;
        let meta = Job {
            id: new_job_id()?,
            kind: JobKind::Export,
            status: JobStatus::Queued,
            connection_id: input.connection.id.clone(),
            connection_name: input.connection.name.clone(),
            database: input.database.clone(),
            format: input.request.format.as_str().to_owned(),
            content: Some(input.request.content),
            atomic: None,
            clean: None,
            created_at: now(),
            started_at: None,
            finished_at: None,
            bytes: None,
            errors: None,
            exit_code: None,
            message: None,
            filename: Some(export_filename(
                &input.database,
                input.request.format,
                Local::now(),
            )),
            log: None,
        };
        let fallback = meta.summary();
        create_dir_0700(&job_dir(&self.inner, &meta.id)).await?;
        persist(&self.inner, meta.clone()).await?;
        let id = meta.id.clone();
        {
            let mut state = lock(&self.inner.state);
            state.jobs.insert(meta.id.clone(), meta);
            let runtime = Arc::new(Runtime::new(id.clone(), RuntimeJob::Export(input)));
            state.active.insert(id.clone(), runtime);
            state.queue.push_back(id.clone());
        }
        Ok(pump(&self.inner, Some(&id))
            .map(|job| job.summary())
            .unwrap_or(fallback))
    }

    /// Creates a restore job and the file its upload goes into. The route
    /// writes the body, then calls [`JobStore::upload_complete`].
    pub async fn begin_restore(
        &self,
        input: RestoreJobInput,
    ) -> Result<BegunRestore, JobStoreError> {
        self.init().await?;
        let meta = Job {
            id: new_job_id()?,
            kind: JobKind::Restore,
            status: JobStatus::Uploading,
            connection_id: input.connection.id.clone(),
            connection_name: input.connection.name.clone(),
            database: input.params.database.clone(),
            format: input.params.format.as_str().to_owned(),
            content: None,
            atomic: Some(input.params.atomic),
            clean: Some(input.params.clean),
            created_at: now(),
            started_at: None,
            finished_at: None,
            bytes: None,
            errors: None,
            exit_code: None,
            message: None,
            filename: None,
            log: None,
        };
        let dir = job_dir(&self.inner, &meta.id);
        create_dir_0700(&dir).await?;
        let file = dir.join(match input.params.format {
            RestoreFormat::Custom => "dump.dump",
            _ => "dump.sql",
        });
        persist(&self.inner, meta.clone()).await?;
        let id = meta.id.clone();
        let runtime = Arc::new(Runtime::new(id.clone(), RuntimeJob::Restore(input)));
        *lock(&runtime.upload_file) = Some(file.clone());
        {
            let mut state = lock(&self.inner.state);
            state.jobs.insert(id.clone(), meta.clone());
            state.active.insert(id, runtime);
        }
        Ok(BegunRestore {
            job: meta.summary(),
            file,
            cancel: {
                let state = lock(&self.inner.state);
                state
                    .active
                    .get(&meta.id)
                    .map(|runtime| runtime.cancel.clone())
                    .unwrap_or_default()
            },
        })
    }

    /// The upload is on disk; queue the restore for a free slot.
    pub async fn upload_complete(
        &self,
        id: &str,
        bytes: u64,
    ) -> Result<Option<JobSummary>, JobStoreError> {
        self.init().await?;
        let to_persist = {
            let mut state = lock(&self.inner.state);
            if !state.active.contains_key(id) {
                return Ok(state.jobs.get(id).map(Job::summary));
            }
            let Some(job) = state.jobs.get_mut(id) else {
                return Ok(None);
            };
            if job.status != JobStatus::Uploading {
                return Ok(Some(job.summary()));
            }
            job.bytes = Some(bytes);
            job.status = JobStatus::Queued;
            Some(job.clone())
        };
        if let Some(job) = to_persist {
            persist(&self.inner, job).await?;
        }
        {
            let mut state = lock(&self.inner.state);
            state.queue.push_back(id.to_owned());
        }
        Ok(pump(&self.inner, Some(id)).map(|job| job.summary()))
    }

    /// The upload failed or was aborted. The job stays in the list so the
    /// reason is visible.
    pub async fn upload_failed(&self, id: &str, message: &str) -> Result<(), JobStoreError> {
        self.init().await?;
        let mut to_persist = None;
        {
            let mut state = lock(&self.inner.state);
            let Some(runtime) = state.active.get(id).cloned() else {
                return Ok(());
            };
            if let Some(job) = state.jobs.get_mut(id)
                && job.status == JobStatus::Uploading
            {
                let aborted = runtime.cancel.is_cancelled();
                job.status = if aborted {
                    JobStatus::Cancelled
                } else {
                    JobStatus::Failed
                };
                job.message = Some(if aborted {
                    "The upload was cancelled.".to_owned()
                } else {
                    message_of(message)
                });
                job.finished_at = Some(now());
                to_persist = Some(job.clone());
            }
        }
        if let Some(job) = to_persist {
            persist(&self.inner, job).await?;
        }
        let upload_file = {
            let mut state = lock(&self.inner.state);
            let runtime = state.active.shift_remove(id);
            runtime.and_then(|runtime| lock(&runtime.upload_file).clone())
        };
        if let Some(file) = upload_file {
            remove_path_force(&file).await.ok();
        }
        Ok(())
    }

    /// Stops a queued, uploading or running job. The process is killed and
    /// its temp file removed.
    pub async fn cancel(&self, id: &str) -> Result<Option<JobSummary>, JobStoreError> {
        self.init().await?;
        let (updated, runtime, upload_file) = {
            let mut state = lock(&self.inner.state);
            let Some(meta) = state.jobs.get(id).cloned() else {
                return Ok(None);
            };
            if is_terminal_job(meta.status) {
                return Ok(Some(meta.summary()));
            }
            let runtime = state.active.get(id).cloned();
            let job = state
                .jobs
                .get_mut(id)
                .map(|job| {
                    job.status = JobStatus::Cancelled;
                    job.message = Some("The job was cancelled.".to_owned());
                    job.finished_at = Some(now());
                    job.clone()
                })
                .unwrap_or(meta);
            if let Some(runtime) = runtime.clone() {
                runtime.cancel.cancel();
                state.queue.retain(|queued| queued != id);
                if job.started_at.is_none() {
                    let file = lock(&runtime.upload_file).clone();
                    state.active.shift_remove(id);
                    (job, Some(runtime), file)
                } else {
                    (job, Some(runtime), None)
                }
            } else {
                (job, None, None)
            }
        };
        if let Some(file) = upload_file {
            remove_path_force(&file).await.ok();
        }
        if runtime.is_some() {
            persist(&self.inner, updated.clone()).await?;
        }
        Ok(Some(updated.summary()))
    }

    /// Removes a finished job and its files.
    pub async fn dismiss(&self, id: &str) -> Result<bool, JobStoreError> {
        self.init().await?;
        let Some(meta) = lock(&self.inner.state).jobs.get(id).cloned() else {
            return Ok(false);
        };
        if !is_terminal_job(meta.status) {
            return Ok(false);
        }
        // The runner may have set the final status just before its finally
        // block clears the runtime.
        let done = lock(&self.inner.state)
            .active
            .get(id)
            .and_then(|runtime| lock(&runtime.done).clone());
        if let Some(done) = done {
            done.wait().await;
        }
        if lock(&self.inner.state).active.contains_key(id) {
            return Ok(false);
        }
        remove_dir_all_force(&job_dir(&self.inner, id))
            .await
            .map_err(|error| io_error(&job_dir(&self.inner, id), error))?;
        lock(&self.inner.state).jobs.shift_remove(id);
        Ok(true)
    }

    /// The finished export file, or `None` when the job is not a finished
    /// export or the file is gone.
    pub async fn download(&self, id: &str) -> Result<Option<Download>, JobStoreError> {
        self.init().await?;
        let meta = lock(&self.inner.state).jobs.get(id).cloned();
        let Some(meta) = meta else {
            return Ok(None);
        };
        if meta.kind != JobKind::Export || meta.status != JobStatus::Done {
            return Ok(None);
        }
        let Some(filename) = meta.filename else {
            return Ok(None);
        };
        let file = job_dir(&self.inner, id).join(&filename);
        match tokio::fs::metadata(&file).await {
            Ok(_) => Ok(Some(Download { file, filename })),
            Err(_) => Ok(None),
        }
    }

    /// Deletes finished jobs past the retention time or over the keep count.
    pub async fn cleanup(&self) -> Result<(), JobStoreError> {
        if !lock(&self.inner.state).loaded {
            self.init().await?;
        }
        cleanup(&self.inner).await
    }

    /// Marks running jobs interrupted, then kills their child processes. The
    /// production server calls this when it is about to exit; the writes are
    /// synchronous because the process is about to end.
    pub fn stop_sync(&self) {
        lock(&self.inner.state).stopped = true;
        let runtimes: Vec<Arc<Runtime>> =
            lock(&self.inner.state).active.values().cloned().collect();
        for runtime in runtimes {
            let interrupted = {
                let mut state = lock(&self.inner.state);
                state.jobs.get_mut(&runtime.id).and_then(|job| {
                    if is_terminal_job(job.status) {
                        return None;
                    }
                    job.status = JobStatus::Interrupted;
                    job.message = Some("pow/view stopped before the job finished.".to_owned());
                    job.finished_at = Some(now());
                    Some(job.clone())
                })
            };
            if let Some(job) = interrupted {
                remove_job_files_sync(&self.inner.dir, &runtime.id);
                persist_sync(&self.inner, &job);
            }
            let kills = lock(&runtime.kills).clone();
            for kill in kills {
                kill.kill();
            }
        }
    }

    /// Stops the store and waits for the running jobs to settle. Used by tests
    /// and shutdown paths.
    pub async fn stop(&self) {
        lock(&self.inner.state).stopped = true;
        if let Some(timer) = lock(&self.inner.timer).take() {
            timer.abort();
        }
        let runtimes: Vec<Arc<Runtime>> =
            lock(&self.inner.state).active.values().cloned().collect();
        for runtime in &runtimes {
            runtime.cancel.cancel();
        }
        for runtime in &runtimes {
            let done = lock(&runtime.done).clone();
            if let Some(done) = done {
                done.wait().await;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Running
// ---------------------------------------------------------------------------

/// Starts queued jobs while a slot is free. The status change and the queued
/// metadata write happen before the runner task starts, so a caller sees
/// `running` at once, like the reference's synchronous `execute` prefix.
fn pump(inner: &Arc<Inner>, capture: Option<&str>) -> Option<Job> {
    let mut captured = None;
    loop {
        let (runtime, done) = {
            let mut state = lock(&inner.state);
            if state.stopped || state.running >= inner.max_running {
                break;
            }
            let Some(id) = state.queue.pop_front() else {
                break;
            };
            let Some(runtime) = state.active.get(&id).cloned() else {
                continue;
            };
            let Some(job) = state.jobs.get_mut(&id) else {
                continue;
            };
            if job.status != JobStatus::Queued {
                continue;
            }
            job.status = JobStatus::Running;
            job.started_at = Some(now());
            let snapshot = job.clone();
            let done = Arc::new(DoneSignal::new());
            *lock(&runtime.done) = Some(done.clone());
            state.running += 1;
            // Inside the state lock, so a concurrent cancel cannot enqueue its
            // write first and then be overwritten by this older snapshot.
            enqueue(inner, snapshot.clone());
            if capture == Some(id.as_str()) {
                captured = Some(snapshot);
            }
            (runtime, done)
        };
        let inner = inner.clone();
        tokio::spawn(async move {
            execute(inner.clone(), runtime).await;
            {
                let mut state = lock(&inner.state);
                state.running = state.running.saturating_sub(1);
            }
            pump(&inner, None);
            done.complete();
        });
    }
    if captured.is_none()
        && let Some(id) = capture
    {
        captured = lock(&inner.state).jobs.get(id).cloned();
    }
    captured
}

async fn execute(inner: Arc<Inner>, runtime: Arc<Runtime>) {
    match &runtime.job {
        RuntimeJob::Export(input) => run_export_job(&inner, &runtime, input).await,
        RuntimeJob::Restore(input) => run_restore_job(&inner, &runtime, input).await,
    }
    let id = runtime.id.clone();
    {
        let mut state = lock(&inner.state);
        if let Some(job) = state.jobs.get_mut(&id) {
            if job.status == JobStatus::Running {
                job.status = JobStatus::Failed;
                job.message = Some("The job stopped without a result.".to_owned());
            }
            if job.finished_at.is_none() {
                job.finished_at = Some(now());
            }
            if job.log.is_none() {
                job.log = Some(lock(&runtime.tally).log());
            }
        }
    }
    let snapshot = lock(&inner.state).jobs.get(&id).cloned();
    if let Some(job) = snapshot
        && let Err(error) = persist(&inner, job).await
    {
        error!("[powview] could not save a job: {error}");
    }
    lock(&inner.state).active.shift_remove(&id);
}

async fn run_export_job(inner: &Arc<Inner>, runtime: &Arc<Runtime>, input: &ExportJobInput) {
    let dir = job_dir(inner, &runtime.id);
    let part = dir.join("export.part");
    let result: Result<(), String> = async {
        let target = pg_target(&inner.tunnels, &input.connection, &input.database)
            .await
            .map_err(|error| error.to_string())?;
        let plan = build_dump_plan(&input.pg_dump, &target, &input.request)
            .map_err(|error| error.message().to_owned())?;
        let runtime_for_proc = runtime.clone();
        let inner_for_bytes = inner.clone();
        let runtime_for_bytes = runtime.clone();
        let mut hooks = DumpHooks {
            tally: None,
            on_proc: Some(Box::new(move |killer| {
                runtime_for_proc.register_process(killer);
            })),
            on_bytes: Some(Box::new(move |bytes| {
                with_job(&inner_for_bytes, &runtime_for_bytes.id, |job| {
                    job.bytes = Some(bytes);
                });
                maybe_persist(&inner_for_bytes, &runtime_for_bytes);
            })),
            on_line: None,
            cancel: runtime.cancel.clone(),
        };
        let outcome = run_dump(&plan, &part, &mut hooks)
            .await
            .map_err(|error| error.message().to_owned())?;
        with_job(inner, &runtime.id, |job| {
            job.bytes = Some(outcome.bytes);
            job.exit_code = Some(i64::from(outcome.exit_code));
        });
        if outcome.cancelled || runtime.cancel.is_cancelled() {
            remove_path_force(&part).await.ok();
            finish(
                inner,
                runtime,
                JobStatus::Cancelled,
                Some("The backup was cancelled.".to_owned()),
                None,
            );
            return Ok(());
        }
        if outcome.exit_code != 0 {
            remove_path_force(&part).await.ok();
            finish(
                inner,
                runtime,
                JobStatus::Failed,
                Some(format!("pg_dump failed (exit {}).", outcome.exit_code)),
                Some(outcome.log),
            );
            return Ok(());
        }
        let filename = lock(&inner.state)
            .jobs
            .get(&runtime.id)
            .and_then(|job| job.filename.clone())
            .unwrap_or_else(|| {
                export_filename(&input.database, input.request.format, Local::now())
            });
        with_job(inner, &runtime.id, |job| {
            job.filename = Some(filename.clone());
        });
        tokio::fs::rename(&part, dir.join(&filename))
            .await
            .map_err(|error| error.to_string())?;
        finish(inner, runtime, JobStatus::Done, None, Some(outcome.log));
        Ok(())
    }
    .await;
    if let Err(message) = result {
        remove_path_force(&part).await.ok();
        if runtime.cancel.is_cancelled() {
            finish(
                inner,
                runtime,
                JobStatus::Cancelled,
                Some("The backup was cancelled.".to_owned()),
                None,
            );
        } else {
            finish(inner, runtime, JobStatus::Failed, Some(message), None);
        }
    }
}

async fn run_restore_job(inner: &Arc<Inner>, runtime: &Arc<Runtime>, input: &RestoreJobInput) {
    let file = lock(&runtime.upload_file).clone();
    let Some(file) = file else {
        finish(
            inner,
            runtime,
            JobStatus::Failed,
            Some("The uploaded file is missing.".to_owned()),
            None,
        );
        return;
    };
    let result: Result<(JobStatus, Option<String>, Option<String>), String> = async {
        let target = pg_target(&inner.tunnels, &input.connection, &input.params.database)
            .await
            .map_err(|error| error.to_string())?;
        let file_text = file.to_string_lossy().into_owned();
        let plan = match input.psql.as_deref() {
            Some(psql) => RestoreRunPlan::Script(build_script_restore_plan(
                &input.binary,
                psql,
                &target,
                &input.params,
                &file_text,
            )),
            None => RestoreRunPlan::Single(build_restore_plan(
                &input.binary,
                &target,
                &input.params,
                &file_text,
            )),
        };
        let runtime_for_proc = runtime.clone();
        let mut hooks = RestoreHooks {
            tally: Some(runtime.tally.clone()),
            on_proc: Some(Box::new(move |killer| {
                runtime_for_proc.register_process(killer);
            })),
            on_line: None,
            cancel: runtime.cancel.clone(),
        };
        let outcome = run_restore(&plan, &mut hooks)
            .await
            .map_err(|error| error.message().to_owned())?;
        let log = tidy_log(&outcome.log, &file_text);
        with_job(inner, &runtime.id, |job| {
            job.errors = Some(outcome.errors);
            job.exit_code = Some(i64::from(outcome.exit_code));
        });
        if outcome.cancelled || runtime.cancel.is_cancelled() {
            return Ok((
                JobStatus::Cancelled,
                Some(if input.params.atomic {
                    "The restore was cancelled. Nothing was changed.".to_owned()
                } else {
                    "The restore was cancelled. Some changes may have been applied.".to_owned()
                }),
                Some(log),
            ));
        }
        if outcome.exit_code != 0 {
            return Ok((
                JobStatus::Failed,
                Some(if input.params.atomic {
                    "The restore stopped with an error. Nothing was changed.".to_owned()
                } else {
                    "The restore finished with errors.".to_owned()
                }),
                Some(log),
            ));
        }
        Ok((JobStatus::Done, None, Some(log)))
    }
    .await;
    // The reference removes the upload in `finally`, after the tool settles;
    // removing it before the final status makes "done means the file is gone"
    // observable at the same moment.
    remove_path_force(&file).await.ok();
    match result {
        Ok((status, message, log)) => finish(inner, runtime, status, message, log),
        Err(message) => {
            if runtime.cancel.is_cancelled() {
                finish(
                    inner,
                    runtime,
                    JobStatus::Cancelled,
                    Some("The restore was cancelled.".to_owned()),
                    None,
                );
            } else {
                finish(inner, runtime, JobStatus::Failed, Some(message), None);
            }
        }
    }
}

/// Applies a change to one job record, ignoring a job that is gone.
fn with_job(inner: &Inner, id: &str, change: impl FnOnce(&mut Job)) {
    if let Some(job) = lock(&inner.state).jobs.get_mut(id) {
        change(job);
    }
}

/// Sets the final state, unless a cancel or shutdown that arrived while the
/// tool was stopping should stay what it was.
fn finish(
    inner: &Inner,
    runtime: &Runtime,
    status: JobStatus,
    message: Option<String>,
    log: Option<String>,
) {
    if let Some(job) = lock(&inner.state).jobs.get_mut(&runtime.id) {
        if (job.status == JobStatus::Cancelled || job.status == JobStatus::Interrupted)
            && status != job.status
        {
            return;
        }
        job.status = status;
        job.message = message;
        job.finished_at = Some(now());
        if log.is_some() {
            job.log = log;
        }
    }
}

fn maybe_persist(inner: &Inner, runtime: &Runtime) {
    let time = now_ms();
    let last = runtime.last_persist.load(Ordering::SeqCst);
    if time - last < PROGRESS_WRITE_MS {
        return;
    }
    runtime.last_persist.store(time, Ordering::SeqCst);
    let snapshot = lock(&inner.state).jobs.get(&runtime.id).cloned();
    if let Some(job) = snapshot {
        enqueue(inner, job);
    }
}

// ---------------------------------------------------------------------------
// Storage
// ---------------------------------------------------------------------------

fn job_dir(inner: &Inner, id: &str) -> PathBuf {
    inner.dir.join(id)
}

fn meta_file(inner: &Inner, id: &str) -> PathBuf {
    job_dir(inner, id).join(META_FILE)
}

async fn create_dir_0700(dir: &Path) -> Result<(), JobStoreError> {
    let mut builder = tokio::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder
        .create(dir)
        .await
        .map_err(|error| io_error(dir, error))
}

async fn remove_dir_all_force(path: &Path) -> std::io::Result<()> {
    match tokio::fs::remove_dir_all(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// `rm(path, { recursive: true, force: true })`: a file or a directory.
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

fn remove_path_force_sync(path: &Path) {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => {
            let _ = std::fs::remove_dir_all(path);
        }
        Ok(_) => {
            let _ = std::fs::remove_file(path);
        }
        Err(_) => {}
    }
}

/// Reads `meta.json`, like `readMeta`: `Ok(None)` means the folder has no
/// useful state and is removed; `Err` means a disk error, so the folder is
/// kept for the next start.
async fn read_meta(inner: &Inner, id: &str) -> Result<Option<Job>, JobStoreError> {
    let file = meta_file(inner, id);
    let raw = match tokio::fs::read_to_string(&file).await {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(&file, error)),
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
        error!("[powview] job {id}: meta.json is not valid JSON; the folder is removed.");
        return Ok(None);
    };
    let Ok(meta) = serde_json::from_value::<Job>(value) else {
        error!("[powview] job {id}: meta.json is not valid; the folder is removed.");
        return Ok(None);
    };
    if meta.id != id {
        error!("[powview] job {id}: meta.json is not valid; the folder is removed.");
        return Ok(None);
    }
    Ok(Some(meta))
}

async fn remove_job_files(dir: &Path, id: &str) {
    let dir = dir.join(id);
    let Ok(mut entries) = tokio::fs::read_dir(&dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if entry.file_name() == META_FILE {
            continue;
        }
        let _ = remove_path_force(&entry.path()).await;
    }
}

fn remove_job_files_sync(dir: &Path, id: &str) {
    let dir = dir.join(id);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name() == META_FILE {
            continue;
        }
        remove_path_force_sync(&entry.path());
    }
}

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
        match read_meta(inner, &name).await {
            Err(error) => {
                // A permission or disk error is not a reason to delete a job folder.
                error!("[powview] job {name}: could not read meta.json: {error}");
                continue;
            }
            Ok(None) => {
                // A directory without readable metadata has no useful state.
                let dir = inner.dir.join(&name);
                if let Err(error) = remove_dir_all_force(&dir).await {
                    error!("[powview] job {name}: could not remove the folder: {error}");
                }
                continue;
            }
            Ok(Some(mut meta)) => {
                if !is_terminal_job(meta.status) {
                    meta.status = JobStatus::Interrupted;
                    meta.message = Some("pow/view stopped before the job finished.".to_owned());
                    meta.finished_at = Some(now());
                    remove_job_files(&inner.dir, &meta.id).await;
                    persist(inner, meta.clone()).await?;
                } else if meta.status == JobStatus::Interrupted {
                    // A graceful stop marks the job and removes its payload; a
                    // crash may have left it behind.
                    remove_job_files(&inner.dir, &meta.id).await;
                }
                lock(&inner.state).jobs.insert(meta.id.clone(), meta);
            }
        }
    }
    lock(&inner.state).loaded = true;
    cleanup(inner).await?;
    let weak = Arc::downgrade(inner);
    let timer = tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(HOUR_MS)).await;
            let Some(inner) = weak.upgrade() else {
                break;
            };
            if let Err(error) = cleanup(&inner).await {
                error!("[powview] could not clean up jobs: {error}");
            }
        }
    });
    *lock(&inner.timer) = Some(timer);
    Ok(())
}

async fn cleanup(inner: &Arc<Inner>) -> Result<(), JobStoreError> {
    let (finished, loaded) = {
        let state = lock(&inner.state);
        let mut finished: Vec<Job> = state
            .jobs
            .values()
            .filter(|job| is_terminal_job(job.status))
            .cloned()
            .collect();
        finished.sort_by(|a, b| {
            let a_key = a.finished_at.as_deref().unwrap_or(&a.created_at);
            let b_key = b.finished_at.as_deref().unwrap_or(&b.created_at);
            b_key.cmp(a_key)
        });
        (finished, state.loaded)
    };
    if !loaded {
        return Ok(());
    }
    for job in &finished {
        let done = lock(&inner.state)
            .active
            .get(&job.id)
            .and_then(|runtime| lock(&runtime.done).clone());
        if let Some(done) = done {
            done.wait().await;
        }
    }
    let retention = inner.retention_ms.min(i64::MAX as u64) as i64;
    let cutoff = now_ms().saturating_sub(retention);
    let mut remove = Vec::new();
    for (index, job) in finished.iter().enumerate() {
        if lock(&inner.state).active.contains_key(&job.id) {
            continue;
        }
        let finished_at = parse_js_date_ms(
            job.finished_at
                .as_deref()
                .unwrap_or(job.created_at.as_str()),
        );
        if index >= inner.keep || finished_at.is_some_and(|time| time < cutoff) {
            remove.push(job.id.clone());
        }
    }
    for id in remove {
        let dir = job_dir(inner, &id);
        match remove_dir_all_force(&dir).await {
            Ok(()) => {
                lock(&inner.state).jobs.shift_remove(&id);
            }
            Err(error) => {
                // Keep the record and try again on the next cleanup.
                error!("[powview] could not remove job {id}: {error}");
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Serialized metadata writes
// ---------------------------------------------------------------------------

/// Starts the writer task on first use. The task owns all `meta.json` writes,
/// so they happen in call order, like the reference's `writeChain`.
fn ensure_writer(inner: &Inner) -> mpsc::UnboundedSender<PersistRequest> {
    let mut writer = lock(&inner.writer);
    if let Some(sender) = writer.as_ref() {
        return sender.clone();
    }
    let (sender, receiver) = mpsc::unbounded_channel();
    tokio::spawn(writer_loop(inner.dir.clone(), receiver));
    *writer = Some(sender.clone());
    sender
}

fn enqueue(inner: &Inner, job: Job) {
    let sender = ensure_writer(inner);
    if sender.send(PersistRequest { job, ack: None }).is_err() {
        error!("[powview] could not save a job: the metadata writer stopped");
    }
}

async fn persist(inner: &Inner, job: Job) -> Result<(), JobStoreError> {
    let sender = ensure_writer(inner);
    let (ack, wait) = oneshot::channel();
    sender
        .send(PersistRequest {
            job,
            ack: Some(ack),
        })
        .map_err(|_| JobStoreError::WriterClosed)?;
    wait.await.map_err(|_| JobStoreError::WriterClosed)?
}

fn persist_sync(inner: &Inner, job: &Job) {
    let file = meta_file(inner, &job.id);
    let value = job.for_persist();
    if let Err(error) = json_file::write_json_file(&file, &value) {
        error!("[powview] could not save a job: {error}");
    }
}

async fn writer_loop(dir: PathBuf, mut receiver: mpsc::UnboundedReceiver<PersistRequest>) {
    while let Some(request) = receiver.recv().await {
        let PersistRequest { job, ack } = request;
        let file = dir.join(&job.id).join(META_FILE);
        let value = job.for_persist();
        let result =
            match tokio::task::spawn_blocking(move || json_file::write_json_file(&file, &value))
                .await
            {
                Ok(result) => result.map_err(JobStoreError::Write),
                Err(error) => Err(JobStoreError::Join(error)),
            };
        if let Err(error) = &result {
            error!("[powview] could not save a job: {error}");
        }
        if let Some(ack) = ack {
            let _ = ack.send(result);
        }
    }
}

// ---------------------------------------------------------------------------
// Process-wide store (jobStore)
// ---------------------------------------------------------------------------

/// The one store of this process, created on first use.
///
/// The reference keeps it on `globalThis` so a dev reload cannot start a
/// second one; a Rust process has no reload, so a `OnceLock` is enough.
pub fn job_store() -> &'static JobStore {
    static STORE: OnceLock<JobStore> = OnceLock::new();
    STORE.get_or_init(|| {
        let max_running = env_int("POWVIEW_MAX_JOBS", DEFAULT_MAX_RUNNING as i64) as usize;
        let retention_hours = env_int(
            "POWVIEW_JOB_RETENTION_HOURS",
            DEFAULT_RETENTION_HOURS as i64,
        ) as u64;
        JobStore::new(JobStoreOptions {
            max_running: Some(max_running),
            retention_ms: Some(retention_hours.saturating_mul(HOUR_MS)),
            ..JobStoreOptions::default()
        })
    })
}

/// The global `JOBS_STOP` hook: marks running jobs interrupted and asks their
/// processes to stop, without waiting. The server phase calls it on SIGTERM.
pub fn stop_jobs() {
    job_store().stop_sync();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(patch: impl FnOnce(&mut Job)) -> Job {
        let mut job = Job {
            id: "11111111-1111-4111-8111-111111111111".to_owned(),
            kind: JobKind::Export,
            status: JobStatus::Running,
            connection_id: "c1".to_owned(),
            connection_name: "Demo".to_owned(),
            database: "shop".to_owned(),
            format: "sql".to_owned(),
            content: Some(ExportContent::All),
            atomic: None,
            clean: None,
            created_at: "2026-01-01T00:00:00.000Z".to_owned(),
            started_at: Some("2026-01-01T00:00:00.000Z".to_owned()),
            finished_at: None,
            bytes: None,
            errors: None,
            exit_code: None,
            message: None,
            filename: None,
            log: None,
        };
        patch(&mut job);
        job
    }

    #[test]
    fn job_ids_are_lowercase_uuids() {
        assert!(is_job_id("11111111-1111-4111-8111-111111111111"));
        assert!(is_job_id(&new_job_id().expect("an id")));
        for value in [
            "",
            "..",
            "../../etc/passwd",
            "11111111-1111-4111-8111-11111111111Z",
            "11111111111141118111111111111111",
            "AAAAAAAA-1111-4111-8111-111111111111",
        ] {
            assert!(!is_job_id(value), "{value}");
        }
    }

    #[test]
    fn new_ids_are_version_4() {
        let id = new_job_id().expect("an id");
        assert_eq!(id.as_bytes()[14], b'4');
        assert!(matches!(id.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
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
    fn titles_and_labels_match_the_reference() {
        assert_eq!(job_title(JobKind::Export, "shop"), "Backup shop");
        assert_eq!(job_title(JobKind::Restore, "shop"), "Restore shop");
        assert_eq!(job_status_label(JobStatus::Uploading), "Uploading");
        assert_eq!(job_status_label(JobStatus::Queued), "Queued");
        assert_eq!(job_status_label(JobStatus::Running), "Running");
        assert_eq!(job_status_label(JobStatus::Done), "Done");
        assert_eq!(job_status_label(JobStatus::Failed), "Failed");
        assert_eq!(job_status_label(JobStatus::Cancelled), "Cancelled");
        assert_eq!(job_status_label(JobStatus::Interrupted), "Interrupted");
    }

    #[test]
    fn formats_use_the_dialog_words() {
        assert_eq!(format_job_format("sql"), "SQL");
        assert_eq!(format_job_format("sql-gz"), "Compressed SQL");
        assert_eq!(format_job_format("custom"), "pg_dump custom");
        assert_eq!(format_job_format("other"), "other");
    }

    #[test]
    fn duration_uses_the_finish_time_or_now() {
        let running = job(|_| {});
        assert_eq!(
            job_duration_ms(
                &running,
                parse_js_date_ms("2026-01-01T00:00:02.000Z").expect("time")
            ),
            Some(2_000)
        );
        let done = job(|job| {
            job.status = JobStatus::Done;
            job.finished_at = Some("2026-01-01T00:00:05.000Z".to_owned());
        });
        assert_eq!(job_duration_ms(&done, 0), Some(5_000));
        let queued = job(|job| {
            job.status = JobStatus::Queued;
            job.started_at = None;
        });
        assert_eq!(job_duration_ms(&queued, 0), None);
        // A clock that went backwards never yields a negative duration.
        let earlier = job(|job| {
            job.started_at = Some("2026-01-01T00:00:10.000Z".to_owned());
        });
        assert_eq!(job_duration_ms(&earlier, 0), Some(0));
    }

    #[test]
    fn job_wire_shape_uses_camel_case_and_omits_absent_fields() {
        let value = serde_json::to_value(job(|job| {
            job.status = JobStatus::Done;
            job.bytes = Some(10);
            job.exit_code = Some(0);
            job.finished_at = Some("2026-01-01T00:00:01.000Z".to_owned());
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
    fn a_null_optional_field_is_not_a_missing_one() {
        // The reference schema accepts `undefined` (absent) but not `null`.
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
        assert!(serde_json::from_str::<Job>(raw).is_err());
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

    #[test]
    fn messages_are_capped_like_message_of() {
        let short = message_of("boom");
        assert_eq!(short, "boom");
        let long = message_of(&"é".repeat(2_001));
        assert!(long.ends_with("..."));
        assert_eq!(long.trim_end_matches('.').chars().count(), 2_000);
    }

    #[test]
    fn summaries_drop_the_log() {
        let summary = job(|job| job.log = Some("hidden".to_owned())).summary();
        let value = serde_json::to_value(summary).expect("json");
        assert!(value.get("log").is_none());
        assert_eq!(value["id"], "11111111-1111-4111-8111-111111111111");
    }

    #[test]
    fn paths_match_the_reference() {
        let id = "11111111-1111-4111-8111-111111111111";
        assert_eq!(job_path(id), format!("/api/jobs/{id}"));
        assert_eq!(job_cancel_path(id), format!("/api/jobs/{id}/cancel"));
        assert_eq!(job_download_path(id), format!("/api/jobs/{id}/download"));
        assert_eq!(JOBS_PATH, "/api/jobs");
        assert_eq!(EXPORT_JOB_PATH, "/api/export/database");
        assert_eq!(JOB_POLL_MS, 1500);
        assert_eq!(JOBS_STOP, "powview.jobs.stop");
    }

    #[test]
    fn env_int_accepts_positive_integers_only() {
        // Uses a name no other test reads; the value is restored at the end.
        let name = "POWVIEW_TEST_P4D_ENV_INT";
        assert_eq!(env_int(name, 7), 7);
        // SAFETY: the test holds the crate's environment lock while mutating.
        let _guard = crate::run::lock_env_for_test();
        unsafe { std::env::set_var(name, "4") };
        assert_eq!(env_int(name, 7), 4);
        unsafe { std::env::set_var(name, "0") };
        assert_eq!(env_int(name, 7), 7);
        unsafe { std::env::set_var(name, "4.0") };
        assert_eq!(env_int(name, 7), 4);
        unsafe { std::env::set_var(name, "nope") };
        assert_eq!(env_int(name, 7), 7);
        unsafe { std::env::remove_var(name) };
    }
}
