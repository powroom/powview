//! Database export: runs `pg_dump` into a file owned by a background job.
//!
//! Port of the non-HTTP parts of `src/server/dump.server.ts` and of
//! `src/lib/db-export.ts`. Arguments are always an array (never a shell
//! string) and the password only ever travels in `PGPASSWORD`.
//!
//! The API is job-agnostic: [`run_dump`] takes explicit hooks for progress,
//! logging and cancellation instead of a job store.

use std::collections::HashMap;
use std::path::Path;

use chrono::{DateTime, Datelike, Local, Timelike};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::literal::quote_ident;
use crate::log_tail::{SharedLineCallback, SharedTally, StderrFeed, StderrTally};
use crate::pg_target::{PgTarget, child_path, conninfo, pg_client_env};
use crate::run::{CancelFlag, ProcessKiller, kill_channel, which};
use crate::store::redact_secrets;
use crate::text::{is_javascript_space, javascript_length, javascript_trim};

// ---------------------------------------------------------------------------
// Formats (src/lib/db-export.ts)
// ---------------------------------------------------------------------------

/// Export contents: `all` dumps structure and data.
pub const EXPORT_CONTENTS: [&str; 3] = ["all", "schema", "data"];

/// Export formats: plain SQL, gzipped SQL, or the custom format.
pub const EXPORT_FORMATS: [&str; 3] = ["sql", "sql-gz", "custom"];

/// What a backup holds. `schema` dumps structure only, `data` data only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExportContent {
    /// Structure and data.
    All,
    /// Structure only.
    Schema,
    /// Data only.
    Data,
}

impl ExportContent {
    /// The wire value, as in `EXPORT_CONTENTS`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Schema => "schema",
            Self::Data => "data",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "all" => Some(Self::All),
            "schema" => Some(Self::Schema),
            "data" => Some(Self::Data),
            _ => None,
        }
    }
}

/// The backup file format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExportFormat {
    /// Plain SQL.
    Sql,
    /// Plain SQL compressed by `pg_dump`.
    SqlGz,
    /// The `pg_dump` custom format.
    Custom,
}

impl ExportFormat {
    /// The wire value, as in `EXPORT_FORMATS`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sql => "sql",
            Self::SqlGz => "sql-gz",
            Self::Custom => "custom",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "sql" => Some(Self::Sql),
            "sql-gz" => Some(Self::SqlGz),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }
}

/// The single place that maps a format to its file extension.
pub fn export_extension(format: ExportFormat) -> &'static str {
    match format {
        ExportFormat::Custom => "dump",
        ExportFormat::SqlGz => "sql.gz",
        ExportFormat::Sql => "sql",
    }
}

/// The status route path.
pub const EXPORT_STATUS_PATH: &str = "/api/export/database/status";

/// Sent when `pg_dump` is not installed.
pub const PG_DUMP_MISSING_MESSAGE: &str = "pg_dump is not installed. The pow/view Docker image includes it; when running from source, install the PostgreSQL 18 client.";

/// Answer of `GET /api/export/database/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PgDumpStatus {
    /// Whether `pg_dump` is available.
    pub available: bool,
    /// The `pg_dump` version such as `"18.1"`, or null when it is missing.
    pub version: Option<String>,
}

/// One table of a table-scoped export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportTable {
    /// The table's schema.
    pub schema: String,
    /// The table's name.
    pub name: String,
}

/// A parsed database export request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatabaseExportRequest {
    /// The connection id.
    pub connection: String,
    /// The database to dump.
    pub database: String,
    /// What the backup holds.
    pub content: ExportContent,
    /// The backup file format.
    pub format: ExportFormat,
    /// Whole schemas; exclusive with `tables` (`pg_dump` ANDs them).
    pub schemas: Vec<String>,
    /// Individual tables; exclusive with `schemas`.
    pub tables: Vec<ExportTable>,
}

// ---------------------------------------------------------------------------
// Command line
// ---------------------------------------------------------------------------

/// The `pg_dump` arguments and environment for one export.
#[derive(Debug, Clone)]
pub struct DumpPlan {
    /// The full argument list; `args[0]` is the `pg_dump` program.
    pub args: Vec<String>,
    /// The child's environment, with the password only in `PGPASSWORD`.
    pub env: HashMap<String, String>,
}

/// Building a dump plan failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DumpPlanError {
    message: String,
}

