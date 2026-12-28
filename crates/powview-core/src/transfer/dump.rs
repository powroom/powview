//! Database export: runs `pg_dump` into a file owned by a background job.
//!
//! Arguments are always an array (never a shell string) and the password only ever travels in
//! `PGPASSWORD`.
//!
//! The API is job-agnostic: [`run_dump`] takes the tally, the cancellation token and the progress
//! callback as parameters instead of a job store.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use crate::config::PgToolPaths;
use crate::connections::redact::redact_secrets;
use crate::json_file::open_new_private_file;
use crate::query::literal::quote_ident;
use crate::transfer::format::BackupFormat;
use crate::transfer::log_tail::{SharedTally, lock_tally};
use crate::transfer::pg_target::{ClientEnv, Target, env_value};
use crate::transfer::run::{
    Exit, LocateError, Tool, command_for, configured, find_in, search_path,
};
use crate::transfer::safe_file_stem;

// ---------------------------------------------------------------------------
// Formats
// ---------------------------------------------------------------------------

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

/// The file extension of a downloaded backup.
pub fn export_extension(format: BackupFormat) -> &'static str {
    match format {
        BackupFormat::Custom => "dump",
        BackupFormat::SqlGz => "sql.gz",
        BackupFormat::Sql => "sql",
    }
}

/// One table of a table-scoped export.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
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
    pub format: BackupFormat,
    /// Whole schemas; exclusive with `tables` (`pg_dump` ANDs them).
    pub schemas: Vec<String>,
    /// Individual tables; exclusive with `schemas`.
    pub tables: Vec<ExportTable>,
}

// ---------------------------------------------------------------------------
// Command line
// ---------------------------------------------------------------------------

/// The `pg_dump` program, its arguments and environment for one export.
#[derive(Debug, Clone)]
pub struct DumpPlan {
    /// The `pg_dump` program.
    pub program: PathBuf,
    /// The arguments, without the program.
    pub args: Vec<String>,
    /// The child's environment, with the password only in `PGPASSWORD`.
    pub env: ClientEnv,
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

/// The `pg_dump` program, arguments and environment for one export. Pure: no
/// process is started.
///
/// `request.connection` and `request.database` are not used; `target` says
/// where `pg_dump` connects.
pub fn build_dump_plan(
    pg_dump: &Path,
    target: &Target,
    request: &DatabaseExportRequest,
) -> Result<DumpPlan, DumpPlanError> {
    if !request.schemas.is_empty() && !request.tables.is_empty() {
        return Err(DumpPlanError {
            message: "Choose schemas or tables, not both.".to_owned(),
        });
    }
    let mut args = vec![
        format!("--dbname={}", target.conninfo()),
        // Never prompt: a missing password fails instead of hanging.
        "--no-password".to_owned(),
        "--no-owner".to_owned(),
        "--no-privileges".to_owned(),
        if request.format == BackupFormat::Custom {
            "--format=custom".to_owned()
        } else {
            "--format=plain".to_owned()
        },
    ];
    // pg_dump gzips the plain output itself at level 6 (an integer --compress
    // means gzip in pg_dump 14 through 19).
    if request.format == BackupFormat::SqlGz {
        args.push("--compress=6".to_owned());
    }
    if request.content == ExportContent::Schema {
        args.push("--schema-only".to_owned());
    }
    if request.content == ExportContent::Data {
        args.push("--data-only".to_owned());
    }
    // pg_dump patterns: double-quoted names keep case, dots and wildcards literal.
    for schema in &request.schemas {
        args.push(format!("--schema={}", quote_ident(schema)));
    }
    for table in &request.tables {
        args.push(format!(
            "--table={}.{}",
            quote_ident(&table.schema),
            quote_ident(&table.name)
        ));
    }
    Ok(DumpPlan {
        program: pg_dump.to_owned(),
        args,
        env: target.client_env(),
    })
}

// ---------------------------------------------------------------------------
// Locating pg_dump
// ---------------------------------------------------------------------------

/// `POWVIEW_PG_DUMP` when set (a path or a command name), else `pg_dump` on
/// `PATH`.
///
/// # Errors
/// [`LocateError`] when the program is missing, or the path that was set is
/// not an executable file.
pub fn locate_pg_dump(paths: &PgToolPaths) -> Result<PathBuf, LocateError> {
    locate_pg_dump_in(search_path().as_deref(), paths)
}

/// [`locate_pg_dump`] with the folders of `search` in place of `PATH`.
pub(super) fn locate_pg_dump_in(
    search: Option<&OsStr>,
    paths: &PgToolPaths,
) -> Result<PathBuf, LocateError> {
    match paths.pg_dump.as_deref() {
        Some(configured_path) => configured("POWVIEW_PG_DUMP", configured_path),
        None => find_in(search, "pg_dump", "set POWVIEW_PG_DUMP to its path"),
    }
}

/// Downloads are named `<database>-<YYYYMMDD-HHmm>.sql`, `.sql.gz` or
/// `.dump`; the name is plain ASCII and the stamp is local time.
pub fn export_filename(database: &str, format: BackupFormat, now: DateTime<Local>) -> String {
    let stem = safe_file_stem(database, "database");
    format!(
        "{stem}-{}.{}",
        now.format("%Y%m%d-%H%M"),
        export_extension(format)
    )
}

// ---------------------------------------------------------------------------
// Run
// ---------------------------------------------------------------------------

/// Running a dump failed. A cancelled dump is not an error: it comes back as a
/// [`DumpOutcome`] whose exit is [`Exit::Stopped`].
#[derive(Debug)]
pub enum DumpError {
    /// `pg_dump` could not start, or its status could not be read. The message
    /// names the program and has secrets hidden.
    Run {
        /// The user-facing message.
        message: String,
    },
    /// The backup file could not be written. The message is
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
            Self::Run { message } | Self::Write { message } => message,
        }
    }
}

