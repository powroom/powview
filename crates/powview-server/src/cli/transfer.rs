//! `powview export`, `powview dump` and `powview restore`.

use std::path::Path;
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::io::AsyncWriteExt as _;

use crate::cli::args::Parsed;
use crate::cli::connections::find_connection_row;
use crate::cli::context::{AuthMode, Context};
use crate::cli::error::Error;
use crate::cli::http::{self, error_message, form_encode, job_download_path, job_path};
use crate::cli::output::{Output, format_bytes, js_number, js_value};

const TABLE_FORMATS: [&str; 4] = ["csv", "json", "ndjson", "sql"];
const EXPORT_CONTENTS: [&str; 3] = ["all", "schema", "data"];
const EXPORT_FORMATS: [&str; 3] = ["sql", "sql-gz", "custom"];

/// `powview export <conn> <table> ...`.
pub(crate) async fn export(
    context: &Context,
    output: &Output,
    parsed: &Parsed,
) -> Result<u8, Error> {
    let values = parsed.positionals(&["conn", "table"])?;
    let (schema, name) = table_ref(&values[1], parsed.string("schema"));
    let format = parsed.string("format").unwrap_or("csv");
    if !TABLE_FORMATS.contains(&format) {
        return Err(Error::message("--format must be csv, json, ndjson or sql."));
    }
    let mut query = String::new();
    for (key, value) in [
        ("connection", values[0].as_str()),
        ("schema", schema.as_str()),
        ("table", name.as_str()),
        ("format", format),
    ] {
        if !query.is_empty() {
            query.push('&');
        }
        query.push_str(&form_encode(key));
        query.push('=');
        query.push_str(&form_encode(value));
    }
    if let Some(where_) = parsed.string("where") {
        query.push_str("&where=");
        query.push_str(&form_encode(where_));
    }
    let path = format!("/api/export/table?{query}");
    let output_name = parsed
        .string("output")
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("{}.{format}", safe_file_base(&name)));

    let mut response = http::open_download(context, &path).await?;
    let bytes = save_body(&mut response, &output_name, output).await?;
    if output_name != "-" {
        output.error_line(&format!("Saved {} ({})", output_name, format_bytes(bytes)));
    }
    Ok(0)
}