impl DumpPlanError {
    /// The user-facing message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for DumpPlanError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for DumpPlanError {}

/// A `pg_dump` pattern for one name: double quoted, so case, dots and
/// wildcards stay literal. Delegates to the shared identifier quoting.
pub fn quote_pg_name(name: &str) -> String {
    quote_ident(name)
}

/// The `pg_dump` arguments and environment for one export. Pure: no process
/// is started.
///
/// `request.connection` and `request.database` are not used; the target
/// carries where `pg_dump` connects.
pub fn build_dump_plan(
    pg_dump: &str,
    target: &PgTarget,
    request: &DatabaseExportRequest,
) -> Result<DumpPlan, DumpPlanError> {
    if !request.schemas.is_empty() && !request.tables.is_empty() {
        return Err(DumpPlanError {
            message: "Choose schemas or tables, not both.".to_owned(),
        });
    }
    let mut args = vec![
        pg_dump.to_owned(),
        format!("--dbname={}", conninfo(target)),
        // Never prompt: a missing password fails instead of hanging.
        "--no-password".to_owned(),
        "--no-owner".to_owned(),
        "--no-privileges".to_owned(),
        if request.format == ExportFormat::Custom {
            "--format=custom".to_owned()
        } else {
            "--format=plain".to_owned()
        },
    ];
    // pg_dump gzips the plain output itself at level 6 (an integer --compress
    // means gzip in pg_dump 14 through 18).
    if request.format == ExportFormat::SqlGz {
        args.push("--compress=6".to_owned());
    }
    if request.content == ExportContent::Schema {
        args.push("--schema-only".to_owned());
    }
    if request.content == ExportContent::Data {
        args.push("--data-only".to_owned());
    }
    for schema in &request.schemas {
        args.push(format!("--schema={}", quote_pg_name(schema)));
    }
    for table in &request.tables {
        args.push(format!(
            "--table={}.{}",
            quote_pg_name(&table.schema),
            quote_pg_name(&table.name)
        ));
    }
    Ok(DumpPlan {
        args,
        env: pg_client_env(target),
    })
}

// ---------------------------------------------------------------------------
// Locating pg_dump
// ---------------------------------------------------------------------------

/// `POWVIEW_PG_DUMP` when set (a path or a command name), else `pg_dump` on
/// `PATH`. `None` when missing.
pub fn locate_pg_dump() -> Option<String> {
    let raw = std::env::var("POWVIEW_PG_DUMP").ok();
    if let Some(configured) = crate::config::pg_dump(raw.as_deref()) {
        return which(configured);
    }
    which("pg_dump")
}

/// The `pg_dump` version, such as `"18.1"`. `None` when the program cannot
/// run or does not report one.
pub async fn pg_dump_version(pg_dump: &str) -> Option<String> {
    let output = tokio::process::Command::new(pg_dump)
        .arg("--version")
        .env_clear()
        .env("PATH", child_path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let decoded = String::from_utf8_lossy(&output.stdout);
    let out = javascript_trim(&decoded);
    // "pg_dump (PostgreSQL) 18.1 (Debian 18.1-1.pgdg120+1)"
    if let Some(at) = out.find("(PostgreSQL)") {
        let rest = &out[at + "(PostgreSQL)".len()..];
        if rest.starts_with(is_javascript_space) {
            let token: String = rest
                .trim_start_matches(is_javascript_space)
                .chars()
                .take_while(|character| !is_javascript_space(*character))
                .collect();
            if !token.is_empty() {
                return Some(token);
            }
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out.to_owned())
    }
}

// ---------------------------------------------------------------------------
// Request parsing
// ---------------------------------------------------------------------------

/// At most this many schemas or tables per export.
pub const MAX_LIST_ITEMS: usize = 1000;
/// At most this many JavaScript characters per schema, table or database name.
pub const MAX_NAME_LENGTH: usize = 255;

/// Parsing export parameters failed. The message is the 400 text the
/// reference sends with code `invalid_request`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportParamsError {
    message: String,
}

impl ExportParamsError {
    /// The user-facing message.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The error code the HTTP phase sends.
    pub fn code(&self) -> &'static str {
        "invalid_request"
    }
}

impl std::fmt::Display for ExportParamsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ExportParamsError {}

fn bad_request(message: String) -> ExportParamsError {
    ExportParamsError { message }
}

/// The first value of a query parameter, like `URLSearchParams.get`.
fn query_param<'a>(query: &'a [(String, String)], name: &str) -> Option<&'a str> {
    query
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

fn check_name(value: &str, what: &str) -> Result<String, ExportParamsError> {
    if javascript_length(value) > MAX_NAME_LENGTH || value.contains('\0') {
        return Err(bad_request(format!("{what} is not a valid name.")));
    }
    Ok(value.to_owned())
}

/// A comma separated list, trimmed, without empty or repeated items.
fn split_list(value: Option<&str>) -> Result<Vec<String>, ExportParamsError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let mut items = Vec::new();
    for item in value.split(',') {
        let trimmed = javascript_trim(item);
        if trimmed.is_empty() || items.contains(&trimmed.to_owned()) {
            continue;
        }
        items.push(trimmed.to_owned());
    }
    if items.len() > MAX_LIST_ITEMS {
        return Err(bad_request(format!(
            "Choose at most {MAX_LIST_ITEMS} schemas or tables."
        )));
    }
    Ok(items)
}

/// `"schema.table"`. The first dot separates, so a table name may hold dots.
fn parse_table(item: &str) -> Result<ExportTable, ExportParamsError> {
    let Some(dot) = item.find('.') else {
        return Err(bad_request(format!(
            "tables must be schema.table (got \"{item}\")."
        )));
    };
    if dot == 0 || dot == item.len() - 1 {
        return Err(bad_request(format!(
            "tables must be schema.table (got \"{item}\")."
        )));
    }
    Ok(ExportTable {
        schema: check_name(&item[..dot], "Schema")?,
        name: check_name(&item[dot + 1..], "Table")?,
    })
}

fn one_of_content(value: Option<&str>) -> Result<ExportContent, ExportParamsError> {
    match value {
        None => Ok(ExportContent::All),
        Some("") => Ok(ExportContent::All),
        Some(found) => ExportContent::parse(found).ok_or_else(|| {
            bad_request(format!(
                "content must be one of: {}.",
                EXPORT_CONTENTS.join(", ")
            ))
        }),
    }
}

fn one_of_format(value: Option<&str>) -> Result<ExportFormat, ExportParamsError> {
    match value {
        None => Ok(ExportFormat::Sql),
        Some("") => Ok(ExportFormat::Sql),
        Some(found) => ExportFormat::parse(found).ok_or_else(|| {
            bad_request(format!(
                "format must be one of: {}.",
                EXPORT_FORMATS.join(", ")
            ))
        }),
    }
}

