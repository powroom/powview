//! Restore: a backup file is run into a database with `psql` or `pg_restore`.
//!
//! The file is an upload that [`receive_upload`](crate::transfer::upload::receive_upload) stored,
//! so its first bytes match the chosen format. Arguments are always an array, and the password only
//! travels in `PGPASSWORD`.
//!
//! The API is job-agnostic: explicit parameters; the tally and the cancellation token are passed in.

use std::borrow::Cow;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::LazyLock;

use regex::Regex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStdin, ChildStdout};
use tokio_util::sync::CancellationToken;

use crate::config::PgToolPaths;
use crate::postgres::{PgError, Pool};
use crate::transfer::dump::locate_pg_dump_in;
use crate::transfer::format::BackupFormat;
use crate::transfer::log_tail::{SharedTally, lock_tally};
use crate::transfer::pg_target::{ClientEnv, Target};
use crate::transfer::run::{
    Exit, LocateError, Tool, command_for, configured, find_in, search_path,
};

// ---------------------------------------------------------------------------
// Formats
// ---------------------------------------------------------------------------

/// The name of each format as the UI and the messages show it.
pub(crate) fn restore_format_label(format: BackupFormat) -> &'static str {
    match format {
        BackupFormat::Sql => "SQL",
        BackupFormat::SqlGz => "Compressed SQL",
        BackupFormat::Custom => "pg_dump custom",
    }
}

/// The first bytes needed to tell the formats apart.
pub const RESTORE_SNIFF_BYTES: usize = 5;

const PGDMP: [u8; 5] = [0x50, 0x47, 0x44, 0x4d, 0x50];
const GZIP: [u8; 2] = [0x1f, 0x8b];

/// The format the first bytes of a file belong to. Anything without a known
/// magic number is plain SQL.
pub fn detect_restore_format(head: &[u8]) -> BackupFormat {
    if head.starts_with(&PGDMP) {
        return BackupFormat::Custom;
    }
    if head.starts_with(&GZIP) {
        return BackupFormat::SqlGz;
    }
    BackupFormat::Sql
}

/// `None` when the file's first bytes match the expected format, else the
/// message the server sends.
pub fn restore_format_mismatch(head: &[u8], expected: BackupFormat) -> Option<String> {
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
    pub format: BackupFormat,
    /// One transaction; an error stops the run and undoes it.
    pub atomic: bool,
    /// `pg_restore --clean --if-exists` (custom only).
    pub clean: bool,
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
pub fn tool_for(format: BackupFormat) -> PgTool {
    if format == BackupFormat::Custom {
        PgTool::PgRestore
    } else {
        PgTool::Psql
    }
}

/// Finds a PostgreSQL client program: in `POWVIEW_PG_BIN` when set, else next
/// to the located `pg_dump`, else on `PATH`.
///
/// # Errors
/// [`LocateError`] when the program is missing, or a path that was set does not work. A
/// `pg_dump` path that was set but does not work is an error here too, because the search
/// would otherwise go on to a different installation.
pub fn require_tool(name: PgTool, paths: &PgToolPaths) -> Result<PathBuf, LocateError> {
    require_tool_in(search_path().as_deref(), name, paths)
}

/// [`require_tool`] with the folders of `search` in place of `PATH`.
fn require_tool_in(
    search: Option<&OsStr>,
    name: PgTool,
    paths: &PgToolPaths,
) -> Result<PathBuf, LocateError> {
    if let Some(dir) = paths.pg_bin.as_deref() {
        return configured("POWVIEW_PG_BIN", &dir.join(name.as_str()));
    }
    match locate_pg_dump_in(search, paths) {
        Ok(pg_dump) => {
            // The program beside pg_dump, with the platform's executable extension. Nothing
            // there means the search goes on to PATH.
            let beside = pg_dump
                .parent()
                .map(|parent| which::which(parent.join(name.as_str())));
            if let Some(Ok(sibling)) = beside {
                return Ok(sibling);
            }
        }
        Err(error @ LocateError::NotExecutable { .. }) => return Err(error),
        Err(LocateError::NotInstalled { .. }) => {}
    }
    find_in(
        search,
        name.as_str(),
        "set POWVIEW_PG_BIN to the folder that holds it",
    )
}

// ---------------------------------------------------------------------------
// Command line
// ---------------------------------------------------------------------------

/// One restore program, its arguments and environment.
#[derive(Debug, Clone)]
pub struct RestorePlan {
    /// Which program this is.
    pub tool: PgTool,
    /// The program's path.
    pub program: PathBuf,
    /// The arguments, without the program.
    pub args: Vec<String>,
    /// The child's environment, with the password only in `PGPASSWORD`.
    pub env: ClientEnv,
}

/// The program and arguments for one restore. Pure: no process is started.
/// `file` is the plain SQL (already decompressed) or the custom dump on disk.
/// `target` says where the program connects.
pub fn build_restore_plan(
    program: &Path,
    target: &Target,
    params: &RestoreParams,
    file: &Path,
) -> RestorePlan {
    let file = file.display().to_string();
    let args = if params.format == BackupFormat::Custom {
        let mut args = connection_args(target);
        args.extend(pg_restore_flags(params.clean));
        if params.atomic {
            args.push("--single-transaction".to_owned());
            args.push("--exit-on-error".to_owned());
        }
        args.push(file);
        args
    } else {
        let mut args = psql_args(target, params.atomic);
        args.push(format!("--file={file}"));
        args
    };
    RestorePlan {
        tool: tool_for(params.format),
        program: program.to_owned(),
        args,
        env: target.client_env(),
    }
}

/// The connection arguments that every restore program gets: the target and no password prompt.
/// The password is not among them; it only travels in `PGPASSWORD`.
fn connection_args(target: &Target) -> Vec<String> {
    vec![
        format!("--dbname={}", target.conninfo()),
        "--no-password".to_owned(),
    ]
}

/// The arguments of `psql` for a restore, without the file. With `atomic`, an error stops the run
/// and undoes everything, in one transaction.
fn psql_args(target: &Target, atomic: bool) -> Vec<String> {
    let mut args = connection_args(target);
    args.push("--no-psqlrc".to_owned());
    args.push("--quiet".to_owned());
    args.push(format!("--set=ON_ERROR_STOP={}", u8::from(atomic)));
    if atomic {
        args.push("--single-transaction".to_owned());
    }
    args
}

/// The flags of `pg_restore` that keep the owners and privileges of the dump out, and that drop
/// the objects first when `clean` is set.
fn pg_restore_flags(clean: bool) -> Vec<String> {
    let mut flags = vec!["--no-owner".to_owned(), "--no-privileges".to_owned()];
    if clean {
        flags.push("--clean".to_owned());
        flags.push("--if-exists".to_owned());
    }
    flags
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
    restore_program: &Path,
    psql_program: &Path,
    target: &Target,
    params: &RestoreParams,
    file: &Path,
) -> ScriptRestorePlan {
    // --file=- writes the script to stdout; pg_restore 18 needs --file or --dbname.
    let mut dump_args = vec!["--file=-".to_owned()];
    dump_args.extend(pg_restore_flags(params.clean));
    dump_args.push(file.display().to_string());

    // psql reads the script from stdin, so no file argument is added to its arguments.
    let mut psql = psql_args(target, params.atomic);
    psql.push("--file=-".to_owned());

    let env = target.client_env();
    ScriptRestorePlan {
        dump: RestorePlan {
            tool: PgTool::PgRestore,
            program: restore_program.to_owned(),
            args: dump_args,
            env: env.clone(),
        },
        psql: RestorePlan {
            tool: PgTool::Psql,
            program: psql_program.to_owned(),
            args: psql,
            env,
        },
    }
}

// ---------------------------------------------------------------------------
// Dump header for servers older than PostgreSQL 17
// ---------------------------------------------------------------------------

/// PostgreSQL 17 is the first release that knows the `transaction_timeout`
/// setting (17.0 is 170000).
pub(crate) const TRANSACTION_TIMEOUT_SINCE: u32 = 170_000;

/// A header line longer than this is not a header line; keeps memory small
/// for odd files.
const MAX_HEADER_LINE: usize = 64 * 1024;

/// One filtered header line: the line and whether the header continues.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeaderLine {
    /// The line, or the emptied line for the `transaction_timeout` setting.
    pub line: String,
    /// Whether the header continues after this line.
    pub in_header: bool,
}