/// `powview dump <conn> ...`.
pub(crate) async fn dump(context: &Context, output: &Output, parsed: &Parsed) -> Result<u8, Error> {
    let values = parsed.positionals(&["conn"])?;
    let content = parsed.string("content").unwrap_or("all");
    if !EXPORT_CONTENTS.contains(&content) {
        return Err(Error::message("--content must be all, schema or data."));
    }
    let format = parsed.string("format").unwrap_or("sql");
    if !EXPORT_FORMATS.contains(&format) {
        return Err(Error::message("--format must be sql, sql-gz or custom."));
    }
    let schemas = parsed
        .list("schema")
        .iter()
        .map(|schema| check_no_comma(schema, "--schema"))
        .collect::<Result<Vec<_>, _>>()?;
    let tables = parsed
        .list("table")
        .iter()
        .map(|table| parse_table_arg(table))
        .collect::<Result<Vec<_>, _>>()?;
    if !schemas.is_empty() && !tables.is_empty() {
        return Err(Error::message(
            "Choose --schema or --table, not both. pg_dump cannot combine them.",
        ));
    }

    let found = find_connection_row(context, &values[0], AuthMode::Local).await?;
    let database = parsed
        .string("database")
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| field(&found, "database"));
    let output_name = parsed
        .string("output")
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            format!(
                "{}-{}.{}",
                safe_file_base(&database),
                file_stamp(),
                export_extension(format)
            )
        });

    let mut body = Map::new();
    body.insert("connection".to_owned(), Value::String(field(&found, "id")));
    body.insert("database".to_owned(), Value::String(database.clone()));
    body.insert("content".to_owned(), Value::String(content.to_owned()));
    body.insert("format".to_owned(), Value::String(format.to_owned()));
    if !schemas.is_empty() {
        body.insert(
            "schemas".to_owned(),
            Value::Array(schemas.into_iter().map(Value::String).collect()),
        );
    }
    if !tables.is_empty() {
        body.insert(
            "tables".to_owned(),
            Value::Array(
                tables
                    .into_iter()
                    .map(|(schema, name)| {
                        let mut table = Map::new();
                        table.insert("schema".to_owned(), Value::String(schema));
                        table.insert("name".to_owned(), Value::String(name));
                        Value::Object(table)
                    })
                    .collect(),
            ),
        );
    }
    let created = http::api(
        context,
        "POST",
        "/api/export/database",
        AuthMode::Local,
        Some(&Value::Object(body)),
    )
    .await?;
    let Some(start) = created.get("job") else {
        return Err(Error::message("pow/view did not return a backup job."));
    };
    let job = wait_for_job(context, output, start, &format!("Backing up {database}")).await?;
    if job.get("status").and_then(Value::as_str) != Some("done") {
        for line in job
            .get("log")
            .and_then(Value::as_str)
            .unwrap_or("")
            .split('\n')
        {
            if !line.is_empty() {
                output.error_line(line);
            }
        }
        return Err(Error::message(
            job.get("message")
                .filter(|value| !value.is_null())
                .map(js_value)
                .unwrap_or_else(|| "The backup failed.".to_owned()),
        ));
    }

    let id = field(&job, "id");
    let mut response = http::open_download(context, &job_download_path(&id)).await?;
    let bytes = save_body(&mut response, &output_name, output).await?;
    if output_name != "-" {
        output.error_line(&format!("Saved {} ({})", output_name, format_bytes(bytes)));
    }
    let _ = http::api(context, "DELETE", &job_path(&id), AuthMode::Local, None).await;
    Ok(0)
}

/// `powview restore <conn> <file> ...`.
pub(crate) async fn restore(
    context: &Context,
    output: &Output,
    parsed: &Parsed,
) -> Result<u8, Error> {
    let values = parsed.positionals(&["conn", "file"])?;
    let found = find_connection_row(context, &values[0], AuthMode::Local).await?;
    let database = parsed
        .string("database")
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| field(&found, "database"));
    let atomic = !parsed.boolean("keep-going");
    let clean = parsed.boolean("clean");
    let file = Path::new(&values[1]);

    let metadata = tokio::fs::metadata(file).await.ok();
    if !metadata.is_some_and(|metadata| metadata.is_file()) {
        return Err(Error::message(format!("No file at {}.", values[1])));
    }
    let mut head = [0_u8; 5];
    let read = {
        let mut handle = tokio::fs::File::open(file).await.map_err(Error::Io)?;
        use tokio::io::AsyncReadExt as _;
        handle.read(&mut head).await.map_err(Error::Io)?
    };
    let format = detect_restore_format(&head[..read]);
    if clean && format != "custom" {
        return Err(Error::message(
            "--clean only works with pg_dump custom files.",
        ));
    }
    let mut query = String::new();
    for (key, value) in [
        ("connection", field(&found, "id")),
        ("database", database.clone()),
        ("format", format.to_owned()),
        ("atomic", if atomic { "1" } else { "0" }.to_owned()),
        ("clean", if clean { "1" } else { "0" }.to_owned()),
    ] {
        if !query.is_empty() {
            query.push('&');
        }
        query.push_str(&form_encode(key));
        query.push('=');
        query.push_str(&form_encode(&value));
    }
    let path = format!("/api/import/restore?{query}");
    let response = http::upload_file(context, &path, file).await?;
    if response.status == 401 {
        return Err(Error::message(context.local_key_rejected()));
    }
    let body: Value = serde_json::from_str(&response.text).unwrap_or_else(|_| json!({}));
    if !(200..=299).contains(&response.status) {
        let message = body
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| error_message(response.status, &response.text));
        return Err(Error::message(message));
    }
    let Some(start) = body.get("job") else {
        return Err(Error::message("pow/view did not return a restore job."));
    };
    let job = wait_for_job(context, output, start, &format!("Restoring {database}")).await?;
    for line in job
        .get("log")
        .and_then(Value::as_str)
        .unwrap_or("")
        .split('\n')
    {
        if !line.is_empty() {
            output.error_line(line);
        }
    }
    if job.get("status").and_then(Value::as_str) != Some("done") {
        return Err(Error::message(
            job.get("message")
                .filter(|value| !value.is_null())
                .map(js_value)
                .unwrap_or_else(|| "The restore failed.".to_owned()),
        ));
    }
    let errors = job.get("errors").and_then(Value::as_f64).unwrap_or(0.0);
    if errors > 0.0 {
        output.error_line(&format!(
            "Restore finished with {} {}.",
            js_number(errors),
            if errors == 1.0 { "error" } else { "errors" }
        ));
        return Ok(1);
    }
    output.error_line(&format!("Restored {} into {database}.", values[1]));
    Ok(0)
}