/// Parses export parameters from URL query pairs, like `parseExportParams`.
/// Each pair is one decoded `(name, value)`; the first value of a repeated
/// name wins, like `URLSearchParams.get`.
pub fn parse_export_params(
    query: &[(String, String)],
) -> Result<DatabaseExportRequest, ExportParamsError> {
    let connection = query_param(query, "connection")
        .map(javascript_trim)
        .filter(|value| !value.is_empty());
    let Some(connection) = connection else {
        return Err(bad_request("connection is required.".to_owned()));
    };
    let database = query_param(query, "database")
        .map(javascript_trim)
        .filter(|value| !value.is_empty());
    let Some(database) = database else {
        return Err(bad_request("database is required.".to_owned()));
    };
    let mut schemas = Vec::new();
    for schema in split_list(query_param(query, "schemas"))? {
        schemas.push(check_name(&schema, "Schema")?);
    }
    let mut tables = Vec::new();
    for table in split_list(query_param(query, "tables"))? {
        tables.push(parse_table(&table)?);
    }
    if !schemas.is_empty() && !tables.is_empty() {
        return Err(bad_request(
            "Choose schemas or tables, not both.".to_owned(),
        ));
    }
    Ok(DatabaseExportRequest {
        connection: connection.to_owned(),
        database: check_name(database, "Database")?,
        content: one_of_content(query_param(query, "content"))?,
        format: one_of_format(query_param(query, "format"))?,
        schemas,
        tables,
    })
}

/// Downloads are named `<database>-<YYYYMMDD-HHmm>.sql`, `.sql.gz` or
/// `.dump`; the name is plain ASCII and the stamp is local time.
pub fn export_filename(database: &str, format: ExportFormat, now: DateTime<Local>) -> String {
    let mut safe = String::with_capacity(database.len());
    for character in database.chars() {
        if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-') {
            safe.push(character);
        } else if !safe.ends_with('_') {
            safe.push('_');
        }
    }
    let trimmed = safe.trim_matches('_');
    let stem = if trimmed.is_empty() {
        "database"
    } else {
        trimmed
    };
    format!(
        "{stem}-{}{:02}{:02}-{:02}{:02}.{}",
        now.year(),
        now.month(),
        now.day(),
        now.hour(),
        now.minute(),
        export_extension(format)
    )
}

/// Names the action in the 401 message of the export routes.
pub const EXPORT_SIGN_IN: &str = "export a database";
/// The 403 message for API tokens on the export routes.
pub const EXPORT_TOKENS: &str =
    "Database exports are for signed-in users only. API tokens cannot export.";

// ---------------------------------------------------------------------------
// Run
// ---------------------------------------------------------------------------

/// Running a dump failed. Cancellation is not an error: it comes back as a
/// [`DumpOutcome`] with `cancelled` set.
#[derive(Debug)]
pub enum DumpError {
    /// `pg_dump` could not start. The message is the 500 text the reference
    /// sends with code `pg_dump_failed`, with secrets hidden.
    Spawn {
        /// The user-facing message.
        message: String,
    },
    /// The backup file could not be written. The message is the reference's
    /// `Could not write the backup file: ...`.
    Write {
        /// The user-facing message.
        message: String,
    },
}

impl DumpError {
    /// The user-facing message.
    pub fn message(&self) -> &str {
        match self {
            Self::Spawn { message } | Self::Write { message } => message,
        }
    }

    /// The error code the HTTP phase sends.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Spawn { .. } => "pg_dump_failed",
            Self::Write { .. } => "internal",
        }
    }
}

impl std::fmt::Display for DumpError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for DumpError {}

/// Hooks for [`run_dump`]. Every field is optional; `cancel` starts out
/// never cancelled.
pub struct DumpHooks {
    /// The job's tally, so the jobs panel can read stderr while `pg_dump`
    /// runs. A private tally is used when this is `None`.
    pub tally: Option<SharedTally>,
    /// Registers the process, so the server can kill it when it exits
    /// without waiting for the event loop.
    pub on_proc: Option<Box<dyn FnMut(ProcessKiller) + Send>>,
    /// Receives the total bytes written so far, after each stdout chunk.
    pub on_bytes: Option<Box<dyn FnMut(u64) + Send>>,
    /// Receives each stderr line, including blank ones.
    pub on_line: Option<SharedLineCallback>,
    /// Cancels the dump: the process is killed and the outcome reports it.
    pub cancel: CancelFlag,
}

impl Default for DumpHooks {
    fn default() -> Self {
        Self {
            tally: None,
            on_proc: None,
            on_bytes: None,
            on_line: None,
            cancel: CancelFlag::new(),
        }
    }
}

impl std::fmt::Debug for DumpHooks {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DumpHooks")
            .field("tally", &self.tally.is_some())
            .field("on_proc", &self.on_proc.is_some())
            .field("on_bytes", &self.on_bytes.is_some())
            .field("on_line", &self.on_line.is_some())
            .field("cancel", &self.cancel)
            .finish()
    }
}

/// What a finished dump reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DumpOutcome {
    /// The `pg_dump` exit code, or `-1` when it died on a signal.
    pub exit_code: i32,
    /// Bytes of stdout written to the file.
    pub bytes: u64,
    /// The end of stderr, with secrets hidden.
    pub log: String,
    /// Whether the dump was cancelled.
    pub cancelled: bool,
}

