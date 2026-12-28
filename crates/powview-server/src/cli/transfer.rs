//! `powview export`, `powview dump` and `powview restore`.

use std::fs::OpenOptions;
use std::path::Path;
use std::time::Duration;

use reqwest::Method;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use powview_core::transfer::dump::{ExportContent, ExportTable, export_extension};
use powview_core::transfer::export::TableExportFormat;
use powview_core::transfer::format::BackupFormat;
use powview_core::transfer::jobs::{Job, JobStatus, is_active_job};
use powview_core::transfer::restore::detect_restore_format;

use crate::cli::args::{DumpArgs, DumpContent, DumpFormat, ExportArgs, RestoreArgs, TableName};
use crate::cli::connections::find_connection;
use crate::cli::context::{AuthMode, Context};
use crate::cli::error::Error;
use crate::cli::http::{self, Endpoint, Reply};
use crate::cli::output::{Output, format_bytes};
use crate::routes::jobs::JobReply;
use crate::routes::transfer::export::ExportDatabaseBody;
use crate::signals::StopSignals;

/// Runs the work of an export or a dump until it ends or a stop signal arrives.
///
/// A signal drops `work`, which removes the temporary file of a download, so a target that exists
/// stays as it was. For stdout (`-`) the signals keep their default handling, which ends the program
/// at once: a write to a pipe that nobody reads blocks, and a listener would never get its turn.
///
/// # Errors
/// [`Error::Stopped`] when a signal arrives first, otherwise the error of `work`.
async fn until_stopped<T>(
    output_name: &str,
    work: impl Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    if output_name == "-" {
        return work.await;
    }
    let mut signals = StopSignals::register()
        .map_err(|error| Error::message(format!("Could not listen for stop signals: {error}")))?;
    tokio::select! {
        done = work => done,
        signal = signals.recv() => Err(Error::Stopped(signal)),
    }
}

/// `powview export <conn> <table> ...`.
pub(crate) async fn export(
    context: &Context,
    output: &Output,
    args: &ExportArgs,
) -> Result<u8, Error> {
    let table = TableName::from_argument(&args.table, args.schema.as_deref());
    let format = core_table_format(args.format);
    let mut endpoint = Endpoint::path(&["api", "export", "table"])
        .query("connection", args.conn.as_str())
        .query("schema", table.schema.as_str())
        .query("table", table.name.as_str())
        .query("format", format.as_str());
    if let Some(where_clause) = &args.where_clause {
        endpoint = endpoint.query("where", where_clause.as_str());
    }
    let output_name = args
        .output
        .clone()
        .unwrap_or_else(|| format!("{}.{}", safe_file_base(&table.name), format.as_str()));
    check_output_target(&output_name).await?;

    let bytes = until_stopped(&output_name, async {
        let mut response = http::open_download(context, &endpoint).await?;
        save_download(&mut response, &output_name, output).await
    })
    .await?;
    if output_name != "-" {
        output.error_line(&format!("Saved {} ({})", output_name, format_bytes(bytes)));
    }
    Ok(0)
}

/// `powview dump <conn> ...`.
pub(crate) async fn dump(context: &Context, output: &Output, args: &DumpArgs) -> Result<u8, Error> {
    let found = find_connection(context, &args.conn, AuthMode::Local).await?;
    let database = args
        .database
        .clone()
        .unwrap_or_else(|| found.info.database.clone());
    let format = core_dump_format(args.format);
    let output_name = args.output.clone().unwrap_or_else(|| {
        format!(
            "{}-{}.{}",
            safe_file_base(&database),
            file_stamp(),
            export_extension(format)
        )
    });
    check_output_target(&output_name).await?;

    let body = ExportDatabaseBody {
        connection: found.info.id.clone(),
        database: database.clone(),
        content: core_content(args.content),
        format,
        schemas: args.schema.clone(),
        tables: args
            .table
            .iter()
            .map(|table| ExportTable {
                schema: table.schema.clone(),
                name: table.name.clone(),
            })
            .collect(),
    };
    let (job, bytes) = until_stopped(&output_name, async {
        let created = http::api_send::<JobReply, _>(
            context,
            Method::POST,
            &Endpoint::path(&["api", "export", "database"]),
            AuthMode::Local,
            &body,
        )
        .await?;
        let job = wait_for_job(
            context,
            output,
            created.value.job,
            &format!("Backing up {database}"),
        )
        .await?;
        if job.status != JobStatus::Done {
            print_log(output, job.log.as_deref());
            return Err(failure_reason(job.message));
        }
        let mut response = http::open_download(
            context,
            &Endpoint::path(&["api", "jobs", job.id.as_str(), "download"]),
        )
        .await?;
        let bytes = save_download(&mut response, &output_name, output).await?;
        Ok((job, bytes))
    })
    .await?;
    if output_name != "-" {
        output.error_line(&format!("Saved {} ({})", output_name, format_bytes(bytes)));
    }
    remove_job(context, output, &job.id).await;
    Ok(0)
}