/// Shows job progress on stderr and returns the finished job.
async fn wait_for_job(
    context: &Context,
    output: &Output,
    start: &Value,
    label: &str,
) -> Result<Value, Error> {
    let mut job = start.clone();
    let mut detail: Option<Value> = None;
    let mut last = String::new();
    loop {
        let status = job.get("status").and_then(Value::as_str).unwrap_or("");
        let mut parts = vec![label.to_owned(), status_label(status).to_owned()];
        if let Some(bytes) = job.get("bytes").and_then(Value::as_f64)
            && bytes != 0.0
        {
            parts.push(format_bytes(bytes.max(0.0) as u64));
        }
        if let Some(errors) = job.get("errors").and_then(Value::as_f64)
            && errors != 0.0
        {
            parts.push(format!(
                "{} {}",
                js_number(errors),
                if errors == 1.0 { "error" } else { "errors" }
            ));
        }
        let text = parts.join(" · ");
        let key = if output.stderr_is_terminal() {
            text.clone()
        } else {
            status.to_owned()
        };
        if key != last {
            last = key;
            if output.stderr_is_terminal() {
                output.progress(&text);
            } else {
                output.error_line(&text);
            }
        }
        if !is_active(status) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(750)).await;
        let answer = http::api(
            context,
            "GET",
            &job_path(&field(&job, "id")),
            AuthMode::Local,
            None,
        )
        .await?;
        job = answer.get("job").cloned().unwrap_or(Value::Null);
        detail = Some(job.clone());
    }
    if output.stderr_is_terminal() {
        output.progress_done();
    }
    if detail.is_none() {
        let answer = http::api(
            context,
            "GET",
            &job_path(&field(&job, "id")),
            AuthMode::Local,
            None,
        )
        .await?;
        detail = answer.get("job").cloned();
    }
    Ok(detail.unwrap_or(job))
}

fn is_active(status: &str) -> bool {
    matches!(status, "uploading" | "queued" | "running")
}

fn status_label(status: &str) -> &'static str {
    match status {
        "uploading" => "Uploading",
        "queued" => "Queued",
        "running" => "Running",
        "done" => "Done",
        "failed" => "Failed",
        "cancelled" => "Cancelled",
        "interrupted" => "Interrupted",
        // `Array.prototype.join` renders an unknown label (undefined) as an
        // empty string.
        _ => "",
    }
}

/// Streams a response body to a file, or to stdout for `-`.
async fn save_body(
    response: &mut reqwest::Response,
    output_name: &str,
    output: &Output,
) -> Result<u64, Error> {
    let to_stdout = output_name == "-";
    let mut bytes = 0_u64;
    if to_stdout {
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| Error::message(error.to_string()))?
        {
            output.bytes(&chunk);
            bytes += chunk.len() as u64;
        }
        return Ok(bytes);
    }
    let mut file = tokio::fs::File::create(output_name)
        .await
        .map_err(|error| file_error(output_name, &error))?;
    let result: Result<(), Error> = async {
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| Error::message(error.to_string()))?
        {
            file.write_all(&chunk).await.map_err(Error::Io)?;
            bytes += chunk.len() as u64;
        }
        file.flush().await.map_err(Error::Io)?;
        Ok(())
    }
    .await;
    if let Err(error) = result {
        let _ = file.shutdown().await;
        let _ = tokio::fs::remove_file(output_name).await;
        return Err(error);
    }
    let _ = file.shutdown().await;
    Ok(bytes)
}

