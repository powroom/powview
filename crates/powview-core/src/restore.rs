//! Restore: a backup file is run into a database with `psql` or `pg_restore`.
//!
//! Port of the non-HTTP parts of `src/server/restore.server.ts` and of
//! `src/lib/db-restore.ts`. The file is streamed, never held in memory:
//! [`receive_upload`] takes any Tokio reader. Arguments are always an array,
//! the password only travels in `PGPASSWORD`, and nothing runs until the
//! first bytes match the chosen format.
//!
//! The API is job-agnostic: explicit parameters, progress and logs through
//! hooks, no job store.

use std::collections::HashMap;
use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll};

use async_compression::tokio::bufread::GzipDecoder;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader, ReadBuf};

use crate::log_tail::{SharedLineCallback, SharedTally, StderrFeed};
pub use crate::log_tail::{StderrTally, is_error_line};
use crate::pg_target::{PgTarget, conninfo, pg_client_env};
use crate::pool::PoolRegistry;
use crate::run::{CancelFlag, KillReceiver, ProcessKiller, kill_channel, which};
use crate::text::{javascript_length, javascript_trim};

use crate::dump::locate_pg_dump;

// ---------------------------------------------------------------------------
// Formats (src/lib/db-restore.ts)
// ---------------------------------------------------------------------------

/// Restore formats: plain SQL, gzipped SQL, or the custom format.
pub const RESTORE_FORMATS: [&str; 3] = ["sql", "sql-gz", "custom"];

/// The backup file format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RestoreFormat {
    /// Plain SQL.
    Sql,
    /// Compressed SQL.
    SqlGz,
    /// The `pg_dump` custom format.
    Custom,
}

impl RestoreFormat {
    /// The wire value, as in `RESTORE_FORMATS`.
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

/// The name of each format as the UI and the messages show it.
pub fn restore_format_label(format: RestoreFormat) -> &'static str {
    match format {
        RestoreFormat::Sql => "SQL",
        RestoreFormat::SqlGz => "Compressed SQL",
        RestoreFormat::Custom => "pg_dump custom",
    }
}

/// The first bytes needed to tell the formats apart.
pub const RESTORE_SNIFF_BYTES: usize = 5;

const PGDMP: [u8; 5] = [0x50, 0x47, 0x44, 0x4d, 0x50];
const GZIP: [u8; 2] = [0x1f, 0x8b];

fn starts_with(head: &[u8], magic: &[u8]) -> bool {
    head.len() >= magic.len() && head[..magic.len()] == *magic
}

/// The format the first bytes of a file belong to. Anything without a known
/// magic number is plain SQL.
pub fn detect_restore_format(head: &[u8]) -> RestoreFormat {
    if starts_with(head, &PGDMP) {
        return RestoreFormat::Custom;
    }
    if starts_with(head, &GZIP) {
        return RestoreFormat::SqlGz;
    }
    RestoreFormat::Sql
}

/// `None` when the file's first bytes match the expected format, else the
/// message the server sends.
pub fn restore_format_mismatch(head: &[u8], expected: RestoreFormat) -> Option<String> {
    let found = detect_restore_format(head);
    if found == expected {
        return None;
    }
    Some(format!(
        "The file looks like {}, not {}.",
        restore_format_label(found),
        restore_format_label(expected)
    ))
}

/// A parsed restore request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreRequest {
    /// The connection id.
    pub connection: String,
    /// The database to restore into.
    pub database: String,
    /// The backup file format.
    pub format: RestoreFormat,
    /// One transaction; an error stops the run and undoes it.
    pub atomic: bool,
    /// Drop each object before it is recreated (custom only).
    pub clean: bool,
}

/// The POST URL for a restore. The file itself is the request body.
pub fn restore_url(request: &RestoreRequest) -> String {
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("connection", &request.connection)
        .append_pair("database", &request.database)
        .append_pair("format", request.format.as_str())
        .append_pair("atomic", if request.atomic { "1" } else { "0" })
        .append_pair("clean", if request.clean { "1" } else { "0" })
        .finish();
    format!("/api/import/restore?{query}")
}

/// The body of a restore response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreResult {
    /// True when the tool exited with 0 (errors may still be counted when
    /// not all or nothing).
    pub ok: bool,
    /// The tool's exit code.
    pub exit_code: i32,
    /// Error lines in the tool's stderr.
    pub errors: u64,
    /// The last lines of the tool's stderr, `""` when there is none.
    pub log: String,
}

// ---------------------------------------------------------------------------
// Request parsing
// ---------------------------------------------------------------------------

/// The parsed parameters of a restore upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreParams {
    /// The connection id.
    pub connection: String,
    /// The database to restore into.
    pub database: String,
    /// The backup file format.
    pub format: RestoreFormat,
    /// One transaction; an error stops the run and undoes it.
    pub atomic: bool,
    /// `pg_restore --clean --if-exists` (custom only).
    pub clean: bool,
}

/// Parsing restore parameters failed. The message is the 400 text the
/// reference sends with code `invalid_request`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreParamsError {
    message: String,
}

impl RestoreParamsError {
    /// The user-facing message.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The error code the HTTP phase sends.
    pub fn code(&self) -> &'static str {
        "invalid_request"
    }
}

impl std::fmt::Display for RestoreParamsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for RestoreParamsError {}

fn bad_request(message: String) -> RestoreParamsError {
    RestoreParamsError { message }
}

/// The first value of a query parameter, like `URLSearchParams.get`.
fn query_param<'a>(query: &'a [(String, String)], name: &str) -> Option<&'a str> {
    query
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

/// A required 0 or 1 query flag, like `flagParam`.
fn flag_param(query: &[(String, String)], name: &str) -> Result<bool, RestoreParamsError> {
    match query_param(query, name) {
        Some("1") => Ok(true),
        Some("0") => Ok(false),
        _ => Err(bad_request(format!("{name} must be 0 or 1."))),
    }
}

/// Parses restore parameters from URL query pairs, like
/// `parseRestoreParams`. The first value of a repeated name wins.
pub fn parse_restore_params(
    query: &[(String, String)],
) -> Result<RestoreParams, RestoreParamsError> {
    let connection = query_param(query, "connection")
        .map(javascript_trim)
        .unwrap_or("");
    if connection.is_empty() || javascript_length(connection) > 200 {
        return Err(bad_request("connection is required.".to_owned()));
    }
    let database = query_param(query, "database")
        .map(javascript_trim)
        .unwrap_or("");
    if database.is_empty() {
        return Err(bad_request("database is required.".to_owned()));
    }
    if javascript_length(database) > 255 || database.contains('\0') {
        return Err(bad_request("database is not a valid name.".to_owned()));
    }
    let format = query_param(query, "format").unwrap_or("");
    let Some(format) = RestoreFormat::parse(format) else {
        return Err(bad_request(format!(
            "format must be one of: {}.",
            RESTORE_FORMATS.join(", ")
        )));
    };
    let atomic = flag_param(query, "atomic")?;
    let clean = flag_param(query, "clean")?;
    if clean && format != RestoreFormat::Custom {
        return Err(bad_request(
            "clean only applies to pg_dump custom files.".to_owned(),
        ));
    }
    Ok(RestoreParams {
        connection: connection.to_owned(),
        database: database.to_owned(),
        format,
        atomic,
        clean,
    })
}

/// Upper limit for the upload in MB. `POWVIEW_MAX_RESTORE_MB`, default 2048.
pub fn restore_limit_mb() -> f64 {
    crate::config::restore_limit_mb(std::env::var("POWVIEW_MAX_RESTORE_MB").ok().as_deref())
}

/// The default upload limit in MB, matching `DEFAULT_MAX_RESTORE_MB`.
pub use crate::config::DEFAULT_MAX_RESTORE_MB;

/// Formats a megabyte limit like JavaScript's number-to-string. One bounded
/// deviation: magnitudes at or above 1e21 print in full instead of
/// exponential notation.
fn format_limit(limit: f64) -> String {
    format!("{limit}")
}

// ---------------------------------------------------------------------------
// Tools
// ---------------------------------------------------------------------------

/// A PostgreSQL client program used for restores.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PgTool {
    /// Plain and gzipped SQL files.
    Psql,
    /// Custom files.
    PgRestore,
}

impl PgTool {
    /// The program name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Psql => "psql",
            Self::PgRestore => "pg_restore",
        }
    }
}

/// The tool for one format: `pg_restore` for custom, `psql` otherwise.
pub fn tool_for(format: RestoreFormat) -> PgTool {
    if format == RestoreFormat::Custom {
        PgTool::PgRestore
    } else {
        PgTool::Psql
    }
}

/// Finds a PostgreSQL client program: in `POWVIEW_PG_BIN` when set, else next
/// to the located `pg_dump`, else on `PATH`. `None` when it is not there.
fn locate_pg_tool(name: PgTool) -> Option<String> {
    let raw = std::env::var("POWVIEW_PG_BIN").ok();
    if let Some(dir) = crate::config::pg_bin(raw.as_deref()) {
        let candidate = Path::new(dir).join(name.as_str());
        return candidate
            .exists()
            .then(|| candidate.to_str().map(str::to_owned))
            .flatten();
    }
    if let Some(pg_dump) = locate_pg_dump()
        && let Some(parent) = Path::new(&pg_dump).parent()
    {
        let candidate = parent.join(name.as_str());
        if candidate.exists()
            && let Some(text) = candidate.to_str()
        {
            return Some(text.to_owned());
        }
    }
    which(name.as_str())
}

fn missing_tool_message(tool: PgTool) -> String {
    format!(
        "{} is not installed. The pow/view Docker image includes it; when running from source, install the PostgreSQL 18 client, or set POWVIEW_PG_BIN to the folder that holds it.",
        tool.as_str()
    )
}