/// Filters one line of a dump. In the header, a `transaction_timeout` line
/// becomes an empty line (the newline stays, so `psql`'s line numbers still
/// match the user's file). The first line that is not header ends the header
/// for good. Pure: returns the line and the new state.
pub(crate) fn filter_header_line(line: &str, in_header: bool) -> HeaderLine {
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
    if TRANSACTION_TIMEOUT_LINE.is_match(body) {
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
        in_header: HEADER_LINE.is_match(body),
    }
}

/// The `transaction_timeout` setting line of a dump, without its trailing carriage return. The value
/// has no semicolon in it, and the line ends with one.
static TRANSACTION_TIMEOUT_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^SET transaction_timeout = [^;]*;$")
        .expect("the pattern is a literal, and the tests compile it")
});

/// A dump header line, without its trailing carriage return. It is an empty line, a comment (`--`),
/// the `\restrict <key>` line that `pg_dump` 17.6, 18 and newer write before the `SET` lines, a
/// `SET ... ;` line, or a `SELECT pg_catalog.set_config(...);` line. The rest of the line may not
/// hold a carriage return, so a line with one inside is not header.
static HEADER_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:|--[^\r]*|\\restrict \S+|SET [^\r]*;|SELECT pg_catalog\.set_config\([^\r]*\);)$",
    )
    .expect("the pattern is a literal, and the tests compile it")
});

/// A stream filter that drops the `transaction_timeout` line from the header
/// of a dump (see [`filter_header_line`]). It works on bytes and decodes a
/// line only once it is complete, so a chunk can end anywhere. After the
/// header, every chunk passes through unchanged and unbuffered.
#[derive(Debug)]
pub(crate) struct TimeoutFilter {
    in_header: bool,
    /// The start of a header line whose end is in a later chunk.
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