/// Removes a finished job from the server. A failure does not change the
/// backup, so it is reported as a warning on stderr.
async fn remove_job(context: &Context, output: &Output, id: &str) {
    let endpoint = Endpoint::path(&["api", "jobs"]).segment(id);
    if let Err(error) = http::api_empty(context, Method::DELETE, &endpoint, AuthMode::Local).await {
        output.error_line(&format!(
            "Warning: could not remove backup job {id}: {error}"
        ));
    }
}

/// `powview restore <conn> <file> ...`.
pub(crate) async fn restore(
    context: &Context,
    output: &Output,
    args: &RestoreArgs,
) -> Result<u8, Error> {
    let found = find_connection(context, &args.conn, AuthMode::Local).await?;
    let database = args
        .database
        .clone()
        .unwrap_or_else(|| found.info.database.clone());
    let atomic = !args.keep_going;
    let clean = args.clean;
    let file = args.file.as_path();

    let metadata = tokio::fs::metadata(file)
        .await
        .map_err(|error| Error::message(format!("Could not read {}: {error}", file.display())))?;
    if !metadata.is_file() {
        return Err(Error::message(format!("No file at {}.", file.display())));
    }
    let format = detect_upload_format(file).await?;
    if clean && format != BackupFormat::Custom {
        return Err(Error::message(
            "--clean only works with pg_dump custom files.",
        ));
    }
    let endpoint = Endpoint::path(&["api", "import", "restore"])
        .query("connection", found.info.id.as_str())
        .query("database", database.as_str())
        .query("format", format.as_str())
        .query("atomic", flag(atomic))
        .query("clean", flag(clean));
    let reply: Reply = http::upload_file(context, &endpoint, file).await?;
    let started = http::read_answer::<JobReply>(context, AuthMode::Local, reply)?;
    let job = wait_for_job(
        context,
        output,
        started.value.job,
        &format!("Restoring {database}"),
    )
    .await?;
    print_log(output, job.log.as_deref());
    if job.status != JobStatus::Done {
        return Err(failure_reason(job.message));
    }
    let errors = job.errors.unwrap_or(0);
    if errors > 0 {
        output.error_line(&format!(
            "Restore finished with {errors} {}.",
            if errors == 1 { "error" } else { "errors" }
        ));
        return Ok(1);
    }
    output.error_line(&format!("Restored {} into {database}.", file.display()));
    Ok(0)
}

/// The query value the server reads as a flag.
fn flag(value: bool) -> &'static str {
    if value { "1" } else { "0" }
}

/// Reads the first bytes of an upload to find its format. A file shorter than
/// the signature is read to its end.
///
/// # Errors
/// [`Error`] when the file cannot be read.
async fn detect_upload_format(file: &Path) -> Result<BackupFormat, Error> {
    let handle = tokio::fs::File::open(file)
        .await
        .map_err(|error| Error::message(format!("Could not read {}: {error}", file.display())))?;
    let mut head = Vec::with_capacity(5);
    handle
        .take(5)
        .read_to_end(&mut head)
        .await
        .map_err(|error| Error::message(format!("Could not read {}: {error}", file.display())))?;
    Ok(detect_restore_format(&head))
}

/// Writes the job's log lines to stderr.
fn print_log(output: &Output, log: Option<&str>) {
    for line in log.unwrap_or("").lines() {
        if !line.is_empty() {
            output.error_line(line);
        }
    }
}

/// Shows job progress on stderr and returns the job with its details.
///
/// The start answer and the status polls leave out the log and message, so
/// the returned job is always one fetched from `GET /api/jobs/{id}`.
async fn wait_for_job(
    context: &Context,
    output: &Output,
    start: Job,
    label: &str,
) -> Result<Job, Error> {
    let mut job = start;
    let mut polled = false;
    let mut last = String::new();
    loop {
        let text = progress_text(label, &job);
        let key = if output.stderr_is_terminal() {
            text.clone()
        } else {
            status_label(job.status).to_owned()
        };
        if key != last {
            last.clone_from(&key);
            if output.stderr_is_terminal() {
                output.progress(&text);
            } else {
                output.error_line(&text);
            }
        }
        if !is_active_job(job.status) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(750)).await;
        job = fetch_job(context, &job.id).await?;
        polled = true;
    }
    output.progress_done();
    if !polled {
        job = fetch_job(context, &job.id).await?;
    }
    Ok(job)
}