/// Runs `pg_dump` and writes its stdout to `file`. Nothing is sent to HTTP
/// here: the job owns the file and the process, so closing the browser does
/// not stop the dump. The caller removes the file when the job is cancelled
/// or fails.
///
/// The file is created with `O_EXCL` and mode `0o600`, like the reference's
/// `createWriteStream` with `wx` and `0o600`.
pub async fn run_dump(
    plan: &DumpPlan,
    file: &Path,
    hooks: &mut DumpHooks,
) -> Result<DumpOutcome, DumpError> {
    let Some((program, args)) = plan.args.split_first() else {
        return Err(DumpError::Spawn {
            message: "pg_dump could not start: the plan names no program.".to_owned(),
        });
    };
    let password = plan.env.get("PGPASSWORD").map(String::as_str).unwrap_or("");
    let mut child = tokio::process::Command::new(program)
        .args(args)
        .env_clear()
        .envs(&plan.env)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| DumpError::Spawn {
            message: format!(
                "pg_dump could not start: {}",
                redact_secrets(&error.to_string(), &[password])
            ),
        })?;

    let (killer, mut killed) = kill_channel();
    if let Some(on_proc) = hooks.on_proc.as_mut() {
        on_proc(killer);
    }

    let tally = hooks
        .tally
        .clone()
        .unwrap_or_else(|| SharedTally::new(std::sync::Mutex::new(StderrTally::new())));
    let stderr = child.stderr.take().expect("stderr is piped");
    let drain = tokio::spawn(drain_stderr(stderr, tally.clone(), hooks.on_line.clone()));

    let mut write_error: Option<String> = None;
    let mut sink = match open_dump_file(file).await {
        Ok(sink) => Some(sink),
        // Like a pipeline failure, an unopened file kills the child; whether
        // it becomes the error is decided below, once the exit code is known.
        Err(error) => {
            write_error = Some(error.to_string());
            kill_child(&mut child);
            None
        }
    };

    // A dump cancelled before the first chunk still kills the child at once,
    // like the reference's `if (signal.aborted) kill()`.
    if hooks.cancel.is_cancelled() {
        kill_child(&mut child);
    }

    let mut stdout = child.stdout.take().expect("stdout is piped");
    let mut bytes = 0_u64;
    let mut chunk = vec![0_u8; 64 * 1024];
    if let Some(sink) = sink.as_mut() {
        loop {
            tokio::select! {
                () = hooks.cancel.cancelled() => {
                    kill_child(&mut child);
                    break;
                }
                () = killed.killed() => {
                    // The exit hook asked for the kill; the child dying ends the
                    // loop through EOF below.
                    kill_child(&mut child);
                }
                read = stdout.read(&mut chunk) => {
                    match read {
                        Ok(0) => break,
                        Ok(read) => {
                            if let Err(error) = sink.write_all(&chunk[..read]).await {
                                write_error = Some(error.to_string());
                                kill_child(&mut child);
                                break;
                            }
                            bytes += read as u64;
                            if let Some(on_bytes) = hooks.on_bytes.as_mut() {
                                on_bytes(bytes);
                            }
                        }
                        Err(error) => {
                            write_error = Some(error.to_string());
                            kill_child(&mut child);
                            break;
                        }
                    }
                }
            }
        }
    }
    // Tokio reports a file write done when it is queued, so the bytes only
    // reach the file after a flush, like the reference's pipeline close. A
    // flush error is a write error the same way.
    if let Some(sink) = sink.as_mut()
        && let Err(error) = sink.flush().await
    {
        write_error = Some(error.to_string());
    }
    drop(sink);
    if hooks.cancel.is_cancelled() {
        // A grandchild that inherited stderr must not hold the reader open.
        abort_drain(drain).await;
    } else {
        let _ = drain.await;
    }
    let status = child.wait().await.map_err(|error| DumpError::Spawn {
        message: format!(
            "pg_dump could not start: {}",
            redact_secrets(&error.to_string(), &[password])
        ),
    })?;
    let cancelled = hooks.cancel.is_cancelled();
    let exit_code = status.code().unwrap_or(-1);
    let log = tally.lock().map(|tally| tally.log()).unwrap_or_default();
    let log = redact_secrets(&log, &[password]);
    dump_outcome(exit_code, bytes, log, cancelled, write_error)
}

/// Decides what a finished dump reports. A full disk or a closed file is the
/// reason the dump stopped, even when `pg_dump` itself exited 0.
fn dump_outcome(
    exit_code: i32,
    bytes: u64,
    log: String,
    cancelled: bool,
    write_error: Option<String>,
) -> Result<DumpOutcome, DumpError> {
    if let Some(error) = write_error
        && !cancelled
        && exit_code == 0
    {
        return Err(DumpError::Write {
            message: format!("Could not write the backup file: {error}"),
        });
    }
    Ok(DumpOutcome {
        exit_code,
        bytes,
        log,
        cancelled,
    })
}

/// Creates the backup file: fails when it exists, readable only by the user.
async fn open_dump_file(file: &Path) -> std::io::Result<tokio::fs::File> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(file).await
}

/// Stops a child process. It may have exited already, which is fine.
fn kill_child(child: &mut tokio::process::Child) {
    let _ = child.start_kill();
}

/// Reads a stderr stream into a shared tally, locking only for short
/// in-memory updates. Stderr errors are ignored, like the reference's
/// `stderrDone.catch(() => {})`.
async fn drain_stderr(
    mut stderr: tokio::process::ChildStderr,
    tally: SharedTally,
    on_line: Option<SharedLineCallback>,
) {
    let mut feed = StderrFeed::new();
    let mut chunk = vec![0_u8; 8 * 1024];
    loop {
        let read = match stderr.read(&mut chunk).await {
            Ok(0) => break,
            Ok(read) => read,
            Err(_) => break,
        };
        let mut callback = |line: &str| {
            if let Some(on_line) = on_line.as_ref()
                && let Ok(mut on_line) = on_line.lock()
            {
                on_line(line);
            }
        };
        if let Ok(mut tally) = tally.lock() {
            tally.feed(&mut feed, &chunk[..read], &mut callback);
        }
    }
    let mut callback = |line: &str| {
        if let Some(on_line) = on_line.as_ref()
            && let Ok(mut on_line) = on_line.lock()
        {
            on_line(line);
        }
    };
    if let Ok(mut tally) = tally.lock() {
        tally.finish(feed, &mut callback);
    }
}