    /// Pushes one chunk through the filter and returns the pieces to write, in
    /// order. A piece is borrowed from `chunk` unless the filter has to change
    /// it or it was split across chunks, so only the removed line is copied.
    pub fn push<'a>(&mut self, chunk: &'a [u8]) -> Vec<Cow<'a, [u8]>> {
        let mut pieces = Vec::new();
        let mut rest = chunk;
        while self.in_header {
            let Some(newline) = rest.iter().position(|byte| *byte == b'\n') else {
                if self.pending.len() + rest.len() <= MAX_HEADER_LINE {
                    // The line goes on in a later chunk, so it is held until its end comes.
                    self.pending.extend_from_slice(rest);
                    return pieces;
                }
                // Too long to be a header line: what is held goes out with the rest.
                self.in_header = false;
                let held = std::mem::take(&mut self.pending);
                if !held.is_empty() {
                    pieces.push(Cow::Owned(held));
                }
                break;
            };
            let (line, after) = rest.split_at(newline + 1);
            self.header_line(line, &mut pieces);
            rest = after;
        }
        if !rest.is_empty() {
            pieces.push(Cow::Borrowed(rest));
        }
        pieces
    }

    /// Decides one complete header line, which ends with its newline, and adds
    /// the piece to write.
    fn header_line<'a>(&mut self, line: &'a [u8], pieces: &mut Vec<Cow<'a, [u8]>>) {
        let held = std::mem::take(&mut self.pending);
        let whole: Cow<'a, [u8]> = if held.is_empty() {
            Cow::Borrowed(line)
        } else {
            Cow::Owned([held.as_slice(), line].concat())
        };
        let text = String::from_utf8_lossy(&whole[..whole.len() - 1]);
        let filtered = filter_header_line(&text, true);
        self.in_header = filtered.in_header;
        if filtered.line == text {
            pieces.push(whole);
        } else {
            pieces.push(Cow::Owned(format!("{}\n", filtered.line).into_bytes()));
        }
    }

    /// Ends the stream. A file ending in the middle of a header line still
    /// filters that line; no newline is added.
    pub fn finish(self) -> Vec<u8> {
        let held = self.pending;
        if held.is_empty() {
            return held;
        }
        let text = String::from_utf8_lossy(&held);
        let filtered = filter_header_line(&text, true);
        if filtered.line == text {
            held
        } else {
            filtered.line.into_bytes()
        }
    }
}

/// Whether a server with this `server_version_num` predates `transaction_timeout`, which
/// PostgreSQL 17 added.
fn is_before_transaction_timeout(server_version: u32) -> bool {
    server_version < TRANSACTION_TIMEOUT_SINCE
}

/// Whether the server behind `pool` predates `transaction_timeout`, so that its dumps need the
/// setting removed.
///
/// # Errors
/// [`PgError`] when no connection can be taken from the pool.
pub async fn predates_transaction_timeout(pool: &Pool) -> Result<bool, PgError> {
    Ok(is_before_transaction_timeout(
        pool.get().await?.server_version(),
    ))
}

// ---------------------------------------------------------------------------
// Run
// ---------------------------------------------------------------------------

/// Running a restore failed. A cancelled restore is not an error: it comes back as a
/// [`RestoreOutcome`] whose exit is [`Exit::Stopped`].
#[derive(Debug)]
pub enum RestoreError {
    /// A program could not start, or its status could not be read. The message names the
    /// program and has secrets hidden.
    Run {
        /// The user-facing message.
        message: String,
    },
}