/// A client program is not installed. The message is the 501 text the
/// reference sends with code `pg_tools_missing`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequireToolError {
    message: String,
}

impl RequireToolError {
    /// The user-facing message.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The error code the HTTP phase sends.
    pub fn code(&self) -> &'static str {
        "pg_tools_missing"
    }
}

impl std::fmt::Display for RequireToolError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for RequireToolError {}

/// The path of a client program. An error when it is not installed.
pub fn require_tool(name: PgTool) -> Result<String, RequireToolError> {
    locate_pg_tool(name).ok_or_else(|| RequireToolError {
        message: missing_tool_message(name),
    })
}

// ---------------------------------------------------------------------------
// Command line
// ---------------------------------------------------------------------------

/// The argument list and environment for one restore.
#[derive(Debug, Clone)]
pub struct RestorePlan {
    /// The full argument list; `args[0]` is the tool program.
    pub args: Vec<String>,
    /// The child's environment, with the password only in `PGPASSWORD`.
    pub env: HashMap<String, String>,
}

/// The argument list and environment for one restore. Pure: no process is
/// started. `file` is the plain SQL (already decompressed) or the custom
/// dump on disk. `params.connection` and `params.database` are not used; the
/// target carries where the tool connects.
pub fn build_restore_plan(
    binary: &str,
    target: &PgTarget,
    params: &RestoreParams,
    file: &str,
) -> RestorePlan {
    let mut args = vec![
        binary.to_owned(),
        format!("--dbname={}", conninfo(target)),
        "--no-password".to_owned(),
    ];
    if params.format == RestoreFormat::Custom {
        args.push("--no-owner".to_owned());
        args.push("--no-privileges".to_owned());
        if params.atomic {
            args.push("--single-transaction".to_owned());
            args.push("--exit-on-error".to_owned());
        }
        if params.clean {
            args.push("--clean".to_owned());
            args.push("--if-exists".to_owned());
        }
        args.push(file.to_owned());
    } else {
        args.push("--no-psqlrc".to_owned());
        args.push("--quiet".to_owned());
        args.push(format!(
            "--set=ON_ERROR_STOP={}",
            if params.atomic { 1 } else { 0 }
        ));
        if params.atomic {
            args.push("--single-transaction".to_owned());
        }
        args.push(format!("--file={file}"));
    }
    RestorePlan {
        args,
        env: pg_client_env(target),
    }
}

/// The two commands for a custom file on a server older than 17.
#[derive(Debug, Clone)]
pub struct ScriptRestorePlan {
    /// `pg_restore`, writing the dump as a SQL script to stdout.
    pub dump: RestorePlan,
    /// `psql`, reading that script from stdin.
    pub psql: RestorePlan,
}

/// The two commands for a custom file on a server older than 17. `pg_restore`
/// writes the dump as a SQL script to stdout (no `--dbname`, so it never
/// connects), and `psql` reads that script from stdin. Pure: no process is
/// started.
pub fn build_script_restore_plan(
    restore_binary: &str,
    psql_binary: &str,
    target: &PgTarget,
    params: &RestoreParams,
    file: &str,
) -> ScriptRestorePlan {
    // --file=- writes the script to stdout; pg_restore 18 needs --file or --dbname.
    let mut dump_args = vec![
        restore_binary.to_owned(),
        "--file=-".to_owned(),
        "--no-owner".to_owned(),
        "--no-privileges".to_owned(),
    ];
    if params.clean {
        dump_args.push("--clean".to_owned());
        dump_args.push("--if-exists".to_owned());
    }
    dump_args.push(file.to_owned());

    let mut psql_args = vec![
        psql_binary.to_owned(),
        format!("--dbname={}", conninfo(target)),
        "--no-password".to_owned(),
        "--no-psqlrc".to_owned(),
        "--quiet".to_owned(),
        format!("--set=ON_ERROR_STOP={}", if params.atomic { 1 } else { 0 }),
    ];
    if params.atomic {
        psql_args.push("--single-transaction".to_owned());
    }
    psql_args.push("--file=-".to_owned());

    let env = pg_client_env(target);
    ScriptRestorePlan {
        dump: RestorePlan {
            args: dump_args,
            env: env.clone(),
        },
        psql: RestorePlan {
            args: psql_args,
            env,
        },
    }
}

// ---------------------------------------------------------------------------
// Dump header for servers older than PostgreSQL 17
// ---------------------------------------------------------------------------

/// PostgreSQL 17 is the first release that knows the `transaction_timeout`
/// setting (17.0 is 170000).
pub const TRANSACTION_TIMEOUT_SINCE: u64 = 170_000;

/// A header line longer than this is not a header line; keeps memory small
/// for odd files.
const MAX_HEADER_LINE: usize = 64 * 1024;

/// One filtered header line: the line and whether the header continues.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderLine {
    /// The line, or the emptied line for the `transaction_timeout` setting.
    pub line: String,
    /// Whether the header continues after this line.
    pub in_header: bool,
}

/// Filters one line of a dump. In the header, a `transaction_timeout` line
/// becomes an empty line (the newline stays, so `psql`'s line numbers still
/// match the user's file). The first line that is not header ends the header
/// for good. Pure: returns the line and the new state.
pub fn filter_header_line(line: &str, in_header: bool) -> HeaderLine {
    if !in_header {
        return HeaderLine {
            line: line.to_owned(),
            in_header: false,
        };
    }
    let (body, had_cr) = match line.strip_suffix('\r') {
        Some(body) => (body, true),
        None => (line, false),
    };
    if is_transaction_timeout_line(body) {
        return HeaderLine {
            line: if had_cr {
                "\r".to_owned()
            } else {
                String::new()
            },
            in_header: true,
        };
    }
    HeaderLine {
        line: line.to_owned(),
        in_header: is_header_line(body),
    }
}

/// Whether `body` (without its trailing carriage return) is the
/// `transaction_timeout` setting line, like
/// `/^SET transaction_timeout = [^;]*;\r?$/`.
fn is_transaction_timeout_line(body: &str) -> bool {
    let Some(rest) = body.strip_prefix("SET transaction_timeout = ") else {
        return false;
    };
    let Some(middle) = rest.strip_suffix(';') else {
        return false;
    };
    !middle.contains(';')
}

/// Whether `body` (without its trailing carriage return) is a dump header
/// line: a blank line, a comment, a `SET` or `set_config` line, or the
/// `\restrict <key>` line that `pg_dump` 17.6, 18 and newer write before the
/// `SET` lines. Like the reference's `HEADER_LINE`; the patterns' `.` never
/// crosses a carriage return, so a line with one inside is not header.
fn is_header_line(body: &str) -> bool {
    if body.is_empty() {
        return true;
    }
    if body.contains('\r') {
        return false;
    }
    if body.starts_with("--") {
        return true;
    }
    if let Some(rest) = body.strip_prefix("\\restrict ")
        && !rest.is_empty()
        && rest
            .chars()
            .all(|character| !crate::text::is_javascript_space(character))
    {
        return true;
    }
    if let Some(rest) = body.strip_prefix("SET ")
        && rest.ends_with(';')
    {
        return true;
    }
    if let Some(rest) = body.strip_prefix("SELECT pg_catalog.set_config(")
        && rest.ends_with(");")
    {
        return true;
    }
    false
}

/// A stream filter that drops the `transaction_timeout` line from the header
/// of a dump (see [`filter_header_line`]). It works on bytes and decodes a
/// line only once it is complete, so a chunk can end anywhere. After the
/// header, every chunk passes through unchanged and unbuffered.
#[derive(Debug)]
pub struct TimeoutFilter {
    in_header: bool,
    pending: Vec<u8>,
}

impl Default for TimeoutFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl TimeoutFilter {
    /// A new filter, still in the header.
    pub fn new() -> Self {
        Self {
            in_header: true,
            pending: Vec::new(),
        }
    }

    /// Pushes one chunk through the filter and returns what comes out.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        if !self.in_header {
            return chunk.to_vec();
        }
        let mut buffer = std::mem::take(&mut self.pending);
        buffer.extend_from_slice(chunk);
        let mut out: Vec<u8> = Vec::new();
        let mut start = 0;
        while self.in_header {
            let Some(relative) = buffer[start..].iter().position(|byte| *byte == b'\n') else {
                break;
            };
            let end = start + relative;
            let text = String::from_utf8_lossy(&buffer[start..end]).into_owned();
            let filtered = filter_header_line(&text, true);
            self.in_header = filtered.in_header;
            if filtered.line == text {
                out.extend_from_slice(&buffer[start..end + 1]);
            } else {
                out.extend_from_slice(filtered.line.as_bytes());
                out.push(b'\n');
            }
            start = end + 1;
        }
        let rest = &buffer[start..];
        if self.in_header && rest.len() > MAX_HEADER_LINE {
            self.in_header = false;
        }
        if self.in_header {
            self.pending.extend_from_slice(rest);
        } else {
            out.extend_from_slice(rest);
        }
        out
    }

    /// Ends the stream. A file ending in the middle of a header line still
    /// filters that line; no newline is added.
    pub fn finish(mut self) -> Vec<u8> {
        if self.pending.is_empty() {
            return Vec::new();
        }
        let text = String::from_utf8_lossy(&self.pending).into_owned();
        let filtered = filter_header_line(&text, true);
        if filtered.line == text {
            std::mem::take(&mut self.pending)
        } else {
            filtered.line.into_bytes()
        }
    }
}