/// One `GET /api/jobs/{id}`.
async fn fetch_job(context: &Context, id: &str) -> Result<Job, Error> {
    let answer = http::api::<JobReply>(
        context,
        Method::GET,
        &Endpoint::path(&["api", "jobs"]).segment(id),
        AuthMode::Local,
    )
    .await?;
    Ok(answer.value.job)
}

/// The progress line: label, status, size and error count when known.
fn progress_text(label: &str, job: &Job) -> String {
    let mut parts = vec![label.to_owned(), status_label(job.status).to_owned()];
    if let Some(bytes) = job.bytes.filter(|bytes| *bytes != 0) {
        parts.push(format_bytes(bytes));
    }
    if let Some(errors) = job.errors.filter(|errors| *errors != 0) {
        parts.push(format!(
            "{errors} {}",
            if errors == 1 { "error" } else { "errors" }
        ));
    }
    parts.join(" · ")
}

/// The error for a job that did not finish as done. The server always sends the reason, so a
/// missing reason is an answer of another shape.
fn failure_reason(message: Option<String>) -> Error {
    match message {
        Some(message) => Error::message(message),
        None => Error::Answer("a job that did not finish as done has no message".to_owned()),
    }
}

/// The word shown for a job status.
fn status_label(status: JobStatus) -> &'static str {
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

/// Refuses a target that is a symbolic link to a file that does not exist. Writing it would replace
/// the link. A link to a file that exists is followed, so the file is written and the link stays.
///
/// # Errors
/// [`Error`] for such a dangling link, and when the target cannot be looked at.
async fn check_output_target(output_name: &str) -> Result<(), Error> {
    if output_name == "-" {
        return Ok(());
    }
    let path = Path::new(output_name);
    let metadata = match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(write_error(path, error)),
    };
    if !metadata.is_symlink() {
        return Ok(());
    }
    match tokio::fs::metadata(path).await {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(Error::message(format!(
            "Could not write {output_name}: it is a symbolic link to a file that does not exist"
        ))),
        Err(error) => Err(write_error(path, error)),
    }
}

/// Writes a download to `output_name`, or to stdout for `-`, and returns the
/// number of bytes written.
///
/// A regular file is written through a temporary file in the same folder and
/// renamed over the target only when the whole body arrived and has been
/// synced to disk, so a failed download leaves the target as it was, and a
/// crash cannot leave an empty file in its place. A symbolic link is followed first, so
/// the file it names is replaced and the link stays. The temporary file takes
/// the permissions of an existing file before any byte is written. Other
/// targets, such as `/dev/stdout`, are written directly.
///
/// # Errors
/// [`Error`] when the target cannot be written or the download stops early.
async fn save_download(
    response: &mut reqwest::Response,
    output_name: &str,
    output: &Output,
) -> Result<u64, Error> {
    if output_name == "-" {
        let mut bytes = 0_u64;
        while let Some(chunk) = response.chunk().await.map_err(download_error)? {
            output.bytes(&chunk)?;
            bytes += chunk.len() as u64;
        }
        return Ok(bytes);
    }
    let path = Path::new(output_name);
    let existing = match tokio::fs::metadata(path).await {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(write_error(path, error)),
    };
    if let Some(metadata) = &existing
        && !metadata.is_file()
    {
        let mut file = tokio::fs::File::create(path)
            .await
            .map_err(|error| write_error(path, error))?;
        return copy_chunks_to(response, &mut file, path).await;
    }

    let (target, permissions) = match existing {
        Some(metadata) => (
            tokio::fs::canonicalize(path)
                .await
                .map_err(|error| write_error(path, error))?,
            Some(metadata.permissions()),
        ),
        None => (path.to_path_buf(), None),
    };
    let folder = match target.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let temporary = tempfile::Builder::new()
        .prefix(".powview-download-")
        .make_in(folder, |candidate| {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(candidate)
        })
        .map_err(|error| write_error(&target, error))?;
    if let Some(permissions) = permissions {
        temporary
            .as_file()
            .set_permissions(permissions)
            .map_err(|error| write_error(&target, error))?;
    }
    let handle = temporary
        .as_file()
        .try_clone()
        .map_err(|error| write_error(&target, error))?;
    let mut file = tokio::fs::File::from_std(handle);
    let bytes = copy_chunks_to(response, &mut file, &target).await?;
    file.sync_all()
        .await
        .map_err(|error| write_error(&target, error))?;
    drop(file);
    temporary
        .persist(&target)
        .map_err(|error| write_error(&target, error.error))?;
    Ok(bytes)
}