impl RestoreError {
    /// The user-facing message.
    pub fn message(&self) -> &str {
        match self {
            Self::Run { message } => message,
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

/// What a finished restore reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreOutcome {
    /// How the program that decides the result ended: `psql` for a script run unless
    /// `pg_restore` failed. [`Exit::Stopped`] when pow/view stopped it.
    pub exit: Exit,
    /// The program that `exit` belongs to.
    pub program: PgTool,
    /// Error lines in the tool's stderr.
    pub errors: u64,
    /// The last lines of the tool's stderr.
    pub log: String,
    /// The first error line of the tool's stderr.
    pub first_error: Option<String>,
    /// Why the script stopped early: it could not be read or sent on. `None` when the
    /// script went through.
    pub pipe_error: Option<String>,
}

/// Runs a restore. The job store decides what the result means; nothing is
/// written to HTTP here. The caller tidies the log with [`tidy_log`].
///
/// Cancelling `cancel` stops every program, so an atomic restore rolls back.
///
/// # Errors
/// [`RestoreError::Run`] when a program cannot start or its status cannot be read.
pub async fn run_restore(
    plan: &RestoreRunPlan,
    tally: &SharedTally,
    cancel: &CancellationToken,
) -> Result<RestoreOutcome, RestoreError> {
    match plan {
        RestoreRunPlan::Single(plan) => run_tool(plan, tally, cancel).await,
        RestoreRunPlan::Script(plan) => run_script(plan, tally, cancel).await,
    }
}

/// Starts one program with its arguments, environment and pipes.
fn start_tool(
    plan: &RestorePlan,
    stdin: Stdio,
    stdout: Stdio,
    tally: &SharedTally,
) -> Result<Tool, RestoreError> {
    Tool::start(
        &mut command_for(&plan.program, &plan.args, &plan.env),
        stdin,
        stdout,
        tally,
    )
    .map_err(|error| RestoreError::Run {
        message: format!("{} could not start: {error}", plan.program.display()),
    })
}

/// Waits for a program to end, with the error text of a failed wait.
async fn finish_tool(
    tool: Tool,
    plan: &RestorePlan,
    cancel: &CancellationToken,
) -> Result<Exit, RestoreError> {
    tool.finish(cancel)
        .await
        .map_err(|error| RestoreError::Run {
            message: format!("{} could not be run: {error}", plan.program.display()),
        })
}

/// The outcome of a finished run, read from the tally.
fn outcome_of(
    tally: &SharedTally,
    exit: Exit,
    program: PgTool,
    pipe_error: Option<String>,
) -> RestoreOutcome {
    let tally = lock_tally(tally);
    RestoreOutcome {
        exit,
        program,
        errors: tally.errors,
        log: tally.log(),
        first_error: tally.first_error.clone(),
        pipe_error,
    }
}

/// Runs one tool.
async fn run_tool(
    plan: &RestorePlan,
    tally: &SharedTally,
    cancel: &CancellationToken,
) -> Result<RestoreOutcome, RestoreError> {
    // Stdout is ignored: psql prints the result rows of the dump's SELECT
    // statements there.
    let tool = start_tool(plan, Stdio::null(), Stdio::null(), tally)?;
    let exit = finish_tool(tool, plan, cancel).await?;
    Ok(outcome_of(tally, exit, plan.tool, None))
}

/// Runs a custom file on a server older than 17: `pg_restore` writes the
/// script, the header filter drops the `transaction_timeout` line, and `psql`
/// runs what comes out.
///
/// `psql` commits at its end of input, so it gets that end only after `pg_restore` has ended
/// with status 0. Any other end stops `psql` while its input is still open, so the transaction of
/// an atomic restore rolls back.
async fn run_script(
    plan: &ScriptRestorePlan,
    tally: &SharedTally,
    cancel: &CancellationToken,
) -> Result<RestoreOutcome, RestoreError> {
    let mut dump = start_tool(&plan.dump, Stdio::null(), Stdio::piped(), tally)?;
    let mut psql = match start_tool(&plan.psql, Stdio::piped(), Stdio::null(), tally) {
        Ok(psql) => psql,
        Err(error) => {
            dump.stop();
            if let Err(finish) = finish_tool(dump, &plan.dump, cancel).await {
                tracing::warn!(%finish, "could not end pg_restore after psql did not start");
            }
            return Err(error);
        }
    };
    // Both programs were started with their pipes set above, and these are taken only here.
    let mut script = dump
        .take_stdout()
        .expect("pg_restore's stdout was set to a pipe when it started");
    let mut stdin = psql
        .take_stdin()
        .expect("psql's stdin was set to a pipe when it started");

    let copied = copy_script(&mut script, &mut stdin, cancel).await;
    let (dump_exit, psql_exit, pipe_error) = match copied {
        Ok(ScriptEnd::Eof) => {
            // The script is complete: pg_restore has closed its output. psql may commit only
            // when pg_restore ended with status 0.
            let dump_exit = finish_tool(dump, &plan.dump, cancel).await?;
            if dump_exit.succeeded() {
                drop(stdin);
            } else {
                psql.stop();
            }
            let psql_exit = finish_tool(psql, &plan.psql, cancel).await?;
            (dump_exit, psql_exit, None)
        }
        Ok(ScriptEnd::Closed) => {
            // psql has ended or is ending on its own, and its status says why. Nobody reads the
            // script any more, so pg_restore is stopped and psql is not.
            dump.stop();
            let psql_exit = finish_tool(psql, &plan.psql, cancel).await?;
            let dump_exit = finish_tool(dump, &plan.dump, cancel).await?;
            (dump_exit, psql_exit, None)
        }
        Ok(ScriptEnd::Halted) => {
            let (dump_exit, psql_exit) = stop_both(dump, psql, plan, cancel).await?;
            (dump_exit, psql_exit, None)
        }
        Err(message) => {
            let (dump_exit, psql_exit) = stop_both(dump, psql, plan, cancel).await?;
            (dump_exit, psql_exit, Some(message))
        }
    };
    let (program, exit) = script_exit(psql_exit, dump_exit);
    Ok(outcome_of(tally, exit, program, pipe_error))
}

/// Stops both programs without ending the run, and waits for them. `psql` is stopped while its
/// input is open, so an atomic restore rolls back.
async fn stop_both(
    mut dump: Tool,
    mut psql: Tool,
    plan: &ScriptRestorePlan,
    cancel: &CancellationToken,
) -> Result<(Exit, Exit), RestoreError> {
    dump.stop();
    psql.stop();
    let dump_exit = finish_tool(dump, &plan.dump, cancel).await?;
    let psql_exit = finish_tool(psql, &plan.psql, cancel).await?;
    Ok((dump_exit, psql_exit))
}

/// The program that decides a script run, and how it ended. A `psql` that failed on its own
/// decides. Otherwise a `pg_restore` that did not succeed decides, since `psql` was stopped
/// because of it. Otherwise `psql` decides, which is success or a stop.
fn script_exit(psql: Exit, dump: Exit) -> (PgTool, Exit) {
    match (psql, dump) {
        (Exit::Ended(status), _) if !status.success() => (PgTool::Psql, psql),
        (_, _) if !dump.succeeded() => (PgTool::PgRestore, dump),
        _ => (PgTool::Psql, psql),
    }
}

/// How the copy from `pg_restore` to `psql` ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScriptEnd {
    /// The script was copied to its end.
    Eof,
    /// `psql` closed its input: it ended, or it stopped reading.
    Closed,
    /// The run was cancelled.
    Halted,
}

/// Copies `pg_restore`'s script through the header filter into `psql`'s stdin. Returns when the
/// script ends, when `psql` stops reading, when `cancel` is cancelled, or with the reason of a read
/// or write error. `stdin` stays open: the caller decides when `psql` gets its end of input.
async fn copy_script(
    script: &mut ChildStdout,
    stdin: &mut ChildStdin,
    cancel: &CancellationToken,
) -> Result<ScriptEnd, String> {
    let mut filter = TimeoutFilter::new();
    let mut chunk = vec![0_u8; 64 * 1024];
    loop {
        let read = tokio::select! {
            biased;
            () = cancel.cancelled() => return Ok(ScriptEnd::Halted),
            read = script.read(&mut chunk) => read,
        };
        let read =
            read.map_err(|error| format!("Could not read the script from pg_restore: {error}"))?;
        if read == 0 {
            break;
        }
        for piece in filter.push(&chunk[..read]) {
            if let Some(end) = send(stdin, &piece, cancel).await? {
                return Ok(end);
            }
        }
    }
    let tail = filter.finish();
    Ok(send(stdin, &tail, cancel).await?.unwrap_or(ScriptEnd::Eof))
}

/// Writes one piece of the script to `psql`. `None` when all of it was written.
async fn send(
    stdin: &mut ChildStdin,
    bytes: &[u8],
    cancel: &CancellationToken,
) -> Result<Option<ScriptEnd>, String> {
    if bytes.is_empty() {
        return Ok(None);
    }
    tokio::select! {
        biased;
        () = cancel.cancelled() => Ok(Some(ScriptEnd::Halted)),
        written = stdin.write_all(bytes) => match written {
            Ok(()) => Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {
                Ok(Some(ScriptEnd::Closed))
            }
            Err(error) => Err(format!("Could not send the script to psql: {error}")),
        },
    }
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
    use std::sync::Arc;

    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::connections::types::SslMode;
    use crate::postgres::{ConnectOptions, NoPassage};
    use crate::transfer::log_tail::new_shared_tally;
    use crate::transfer::pg_target::env_value;
    use crate::transfer::run::Exit;
    #[cfg(unix)]
    use crate::transfer::test_program::write_script;

    fn params(format: BackupFormat, atomic: bool, clean: bool) -> RestoreParams {
        RestoreParams {
            connection: "c1".to_owned(),
            database: "shop".to_owned(),
            format,
            atomic,
            clean,
        }
    }

    const PSQL: &str = "/usr/lib/postgresql/19/bin/psql";
    const PG_RESTORE: &str = "/usr/lib/postgresql/19/bin/pg_restore";
    const FILE: &str = "/tmp/powview-restore-x/dump.sql";
    const SECRET: &str = "p@ss w'o\"rd\\1";

    fn options() -> ConnectOptions {
        ConnectOptions {
            host: "127.0.0.1".to_owned(),
            port: 55432,
            tunnel: None,
            user: "demo".to_owned(),
            password: Some(SECRET.to_owned()),
            database: "shop".to_owned(),
            ssl: SslMode::Disable,
            read_only: false,
        }
    }

    fn target() -> Target {
        Target::open(options()).expect("a target")
    }

    #[test]
    fn sql_plan_runs_one_transaction_and_stops_on_error() {
        let plan = build_restore_plan(
            Path::new(PSQL),
            &target(),
            &params(BackupFormat::Sql, true, false),
            Path::new(FILE),
        );
        assert_eq!(plan.program, Path::new(PSQL));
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
            Path::new(PSQL),
            &target(),
            &params(BackupFormat::SqlGz, false, false),
            Path::new(FILE),
        );
        assert!(plan.args.contains(&"--set=ON_ERROR_STOP=0".to_owned()));
        assert!(!plan.args.contains(&"--single-transaction".to_owned()));
        assert!(!plan.args.join(" ").contains("sh -c"));
    }