/// True when a server reporting this `server_version_num` predates
/// `transaction_timeout` (PostgreSQL 14 to 16). Pure. A missing or
/// unreadable version is not older, so nothing changes.
pub fn predates_transaction_timeout(version_num: Option<&str>) -> bool {
    let Some(version) = version_num else {
        return false;
    };
    if version.is_empty() || !version.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    // Any value below the gate fits; anything larger, including values that
    // overflow, does not predate it.
    version
        .parse::<u64>()
        .is_ok_and(|number| number < TRANSACTION_TIMEOUT_SINCE)
}

/// Asks one pool for its server version. If that fails, the server counts as
/// 17 or newer.
pub async fn pool_predates_transaction_timeout(pool: &sqlx::PgPool) -> bool {
    let version = sqlx::query_scalar::<_, String>("SHOW server_version_num")
        .fetch_one(pool)
        .await
        .ok();
    predates_transaction_timeout(version.as_deref())
}

/// Asks the target server for its version. If that fails, the server counts
/// as 17 or newer.
pub async fn target_predates_transaction_timeout(
    pools: &PoolRegistry,
    connection_id: &str,
    database: &str,
) -> bool {
    let Ok(pooled) = pools.pool_for(connection_id, Some(database)).await else {
        return false;
    };
    pool_predates_transaction_timeout(pooled.pool()).await
}

// ---------------------------------------------------------------------------
// Upload
// ---------------------------------------------------------------------------

/// Bytes in a mebibyte, for the upload limit.
const MIB: f64 = 1024.0 * 1024.0;

/// Receiving an upload failed. Cancellation is an error here (unlike the
/// runners): the caller reports the reason, like `uploadFailed`.
#[derive(Debug)]
pub enum UploadError {
    /// The request is not valid: an empty file, a format mismatch, or a
    /// damaged archive. The message is the 400 text the reference sends.
    BadRequest {
        /// The user-facing message.
        message: String,
    },
    /// The file exceeds the limit. The message names the limit and the
    /// variable that raises it.
    TooLarge {
        /// The limit in MB.
        limit_mb: f64,
    },
    /// The upload was cancelled.
    Cancelled,
    /// Reading the upload or writing the file failed.
    Io {
        /// The underlying error.
        error: std::io::Error,
    },
}

impl UploadError {
    /// The user-facing message.
    pub fn message(&self) -> String {
        match self {
            Self::BadRequest { message } => message.clone(),
            Self::TooLarge { limit_mb } => format!(
                "The file is larger than {} MB. Set POWVIEW_MAX_RESTORE_MB to allow more.",
                format_limit(*limit_mb)
            ),
            Self::Cancelled => "The upload was cancelled.".to_owned(),
            Self::Io { error } => error.to_string(),
        }
    }

    /// The error code the HTTP phase sends.
    pub fn code(&self) -> &'static str {
        match self {
            Self::BadRequest { .. } => "invalid_request",
            Self::TooLarge { .. } => "too_large",
            Self::Cancelled => "aborted",
            Self::Io { .. } => "internal",
        }
    }
}

impl std::fmt::Display for UploadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message())
    }
}

impl std::error::Error for UploadError {}

/// A reader that meters what arrives: the byte count, the sniffed head, and
/// whether the source itself failed (so a source failure is not mistaken for
/// a damaged archive).
#[derive(Debug)]
struct MeteredReader<R> {
    inner: R,
    bytes: u64,
    head: Vec<u8>,
    failed: bool,
}

impl<R> MeteredReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            bytes: 0,
            head: Vec::new(),
            failed: false,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for MeteredReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        match Pin::new(&mut self.inner).poll_read(context, buf) {
            Poll::Ready(Ok(())) => {
                let bytes = &buf.filled()[before..];
                self.bytes += bytes.len() as u64;
                let need = RESTORE_SNIFF_BYTES.saturating_sub(self.head.len());
                self.head.extend_from_slice(&bytes[..bytes.len().min(need)]);
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(error)) => {
                self.failed = true;
                Poll::Ready(Err(error))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Streams an upload into the file the tool reads, and returns the bytes
/// received.
///
/// The first bytes must match the chosen `format` (checked before anything
/// else is written); a gzip file is decompressed on the way in, and
/// `drop_timeout` removes the `transaction_timeout` line from a plain dump.
/// Bytes are counted as they arrive, so a wrong size cannot exceed the limit.
/// Nothing is held in memory: chunks flow from `reader` to `file`.
///
/// The file is created with `O_EXCL` and mode `0o600`, like the reference.
pub async fn receive_upload<R>(
    reader: &mut R,
    file: &Path,
    format: RestoreFormat,
    limit_mb: f64,
    drop_timeout: bool,
    cancel: &CancelFlag,
) -> Result<u64, UploadError>
where
    R: AsyncRead + Unpin,
{
    let metered = MeteredReader::new(reader);
    match format {
        RestoreFormat::SqlGz => {
            receive_gunzipped(metered, file, format, limit_mb, drop_timeout, cancel).await
        }
        _ => receive_plain(metered, file, format, limit_mb, drop_timeout, cancel).await,
    }
}

/// Opens the upload file, like the dump runner's sink.
async fn open_upload_file(file: &Path) -> std::io::Result<tokio::fs::File> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(file).await
}

fn sniff_error(bytes: u64, head: &[u8], format: RestoreFormat) -> Option<UploadError> {
    if bytes == 0 {
        return Some(UploadError::BadRequest {
            message: "The file is empty.".to_owned(),
        });
    }
    restore_format_mismatch(head, format).map(|message| UploadError::BadRequest { message })
}

/// Receives a plain or custom upload.
async fn receive_plain<R>(
    mut metered: MeteredReader<&mut R>,
    file: &Path,
    format: RestoreFormat,
    limit_mb: f64,
    drop_timeout: bool,
    cancel: &CancelFlag,
) -> Result<u64, UploadError>
where
    R: AsyncRead + Unpin,
{
    let limit = limit_mb * MIB;
    let mut sink = open_upload_file(file)
        .await
        .map_err(|error| UploadError::Io { error })?;
    let mut filter = drop_timeout.then(TimeoutFilter::new);
    let mut checked = false;
    let mut chunk = vec![0_u8; 64 * 1024];
    loop {
        let read = tokio::select! {
            () = cancel.cancelled() => return Err(UploadError::Cancelled),
            read = metered.read(&mut chunk) => read.map_err(|error| UploadError::Io { error })?,
        };
        if read == 0 {
            break;
        }
        if metered.bytes as f64 > limit {
            return Err(UploadError::TooLarge { limit_mb });
        }
        if !checked && metered.head.len() >= RESTORE_SNIFF_BYTES {
            checked = true;
            if let Some(error) = sniff_error(metered.bytes, &metered.head, format) {
                return Err(error);
            }
        }
        let piece = match filter.as_mut() {
            Some(filter) => filter.push(&chunk[..read]),
            None => chunk[..read].to_vec(),
        };
        sink.write_all(&piece)
            .await
            .map_err(|error| UploadError::Io { error })?;
    }
    if let Some(filter) = filter {
        let tail = filter.finish();
        sink.write_all(&tail)
            .await
            .map_err(|error| UploadError::Io { error })?;
    }
    sink.flush()
        .await
        .map_err(|error| UploadError::Io { error })?;
    drop(sink);
    if !checked && let Some(error) = sniff_error(metered.bytes, &metered.head, format) {
        return Err(error);
    }
    Ok(metered.bytes)
}

/// Receives a gzipped upload, decompressing on the way in. Bytes and the
/// sniffed head count what arrives, before decompression.
async fn receive_gunzipped<R>(
    metered: MeteredReader<&mut R>,
    file: &Path,
    format: RestoreFormat,
    limit_mb: f64,
    drop_timeout: bool,
    cancel: &CancelFlag,
) -> Result<u64, UploadError>
where
    R: AsyncRead + Unpin,
{
    let limit = limit_mb * MIB;
    let mut sink = open_upload_file(file)
        .await
        .map_err(|error| UploadError::Io { error })?;
    let mut decoder = GzipDecoder::new(BufReader::new(metered));
    // A gzip file is a series of members (RFC 1952 §2.2): `pg_dump` writes
    // one, but `gzip` concatenates, and the reference's `createGunzip()`
    // decodes them all. The decoder stops after the first member unless told
    // otherwise, which would silently drop every later member's SQL.
    decoder.multiple_members(true);
    let mut filter = drop_timeout.then(TimeoutFilter::new);
    let mut checked = false;
    let mut chunk = vec![0_u8; 64 * 1024];
    loop {
        let read = tokio::select! {
            () = cancel.cancelled() => return Err(UploadError::Cancelled),
            read = decoder.read(&mut chunk) => match read {
                Ok(read) => read,
                Err(error) => {
                    // A source failure is the source's error; anything else
                    // is a damaged archive.
                    if decoder.get_mut().get_mut().failed {
                        return Err(UploadError::Io { error });
                    }
                    return Err(UploadError::BadRequest {
                        message: "The compressed file is damaged or incomplete.".to_owned(),
                    });
                }
            },
        };
        if read == 0 {
            break;
        }
        let metered = decoder.get_mut().get_mut();
        if metered.bytes as f64 > limit {
            return Err(UploadError::TooLarge { limit_mb });
        }
        if !checked && metered.head.len() >= RESTORE_SNIFF_BYTES {
            checked = true;
            if let Some(error) = sniff_error(metered.bytes, &metered.head, format) {
                return Err(error);
            }
        }
        let piece = match filter.as_mut() {
            Some(filter) => filter.push(&chunk[..read]),
            None => chunk[..read].to_vec(),
        };
        sink.write_all(&piece)
            .await
            .map_err(|error| UploadError::Io { error })?;
    }
    if let Some(filter) = filter {
        let tail = filter.finish();
        sink.write_all(&tail)
            .await
            .map_err(|error| UploadError::Io { error })?;
    }
    sink.flush()
        .await
        .map_err(|error| UploadError::Io { error })?;
    drop(sink);
    let metered = decoder.into_inner().into_inner();
    if !checked && let Some(error) = sniff_error(metered.bytes, &metered.head, format) {
        return Err(error);
    }
    Ok(metered.bytes)
}

// ---------------------------------------------------------------------------
// Run
// ---------------------------------------------------------------------------

/// Running a restore failed. Cancellation is not an error: it comes back as
/// a [`RestoreOutcome`] with `cancelled` set.
#[derive(Debug)]
pub enum RestoreError {
    /// A tool could not start. The message is the 500 text the reference
    /// sends with code `restore_failed`.
    Spawn {
        /// The user-facing message.
        message: String,
    },
}

impl RestoreError {
    /// The user-facing message.
    pub fn message(&self) -> &str {
        match self {
            Self::Spawn { message } => message,
        }
    }

    /// The error code the HTTP phase sends.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Spawn { .. } => "restore_failed",
        }
    }
}