impl std::fmt::Display for DumpError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for DumpError {}

/// What a finished dump reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DumpOutcome {
    /// How `pg_dump` ended. [`Exit::Stopped`] when the dump was cancelled.
    pub exit: Exit,
    /// Bytes of stdout written to the file.
    pub bytes: u64,
    /// The end of stderr, with secrets hidden.
    pub log: String,
    /// The first error line of stderr, with secrets hidden.
    pub first_error: Option<String>,
}

/// Runs `pg_dump` and writes its stdout to `file`. Nothing is sent to HTTP
/// here: the job owns the file and the process, so closing the browser does
/// not stop the dump. The caller removes the file when the job is cancelled
/// or fails.
///
/// `on_bytes` receives the total bytes written so far, after each stdout chunk.
/// Cancelling `cancel` stops `pg_dump`, unless it has ended by itself already.
///
/// The file is created with `O_EXCL` and mode `0o600`: it must not exist yet,
/// and only the owner can read it.
///
/// # Errors
/// [`DumpError::Run`] when `pg_dump` cannot start, and [`DumpError::Write`]
/// when the file cannot be written or `pg_dump`'s output cannot be read, unless
/// the dump was cancelled.
pub async fn run_dump(
    plan: &DumpPlan,
    file: &Path,
    tally: &SharedTally,
    cancel: &CancellationToken,
    mut on_bytes: impl FnMut(u64),
) -> Result<DumpOutcome, DumpError> {
    let password = env_value(&plan.env, "PGPASSWORD").unwrap_or("");
    let describe = |error: std::io::Error| DumpError::Run {
        message: format!(
            "pg_dump could not be run: {}",
            redact_secrets(&error.to_string(), &[password])
        ),
    };
    let mut tool = Tool::start(
        &mut command_for(&plan.program, &plan.args, &plan.env),
        Stdio::null(),
        Stdio::piped(),
        tally,
    )
    .map_err(describe)?;
    // The stdout of pg_dump is piped by `Stdio::piped()` above, and it is taken only here.
    let mut stdout = tool
        .take_stdout()
        .expect("pg_dump's stdout was set to a pipe when it started");

    let mut write_error: Option<String> = None;
    let mut read_error: Option<String> = None;
    let mut bytes = 0_u64;
    // A backup is complete only when pg_dump ended with status 0 and its whole output was
    // read and written. A cancel can arrive after pg_dump ended, with output still in the
    // pipe, so the cancel is checked first.
    let mut complete = false;
    match open_new_private_file(file).await {
        Ok(mut sink) => {
            let mut chunk = vec![0_u8; 64 * 1024];
            loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        tool.stop();
                        break;
                    }
                    read = stdout.read(&mut chunk) => {
                        match read {
                            Ok(0) => {
                                complete = true;
                                break;
                            }
                            Ok(read) => {
                                if let Err(error) = sink.write_all(&chunk[..read]).await {
                                    write_error = Some(error.to_string());
                                    tool.stop();
                                    break;
                                }
                                bytes += read as u64;
                                on_bytes(bytes);
                            }
                            Err(error) => {
                                read_error = Some(error.to_string());
                                tool.stop();
                                break;
                            }
                        }
                    }
                }
            }
            // Tokio reports a file write done when it is queued, so the bytes only
            // reach the file after a flush. A flush error is a write error the same way.
            if let Err(error) = sink.flush().await {
                write_error.get_or_insert(error.to_string());
            }
        }
        // The file is not written: the dump is stopped, and the open error is the reason.
        Err(error) => {
            write_error = Some(error.to_string());
            tool.stop();
        }
    }
    drop(stdout);
    let exit = tool.finish(cancel).await.map_err(describe)?;
    if let Some(error) = write_error {
        return Err(DumpError::Write {
            message: format!("Could not write the backup file: {error}"),
        });
    }
    if let Some(error) = read_error {
        return Err(DumpError::Run {
            message: format!(
                "Could not read the output of pg_dump: {}",
                redact_secrets(&error, &[password])
            ),
        });
    }
    let exit = if complete { exit } else { Exit::Stopped };
    let (log, first_error) = {
        let tally = lock_tally(tally);
        (tally.log(), tally.first_error.clone())
    };
    Ok(DumpOutcome {
        exit,
        bytes,
        log: redact_secrets(&log, &[password]),
        first_error: first_error.map(|line| redact_secrets(&line, &[password])),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use crate::connections::types::SslMode;
    use crate::postgres::{ConnectOptions, NoPassage};
    use crate::transfer::log_tail::new_shared_tally;
    #[cfg(unix)]
    use crate::transfer::run::tool_version;
    #[cfg(unix)]
    use crate::transfer::test_program::write_script;
    use chrono::TimeZone;

    const PG: &str = "/usr/lib/postgresql/19/bin/pg_dump";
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

    fn request() -> DatabaseExportRequest {
        DatabaseExportRequest {
            connection: "c1".to_owned(),
            database: "shop".to_owned(),
            content: ExportContent::All,
            format: BackupFormat::Sql,
            schemas: Vec::new(),
            tables: Vec::new(),
        }
    }

    fn target(options: ConnectOptions) -> Target {
        Target::open(options).expect("a target")
    }

    fn plan(request: &DatabaseExportRequest) -> DumpPlan {
        build_dump_plan(Path::new(PG), &target(options()), request).expect("a plan")
    }

    #[test]
    fn full_plain_dump_has_no_content_filter() {
        let made = plan(&request());
        assert_eq!(made.program, PathBuf::from(PG));
        for flag in [
            "--format=plain",
            "--no-owner",
            "--no-privileges",
            "--no-password",
        ] {
            assert!(made.args.contains(&flag.to_owned()), "{flag}");
        }
        assert!(!made.args.contains(&"--schema-only".to_owned()));
        assert!(!made.args.contains(&"--data-only".to_owned()));
        assert!(
            !made
                .args
                .iter()
                .any(|arg| arg == "--verbose" || arg == "-v")
        );
    }

    #[test]
    fn content_and_format_flags() {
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
        custom.format = BackupFormat::Custom;
        assert!(plan(&custom).args.contains(&"--format=custom".to_owned()));

        let mut gz = request();
        gz.format = BackupFormat::SqlGz;
        let args = plan(&gz).args;
        assert!(args.contains(&"--format=plain".to_owned()));
        assert!(args.contains(&"--compress=6".to_owned()));

        for format in [BackupFormat::Sql, BackupFormat::Custom] {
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
        let mut request = request();
        request.schemas = vec!["app".to_owned()];
        request.tables = vec![ExportTable {
            schema: "public".to_owned(),
            name: "orders".to_owned(),
        }];
        assert_eq!(
            build_dump_plan(Path::new(PG), &target(options()), &request)
                .expect_err("refused")
                .message(),
            "Choose schemas or tables, not both."
        );
    }

    #[test]
    fn dbname_carries_the_quoted_connection() {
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
        let made = plan(&request());
        for arg in &made.args {
            assert!(!arg.contains(SECRET), "{arg}");
        }
        assert!(!made.args.join(" ").contains("w'o\"rd"));
        assert_eq!(env_value(&made.env, "PGPASSWORD"), Some(SECRET));

        let options = ConnectOptions {
            password: None,
            ..options()
        };
        let made = build_dump_plan(Path::new(PG), &target(options), &request()).expect("a plan");
        assert!(env_value(&made.env, "PGPASSWORD").is_none());
    }

    #[tokio::test]
    async fn tunnel_conninfo_keeps_hostaddr_and_tls_name() {
        let options = ConnectOptions {
            host: "db.internal".to_owned(),
            port: 5432,
            tunnel: Some(Arc::new(NoPassage)),
            ssl: SslMode::VerifyFull,
            ..options()
        };
        let target = target(options);
        let port = target.endpoint().expect("a local port").port();
        let made = build_dump_plan(Path::new(PG), &target, &request()).expect("a plan");
        let dbname = made
            .args
            .iter()
            .find(|arg| arg.starts_with("--dbname="))
            .expect("dbname");
        assert!(dbname.starts_with(&format!(
            "--dbname=host='db.internal' hostaddr='127.0.0.1' port='{port}'"
        )));
        assert!(!made.args.join(" ").contains(SECRET));
        assert_eq!(env_value(&made.env, "PGSSLMODE"), Some("verify-full"));
        assert_eq!(env_value(&made.env, "PGSSLROOTCERT"), Some("system"));
    }

    #[test]
    fn filenames_carry_stamp_and_extension() {
        let at = Local.with_ymd_and_hms(2026, 11, 7, 9, 5, 0).unwrap();
        assert_eq!(
            export_filename("shop", BackupFormat::Sql, at),
            "shop-20261107-0905.sql"
        );
        assert_eq!(
            export_filename("shop", BackupFormat::Custom, at),
            "shop-20261107-0905.dump"
        );
        let at = Local.with_ymd_and_hms(2026, 11, 17, 11, 38, 0).unwrap();
        assert_eq!(
            export_filename("shop", BackupFormat::SqlGz, at),
            "shop-20261117-1138.sql.gz"
        );
        let at = Local.with_ymd_and_hms(2026, 1, 2, 3, 4, 0).unwrap();
        assert_eq!(
            export_filename("My Shop/2025\"", BackupFormat::Sql, at),
            "My_Shop_2025-20260102-0304.sql"
        );
        assert_eq!(
            export_filename("///", BackupFormat::Sql, at),
            "database-20260102-0304.sql"
        );
        // A name that starts with a dot would hide the file.
        assert_eq!(
            export_filename(".hidden", BackupFormat::Sql, at),
            "hidden-20260102-0304.sql"
        );
    }

    #[cfg(unix)]
    #[test]
    fn locate_pg_dump_honors_the_override() {
        let configured = |path: &str| PgToolPaths::from_values(Some(path), None);
        // A set path that does not work is an error that names the path.
        let error =
            locate_pg_dump(&configured("/nonexistent/powview/pg_dump")).expect_err("missing");
        assert_eq!(
            error.message(),
            "POWVIEW_PG_DUMP points to /nonexistent/powview/pg_dump, which is not an executable file."
        );
        assert_eq!(
            locate_pg_dump(&configured("  /bin/sh  ")).expect("found"),
            PathBuf::from("/bin/sh")
        );

        // Without a set path the folders of the search path count.
        let unset = PgToolPaths::default();
        let dir = std::env::temp_dir().join(format!("powview-dump-{}-which", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let missing = locate_pg_dump_in(Some(dir.as_os_str()), &unset).expect_err("not installed");
        assert_eq!(
            missing.message(),
            "pg_dump is not installed. The pow/view Docker image includes it. Elsewhere, install the PostgreSQL 19 client, or set POWVIEW_PG_DUMP to its path."
        );
        assert_eq!(locate_pg_dump_in(None, &unset), Err(missing));
        let fake = write_script(&dir, "pg_dump", "echo fake");
        assert_eq!(
            locate_pg_dump_in(Some(dir.as_os_str()), &unset).expect("found"),
            fake
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_dump_streams_stdout_and_redacts_stderr() {
        let dir = std::env::temp_dir().join(format!("powview-dump-{}-run", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        // A fake pg_dump: SQL on stdout, the password leaked on stderr.
        let mut plan = plan(&request());
        plan.program = PathBuf::from("/bin/sh");
        plan.args = vec![
            "-c".to_owned(),
            "printf 'CREATE TABLE t();\\n'; printf 'oops %s\\n' \"$0\" 1>&2".to_owned(),
            SECRET.to_owned(),
        ];
        let file = dir.join("out.sql");
        let tally = new_shared_tally();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let outcome = {
            let seen = seen.clone();
            run_dump(
                &plan,
                &file,
                &tally,
                &CancellationToken::new(),
                move |total| {
                    seen.lock().expect("seen").push(total);
                },
            )
            .await
            .expect("dumped")
        };
        assert_eq!(outcome.exit.code(), Some(0));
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
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_existing_file_is_a_write_error() {
        let dir = std::env::temp_dir().join(format!("powview-dump-{}-exists", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let file = dir.join("out.sql");
        std::fs::write(&file, "keep me").expect("existing file");
        let mut plan = plan(&request());
        plan.program = PathBuf::from("/bin/sh");
        plan.args = vec!["-c".to_owned(), "printf 'SELECT 1;\\n'".to_owned()];
        let error = run_dump(
            &plan,
            &file,
            &new_shared_tally(),
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .expect_err("the file exists");
        assert!(matches!(error, DumpError::Write { .. }), "{error:?}");
        assert!(
            error
                .message()
                .starts_with("Could not write the backup file: "),
            "{}",
            error.message()
        );
        assert_eq!(std::fs::read_to_string(&file).expect("kept"), "keep me");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_dump_reports_spawn_failure_without_secrets() {
        let mut plan = plan(&request());
        plan.program = PathBuf::from("/nonexistent/powview/pg_dump");
        let dir = std::env::temp_dir().join(format!("powview-dump-{}-spawn", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let error = run_dump(
            &plan,
            &dir.join("out.sql"),
            &new_shared_tally(),
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .expect_err("failed");
        assert!(matches!(error, DumpError::Run { .. }), "{error:?}");
        assert!(error.message().starts_with("pg_dump could not be run: "));
        assert!(!error.message().contains(SECRET));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_dump_cancel_stops_the_child() {
        let mut plan = plan(&request());
        plan.program = PathBuf::from("/bin/sh");
        plan.args = vec!["-c".to_owned(), "echo hi; exec /bin/sleep 30".to_owned()];
        let dir = std::env::temp_dir().join(format!("powview-dump-{}-cancel", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let cancel = CancellationToken::new();
        // Cancel only after the first bytes arrive, so the count below is
        // deterministic no matter how slowly the runner starts.
        let (first_bytes, waiter) = tokio::sync::oneshot::channel::<u64>();
        let first_bytes = std::sync::Arc::new(std::sync::Mutex::new(Some(first_bytes)));
        let file = dir.join("out.sql");
        let task = {
            let cancel = cancel.clone();
            tokio::spawn(async move {
                run_dump(&plan, &file, &new_shared_tally(), &cancel, move |total| {
                    if let Some(sender) = first_bytes.lock().expect("first bytes").take() {
                        let _ = sender.send(total);
                    }
                })
                .await
                .expect("outcome")
            })
        };
        let arrived = tokio::time::timeout(std::time::Duration::from_secs(30), waiter)
            .await
            .expect("bytes arrive")
            .expect("sender lives");
        assert_eq!(arrived, 3);
        cancel.cancel();
        let outcome = task.await.expect("joined");
        assert_eq!(outcome.exit, Exit::Stopped);
        assert_eq!(outcome.bytes, 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_cancel_while_output_is_read_makes_the_backup_stopped() {
        // The cancel comes from the first byte callback, while output is still
        // unread. The backup is not complete, so it is stopped even though the
        // program would have ended with status 0.
        let mut plan = plan(&request());
        plan.program = PathBuf::from("/bin/sh");
        plan.args = vec![
            "-c".to_owned(),
            "head -c 100000 /dev/zero | tr '\\0' 'x'".to_owned(),
        ];
        let dir = std::env::temp_dir().join(format!("powview-dump-{}-cut", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let cancel = CancellationToken::new();
        let outcome = run_dump(
            &plan,
            &dir.join("out.sql"),
            &new_shared_tally(),
            &cancel,
            |_| cancel.cancel(),
        )
        .await
        .expect("outcome");
        assert_eq!(outcome.exit, Exit::Stopped);
        assert!(outcome.bytes < 100_000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cancel_after_the_end_changes_nothing() {
        // The program ends with status 0 and the token is cancelled afterwards: the
        // program ended by itself, so the outcome is its exit, not a stop.
        let mut plan = plan(&request());
        plan.program = PathBuf::from("/bin/sh");
        plan.args = vec!["-c".to_owned(), "printf 'SELECT 1;\\n'".to_owned()];
        let dir = std::env::temp_dir().join(format!("powview-dump-{}-ended", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let cancel = CancellationToken::new();
        let outcome = run_dump(
            &plan,
            &dir.join("out.sql"),
            &new_shared_tally(),
            &cancel,
            |_| {},
        )
        .await
        .expect("outcome");
        cancel.cancel();
        assert!(outcome.exit.succeeded());
        assert_eq!(outcome.bytes, 10);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tool_version_parses_script_output() {
        let dir = std::env::temp_dir().join(format!("powview-dump-{}-version", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let ok = write_script(
            &dir,
            "ok",
            "echo 'pg_dump (PostgreSQL) 18.1 (Debian 18.1-1.pgdg120+1)'",
        );
        assert_eq!(tool_version(&ok).await.as_deref(), Some("18.1"));
        let tabs = write_script(&dir, "tabs", "printf 'pg_dump (PostgreSQL)\\t\\t17.5\\n'");
        assert_eq!(tool_version(&tabs).await.as_deref(), Some("17.5"));
        let weird = write_script(&dir, "weird", "echo weird");
        assert_eq!(tool_version(&weird).await.as_deref(), Some("weird"));
        let empty = write_script(&dir, "empty", "true");
        assert_eq!(tool_version(&empty).await, None);
        let failing = write_script(&dir, "failing", "echo boom; exit 3");
        assert_eq!(tool_version(&failing).await, None);
        assert_eq!(
            tool_version(Path::new("/nonexistent/powview/pg_dump")).await,
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