fn file_error(path: &str, error: &std::io::Error) -> Error {
    Error::message(crate::cli::context::bun_file_error(error, Path::new(path)))
}

/// `tableRef` for the export command.
fn table_ref(argument: &str, schema_flag: Option<&str>) -> (String, String) {
    if let Some(schema) = schema_flag {
        return (schema.to_owned(), argument.to_owned());
    }
    match argument.split_once('.') {
        Some((schema, name)) => (schema.to_owned(), name.to_owned()),
        None => ("public".to_owned(), argument.to_owned()),
    }
}

/// `--table` takes `schema.table`; the first dot separates.
fn parse_table_arg(item: &str) -> Result<(String, String), Error> {
    let Some(dot) = item.find('.') else {
        return Err(Error::message(format!(
            "--table takes schema.table (got \"{item}\")."
        )));
    };
    if dot == 0 || dot == item.len() - 1 {
        return Err(Error::message(format!(
            "--table takes schema.table (got \"{item}\")."
        )));
    }
    Ok((
        check_no_comma(&item[..dot], "--table")?,
        check_no_comma(&item[dot + 1..], "--table")?,
    ))
}

fn check_no_comma(value: &str, flag: &str) -> Result<String, Error> {
    if value.contains(',') {
        return Err(Error::message(format!(
            "{flag} names cannot contain a comma."
        )));
    }
    Ok(value.to_owned())
}

/// `safeFileBase`: runs of anything outside A-Za-z0-9._- become one `_`.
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

fn export_extension(format: &str) -> &'static str {
    match format {
        "custom" => "dump",
        "sql-gz" => "sql.gz",
        _ => "sql",
    }
}

fn detect_restore_format(head: &[u8]) -> &'static str {
    if head.starts_with(b"PGDMP") {
        "custom"
    } else if head.starts_with(&[0x1f, 0x8b]) {
        "sql-gz"
    } else {
        "sql"
    }
}

fn field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .map(js_value)
        .unwrap_or_else(|| "undefined".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_arguments_use_the_first_dot() {
        assert_eq!(
            parse_table_arg("analytics.page_views").unwrap(),
            ("analytics".to_owned(), "page_views".to_owned())
        );
        assert_eq!(
            parse_table_arg("a.b.c").unwrap(),
            ("a".to_owned(), "b.c".to_owned())
        );
        for bad in ["", "table", ".name", "schema."] {
            assert!(parse_table_arg(bad).is_err(), "{bad}");
        }
        assert_eq!(
            parse_table_arg("a,b.c").unwrap_err().to_string(),
            "--table names cannot contain a comma."
        );
    }

    #[test]
    fn file_names_are_sanitized_like_the_reference() {
        assert_eq!(safe_file_base("shop"), "shop");
        assert_eq!(safe_file_base("my shop/db"), "my_shop_db");
        assert_eq!(safe_file_base("a...b"), "a...b");
        assert_eq!(safe_file_base("é✓"), "_");
    }

    #[test]
    fn extensions_and_restore_magic_match() {
        assert_eq!(export_extension("sql"), "sql");
        assert_eq!(export_extension("sql-gz"), "sql.gz");
        assert_eq!(export_extension("custom"), "dump");
        assert_eq!(detect_restore_format(b"PGDMP"), "custom");
        assert_eq!(detect_restore_format(&[0x1f, 0x8b, 0x08]), "sql-gz");
        assert_eq!(detect_restore_format(b"-- x"), "sql");
    }
}