impl std::fmt::Display for RestoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for RestoreError {}

/// One tool, or the `pg_restore` and `psql` pair used for a custom file on a
/// server older than 17.
#[derive(Debug, Clone)]
pub enum RestoreRunPlan {
    /// One tool run.
    Single(RestorePlan),
    /// A custom file through the script pair.
    Script(ScriptRestorePlan),
}

/// Hooks for [`run_restore`]. Every field is optional; `cancel` starts out
/// never cancelled.
pub struct RestoreHooks {
    /// The job's tally, so the jobs panel can read stderr while the tool
    /// runs. A private tally is used when this is `None`.
    pub tally: Option<SharedTally>,
    /// Registers a process, so the server can kill it when it exits without
    /// waiting for the event loop.
    pub on_proc: Option<Box<dyn FnMut(ProcessKiller) + Send>>,
    /// Receives each stderr line, including blank ones.
    pub on_line: Option<SharedLineCallback>,
    /// Cancels the restore: every tool is stopped, so an atomic restore
    /// rolls back.
    pub cancel: CancelFlag,
}

impl Default for RestoreHooks {
    fn default() -> Self {
        Self {
            tally: None,
            on_proc: None,
            on_line: None,
            cancel: CancelFlag::new(),
        }
    }
}

impl std::fmt::Debug for RestoreHooks {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RestoreHooks")
            .field("tally", &self.tally.is_some())
            .field("on_proc", &self.on_proc.is_some())
            .field("on_line", &self.on_line.is_some())
            .field("cancel", &self.cancel)
            .finish()
    }
}

/// What a finished restore reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreOutcome {
    /// The exit code: the last non-zero one, or 0. `-1` when a tool died on
    /// a signal.
    pub exit_code: i32,
    /// Error lines in the tool's stderr.
    pub errors: u64,
    /// The last lines of the tool's stderr.
    pub log: String,
    /// Whether the restore was cancelled.
    pub cancelled: bool,
}

/// Runs a restore. The job store decides what the result means; nothing is
/// written to HTTP here. The caller tidies the log with [`tidy_log`].
pub async fn run_restore(
    plan: &RestoreRunPlan,
    hooks: &mut RestoreHooks,
) -> Result<RestoreOutcome, RestoreError> {
    match plan {
        RestoreRunPlan::Single(plan) => run_tool(plan, hooks).await,
        RestoreRunPlan::Script(plan) => run_script(plan, hooks).await,
    }
}

/// Starts one tool with stderr piped, and the runner's end of its kill
/// channel. A tool that cannot start is an error with the reason.
fn spawn_tool(
    plan: &RestorePlan,
    stdin: std::process::Stdio,
    stdout: std::process::Stdio,
    hooks: &mut RestoreHooks,
) -> Result<(tokio::process::Child, KillReceiver), RestoreError> {
    let Some((program, args)) = plan.args.split_first() else {
        return Err(RestoreError::Spawn {
            message: "The restore tool could not start: the plan names no program.".to_owned(),
        });
    };
    let child = tokio::process::Command::new(program)
        .args(args)
        .env_clear()
        .envs(&plan.env)
        .stdin(stdin)
        .stdout(stdout)
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| RestoreError::Spawn {
            message: format!("{} could not start: {}", plan.args[0], error),
        })?;
    let (killer, killed) = kill_channel();
    if let Some(on_proc) = hooks.on_proc.as_mut() {
        on_proc(killer);
    }
    Ok((child, killed))
}

/// Stops a process. It may have exited already, which is fine.
fn stop(child: &mut tokio::process::Child) {
    let _ = child.start_kill();
}