async fn abort_drain(drain: tokio::task::JoinHandle<()>) {
    drain.abort();
    let _ = drain.await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::SslMode;
    use chrono::TimeZone;

    const PG: &str = "/usr/lib/postgresql/18/bin/pg_dump";
    const SECRET: &str = "p@ss w'o\"rd\\1";

    fn target() -> PgTarget {
        PgTarget {
            host: "127.0.0.1".to_owned(),
            port: 55432,
            user: "demo".to_owned(),
            database: "shop".to_owned(),
            ssl: SslMode::Disable,
            password: Some(SECRET.to_owned()),
            tls_host: None,
        }
    }

    fn request() -> DatabaseExportRequest {
        DatabaseExportRequest {
            connection: "c1".to_owned(),
            database: "shop".to_owned(),
            content: ExportContent::All,
            format: ExportFormat::Sql,
            schemas: Vec::new(),
            tables: Vec::new(),
        }
    }

    fn plan(request: &DatabaseExportRequest) -> DumpPlan {
        build_dump_plan(PG, &target(), request).expect("a plan")
    }

    fn query(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn quotes_names_like_pg_dump_patterns() {
        assert_eq!(quote_pg_name("Mixed Case Table"), "\"Mixed Case Table\"");
        assert_eq!(quote_pg_name("with.dot"), "\"with.dot\"");
        assert_eq!(quote_pg_name("star*and?"), "\"star*and?\"");
        assert_eq!(quote_pg_name("say \"hi\""), "\"say \"\"hi\"\"\"");
    }

    #[test]
    fn full_plain_dump_has_no_content_filter() {
        let _env = crate::run::lock_env_for_test();
        let args = plan(&request()).args;
        assert_eq!(args[0], PG);
        for flag in [
            "--format=plain",
            "--no-owner",
            "--no-privileges",
            "--no-password",
        ] {
            assert!(args.contains(&flag.to_owned()), "{flag}");
        }
        assert!(!args.contains(&"--schema-only".to_owned()));
        assert!(!args.contains(&"--data-only".to_owned()));
        assert!(!args.iter().any(|arg| arg == "--verbose" || arg == "-v"));
    }

    #[test]
    fn content_and_format_flags() {
        let _env = crate::run::lock_env_for_test();
        let mut schema = request();
        schema.content = ExportContent::Schema;
        let args = plan(&schema).args;
        assert!(args.contains(&"--schema-only".to_owned()));
        assert!(!args.contains(&"--data-only".to_owned()));

        let mut data = request();
        data.content = ExportContent::Data;
        let args = plan(&data).args;
        assert!(args.contains(&"--data-only".to_owned()));

        let mut custom = request();
        custom.format = ExportFormat::Custom;
        assert!(plan(&custom).args.contains(&"--format=custom".to_owned()));

        let mut gz = request();
        gz.format = ExportFormat::SqlGz;
        let args = plan(&gz).args;
        assert!(args.contains(&"--format=plain".to_owned()));
        assert!(args.contains(&"--compress=6".to_owned()));

        for format in [ExportFormat::Sql, ExportFormat::Custom] {
            let mut request = request();
            request.format = format;
            assert!(
                !plan(&request)
                    .args
                    .iter()
                    .any(|arg| arg.starts_with("--compress"))
            );
        }
    }

    #[test]
    fn schemas_and_tables_are_quoted() {
        let _env = crate::run::lock_env_for_test();
        let mut schemas_only = request();
        schemas_only.schemas = vec!["app".to_owned(), "Billing Area".to_owned()];
        let args = plan(&schemas_only).args;
        assert!(args.contains(&"--schema=\"app\"".to_owned()));
        assert!(args.contains(&"--schema=\"Billing Area\"".to_owned()));
        assert_eq!(
            args.iter()
                .filter(|arg| arg.starts_with("--schema="))
                .count(),
            2
        );

        let mut tables_only = request();
        tables_only.tables = vec![
            ExportTable {
                schema: "public".to_owned(),
                name: "Mixed Case Table".to_owned(),
            },
            ExportTable {
                schema: "public".to_owned(),
                name: "with.dot".to_owned(),
            },
            ExportTable {
                schema: "my.schema".to_owned(),
                name: "orders".to_owned(),
            },
            ExportTable {
                schema: "public".to_owned(),
                name: "a\"b".to_owned(),
            },
        ];
        let args = plan(&tables_only).args;
        assert!(args.contains(&"--table=\"public\".\"Mixed Case Table\"".to_owned()));
        assert!(args.contains(&"--table=\"public\".\"with.dot\"".to_owned()));
        assert!(args.contains(&"--table=\"my.schema\".\"orders\"".to_owned()));
        assert!(args.contains(&"--table=\"public\".\"a\"\"b\"".to_owned()));
    }

    #[test]
    fn schemas_and_tables_together_are_refused() {
        let _env = crate::run::lock_env_for_test();
        let mut request = request();
        request.schemas = vec!["app".to_owned()];
        request.tables = vec![ExportTable {
            schema: "public".to_owned(),
            name: "orders".to_owned(),
        }];
        assert_eq!(
            build_dump_plan(PG, &target(), &request)
                .expect_err("refused")
                .message(),
            "Choose schemas or tables, not both."
        );
    }

    #[test]
    fn dbname_carries_the_quoted_connection() {
        let _env = crate::run::lock_env_for_test();
        let args = plan(&request()).args;
        let dbname = args
            .iter()
            .find(|arg| arg.starts_with("--dbname="))
            .expect("dbname");
        assert_eq!(
            dbname,
            "--dbname=host='127.0.0.1' port='55432' user='demo' dbname='shop'"
        );
    }

    #[test]
    fn password_travels_only_in_pgpassword() {
        let _env = crate::run::lock_env_for_test();
        let made = plan(&request());
        for arg in &made.args {
            assert!(!arg.contains(SECRET), "{arg}");
        }
        assert!(!made.args.join(" ").contains("w'o\"rd"));
        assert_eq!(made.env.get("PGPASSWORD").map(String::as_str), Some(SECRET));

        let mut target = target();
        target.password = None;
        let made = build_dump_plan(PG, &target, &request()).expect("a plan");
        assert!(!made.env.contains_key("PGPASSWORD"));
    }

    #[test]
    fn tunnel_conninfo_keeps_hostaddr_and_tls_name() {
        let _env = crate::run::lock_env_for_test();
        let target = PgTarget {
            port: 55555,
            tls_host: Some("db.internal".to_owned()),
            ssl: SslMode::VerifyFull,
            ..target()
        };
        let made = build_dump_plan(PG, &target, &request()).expect("a plan");
        let dbname = made
            .args
            .iter()
            .find(|arg| arg.starts_with("--dbname="))
            .expect("dbname");
        assert!(
            dbname.starts_with("--dbname=host='db.internal' hostaddr='127.0.0.1' port='55555'")
        );
        assert!(!made.args.join(" ").contains(SECRET));
        assert_eq!(
            made.env.get("PGSSLMODE").map(String::as_str),
            Some("verify-full")
        );

        let dbname = plan(&request())
            .args
            .into_iter()
            .find(|arg| arg.starts_with("--dbname="))
            .expect("dbname");
        assert!(!dbname.contains("hostaddr"));
    }

    #[test]
    fn parses_export_params_with_defaults() {
        assert_eq!(
            parse_export_params(&query(&[("connection", "c1"), ("database", "shop")]))
                .expect("parsed"),
            request()
        );
        let parsed = parse_export_params(&query(&[
            ("connection", "c1"),
            ("database", "shop"),
            ("format", "sql-gz"),
        ]))
        .expect("parsed");
        assert_eq!(parsed.format, ExportFormat::SqlGz);
    }

    #[test]
    fn parses_comma_lists_and_first_dot_tables() {
        let parsed = parse_export_params(&query(&[
            ("connection", "c1"),
            ("database", "shop"),
            ("schemas", "app, billing,app"),
        ]))
        .expect("parsed");
        assert_eq!(parsed.schemas, vec!["app".to_owned(), "billing".to_owned()]);

        let parsed = parse_export_params(&query(&[
            ("connection", "c1"),
            ("database", "shop"),
            ("tables", "public.with.dot,my.schema.orders"),
        ]))
        .expect("parsed");
        assert_eq!(
            parsed.tables,
            vec![
                ExportTable {
                    schema: "public".to_owned(),
                    name: "with.dot".to_owned()
                },
                ExportTable {
                    schema: "my".to_owned(),
                    name: "schema.orders".to_owned()
                },
            ]
        );
    }

    #[test]
    fn rejects_bad_params_with_exact_messages() {
        for (params, message) in [
            (query(&[("database", "shop")]), "connection is required."),
            (query(&[("connection", "c1")]), "database is required."),
            (
                query(&[
                    ("connection", "c1"),
                    ("database", "shop"),
                    ("content", "everything"),
                ]),
                "content must be one of: all, schema, data.",
            ),
            (
                query(&[
                    ("connection", "c1"),
                    ("database", "shop"),
                    ("format", "zip"),
                ]),
                "format must be one of: sql, sql-gz, custom.",
            ),
            (
                query(&[
                    ("connection", "c1"),
                    ("database", "shop"),
                    ("tables", "orders"),
                ]),
                "tables must be schema.table (got \"orders\").",
            ),
            (
                query(&[
                    ("connection", "c1"),
                    ("database", "shop"),
                    ("tables", ".orders"),
                ]),
                "tables must be schema.table (got \".orders\").",
            ),
            (
                query(&[
                    ("connection", "c1"),
                    ("database", "shop"),
                    ("schemas", "app"),
                    ("tables", "public.orders"),
                ]),
                "Choose schemas or tables, not both.",
            ),
            (
                query(&[("connection", "  "), ("database", "shop")]),
                "connection is required.",
            ),
        ] {
            let error = parse_export_params(&params).expect_err("rejected");
            assert_eq!(error.message(), message);
            assert_eq!(error.code(), "invalid_request");
        }
    }

    #[test]
    fn enforces_name_and_list_limits() {
        let long = "s".repeat(MAX_NAME_LENGTH + 1);
        let error =
            parse_export_params(&query(&[("connection", "c1"), ("database", long.as_str())]))
                .expect_err("rejected");
        assert_eq!(error.message(), "Database is not a valid name.");
        // JavaScript length: one emoji counts two.
        let emoji = "😀".repeat(128);
        assert_eq!(javascript_length(&emoji), 256);
        let error = parse_export_params(&query(&[
            ("connection", "c1"),
            ("database", "shop"),
            ("schemas", emoji.as_str()),
        ]))
        .expect_err("rejected");
        assert_eq!(error.message(), "Schema is not a valid name.");
        // Exactly at the limit passes.
        let ok = "s".repeat(MAX_NAME_LENGTH);
        assert!(
            parse_export_params(&query(&[("connection", "c1"), ("database", ok.as_str())])).is_ok()
        );

        let many: Vec<String> = (0..MAX_LIST_ITEMS + 1)
            .map(|index| format!("s{index}"))
            .collect();
        let error = parse_export_params(&query(&[
            ("connection", "c1"),
            ("database", "shop"),
            ("schemas", many.join(",").as_str()),
        ]))
        .expect_err("rejected");
        assert_eq!(error.message(), "Choose at most 1000 schemas or tables.");
        // Repeats are dropped before the count.
        let repeated = format!("same,{},same", many[..MAX_LIST_ITEMS - 1].join(","));
        assert_eq!(
            parse_export_params(&query(&[
                ("connection", "c1"),
                ("database", "shop"),
                ("schemas", repeated.as_str()),
            ]))
            .expect("parsed")
            .schemas
            .len(),
            MAX_LIST_ITEMS
        );
    }

    #[test]
    fn filenames_carry_stamp_and_extension() {
        let at = Local.with_ymd_and_hms(2026, 11, 7, 9, 5, 0).unwrap();
        assert_eq!(
            export_filename("shop", ExportFormat::Sql, at),
            "shop-20261107-0905.sql"
        );
        assert_eq!(
            export_filename("shop", ExportFormat::Custom, at),
            "shop-20261107-0905.dump"
        );
        let at = Local.with_ymd_and_hms(2026, 11, 17, 11, 38, 0).unwrap();
        assert_eq!(
            export_filename("shop", ExportFormat::SqlGz, at),
            "shop-20261117-1138.sql.gz"
        );
        let at = Local.with_ymd_and_hms(2026, 1, 2, 3, 4, 0).unwrap();
        assert_eq!(
            export_filename("My Shop/2025\"", ExportFormat::Sql, at),
            "My_Shop_2025-20260102-0304.sql"
        );
        assert_eq!(
            export_filename("///", ExportFormat::Sql, at),
            "database-20260102-0304.sql"
        );
    }

    #[test]
    fn locate_pg_dump_honors_the_override() {
        let _env = crate::run::lock_env_for_test();
        // SAFETY: serialized with the other environment tests by `_env`.
        unsafe {
            let saved_dump = std::env::var("POWVIEW_PG_DUMP").ok();
            let saved_path = std::env::var("PATH").ok();
            std::env::set_var("POWVIEW_PG_DUMP", "/nonexistent/powview/pg_dump");
            assert_eq!(locate_pg_dump(), None);
            std::env::set_var("POWVIEW_PG_DUMP", "  /bin/sh  ");
            assert_eq!(locate_pg_dump(), Some("/bin/sh".to_owned()));
            std::env::remove_var("POWVIEW_PG_DUMP");
            // A directory of our own on PATH, so the search is deterministic.
            let dir =
                std::env::temp_dir().join(format!("powview-dump-{}-which", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("scratch dir");
            std::env::set_var("PATH", dir.to_str().expect("utf8"));
            assert_eq!(locate_pg_dump(), None);
            let fake = dir.join("pg_dump");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::write(&fake, "#!/bin/sh\necho fake\n").expect("fake pg_dump");
                std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755))
                    .expect("chmod");
            }
            #[cfg(not(unix))]
            {
                std::fs::write(&fake, "fake").expect("fake pg_dump");
            }
            assert_eq!(locate_pg_dump(), fake.to_str().map(str::to_owned));
            let _ = std::fs::remove_dir_all(&dir);
            match saved_dump {
                Some(value) => std::env::set_var("POWVIEW_PG_DUMP", value),
                None => std::env::remove_var("POWVIEW_PG_DUMP"),
            }
            match saved_path {
                Some(value) => std::env::set_var("PATH", value),
                None => std::env::remove_var("PATH"),
            }
        }
    }

    #[tokio::test]
    async fn pg_dump_version_parses_like_the_reference() {
        // No environment lock: the scripts run by absolute path and use
        // shell builtins only, so no PATH lookup can observe a mutation.
        let dir = std::env::temp_dir().join(format!("powview-dump-{}-version", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        #[cfg(unix)]
        async fn script(dir: &std::path::Path, name: &str, body: &str) -> String {
            use std::os::unix::fs::PermissionsExt;
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("script");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
            path.to_str().expect("utf8").to_owned()
        }
        #[cfg(unix)]
        {
            let ok = script(
                &dir,
                "ok",
                "echo 'pg_dump (PostgreSQL) 18.1 (Debian 18.1-1.pgdg120+1)'",
            )
            .await;
            assert_eq!(pg_dump_version(&ok).await.as_deref(), Some("18.1"));
            let tabs = script(&dir, "tabs", "printf 'pg_dump (PostgreSQL)\\t\\t17.5\\n'").await;
            assert_eq!(pg_dump_version(&tabs).await.as_deref(), Some("17.5"));
            let weird = script(&dir, "weird", "echo weird").await;
            assert_eq!(pg_dump_version(&weird).await.as_deref(), Some("weird"));
            let empty = script(&dir, "empty", "true").await;
            assert_eq!(pg_dump_version(&empty).await, None);
            let failing = script(&dir, "failing", "echo boom; exit 3").await;
            assert_eq!(pg_dump_version(&failing).await, None);
            assert_eq!(pg_dump_version("/nonexistent/powview/pg_dump").await, None);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn message_consts_match_the_reference() {
        assert_eq!(EXPORT_SIGN_IN, "export a database");
        assert_eq!(
            EXPORT_TOKENS,
            "Database exports are for signed-in users only. API tokens cannot export."
        );
        assert_eq!(
            PG_DUMP_MISSING_MESSAGE,
            "pg_dump is not installed. The pow/view Docker image includes it; when running from source, install the PostgreSQL 18 client."
        );
        assert_eq!(EXPORT_STATUS_PATH, "/api/export/database/status");
        assert_eq!(export_extension(ExportFormat::Sql), "sql");
        assert_eq!(export_extension(ExportFormat::SqlGz), "sql.gz");
        assert_eq!(export_extension(ExportFormat::Custom), "dump");
    }

    #[tokio::test]
    async fn run_dump_streams_stdout_and_redacts_stderr() {
        let dir = std::env::temp_dir().join(format!("powview-dump-{}-run", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        // A fake pg_dump: SQL on stdout, the password leaked on stderr.
        let mut plan = {
            let _env = crate::run::lock_env_for_test();
            plan(&request())
        };
        plan.args = vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            "printf 'CREATE TABLE t();\\n'; printf 'oops %s\\n' \"$0\" 1>&2".to_owned(),
            SECRET.to_owned(),
        ];
        let file = dir.join("out.sql");
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut hooks = DumpHooks::default();
        {
            let seen = seen.clone();
            hooks.on_bytes = Some(Box::new(move |total| {
                seen.lock().expect("seen").push(total);
            }));
        }
        let outcome = run_dump(&plan, &file, &mut hooks).await.expect("dumped");
        assert_eq!(outcome.exit_code, 0);
        assert!(!outcome.cancelled);
        assert_eq!(outcome.bytes, 18);
        assert_eq!(seen.lock().expect("seen").last(), Some(&18));
        assert_eq!(
            std::fs::read_to_string(&file).expect("file"),
            "CREATE TABLE t();\n"
        );
        assert!(!outcome.log.contains(SECRET), "{}", outcome.log);
        assert!(outcome.log.contains("oops ***"), "{}", outcome.log);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&file).expect("meta").permissions().mode() & 0o777,
                0o600
            );
        }
        // O_EXCL: an existing file fails the dump; the killed child reports -1.
        let mut slow = plan.clone();
        slow.args = vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            "exec sleep 30".to_owned(),
        ];
        let mut hooks = DumpHooks::default();
        let outcome = run_dump(&slow, &file, &mut hooks)
            .await
            .expect("outcome, not an error");
        assert_eq!(outcome.exit_code, -1);
        assert_eq!(outcome.bytes, 0);
        assert!(!outcome.cancelled);
        assert!(!outcome.log.contains(SECRET));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_error_wins_only_on_a_clean_uncancelled_exit() {
        let failed = dump_outcome(0, 10, String::new(), false, Some("disk full".to_owned()))
            .expect_err("write error");
        assert_eq!(failed.code(), "internal");
        assert_eq!(
            failed.message(),
            "Could not write the backup file: disk full"
        );
        // Cancelled, or a failing pg_dump: the outcome stands.
        assert!(dump_outcome(0, 10, String::new(), true, Some("x".to_owned())).is_ok());
        assert!(dump_outcome(1, 10, String::new(), false, Some("x".to_owned())).is_ok());
        assert!(dump_outcome(0, 10, String::new(), false, None).is_ok());
    }

    #[tokio::test]
    async fn run_dump_reports_spawn_failure_without_secrets() {
        let mut plan = {
            let _env = crate::run::lock_env_for_test();
            plan(&request())
        };
        plan.args[0] = "/nonexistent/powview/pg_dump".to_owned();
        let dir = std::env::temp_dir().join(format!("powview-dump-{}-spawn", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let mut hooks = DumpHooks::default();
        let error = run_dump(&plan, &dir.join("out.sql"), &mut hooks)
            .await
            .expect_err("failed");
        assert_eq!(error.code(), "pg_dump_failed");
        assert!(error.message().starts_with("pg_dump could not start: "));
        assert!(!error.message().contains(SECRET));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_dump_cancel_kills_the_child() {
        let mut plan = {
            let _env = crate::run::lock_env_for_test();
            plan(&request())
        };
        plan.args = vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            "echo hi; exec sleep 30".to_owned(),
        ];
        let dir = std::env::temp_dir().join(format!("powview-dump-{}-cancel", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let mut hooks = DumpHooks::default();
        let cancel = hooks.cancel.clone();
        // Cancel only after the first bytes arrive, so the count below is
        // deterministic no matter how slowly the runner starts.
        let (first_bytes, waiter) = tokio::sync::oneshot::channel::<u64>();
        let first_bytes = std::sync::Arc::new(std::sync::Mutex::new(Some(first_bytes)));
        {
            let first_bytes = first_bytes.clone();
            hooks.on_bytes = Some(Box::new(move |total| {
                if let Some(sender) = first_bytes.lock().expect("first bytes").take() {
                    let _ = sender.send(total);
                }
            }));
        }
        let file = dir.join("out.sql");
        let task = tokio::spawn(async move {
            let outcome = run_dump(&plan, &file, &mut hooks).await.expect("outcome");
            (outcome, hooks)
        });
        let arrived = tokio::time::timeout(std::time::Duration::from_secs(30), waiter)
            .await
            .expect("bytes arrive")
            .expect("sender lives");
        assert_eq!(arrived, 3);
        cancel.cancel();
        let (outcome, _hooks) = task.await.expect("joined");
        assert!(outcome.cancelled);
        assert_eq!(outcome.bytes, 3);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