    #[test]
    fn custom_plan_flags() {
        let plan = build_restore_plan(
            Path::new(PG_RESTORE),
            &target(),
            &params(BackupFormat::Custom, true, false),
            Path::new(FILE),
        );
        assert_eq!(plan.program, Path::new(PG_RESTORE));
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
            Path::new(PG_RESTORE),
            &target(),
            &params(BackupFormat::Custom, false, false),
            Path::new(FILE),
        );
        assert!(!plan.args.contains(&"--single-transaction".to_owned()));
        assert!(!plan.args.contains(&"--exit-on-error".to_owned()));

        let plan = build_restore_plan(
            Path::new(PG_RESTORE),
            &target(),
            &params(BackupFormat::Custom, true, true),
            Path::new(FILE),
        );
        assert!(plan.args.contains(&"--clean".to_owned()));
        assert!(plan.args.contains(&"--if-exists".to_owned()));
        assert_eq!(plan.args.last().map(String::as_str), Some(FILE));
    }

    #[test]
    fn script_plan_splits_dump_and_psql() {
        let plan = build_script_restore_plan(
            Path::new(PG_RESTORE),
            Path::new(PSQL),
            &target(),
            &params(BackupFormat::Custom, true, false),
            Path::new(FILE),
        );
        assert_eq!(
            plan.dump.args,
            vec![
                "--file=-".to_owned(),
                "--no-owner".to_owned(),
                "--no-privileges".to_owned(),
                FILE.to_owned()
            ]
        );
        assert!(!plan.dump.args.iter().any(|arg| arg.starts_with("--dbname")));
        assert!(!plan.dump.args.contains(&"--single-transaction".to_owned()));
        assert_eq!(plan.psql.program, Path::new(PSQL));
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
            Path::new(PG_RESTORE),
            Path::new(PSQL),
            &target(),
            &params(BackupFormat::Custom, false, false),
            Path::new(FILE),
        );
        assert!(plan.psql.args.contains(&"--set=ON_ERROR_STOP=0".to_owned()));
        assert!(!plan.psql.args.contains(&"--single-transaction".to_owned()));

        let plan = build_script_restore_plan(
            Path::new(PG_RESTORE),
            Path::new(PSQL),
            &target(),
            &params(BackupFormat::Custom, true, true),
            Path::new(FILE),
        );
        assert_eq!(
            plan.dump.args,
            vec![
                "--file=-".to_owned(),
                "--no-owner".to_owned(),
                "--no-privileges".to_owned(),
                "--clean".to_owned(),
                "--if-exists".to_owned(),
                FILE.to_owned()
            ]
        );
        assert!(!plan.psql.args.contains(&"--clean".to_owned()));
        assert_eq!(env_value(&plan.dump.env, "PGPASSWORD"), Some(SECRET));
        assert_eq!(env_value(&plan.psql.env, "PGPASSWORD"), Some(SECRET));
        assert!(!plan.dump.args.join("\n").contains(SECRET));
        assert!(!plan.psql.args.join("\n").contains(SECRET));
    }

    #[tokio::test]
    async fn restore_connection_and_password() {
        let plan = build_restore_plan(
            Path::new(PSQL),
            &target(),
            &params(BackupFormat::Sql, true, false),
            Path::new(FILE),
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
        assert_eq!(env_value(&plan.env, "PGPASSWORD"), Some(SECRET));
        assert!(!plan.args.join("\n").contains(SECRET));
        assert_eq!(env_value(&plan.env, "PGCONNECT_TIMEOUT"), Some("10"));
        assert_eq!(env_value(&plan.env, "PGAPPNAME"), Some("powview"));

        let tunnelled = ConnectOptions {
            host: "db.internal".to_owned(),
            port: 5432,
            tunnel: Some(Arc::new(NoPassage)),
            ..options()
        };
        let target = Target::open(tunnelled.clone()).expect("a target");
        let port = target.endpoint().expect("a local port").port();
        let plan = build_restore_plan(
            Path::new(PSQL),
            &target,
            &params(BackupFormat::Sql, true, false),
            Path::new(FILE),
        );
        let dbname = plan
            .args
            .iter()
            .find(|arg| arg.starts_with("--dbname="))
            .expect("dbname");
        assert_eq!(
            dbname,
            &format!(
                "--dbname=host='db.internal' hostaddr='127.0.0.1' port='{port}' user='demo' dbname='shop'"
            )
        );

        let target = Target::open(ConnectOptions {
            password: None,
            ..tunnelled
        })
        .expect("a target");
        let plan = build_restore_plan(
            Path::new(PSQL),
            &target,
            &params(BackupFormat::Sql, true, false),
            Path::new(FILE),
        );
        assert!(env_value(&plan.env, "PGPASSWORD").is_none());
    }

    #[test]
    fn detects_formats_by_magic_bytes() {
        assert_eq!(
            detect_restore_format(b"PGDMP\x00\x01"),
            BackupFormat::Custom
        );
        assert_eq!(
            detect_restore_format(&[0x1f, 0x8b, 0x08, 0x00, 0x00]),
            BackupFormat::SqlGz
        );
        assert_eq!(
            detect_restore_format(b"-- PostgreSQL database dump"),
            BackupFormat::Sql
        );
        assert_eq!(detect_restore_format(b"PGD"), BackupFormat::Sql);
        assert_eq!(detect_restore_format(b""), BackupFormat::Sql);
        assert_eq!(detect_restore_format(b"PGDMX"), BackupFormat::Sql);
        assert_eq!(detect_restore_format(&[0x1f, 0x00]), BackupFormat::Sql);
        // Boundary: exactly the magic, and one byte short of it.
        assert_eq!(detect_restore_format(b"PGDMP"), BackupFormat::Custom);
        assert_eq!(detect_restore_format(b"PGDM"), BackupFormat::Sql);
        assert_eq!(detect_restore_format(&[0x1f, 0x8b]), BackupFormat::SqlGz);
        assert_eq!(detect_restore_format(&[0x1f]), BackupFormat::Sql);
    }

    #[test]
    fn mismatch_names_both_formats() {
        assert_eq!(
            restore_format_mismatch(b"PGDMP\x00", BackupFormat::Sql).as_deref(),
            Some("The file looks like pg_dump custom, not SQL.")
        );
        assert_eq!(
            restore_format_mismatch(&[0x1f, 0x8b, 8, 0, 0], BackupFormat::Sql).as_deref(),
            Some("The file looks like Compressed SQL, not SQL.")
        );
        assert_eq!(
            restore_format_mismatch(b"SELECT 1;", BackupFormat::Custom).as_deref(),
            Some("The file looks like SQL, not pg_dump custom.")
        );
        assert_eq!(
            restore_format_mismatch(b"SELECT 1;", BackupFormat::SqlGz).as_deref(),
            Some("The file looks like SQL, not Compressed SQL.")
        );
        assert_eq!(
            restore_format_mismatch(b"PGDMP\x00", BackupFormat::Custom),
            None
        );
        assert_eq!(
            restore_format_mismatch(&[0x1f, 0x8b, 8, 0, 0], BackupFormat::SqlGz),
            None
        );
        assert_eq!(
            restore_format_mismatch(b"CREATE TABLE t();", BackupFormat::Sql),
            None
        );
        assert_eq!(restore_format_label(BackupFormat::Sql), "SQL");
        assert_eq!(restore_format_label(BackupFormat::SqlGz), "Compressed SQL");
        assert_eq!(restore_format_label(BackupFormat::Custom), "pg_dump custom");
        assert_eq!(RESTORE_SNIFF_BYTES, 5);
    }

    #[test]
    fn tool_per_format() {
        assert_eq!(tool_for(BackupFormat::Custom), PgTool::PgRestore);
        assert_eq!(tool_for(BackupFormat::Sql), PgTool::Psql);
        assert_eq!(tool_for(BackupFormat::SqlGz), PgTool::Psql);
        assert_eq!(PgTool::Psql.as_str(), "psql");
        assert_eq!(PgTool::PgRestore.as_str(), "pg_restore");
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
        // A line with a carriage return inside is not header.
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
            for piece in filter.push(chunk) {
                out.extend_from_slice(&piece);
            }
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
        assert!(is_before_transaction_timeout(140_020));
        assert!(is_before_transaction_timeout(150_010));
        assert!(is_before_transaction_timeout(160_004));
        assert!(is_before_transaction_timeout(169_999));
        assert!(!is_before_transaction_timeout(170_000));
        assert!(!is_before_transaction_timeout(170_002));
        assert!(!is_before_transaction_timeout(180_000));
        assert_eq!(TRANSACTION_TIMEOUT_SINCE, 170_000);
    }

    #[cfg(unix)]
    #[test]
    fn require_tool_reports_the_missing_program() {
        let missing = PgToolPaths::from_values(None, Some("/nonexistent/powview/bin"));
        let error = require_tool(PgTool::Psql, &missing).expect_err("missing");
        assert_eq!(
            error.message(),
            "POWVIEW_PG_BIN points to /nonexistent/powview/bin/psql, which is not an executable file."
        );
        let dir = scratch("tools");
        let search = Some(dir.as_os_str());
        let none = PgToolPaths::default();
        let error = require_tool_in(search, PgTool::PgRestore, &none).expect_err("not installed");
        assert_eq!(
            error.message(),
            "pg_restore is not installed. The pow/view Docker image includes it. Elsewhere, install the PostgreSQL 19 client, or set POWVIEW_PG_BIN to the folder that holds it."
        );

        // The folder of POWVIEW_PG_BIN, and without it the search path.
        let psql = write_script(&dir, "psql", "exit 0");
        let bin = PgToolPaths::from_values(None, dir.to_str());
        assert_eq!(require_tool(PgTool::Psql, &bin).expect("found"), psql);
        assert_eq!(
            require_tool_in(search, PgTool::Psql, &none).expect("found"),
            psql
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("powview-restore-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    /// A plan that runs `/bin/sh` with the given script; `$0` is the secret.
    fn shell_plan(script: &str) -> RestorePlan {
        let mut plan = build_restore_plan(
            Path::new("/bin/sh"),
            &target(),
            &params(BackupFormat::Sql, true, false),
            Path::new(FILE),
        );
        plan.env.clear();
        plan.args = vec!["-c".to_owned(), script.to_owned(), SECRET.to_owned()];
        plan
    }

    #[tokio::test]
    async fn run_restore_single_counts_errors_and_tidies_nothing_itself() {
        // A fake psql: errors on stderr, exit code preserved, nothing redacted.
        let plan = shell_plan(&format!(
            "echo 'ERROR: first' 1>&2; echo 'psql:{FILE}:4: ERROR: second' 1>&2; printf 'leak: %s\\n' \"$0\" 1>&2; exit 3"
        ));
        let outcome = run_restore(
            &RestoreRunPlan::Single(plan),
            &new_shared_tally(),
            &CancellationToken::new(),
        )
        .await
        .expect("ran");
        assert_eq!(outcome.exit.code(), Some(3));
        assert_eq!(outcome.program, PgTool::Psql);
        assert_eq!(outcome.errors, 2);
        assert_eq!(outcome.pipe_error, None);
        // No redaction, no tidying: the caller owns both.
        assert!(outcome.log.contains(FILE), "{}", outcome.log);
        assert!(outcome.log.contains(SECRET), "{}", outcome.log);
        let tidied = tidy_log(&outcome.log, FILE);
        assert!(tidied.contains("line 4: ERROR: second"), "{tidied}");
    }

    #[tokio::test]
    async fn run_restore_reports_a_signal_as_a_signal() {
        let plan = shell_plan("kill -9 $$");
        let outcome = run_restore(
            &RestoreRunPlan::Single(plan),
            &new_shared_tally(),
            &CancellationToken::new(),
        )
        .await
        .expect("ran");
        assert_eq!(outcome.exit.code(), None);
        assert_eq!(outcome.exit.signal(), Some(9));
        assert!(!matches!(outcome.exit, Exit::Stopped));
    }

    #[tokio::test]
    async fn run_restore_script_reports_psql_exit_code() {
        // A fake pg_restore writing a script, and a fake psql failing on it.
        // The script starts in the header, so the timeout line is filtered.
        let dump = shell_plan("printf '%s\\n' '--' 'SET transaction_timeout = 0;' 'SELECT 1;'");
        let psql = RestorePlan {
            tool: PgTool::Psql,
            program: PathBuf::from("/bin/sh"),
            args: vec![
                "-c".to_owned(),
                "case \"$(/bin/cat)\" in *transaction_timeout*) exit 7;; esac; echo 'psql:<stdin>:9: ERROR: bad row' 1>&2; exit 5".to_owned(),
            ],
            env: Vec::new(),
        };
        let plan = RestoreRunPlan::Script(ScriptRestorePlan { dump, psql });
        let outcome = run_restore(&plan, &new_shared_tally(), &CancellationToken::new())
            .await
            .expect("ran");
        assert_eq!(outcome.exit.code(), Some(5), "{outcome:?}");
        assert_eq!(outcome.program, PgTool::Psql);
        assert_eq!(outcome.errors, 1);
        assert!(tidy_log(&outcome.log, FILE).contains("line 9: ERROR: bad row"));
    }

    #[tokio::test]
    async fn psql_gets_no_end_of_input_when_pg_restore_fails() {
        // pg_restore writes a part of the script and then fails. psql commits at its end of
        // input, so it must be stopped before it gets that end: it never writes its marker.
        let dir = scratch("script-cut");
        let marker = dir.join("committed");
        let dump = shell_plan("printf 'SELECT 1;\\n'; exit 1");
        let psql = RestorePlan {
            tool: PgTool::Psql,
            program: PathBuf::from("/bin/sh"),
            args: vec![
                "-c".to_owned(),
                format!("/bin/cat > /dev/null; : > '{}'; exit 0", marker.display()),
            ],
            env: Vec::new(),
        };
        let plan = RestoreRunPlan::Script(ScriptRestorePlan { dump, psql });
        let outcome = run_restore(&plan, &new_shared_tally(), &CancellationToken::new())
            .await
            .expect("ran");
        assert!(!marker.exists(), "psql got the end of input");
        assert_eq!(outcome.exit.code(), Some(1), "{outcome:?}");
        assert_eq!(outcome.program, PgTool::PgRestore);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn psql_gets_the_end_of_input_when_pg_restore_succeeds() {
        let dir = scratch("script-whole");
        let marker = dir.join("committed");
        let dump = shell_plan("printf 'SELECT 1;\\n'");
        let psql = RestorePlan {
            tool: PgTool::Psql,
            program: PathBuf::from("/bin/sh"),
            args: vec![
                "-c".to_owned(),
                format!("/bin/cat > /dev/null; : > '{}'; exit 0", marker.display()),
            ],
            env: Vec::new(),
        };
        let plan = RestoreRunPlan::Script(ScriptRestorePlan { dump, psql });
        let outcome = run_restore(&plan, &new_shared_tally(), &CancellationToken::new())
            .await
            .expect("ran");
        assert!(marker.exists(), "psql did not get the whole script");
        assert_eq!(outcome.exit.code(), Some(0), "{outcome:?}");
        assert_eq!(outcome.program, PgTool::Psql);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failing_psql_decides_over_a_pg_restore_that_writes_on() {
        // psql reads one line and fails. pg_restore would write forever, so it is stopped,
        // and psql's status is the result.
        let dump = shell_plan("while :; do printf 'SELECT 1;\\n'; done");
        let psql = RestorePlan {
            tool: PgTool::Psql,
            program: PathBuf::from("/bin/sh"),
            args: vec!["-c".to_owned(), "read line; exit 3".to_owned()],
            env: Vec::new(),
        };
        let plan = RestoreRunPlan::Script(ScriptRestorePlan { dump, psql });
        let outcome = run_restore(&plan, &new_shared_tally(), &CancellationToken::new())
            .await
            .expect("ran");
        assert_eq!(outcome.exit.code(), Some(3), "{outcome:?}");
        assert_eq!(outcome.program, PgTool::Psql);
    }

    #[tokio::test]
    async fn a_failing_psql_stops_pg_restore() {
        // psql fails at once and never reads. pg_restore would write forever, so it must be
        // stopped; the psql status decides.
        let dir = scratch("psql-fails");
        let dump = shell_plan("while :; do printf 'SELECT 1;\\n'; done");
        let psql = RestorePlan {
            tool: PgTool::Psql,
            program: PathBuf::from("/bin/sh"),
            args: vec!["-c".to_owned(), "exit 6".to_owned()],
            env: Vec::new(),
        };
        let plan = RestoreRunPlan::Script(ScriptRestorePlan { dump, psql });
        let outcome = run_restore(&plan, &new_shared_tally(), &CancellationToken::new())
            .await
            .expect("ran");
        assert_eq!(outcome.exit.code(), Some(6));
        assert_eq!(outcome.program, PgTool::Psql);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_script_decides_by_the_failing_program() {
        let ok = Exit::Ended(
            std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg("exit 0")
                .status()
                .expect("sh"),
        );
        let bad = Exit::Ended(
            std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg("exit 2")
                .status()
                .expect("sh"),
        );
        assert_eq!(script_exit(ok, ok), (PgTool::Psql, ok));
        assert_eq!(script_exit(bad, Exit::Stopped), (PgTool::Psql, bad));
        assert_eq!(script_exit(Exit::Stopped, bad), (PgTool::PgRestore, bad));
        assert_eq!(
            script_exit(ok, Exit::Stopped),
            (PgTool::PgRestore, Exit::Stopped)
        );
        assert_eq!(
            script_exit(Exit::Stopped, ok),
            (PgTool::Psql, Exit::Stopped)
        );
    }

    #[tokio::test]
    async fn run_restore_spawn_failure_names_the_tool() {
        let mut plan = shell_plan("exit 0");
        plan.program = PathBuf::from("/nonexistent/psql");
        let error = run_restore(
            &RestoreRunPlan::Single(plan),
            &new_shared_tally(),
            &CancellationToken::new(),
        )
        .await
        .expect_err("failed");
        assert!(matches!(error, RestoreError::Run { .. }), "{error:?}");
        assert!(
            error
                .message()
                .starts_with("/nonexistent/psql could not start: ")
        );
    }

    #[tokio::test]
    async fn run_restore_cancel_stops_the_program() {
        // Cancelled before the run: the program is still running, so it is stopped.
        let plan = shell_plan("exec /bin/sleep 30");
        let cancel = CancellationToken::new();
        cancel.cancel();
        let outcome = run_restore(&RestoreRunPlan::Single(plan), &new_shared_tally(), &cancel)
            .await
            .expect("outcome");
        assert_eq!(outcome.exit, Exit::Stopped);
    }
}