/// Reads a stderr stream into a shared tally. Stderr errors are ignored.
async fn drain_stderr(
    mut stderr: tokio::process::ChildStderr,
    tally: SharedTally,
    on_line: Option<SharedLineCallback>,
) {
    let mut feed = StderrFeed::new();
    let mut chunk = vec![0_u8; 8 * 1024];
    loop {
        let read = match tokio::io::AsyncReadExt::read(&mut stderr, &mut chunk).await {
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

fn shared_tally(hooks: &RestoreHooks) -> SharedTally {
    hooks
        .tally
        .clone()
        .unwrap_or_else(|| SharedTally::new(std::sync::Mutex::new(StderrTally::new())))
}

fn outcome_of(tally: &SharedTally, codes: &[i32], cancelled: bool) -> RestoreOutcome {
    // The exit code is the last non-zero one in the list (for a script run
    // that is psql's).
    let exit_code = codes
        .iter()
        .fold(0, |code, next| if *next == 0 { code } else { *next });
    let (errors, log) = tally
        .lock()
        .map(|tally| (tally.errors, tally.log()))
        .unwrap_or_default();
    RestoreOutcome {
        exit_code,
        errors,
        log,
        cancelled,
    }
}

/// Runs one tool.
async fn run_tool(
    plan: &RestorePlan,
    hooks: &mut RestoreHooks,
) -> Result<RestoreOutcome, RestoreError> {
    // Stdout is ignored: psql prints the result rows of the dump's SELECT
    // statements there.
    let (mut child, mut killed) = spawn_tool(
        plan,
        std::process::Stdio::null(),
        std::process::Stdio::null(),
        hooks,
    )?;
    let tally = shared_tally(hooks);
    let stderr = child.stderr.take().expect("stderr is piped");
    let drain = tokio::spawn(drain_stderr(stderr, tally.clone(), hooks.on_line.clone()));
    if hooks.cancel.is_cancelled() {
        stop(&mut child);
    }
    let mut status = None;
    tokio::select! {
        () = hooks.cancel.cancelled() => {
            stop(&mut child);
        }
        () = killed.killed() => {
            stop(&mut child);
        }
        result = child.wait() => {
            status = result.ok();
        }
    }
    // Reap the child; a grandchild that inherited stderr must not hold the
    // reader open on abort.
    let status = match status {
        Some(status) => Some(status),
        None => child.wait().await.ok(),
    };
    if hooks.cancel.is_cancelled() {
        drain.abort();
        let _ = drain.await;
    } else {
        let _ = drain.await;
    }
    let cancelled = hooks.cancel.is_cancelled();
    let code = status.and_then(|status| status.code()).unwrap_or(-1);
    Ok(outcome_of(&tally, &[code], cancelled))
}

/// Runs a custom file on a server older than 17: `pg_restore` writes the
/// script, the header filter drops the `transaction_timeout` line, and `psql`
/// runs what comes out.
async fn run_script(
    plan: &ScriptRestorePlan,
    hooks: &mut RestoreHooks,
) -> Result<RestoreOutcome, RestoreError> {
    let (mut dump, mut dump_killed) = spawn_tool(
        &plan.dump,
        std::process::Stdio::null(),
        std::process::Stdio::piped(),
        hooks,
    )?;
    let dump_stdout = dump.stdout.take().expect("dump stdout is piped");
    let dump_stderr = dump.stderr.take().expect("dump stderr is piped");
    let (mut psql, mut psql_killed) = match spawn_tool(
        &plan.psql,
        std::process::Stdio::piped(),
        std::process::Stdio::null(),
        hooks,
    ) {
        Ok(pair) => pair,
        Err(error) => {
            stop(&mut dump);
            let _ = dump.wait().await;
            return Err(error);
        }
    };
    let psql_stdin = psql.stdin.take().expect("psql stdin is piped");
    let psql_stderr = psql.stderr.take().expect("psql stderr is piped");

    let tally = shared_tally(hooks);
    let dump_drain = tokio::spawn(drain_stderr(
        dump_stderr,
        tally.clone(),
        hooks.on_line.clone(),
    ));
    let psql_drain = tokio::spawn(drain_stderr(
        psql_stderr,
        tally.clone(),
        hooks.on_line.clone(),
    ));
    let pipe = tokio::spawn(pipe_script(dump_stdout, psql_stdin));

    if hooks.cancel.is_cancelled() {
        stop(&mut dump);
        stop(&mut psql);
    }
    // psql stops reading at its first error (ON_ERROR_STOP), so pg_restore
    // must not keep writing: when psql exits, the dump is stopped.
    let (dump_status, psql_status) = tokio::select! {
        () = hooks.cancel.cancelled() => {
            stop(&mut dump);
            stop(&mut psql);
            pipe.abort();
            let dump_status = dump.wait().await.ok();
            let psql_status = psql.wait().await.ok();
            (dump_status, psql_status)
        }
        () = dump_killed.killed() => {
            stop(&mut dump);
            stop(&mut psql);
            pipe.abort();
            let dump_status = dump.wait().await.ok();
            let psql_status = psql.wait().await.ok();
            (dump_status, psql_status)
        }
        () = psql_killed.killed() => {
            stop(&mut dump);
            stop(&mut psql);
            pipe.abort();
            let dump_status = dump.wait().await.ok();
            let psql_status = psql.wait().await.ok();
            (dump_status, psql_status)
        }
        psql_status = psql.wait() => {
            let psql_status = psql_status.ok();
            stop(&mut dump);
            pipe.abort();
            let dump_status = dump.wait().await.ok();
            (dump_status, psql_status)
        }
    };
    let _ = pipe.await;
    if hooks.cancel.is_cancelled() {
        for drain in [dump_drain, psql_drain] {
            drain.abort();
            let _ = drain.await;
        }
    } else {
        for drain in [dump_drain, psql_drain] {
            let _ = drain.await;
        }
    }
    let cancelled = hooks.cancel.is_cancelled();
    let codes = [
        dump_status.and_then(|status| status.code()).unwrap_or(-1),
        psql_status.and_then(|status| status.code()).unwrap_or(-1),
    ];
    Ok(outcome_of(&tally, &codes, cancelled))
}

/// Pipes `pg_restore`'s script through the header filter into `psql`'s
/// stdin. Ends when the script ends or `psql` stops reading.
async fn pipe_script(
    mut stdout: tokio::process::ChildStdout,
    mut stdin: tokio::process::ChildStdin,
) {
    let mut filter = TimeoutFilter::new();
    let mut chunk = vec![0_u8; 64 * 1024];
    loop {
        match tokio::io::AsyncReadExt::read(&mut stdout, &mut chunk).await {
            Ok(0) => break,
            Ok(read) => {
                let piece = filter.push(&chunk[..read]);
                if tokio::io::AsyncWriteExt::write_all(&mut stdin, &piece)
                    .await
                    .is_err()
                {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let tail = filter.finish();
    let _ = tokio::io::AsyncWriteExt::write_all(&mut stdin, &tail).await;
    let _ = tokio::io::AsyncWriteExt::shutdown(&mut stdin).await;
}

/// `psql:/tmp/powview-restore-x/dump.sql:26: ERROR: ...` becomes
/// `line 26: ERROR: ...`. Errors from a script on stdin (`psql:<stdin>:26:`)
/// get the same treatment.
pub fn tidy_log(log: &str, file: &str) -> String {
    log.replace(&format!("psql:{file}:"), "line ")
        .replace("psql:<stdin>:", "line ")
        .replace(file, "the file")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pg_target::PgTarget;
    use crate::types::SslMode;

    const PSQL: &str = "/usr/lib/postgresql/18/bin/psql";
    const PG_RESTORE: &str = "/usr/lib/postgresql/18/bin/pg_restore";
    const FILE: &str = "/tmp/powview-restore-x/dump.sql";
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

    fn params(format: RestoreFormat, atomic: bool, clean: bool) -> RestoreParams {
        RestoreParams {
            connection: "c1".to_owned(),
            database: "shop".to_owned(),
            format,
            atomic,
            clean,
        }
    }

    fn query(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn sql_plan_runs_one_transaction_and_stops_on_error() {
        let _env = crate::run::lock_env_for_test();
        let plan = build_restore_plan(
            PSQL,
            &target(),
            &params(RestoreFormat::Sql, true, false),
            FILE,
        );
        assert_eq!(plan.args[0], PSQL);
        for flag in [
            "--single-transaction",
            "--set=ON_ERROR_STOP=1",
            "--no-psqlrc",
            "--quiet",
            "--no-password",
        ] {
            assert!(plan.args.contains(&flag.to_owned()), "{flag}");
        }
        assert!(plan.args.contains(&format!("--file={FILE}")));
        assert!(
            !plan
                .args
                .iter()
                .any(|arg| arg.starts_with("--clean") || arg == "--exit-on-error")
        );

        let plan = build_restore_plan(
            PSQL,
            &target(),
            &params(RestoreFormat::SqlGz, false, false),
            FILE,
        );
        assert!(plan.args.contains(&"--set=ON_ERROR_STOP=0".to_owned()));
        assert!(!plan.args.contains(&"--single-transaction".to_owned()));
        assert!(!plan.args.join(" ").contains("sh -c"));
    }

    #[test]
    fn custom_plan_flags() {
        let _env = crate::run::lock_env_for_test();
        let plan = build_restore_plan(
            PG_RESTORE,
            &target(),
            &params(RestoreFormat::Custom, true, false),
            FILE,
        );
        assert_eq!(plan.args[0], PG_RESTORE);
        for flag in [
            "--single-transaction",
            "--exit-on-error",
            "--no-owner",
            "--no-privileges",
            "--no-password",
        ] {
            assert!(plan.args.contains(&flag.to_owned()), "{flag}");
        }
        assert!(!plan.args.contains(&"--clean".to_owned()));
        assert_eq!(plan.args.last().map(String::as_str), Some(FILE));

        let plan = build_restore_plan(
            PG_RESTORE,
            &target(),
            &params(RestoreFormat::Custom, false, false),
            FILE,
        );
        assert!(!plan.args.contains(&"--single-transaction".to_owned()));
        assert!(!plan.args.contains(&"--exit-on-error".to_owned()));

        let plan = build_restore_plan(
            PG_RESTORE,
            &target(),
            &params(RestoreFormat::Custom, true, true),
            FILE,
        );
        assert!(plan.args.contains(&"--clean".to_owned()));
        assert!(plan.args.contains(&"--if-exists".to_owned()));
        assert_eq!(plan.args.last().map(String::as_str), Some(FILE));
    }

    #[test]
    fn script_plan_splits_dump_and_psql() {
        let _env = crate::run::lock_env_for_test();
        let plan = build_script_restore_plan(
            PG_RESTORE,
            PSQL,
            &target(),
            &params(RestoreFormat::Custom, true, false),
            FILE,
        );
        assert_eq!(
            plan.dump.args,
            vec![
                PG_RESTORE.to_owned(),
                "--file=-".to_owned(),
                "--no-owner".to_owned(),
                "--no-privileges".to_owned(),
                FILE.to_owned()
            ]
        );
        assert!(!plan.dump.args.iter().any(|arg| arg.starts_with("--dbname")));
        assert!(!plan.dump.args.contains(&"--single-transaction".to_owned()));
        assert_eq!(plan.psql.args[0], PSQL);
        for flag in [
            "--file=-",
            "--no-password",
            "--no-psqlrc",
            "--quiet",
            "--single-transaction",
            "--set=ON_ERROR_STOP=1",
        ] {
            assert!(plan.psql.args.contains(&flag.to_owned()), "{flag}");
        }
        assert!(
            plan.psql
                .args
                .iter()
                .any(|arg| arg.starts_with("--dbname="))
        );

        let plan = build_script_restore_plan(
            PG_RESTORE,
            PSQL,
            &target(),
            &params(RestoreFormat::Custom, false, false),
            FILE,
        );
        assert!(plan.psql.args.contains(&"--set=ON_ERROR_STOP=0".to_owned()));
        assert!(!plan.psql.args.contains(&"--single-transaction".to_owned()));

        let plan = build_script_restore_plan(
            PG_RESTORE,
            PSQL,
            &target(),
            &params(RestoreFormat::Custom, true, true),
            FILE,
        );
        assert_eq!(
            plan.dump.args,
            vec![
                PG_RESTORE.to_owned(),
                "--file=-".to_owned(),
                "--no-owner".to_owned(),
                "--no-privileges".to_owned(),
                "--clean".to_owned(),
                "--if-exists".to_owned(),
                FILE.to_owned()
            ]
        );
        assert!(!plan.psql.args.contains(&"--clean".to_owned()));
        assert_eq!(
            plan.dump.env.get("PGPASSWORD").map(String::as_str),
            Some(SECRET)
        );
        assert_eq!(
            plan.psql.env.get("PGPASSWORD").map(String::as_str),
            Some(SECRET)
        );
        assert!(!plan.dump.args.join("\n").contains(SECRET));
        assert!(!plan.psql.args.join("\n").contains(SECRET));
    }

    #[test]
    fn restore_connection_and_password() {
        let _env = crate::run::lock_env_for_test();
        let plan = build_restore_plan(
            PSQL,
            &target(),
            &params(RestoreFormat::Sql, true, false),
            FILE,
        );
        let dbname = plan
            .args
            .iter()
            .find(|arg| arg.starts_with("--dbname="))
            .expect("dbname");
        assert_eq!(
            dbname,
            "--dbname=host='127.0.0.1' port='55432' user='demo' dbname='shop'"
        );
        assert_eq!(plan.env.get("PGPASSWORD").map(String::as_str), Some(SECRET));
        assert!(!plan.args.join("\n").contains(SECRET));
        assert_eq!(
            plan.env.get("PGCONNECT_TIMEOUT").map(String::as_str),
            Some("10")
        );
        assert_eq!(
            plan.env.get("PGAPPNAME").map(String::as_str),
            Some("powview")
        );

        let target = PgTarget {
            tls_host: Some("db.internal".to_owned()),
            ..target()
        };
        let plan = build_restore_plan(
            PSQL,
            &target,
            &params(RestoreFormat::Sql, true, false),
            FILE,
        );
        let dbname = plan
            .args
            .iter()
            .find(|arg| arg.starts_with("--dbname="))
            .expect("dbname");
        assert!(dbname.contains("host='db.internal' hostaddr='127.0.0.1'"));

        let target = PgTarget {
            password: None,
            ..target.clone()
        };
        let plan = build_restore_plan(
            PSQL,
            &target,
            &params(RestoreFormat::Sql, true, false),
            FILE,
        );
        assert!(!plan.env.contains_key("PGPASSWORD"));
    }

    #[test]
    fn detects_formats_by_magic_bytes() {
        assert_eq!(
            detect_restore_format(b"PGDMP\x00\x01"),
            RestoreFormat::Custom
        );
        assert_eq!(
            detect_restore_format(&[0x1f, 0x8b, 0x08, 0x00, 0x00]),
            RestoreFormat::SqlGz
        );
        assert_eq!(
            detect_restore_format(b"-- PostgreSQL database dump"),
            RestoreFormat::Sql
        );
        assert_eq!(detect_restore_format(b"PGD"), RestoreFormat::Sql);
        assert_eq!(detect_restore_format(b""), RestoreFormat::Sql);
        assert_eq!(detect_restore_format(b"PGDMX"), RestoreFormat::Sql);
        assert_eq!(detect_restore_format(&[0x1f, 0x00]), RestoreFormat::Sql);
        // Boundary: exactly the magic, and one byte short of it.
        assert_eq!(detect_restore_format(b"PGDMP"), RestoreFormat::Custom);
        assert_eq!(detect_restore_format(b"PGDM"), RestoreFormat::Sql);
        assert_eq!(detect_restore_format(&[0x1f, 0x8b]), RestoreFormat::SqlGz);
        assert_eq!(detect_restore_format(&[0x1f]), RestoreFormat::Sql);
    }

    #[test]
    fn mismatch_names_both_formats() {
        assert_eq!(
            restore_format_mismatch(b"PGDMP\x00", RestoreFormat::Sql).as_deref(),
            Some("The file looks like pg_dump custom, not SQL.")
        );
        assert_eq!(
            restore_format_mismatch(&[0x1f, 0x8b, 8, 0, 0], RestoreFormat::Sql).as_deref(),
            Some("The file looks like Compressed SQL, not SQL.")
        );
        assert_eq!(
            restore_format_mismatch(b"SELECT 1;", RestoreFormat::Custom).as_deref(),
            Some("The file looks like SQL, not pg_dump custom.")
        );
        assert_eq!(
            restore_format_mismatch(b"SELECT 1;", RestoreFormat::SqlGz).as_deref(),
            Some("The file looks like SQL, not Compressed SQL.")
        );
        assert_eq!(
            restore_format_mismatch(b"PGDMP\x00", RestoreFormat::Custom),
            None
        );
        assert_eq!(
            restore_format_mismatch(&[0x1f, 0x8b, 8, 0, 0], RestoreFormat::SqlGz),
            None
        );
        assert_eq!(
            restore_format_mismatch(b"CREATE TABLE t();", RestoreFormat::Sql),
            None
        );
        assert_eq!(restore_format_label(RestoreFormat::Sql), "SQL");
        assert_eq!(restore_format_label(RestoreFormat::SqlGz), "Compressed SQL");
        assert_eq!(
            restore_format_label(RestoreFormat::Custom),
            "pg_dump custom"
        );
        assert_eq!(RESTORE_SNIFF_BYTES, 5);
    }

    #[test]
    fn tool_per_format() {
        assert_eq!(tool_for(RestoreFormat::Custom), PgTool::PgRestore);
        assert_eq!(tool_for(RestoreFormat::Sql), PgTool::Psql);
        assert_eq!(tool_for(RestoreFormat::SqlGz), PgTool::Psql);
        assert_eq!(PgTool::Psql.as_str(), "psql");
        assert_eq!(PgTool::PgRestore.as_str(), "pg_restore");
    }

    #[test]
    fn parses_restore_params() {
        let base = [
            ("connection", "c1"),
            ("database", "shop"),
            ("format", "sql"),
            ("atomic", "1"),
            ("clean", "0"),
        ];
        assert_eq!(
            parse_restore_params(&query(&base)).expect("parsed"),
            params(RestoreFormat::Sql, true, false)
        );
        for format in [
            RestoreFormat::Sql,
            RestoreFormat::SqlGz,
            RestoreFormat::Custom,
        ] {
            let mut varied = base.to_vec();
            varied[2] = ("format", format.as_str());
            assert_eq!(
                parse_restore_params(&query(&varied))
                    .expect("parsed")
                    .format,
                format
            );
        }
        for (params, message) in [
            (
                query(&[
                    ("database", "shop"),
                    ("format", "sql"),
                    ("atomic", "1"),
                    ("clean", "0"),
                ]),
                "connection is required.",
            ),
            (
                query(&[
                    ("connection", "c1"),
                    ("database", ""),
                    ("format", "sql"),
                    ("atomic", "1"),
                    ("clean", "0"),
                ]),
                "database is required.",
            ),
            (
                query(&[
                    ("connection", "c1"),
                    ("database", "shop"),
                    ("format", "zip"),
                    ("atomic", "1"),
                    ("clean", "0"),
                ]),
                "format must be one of: sql, sql-gz, custom.",
            ),
            (
                query(&[
                    ("connection", "c1"),
                    ("database", "shop"),
                    ("atomic", "1"),
                    ("clean", "0"),
                ]),
                "format must be one of: sql, sql-gz, custom.",
            ),
            (
                query(&[
                    ("connection", "c1"),
                    ("database", "shop"),
                    ("format", "sql"),
                    ("atomic", "yes"),
                    ("clean", "0"),
                ]),
                "atomic must be 0 or 1.",
            ),
            (
                query(&[
                    ("connection", "c1"),
                    ("database", "shop"),
                    ("format", "sql"),
                    ("atomic", "1"),
                ]),
                "clean must be 0 or 1.",
            ),
            (
                query(&[
                    ("connection", "c1"),
                    ("database", "shop"),
                    ("format", "sql"),
                    ("atomic", "1"),
                    ("clean", "1"),
                ]),
                "clean only applies to pg_dump custom files.",
            ),
            (
                query(&[
                    ("connection", "c1"),
                    ("database", "a\0b"),
                    ("format", "sql"),
                    ("atomic", "1"),
                    ("clean", "0"),
                ]),
                "database is not a valid name.",
            ),
        ] {
            let error = parse_restore_params(&params).expect_err("rejected");
            assert_eq!(error.message(), message, "{params:?}");
            assert_eq!(error.code(), "invalid_request");
        }
        let long = "c".repeat(201);
        let error = parse_restore_params(&query(&[
            ("connection", long.as_str()),
            ("database", "shop"),
            ("format", "sql"),
            ("atomic", "1"),
            ("clean", "0"),
        ]))
        .expect_err("rejected");
        assert_eq!(error.message(), "connection is required.");
        let custom = query(&[
            ("connection", "c1"),
            ("database", "shop"),
            ("format", "custom"),
            ("atomic", "1"),
            ("clean", "1"),
        ]);
        assert!(parse_restore_params(&custom).expect("parsed").clean);
    }

    #[test]
    fn restore_limit_reads_the_environment_like_number() {
        let _env = crate::run::lock_env_for_test();
        // SAFETY: serialized with the other environment tests by `_env`.
        unsafe {
            let saved = std::env::var("POWVIEW_MAX_RESTORE_MB").ok();
            std::env::remove_var("POWVIEW_MAX_RESTORE_MB");
            assert_eq!(restore_limit_mb(), DEFAULT_MAX_RESTORE_MB);
            assert_eq!(DEFAULT_MAX_RESTORE_MB, 2048.0);
            for (value, expected) in [
                ("512", 512.0),
                ("lots", 2048.0),
                ("0", 2048.0),
                ("", 2048.0),
                (" 1e3 ", 1000.0),
                ("0x10", 16.0),
                ("0b101", 5.0),
                ("0o17", 15.0),
                ("Infinity", 2048.0),
                ("-5", 2048.0),
                ("512.5", 512.5),
                ("+42", 42.0),
                ("1_0", 2048.0),
                (".5", 0.5),
                ("5.", 5.0),
                ("1e400", 2048.0),
                ("  ", 2048.0),
            ] {
                std::env::set_var("POWVIEW_MAX_RESTORE_MB", value);
                assert_eq!(restore_limit_mb(), expected, "{value:?}");
            }
            match saved {
                Some(value) => std::env::set_var("POWVIEW_MAX_RESTORE_MB", value),
                None => std::env::remove_var("POWVIEW_MAX_RESTORE_MB"),
            }
        }
    }

    #[test]
    fn restore_url_encodes_like_url_search_params() {
        let url = restore_url(&RestoreRequest {
            connection: "c1".to_owned(),
            database: "my shop".to_owned(),
            format: RestoreFormat::Custom,
            atomic: false,
            clean: true,
        });
        assert_eq!(
            url,
            "/api/import/restore?connection=c1&database=my+shop&format=custom&atomic=0&clean=1"
        );
        let url = restore_url(&RestoreRequest {
            connection: "a+b&c=d".to_owned(),
            database: "x/y?z".to_owned(),
            format: RestoreFormat::Sql,
            atomic: true,
            clean: false,
        });
        assert_eq!(
            url,
            "/api/import/restore?connection=a%2Bb%26c%3Dd&database=x%2Fy%3Fz&format=sql&atomic=1&clean=0"
        );
    }

    #[test]
    fn tidies_tool_paths_to_line_numbers() {
        let file = "/tmp/powview-restore-abc/dump.sql";
        assert_eq!(
            tidy_log(
                format!("psql:{file}:26: ERROR:  schema \"a\" already exists").as_str(),
                file
            ),
            "line 26: ERROR:  schema \"a\" already exists"
        );
        assert_eq!(
            tidy_log(format!("could not open {file}").as_str(), file),
            "could not open the file"
        );
        assert_eq!(
            tidy_log(
                "psql:<stdin>:13: ERROR:  unrecognized configuration parameter",
                "/tmp/x/dump.sql"
            ),
            "line 13: ERROR:  unrecognized configuration parameter"
        );
    }

    #[test]
    fn filters_header_lines() {
        assert_eq!(
            filter_header_line("SET transaction_timeout = 0;", true),
            HeaderLine {
                line: String::new(),
                in_header: true
            }
        );
        assert_eq!(
            filter_header_line("SET transaction_timeout = 0;\r", true),
            HeaderLine {
                line: "\r".to_owned(),
                in_header: true
            }
        );
        for line in [
            "",
            "\r",
            "-- a comment",
            "SET lock_timeout = 0;",
            "SELECT pg_catalog.set_config('search_path', '', false);",
        ] {
            assert_eq!(
                filter_header_line(line, true),
                HeaderLine {
                    line: line.to_owned(),
                    in_header: true
                },
                "{line:?}"
            );
        }
        assert_eq!(
            filter_header_line("CREATE TABLE t ();", true),
            HeaderLine {
                line: "CREATE TABLE t ();".to_owned(),
                in_header: false
            }
        );
        assert_eq!(
            filter_header_line("SET transaction_timeout = 0;", false),
            HeaderLine {
                line: "SET transaction_timeout = 0;".to_owned(),
                in_header: false
            }
        );
        let kept = filter_header_line("SET transaction_timeout = 0; SELECT 1;", true);
        assert_eq!(kept.line, "SET transaction_timeout = 0; SELECT 1;");
        assert!(kept.in_header);
        // Carriage returns inside the line are not header (`.` never crosses \r).
        assert!(!filter_header_line("SET a;\rb;", true).in_header);
        assert!(!filter_header_line("--x\ry", true).in_header);
        assert!(!filter_header_line("\\restrict ", true).in_header);
        assert!(filter_header_line("\\restrict abc", true).in_header);
    }

    const DUMP_HEAD: [&str; 13] = [
        "--",
        "-- PostgreSQL database dump",
        "--",
        "",
        "-- Dumped from database version 16.4",
        "-- Dumped by pg_dump version 18.0",
        "",
        "SET statement_timeout = 0;",
        "SET lock_timeout = 0;",
        "SET idle_in_transaction_session_timeout = 0;",
        "SET client_encoding = 'UTF8';",
        "SET standard_conforming_strings = on;",
        "SET transaction_timeout = 0;",
    ];
    const DUMP_BODY: [&str; 11] = [
        "SELECT pg_catalog.set_config('search_path', '', false);",
        "SET row_security = off;",
        "",
        "CREATE TABLE public.t (id integer);",
        "",
        "COPY public.t (id) FROM stdin;",
        "SET transaction_timeout = 0;",
        "\\.",
        "",
        "-- PostgreSQL database dump complete",
        "",
    ];

    fn filter_dump(chunks: &[&[u8]]) -> String {
        let mut filter = TimeoutFilter::new();
        let mut out = Vec::new();
        for chunk in chunks {
            out.extend_from_slice(&filter.push(chunk));
        }
        out.extend_from_slice(&filter.finish());
        String::from_utf8(out).expect("utf8")
    }

    #[test]
    fn drops_the_timeout_line_keeping_line_numbers() {
        let dump = [DUMP_HEAD.join("\n"), DUMP_BODY.join("\n")].join("\n");
        let out = filter_dump(&[dump.as_bytes()]);
        let lines: Vec<&str> = out.split('\n').collect();
        assert_eq!(lines[12], "");
        assert_eq!(lines.len(), dump.split('\n').count());
        assert_eq!(&lines[..12], &DUMP_HEAD[..12]);
        // The same text later in the file, inside COPY data, stays.
        assert!(out.contains("COPY public.t (id) FROM stdin;\nSET transaction_timeout = 0;\n"));
    }

    #[test]
    fn keeps_the_restrict_line_of_real_dumps() {
        let real = [
            "--",
            "-- PostgreSQL database dump",
            "--",
            "",
            "\\restrict 9EcM7RLWTyZRr5ImzT3I6ZR5c53SXRBq9iC54QkzCfgbcO2dWSklgFNOhEjIOxl",
            "",
            "-- Dumped from database version 16.15",
            "-- Dumped by pg_dump version 18.7",
            "",
            "SET statement_timeout = 0;",
            "SET lock_timeout = 0;",
            "SET idle_in_transaction_session_timeout = 0;",
            "SET transaction_timeout = 0;",
            "SET client_encoding = 'UTF8';",
            "CREATE TABLE public.a (id integer);",
        ]
        .join("\n");
        let filtered = filter_dump(&[real.as_bytes()]);
        let lines: Vec<&str> = filtered.split('\n').collect();
        assert_eq!(lines[12], "");
        assert!(lines[4].starts_with("\\restrict "));
        assert_eq!(lines[13], "SET client_encoding = 'UTF8';");
    }

    #[test]
    fn filter_handles_crlf_chunk_splits_and_missing_lines() {
        let dump = [DUMP_HEAD.join("\n"), DUMP_BODY.join("\n")].join("\n");
        let crlf = dump.replace('\n', "\r\n");
        let out = filter_dump(&[crlf.as_bytes()]);
        assert_eq!(out.split("\r\n").collect::<Vec<_>>()[12], "");
        assert!(out.contains("\r\nSELECT pg_catalog.set_config"));

        // Chunk boundaries anywhere, even inside a line or a UTF-8 character.
        let text = [
            &DUMP_HEAD[..2].join("\n"),
            "-- Dumped by café",
            &DUMP_HEAD[2..].join("\n"),
            &DUMP_BODY.join("\n"),
        ]
        .join("\n");
        let bytes = text.as_bytes();
        let one_byte: Vec<&[u8]> = bytes.iter().map(std::slice::from_ref).collect();
        let split = filter_dump(&one_byte);
        assert_eq!(split, filter_dump(&[bytes]));
        assert_eq!(split.split('\n').collect::<Vec<_>>()[13], "");
        assert!(split.contains("-- Dumped by café"));

        // A file without the line passes unchanged.
        let without = DUMP_HEAD
            .iter()
            .filter(|line| !line.starts_with("SET transaction_timeout"))
            .copied()
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
            + &DUMP_BODY.join("\n");
        assert_eq!(filter_dump(&[without.as_bytes()]), without);
        // A header line that ends the file without a newline is still filtered.
        assert_eq!(filter_dump(&[b"SET transaction_timeout = 0;"]), "");
        assert_eq!(filter_dump(&[b"SELECT 1;"]), "SELECT 1;");
    }

    #[test]
    fn gates_on_server_version_170000() {
        assert!(predates_transaction_timeout(Some("140020")));
        assert!(predates_transaction_timeout(Some("150010")));
        assert!(predates_transaction_timeout(Some("160004")));
        assert!(predates_transaction_timeout(Some("00169999")));
        assert!(!predates_transaction_timeout(Some("170000")));
        assert!(!predates_transaction_timeout(Some("180000")));
        assert!(!predates_transaction_timeout(None));
        assert!(!predates_transaction_timeout(Some("")));
        assert!(!predates_transaction_timeout(Some("new")));
        assert!(!predates_transaction_timeout(Some(
            "99999999999999999999999"
        )));
        assert_eq!(TRANSACTION_TIMEOUT_SINCE, 170_000);
    }

    #[test]
    fn require_tool_reports_the_missing_program() {
        let _env = crate::run::lock_env_for_test();
        // SAFETY: serialized with the other environment tests by `_env`.
        unsafe {
            let saved_bin = std::env::var("POWVIEW_PG_BIN").ok();
            let saved_dump = std::env::var("POWVIEW_PG_DUMP").ok();
            let saved_path = std::env::var("PATH").ok();
            std::env::set_var("POWVIEW_PG_BIN", "/nonexistent/powview/bin");
            std::env::set_var("POWVIEW_PG_DUMP", "/nonexistent/powview/pg_dump");
            let dir =
                std::env::temp_dir().join(format!("powview-restore-{}-tools", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("scratch dir");
            std::env::set_var("PATH", dir.to_str().expect("utf8"));
            let error = require_tool(PgTool::Psql).expect_err("missing");
            assert_eq!(error.code(), "pg_tools_missing");
            assert_eq!(
                error.message(),
                "psql is not installed. The pow/view Docker image includes it; when running from source, install the PostgreSQL 18 client, or set POWVIEW_PG_BIN to the folder that holds it."
            );
            let error = require_tool(PgTool::PgRestore).expect_err("missing");
            assert!(error.message().starts_with("pg_restore is not installed."));

            // A file in POWVIEW_PG_BIN wins, next to pg_dump loses.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let psql = dir.join("psql");
                std::fs::write(&psql, "#!/bin/sh\n").expect("fake psql");
                std::fs::set_permissions(&psql, std::fs::Permissions::from_mode(0o755))
                    .expect("chmod");
                std::env::set_var("POWVIEW_PG_BIN", dir.to_str().expect("utf8"));
                assert_eq!(
                    require_tool(PgTool::Psql).expect("found"),
                    psql.to_str().expect("utf8")
                );
            }
            let _ = std::fs::remove_dir_all(&dir);
            match saved_bin {
                Some(value) => std::env::set_var("POWVIEW_PG_BIN", value),
                None => std::env::remove_var("POWVIEW_PG_BIN"),
            }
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

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("powview-restore-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    #[tokio::test]
    async fn receive_upload_streams_plain_files() {
        let dir = scratch("plain");
        let file = dir.join("dump.sql");
        let mut body: &[u8] = b"CREATE TABLE t (id integer);\n-- done\n";
        let bytes = receive_upload(
            &mut body,
            &file,
            RestoreFormat::Sql,
            2048.0,
            false,
            &CancelFlag::new(),
        )
        .await
        .expect("received");
        assert_eq!(bytes, 37);
        assert_eq!(
            std::fs::read_to_string(&file).expect("file"),
            "CREATE TABLE t (id integer);\n-- done\n"
        );

        // A short file sniffs as SQL too.
        let file = dir.join("short.sql");
        let mut body: &[u8] = b"AB";
        receive_upload(
            &mut body,
            &file,
            RestoreFormat::Sql,
            2048.0,
            false,
            &CancelFlag::new(),
        )
        .await
        .expect("received");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn receive_upload_refuses_empty_mismatch_and_large() {
        let dir = scratch("refuse");
        let cancel = CancelFlag::new();
        let file = dir.join("empty.sql");
        let mut body: &[u8] = b"";
        let error = receive_upload(&mut body, &file, RestoreFormat::Sql, 2048.0, false, &cancel)
            .await
            .expect_err("empty");
        assert_eq!(error.message(), "The file is empty.");
        assert_eq!(error.code(), "invalid_request");

        let file = dir.join("custom.sql");
        let mut body: &[u8] = b"PGDMP binary bytes here";
        let error = receive_upload(&mut body, &file, RestoreFormat::Sql, 2048.0, false, &cancel)
            .await
            .expect_err("mismatch");
        assert_eq!(
            error.message(),
            "The file looks like pg_dump custom, not SQL."
        );

        // The limit counts arriving bytes: 0.000001 MB is about one byte.
        let file = dir.join("big.sql");
        let mut body: &[u8] = b"0123456789";
        let error = receive_upload(
            &mut body,
            &file,
            RestoreFormat::Sql,
            0.000_001,
            false,
            &cancel,
        )
        .await
        .expect_err("too large");
        assert_eq!(error.code(), "too_large");
        assert_eq!(
            error.message(),
            "The file is larger than 0.000001 MB. Set POWVIEW_MAX_RESTORE_MB to allow more."
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn receive_upload_decompresses_gzip_and_filters_timeouts() {
        let dir = scratch("gzip");
        // Built with gzip Flora's way: compress known SQL once, here.
        let sql = "SET transaction_timeout = 0;\nCREATE TABLE t (id integer);\n";
        let gz = gzip_bytes(sql.as_bytes());
        assert_eq!(&gz[..2], &[0x1f, 0x8b]);
        // Sanity: node gunzip would agree; the magic is what the sniffer sees.
        let file = dir.join("dump.sql");
        let mut body: &[u8] = &gz;
        let bytes = receive_upload(
            &mut body,
            &file,
            RestoreFormat::SqlGz,
            2048.0,
            true,
            &CancelFlag::new(),
        )
        .await
        .expect("received");
        assert_eq!(bytes, gz.len() as u64);
        assert_eq!(
            std::fs::read_to_string(&file).expect("file"),
            "\nCREATE TABLE t (id integer);\n"
        );

        // Truncated archives are damaged, not SQL.
        let file = dir.join("cut.sql");
        let mut body: &[u8] = &gz[..gz.len() / 2];
        let error = receive_upload(
            &mut body,
            &file,
            RestoreFormat::SqlGz,
            2048.0,
            false,
            &CancelFlag::new(),
        )
        .await
        .expect_err("damaged");
        assert_eq!(
            error.message(),
            "The compressed file is damaged or incomplete."
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn receive_upload_decompresses_every_gzip_member() {
        // `gzip file1 file2 >> dump.sql.gz` concatenates members; the
        // reference's `createGunzip()` decodes them all, and so must we.
        let dir = scratch("multi-gzip");
        let first = gzip_bytes(b"SELECT 1;\n");
        let second = gzip_bytes(b"SELECT 2;\n");
        let mut archive = first.clone();
        archive.extend_from_slice(&second);
        assert_eq!(&archive[..2], &[0x1f, 0x8b]);
        assert_eq!(&archive[first.len()..first.len() + 2], &[0x1f, 0x8b]);
        let file = dir.join("dump.sql");
        let mut body: &[u8] = &archive;
        let bytes = receive_upload(
            &mut body,
            &file,
            RestoreFormat::SqlGz,
            2048.0,
            false,
            &CancelFlag::new(),
        )
        .await
        .expect("received");
        assert_eq!(bytes, archive.len() as u64, "every member's bytes counted");
        assert_eq!(
            std::fs::read_to_string(&file).expect("file"),
            "SELECT 1;\nSELECT 2;\n",
            "no member's SQL is dropped"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Minimal gzip encoder for the tests (stored blocks, crc32 + size).
    fn gzip_bytes(raw: &[u8]) -> Vec<u8> {
        let mut out = vec![0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03];
        // Final stored DEFLATE block, split into 65535-byte pieces.
        let pieces: Vec<&[u8]> = raw.chunks(65535).collect();
        for (index, piece) in pieces.iter().enumerate() {
            let last = index + 1 == pieces.len();
            out.push(if last { 0x01 } else { 0x00 });
            let len = piece.len() as u16;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(!len).to_le_bytes());
            out.extend_from_slice(piece);
        }
        if raw.is_empty() {
            out.extend_from_slice(&[0x01, 0x00, 0x00, 0xff, 0xff]);
        }
        out.extend_from_slice(&crc32(raw).to_le_bytes());
        out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        out
    }

    fn crc32(raw: &[u8]) -> u32 {
        let mut crc = 0xffff_ffff_u32;
        for byte in raw {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    #[tokio::test]
    async fn run_restore_single_counts_errors_and_tidies_nothing_itself() {
        // A fake psql: errors on stderr, exit code preserved, nothing redacted.
        let mut plan = {
            let _env = crate::run::lock_env_for_test();
            build_restore_plan(
                "/bin/sh",
                &target(),
                &params(RestoreFormat::Sql, true, false),
                FILE,
            )
        };
        plan.env.clear();
        plan.args = vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            format!(
                "echo 'ERROR: first' 1>&2; echo 'psql:{FILE}:4: ERROR: second' 1>&2; printf 'leak: %s\\n' \"$0\" 1>&2; exit 3"
            ),
            SECRET.to_owned(),
        ];
        let mut hooks = RestoreHooks::default();
        let outcome = run_restore(&RestoreRunPlan::Single(plan), &mut hooks)
            .await
            .expect("ran");
        assert_eq!(outcome.exit_code, 3);
        assert_eq!(outcome.errors, 2);
        assert!(!outcome.cancelled);
        // No redaction, no tidying: the caller owns both.
        assert!(outcome.log.contains(FILE), "{}", outcome.log);
        assert!(outcome.log.contains(SECRET), "{}", outcome.log);
        let tidied = tidy_log(&outcome.log, FILE);
        assert!(tidied.contains("line 4: ERROR: second"), "{tidied}");
    }

    #[tokio::test]
    async fn run_restore_script_reports_psql_exit_code() {
        // A fake pg_restore writing a script, and a fake psql failing on it.
        // The script starts in the header, so the timeout line is filtered.
        let script = "--\nSET transaction_timeout = 0;\nSELECT 1;\n";
        let (mut dump, mut psql) = {
            let _env = crate::run::lock_env_for_test();
            (
                build_restore_plan(
                    "/bin/sh",
                    &target(),
                    &params(RestoreFormat::Custom, true, false),
                    FILE,
                ),
                build_restore_plan(
                    "/bin/sh",
                    &target(),
                    &params(RestoreFormat::Sql, true, false),
                    FILE,
                ),
            )
        };
        dump.env.clear();
        dump.args = vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            format!("printf {script:?}"),
        ];
        psql.env.clear();
        // Fail unless the timeout line was filtered out of stdin.
        psql.args = vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            "grep -q transaction_timeout && exit 7; echo 'psql:<stdin>:9: ERROR: bad row' 1>&2; exit 5".to_owned(),
        ];
        let plan = RestoreRunPlan::Script(ScriptRestorePlan { dump, psql });
        let mut hooks = RestoreHooks::default();
        let outcome = run_restore(&plan, &mut hooks).await.expect("ran");
        assert_eq!(outcome.exit_code, 5);
        assert_eq!(outcome.errors, 1);
        assert!(tidy_log(&outcome.log, FILE).contains("line 9: ERROR: bad row"));
    }

    #[tokio::test]
    async fn run_restore_spawn_failure_names_the_tool() {
        let mut plan = {
            let _env = crate::run::lock_env_for_test();
            build_restore_plan(
                "/nonexistent/psql",
                &target(),
                &params(RestoreFormat::Sql, true, false),
                FILE,
            )
        };
        plan.args[0] = "/nonexistent/psql".to_owned();
        let mut hooks = RestoreHooks::default();
        let error = run_restore(&RestoreRunPlan::Single(plan), &mut hooks)
            .await
            .expect_err("failed");
        assert_eq!(error.code(), "restore_failed");
        assert!(
            error
                .message()
                .starts_with("/nonexistent/psql could not start: ")
        );
    }

    #[tokio::test]
    async fn run_restore_cancel_stops_everything() {
        let mut plan = {
            let _env = crate::run::lock_env_for_test();
            build_restore_plan(
                "/bin/sh",
                &target(),
                &params(RestoreFormat::Sql, true, false),
                FILE,
            )
        };
        plan.env.clear();
        plan.args = vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            "exec sleep 30".to_owned(),
        ];
        let mut hooks = RestoreHooks::default();
        let cancel = hooks.cancel.clone();
        let task = tokio::spawn(async move {
            let outcome = run_restore(&RestoreRunPlan::Single(plan), &mut hooks)
                .await
                .expect("outcome");
            (outcome, hooks)
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        cancel.cancel();
        let (outcome, _hooks) = task.await.expect("joined");
        assert!(outcome.cancelled);
    }
}