/// Copies every chunk of `response` into `file` and flushes it.
///
/// # Errors
/// [`Error`] when the download stops or the file cannot be written.
async fn copy_chunks_to(
    response: &mut reqwest::Response,
    file: &mut tokio::fs::File,
    target: &Path,
) -> Result<u64, Error> {
    let failed = |error| write_error(target, error);
    let mut bytes = 0_u64;
    while let Some(chunk) = response.chunk().await.map_err(download_error)? {
        file.write_all(&chunk).await.map_err(failed)?;
        bytes += chunk.len() as u64;
    }
    file.flush().await.map_err(failed)?;
    Ok(bytes)
}

/// The error for a download that stopped before its last byte. The request
/// error's own message names the full URL, which holds the connection id and
/// the filter text, so only its causes are shown.
fn download_error(error: reqwest::Error) -> Error {
    Error::message(format!(
        "The download stopped early: {}.",
        crate::cli::http::chain(&error)
    ))
}

/// The error for a target that cannot be written.
fn write_error(target: &Path, error: std::io::Error) -> Error {
    Error::Write {
        target: target.display().to_string(),
        error,
    }
}

/// Turns a name into a file name part: runs of anything outside A-Za-z0-9._-
/// become one `_`.
fn safe_file_base(name: &str) -> String {
    let mut out = String::new();
    let mut in_run = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            out.push(ch);
            in_run = false;
        } else if !in_run {
            out.push('_');
            in_run = true;
        }
    }
    out
}

/// `YYYYMMDD-HHmm` in local time.
fn file_stamp() -> String {
    chrono::Local::now().format("%Y%m%d-%H%M").to_string()
}

/// The table export format for a CLI flag.
fn core_table_format(format: crate::cli::args::ExportFormat) -> TableExportFormat {
    use crate::cli::args::ExportFormat as Flag;
    match format {
        Flag::Csv => TableExportFormat::Csv,
        Flag::Json => TableExportFormat::Json,
        Flag::Ndjson => TableExportFormat::Ndjson,
        Flag::Sql => TableExportFormat::Sql,
    }
}

/// The database export format for a CLI flag.
fn core_dump_format(format: DumpFormat) -> BackupFormat {
    match format {
        DumpFormat::Sql => BackupFormat::Sql,
        DumpFormat::SqlGz => BackupFormat::SqlGz,
        DumpFormat::Custom => BackupFormat::Custom,
    }
}

/// The export content for a CLI flag.
fn core_content(content: DumpContent) -> ExportContent {
    match content {
        DumpContent::All => ExportContent::All,
        DumpContent::Schema => ExportContent::Schema,
        DumpContent::Data => ExportContent::Data,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use powview_core::transfer::jobs::JobKind;

    #[test]
    fn file_names_are_sanitized() {
        assert_eq!(safe_file_base("shop"), "shop");
        assert_eq!(safe_file_base("my shop/db"), "my_shop_db");
        assert_eq!(safe_file_base("a...b"), "a...b");
        assert_eq!(safe_file_base("é✓"), "_");
    }

    #[test]
    fn restore_flags_are_one_or_zero() {
        assert_eq!(flag(true), "1");
        assert_eq!(flag(false), "0");
    }

    #[test]
    fn job_progress_names_the_status_size_and_errors() {
        let job = Job {
            id: "j1".to_owned(),
            kind: JobKind::Restore,
            status: JobStatus::Running,
            connection_id: "c1".to_owned(),
            connection_name: "Shop".to_owned(),
            database: "shop".to_owned(),
            format: BackupFormat::Custom,
            content: None,
            atomic: Some(true),
            clean: None,
            created_at: "2026-01-01T00:00:00.000Z".parse().expect("a time"),
            filename: None,
            started_at: None,
            bytes: Some(2048),
            errors: Some(1),
            exit_code: None,
            message: None,
            finished_at: None,
            log: None,
        };
        assert_eq!(
            progress_text("Restoring shop", &job),
            "Restoring shop · Running · 2.0 KB · 1 error"
        );
        assert!(is_active_job(JobStatus::Queued));
        assert!(!is_active_job(JobStatus::Interrupted));
    }

    #[test]
    fn a_failed_job_without_a_message_is_an_answer_of_another_shape() {
        let error = failure_reason(None);
        assert!(matches!(error, Error::Answer(_)), "{error}");
        assert_eq!(
            failure_reason(Some("pg_dump: error: boom".to_owned())).to_string(),
            "pg_dump: error: boom"
        );
    }
}
