//! `/api/jobs` and everything under it.
//!
//! Port of `handleJobsRequest` and `sendFile` in
//! `src/server/jobs-http.server.ts`:
//!
//! ```text
//! GET    /api/jobs              list
//! GET    /api/jobs/:id          one job, with its log
//! POST   /api/jobs/:id/cancel   stop it
//! DELETE /api/jobs/:id          remove a finished job and its files
//! GET    /api/jobs/:id/download the finished export
//! ```
//!
//! The reference mounts one splat route, so this module parses the path itself
//! and keeps its order: an invalid id is a 404 before any credential is
//! checked, a wrong method on a known shape is a 405 with the reference's
//! `Allow` header, and only then are the user and the origin checked.

use axum::Router;
use axum::body::Body;
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::Response;
use axum::routing::any;
use powview_core::jobs::{Job, JobKind, JobStatus, JobSummary};
use powview_core::jobs_http::{RangeResult, parse_range};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::http::error::{ApiError, json_response_with};
use crate::http::principal::require_user;
use crate::http::state::ApiState;
use crate::http::util::{decode_path, empty_response, guard_mutation};
use crate::routes::transfer::no_store;

const JOB_NOT_FOUND: &str = "Job not found.";
const SEE_JOBS_SIGN_IN: &str = "see jobs";
const SEE_JOBS_TOKENS: &str = "Jobs are for signed-in users only. API tokens cannot see them.";
const MANAGE_JOBS_SIGN_IN: &str = "manage jobs";
const MANAGE_JOBS_TOKENS: &str =
    "Jobs are for signed-in users only. API tokens cannot manage them.";
const DOWNLOAD_SIGN_IN: &str = "download a backup";
const DOWNLOAD_TOKENS: &str =
    "Backups are for signed-in users only. API tokens cannot download them.";

/// The group's routes. The exact and splat forms both dispatch here so the
/// reference's 405 bodies (`Allow: GET`, `Allow: GET, DELETE`, …) are kept.
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/jobs", any(dispatch))
        .route("/api/jobs/", any(dispatch))
        .route("/api/jobs/{*splat}", any(dispatch))
}

/// One request under `/api/jobs`.
pub(crate) async fn dispatch(
    State(state): State<ApiState>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let parts = match job_path_parts(uri.path()) {
        Ok(Some(parts)) => parts,
        // TanStack's param decoder answers an empty 400 for a malformed escape.
        Ok(None) | Err(()) => return empty_response(StatusCode::BAD_REQUEST),
    };
    match handle(&state, &uri, &method, &headers, parts).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn handle(
    state: &ApiState,
    uri: &Uri,
    method: &Method,
    headers: &HeaderMap,
    parts: Vec<String>,
) -> Result<Response, ApiError> {
    let jobs = state.jobs();

    if parts.is_empty() {
        if method != Method::GET {
            return Err(method_not_allowed("GET"));
        }
        require_user(headers, state, SEE_JOBS_SIGN_IN, SEE_JOBS_TOKENS).await?;
        let list = jobs.list().await.map_err(internal)?;
        let summaries: Vec<Value> = list
            .iter()
            .map(|job| job_summary_json(job, state.is_loaded_job(&job.id)))
            .collect::<Vec<_>>();
        return json_response_with(&json!({ "jobs": summaries }), StatusCode::OK, no_store());
    }

    let id = &parts[0];
    if !powview_core::jobs::is_job_id(id) {
        return Err(ApiError::not_found(JOB_NOT_FOUND));
    }

    if parts.len() == 1 {
        if method == Method::GET {
            require_user(headers, state, SEE_JOBS_SIGN_IN, SEE_JOBS_TOKENS).await?;
            let Some(job) = jobs.get(id).await.map_err(internal)? else {
                return Err(ApiError::not_found(JOB_NOT_FOUND));
            };
            return json_response_with(
                &json!({ "job": job_json(&job, true, state.is_loaded_job(id)) }),
                StatusCode::OK,
                no_store(),
            );
        }
        if method == Method::DELETE {
            require_user(headers, state, MANAGE_JOBS_SIGN_IN, MANAGE_JOBS_TOKENS).await?;
            guard_mutation(method, headers, uri)?;
            if jobs.get(id).await.map_err(internal)?.is_none() {
                return Err(ApiError::not_found(JOB_NOT_FOUND));
            }
            if !jobs.dismiss(id).await.map_err(internal)? {
                return Err(ApiError::new(
                    StatusCode::CONFLICT,
                    "not_finished",
                    "Only a finished job can be removed.",
                ));
            }
            let mut response = Response::new(Body::empty());
            *response.status_mut() = StatusCode::NO_CONTENT;
            return Ok(response);
        }
        return Err(method_not_allowed("GET, DELETE"));
    }

    if parts.len() != 2 {
        return Err(ApiError::not_found(JOB_NOT_FOUND));
    }
    let action = &parts[1];

    if action == "cancel" {
        if method != Method::POST {
            return Err(method_not_allowed("POST"));
        }
        require_user(headers, state, MANAGE_JOBS_SIGN_IN, MANAGE_JOBS_TOKENS).await?;
        guard_mutation(method, headers, uri)?;
        let Some(cancelled) = jobs.cancel(id).await.map_err(internal)? else {
            return Err(ApiError::not_found(JOB_NOT_FOUND));
        };
        // `cancel` snapshots the record before its writer runs; the reference
        // returns the live object, which the runner may already have updated
        // with bytes, the exit code and its own message. Re-reading gives the
        // same post-cancel state whenever the runner has settled.
        let summary = match jobs.get(id).await.map_err(internal)? {
            Some(job) => job.summary(),
            None => cancelled,
        };
        return json_response_with(
            &json!({ "job": job_summary_json(&summary, state.is_loaded_job(id)) }),
            StatusCode::OK,
            no_store(),
        );
    }

    if action == "download" {
        if method != Method::GET {
            return Err(method_not_allowed("GET"));
        }
        require_user(headers, state, DOWNLOAD_SIGN_IN, DOWNLOAD_TOKENS).await?;
        let Some(job) = jobs.get(id).await.map_err(internal)? else {
            return Err(ApiError::not_found(JOB_NOT_FOUND));
        };
        if job.status != JobStatus::Done || job.kind != JobKind::Export {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "not_ready",
                "This backup is not ready to download.",
            ));
        }
        let Some(found) = jobs.download(id).await.map_err(internal)? else {
            return Err(ApiError::new(
                StatusCode::GONE,
                "file_gone",
                "The backup file is no longer on the server.",
            ));
        };
        return send_file(headers, &found.file, &found.filename).await;
    }

    Err(ApiError::not_found(JOB_NOT_FOUND))
}

/// The path segments under `/api/jobs`, with the splat decoded like the
/// reference's `decodeURIComponent`. `None` for a path outside `/api/jobs`,
/// `Err` for a malformed escape (an empty 400 in the reference).
fn job_path_parts(path: &str) -> Result<Option<Vec<String>>, ()> {
    let Some(rest) = path.strip_prefix("/api/jobs") else {
        return Ok(None);
    };
    let rest = rest.strip_prefix('/').unwrap_or(rest);
    if rest.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let Some(decoded) = decode_path(rest) else {
        return Err(());
    };
    Ok(Some(
        decoded
            .split('/')
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect(),
    ))
}

fn internal(error: powview_core::jobs::JobStoreError) -> ApiError {
    ApiError::Internal(error.to_string())
}

/// 405 with the reference's body text and `Allow` header.
fn method_not_allowed(allow: &str) -> ApiError {
    let mut headers = HeaderMap::new();
    if let Ok(value) = HeaderValue::from_str(allow) {
        headers.insert(header::ALLOW, value);
    }
    ApiError::new(
        StatusCode::METHOD_NOT_ALLOWED,
        "method_not_allowed",
        "Method not allowed.",
    )
    .with_headers(headers)
}

/// One job as the reference's `JSON.stringify` writes it.
///
/// A job this process created keeps its object-literal insertion order: an
/// export appends `startedAt` before `bytes`, a restore appends `bytes` before
/// `startedAt`. A job loaded from `meta.json` is rebuilt by the reference's
/// schema, so it follows the schema's fixed order instead (phase 4D's
/// documented key-order divergence for stored records). `log` is included
/// only when the job has one.
pub(crate) fn job_json(job: &Job, with_log: bool, from_disk: bool) -> Value {
    let mut map = Map::new();
    map.insert("id".to_owned(), Value::String(job.id.clone()));
    map.insert(
        "kind".to_owned(),
        Value::String(job.kind.as_str().to_owned()),
    );
    map.insert(
        "status".to_owned(),
        Value::String(job.status.as_str().to_owned()),
    );
    map.insert(
        "connectionId".to_owned(),
        Value::String(job.connection_id.clone()),
    );
    map.insert(
        "connectionName".to_owned(),
        Value::String(job.connection_name.clone()),
    );
    map.insert("database".to_owned(), Value::String(job.database.clone()));
    map.insert("format".to_owned(), Value::String(job.format.clone()));
    insert_optional_fields(&mut map, job);
    map.insert(
        "createdAt".to_owned(),
        Value::String(job.created_at.clone()),
    );
    if from_disk {
        insert_optional(&mut map, "startedAt", job.started_at.clone());
        insert_optional(&mut map, "finishedAt", job.finished_at.clone());
        insert_optional(&mut map, "bytes", job.bytes);
        insert_optional(&mut map, "errors", job.errors);
        insert_optional(&mut map, "exitCode", job.exit_code);
        insert_optional(&mut map, "message", job.message.clone());
        insert_optional(&mut map, "filename", job.filename.clone());
    } else {
        match job.kind {
            JobKind::Export => {
                insert_optional(&mut map, "filename", job.filename.clone());
                insert_optional(&mut map, "startedAt", job.started_at.clone());
                insert_optional(&mut map, "bytes", job.bytes);
                insert_optional(&mut map, "exitCode", job.exit_code);
            }
            JobKind::Restore => {
                insert_optional(&mut map, "bytes", job.bytes);
                insert_optional(&mut map, "startedAt", job.started_at.clone());
                insert_optional(&mut map, "errors", job.errors);
                insert_optional(&mut map, "exitCode", job.exit_code);
            }
        }
        insert_optional(&mut map, "message", job.message.clone());
        insert_optional(&mut map, "finishedAt", job.finished_at.clone());
    }
    if with_log && let Some(log) = &job.log {
        map.insert("log".to_owned(), Value::String(log.clone()));
    }
    Value::Object(map)
}

/// The fields the reference's schema puts right after `format`.
fn insert_optional_fields(map: &mut Map<String, Value>, job: &Job) {
    if let Some(content) = job.content {
        map.insert(
            "content".to_owned(),
            Value::String(content.as_str().to_owned()),
        );
    }
    if let Some(atomic) = job.atomic {
        map.insert("atomic".to_owned(), Value::Bool(atomic));
    }
    if let Some(clean) = job.clean {
        map.insert("clean".to_owned(), Value::Bool(clean));
    }
}

/// Inserts one optional value, dropping it when absent like `JSON.stringify`
/// drops `undefined`.
fn insert_optional<T: Into<Value>>(map: &mut Map<String, Value>, key: &str, value: Option<T>) {
    if let Some(value) = value {
        map.insert(key.to_owned(), value.into());
    }
}

/// A job without its log, like the reference's `jobSummary`.
pub(crate) fn job_summary_json(job: &JobSummary, from_disk: bool) -> Value {
    let full = Job {
        id: job.id.clone(),
        kind: job.kind,
        status: job.status,
        connection_id: job.connection_id.clone(),
        connection_name: job.connection_name.clone(),
        database: job.database.clone(),
        format: job.format.clone(),
        content: job.content,
        atomic: job.atomic,
        clean: job.clean,
        created_at: job.created_at.clone(),
        started_at: job.started_at.clone(),
        finished_at: job.finished_at.clone(),
        bytes: job.bytes,
        errors: job.errors,
        exit_code: job.exit_code,
        message: job.message.clone(),
        filename: job.filename.clone(),
        log: None,
    };
    job_json(&full, false, from_disk)
}

/// The finished export file, as `sendFile` serves it: whole with 200, one
/// range with 206, or 416 for a range that cannot be served.
async fn send_file(
    headers: &HeaderMap,
    file: &std::path::Path,
    filename: &str,
) -> Result<Response, ApiError> {
    let size = tokio::fs::metadata(file)
        .await
        .map_err(|error| ApiError::Internal(error.to_string()))?
        .len();
    let disposition = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
        .map_err(|error| ApiError::Internal(error.to_string()))?;
    let range = parse_range(
        headers
            .get(header::RANGE)
            .and_then(|value| value.to_str().ok()),
        size,
    );
    if range == RangeResult::Invalid {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
        if let Ok(value) = HeaderValue::from_str(&format!("bytes */{size}")) {
            response.headers_mut().insert(header::CONTENT_RANGE, value);
        }
        return Ok(response);
    }

    let mut base = HeaderMap::new();
    base.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    base.insert(header::CONTENT_DISPOSITION, disposition);
    base.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    base.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    base.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));

    match range {
        RangeResult::Satisfiable(range) => {
            let length = range.end - range.start + 1;
            let mut handle = tokio::fs::File::open(file)
                .await
                .map_err(|error| ApiError::Internal(error.to_string()))?;
            handle
                .seek(std::io::SeekFrom::Start(range.start))
                .await
                .map_err(|error| ApiError::Internal(error.to_string()))?;
            let body = Body::from_stream(tokio_util::io::ReaderStream::new(handle.take(length)));
            if let Ok(value) =
                HeaderValue::from_str(&format!("bytes {}-{}/{}", range.start, range.end, size))
            {
                base.insert(header::CONTENT_RANGE, value);
            }
            if let Ok(value) = HeaderValue::from_str(&length.to_string()) {
                base.insert(header::CONTENT_LENGTH, value);
            }
            let mut response = Response::new(body);
            *response.status_mut() = StatusCode::PARTIAL_CONTENT;
            response.headers_mut().extend(base);
            Ok(response)
        }
        _ => {
            let handle = tokio::fs::File::open(file)
                .await
                .map_err(|error| ApiError::Internal(error.to_string()))?;
            let body = Body::from_stream(tokio_util::io::ReaderStream::new(handle));
            if let Ok(value) = HeaderValue::from_str(&size.to_string()) {
                base.insert(header::CONTENT_LENGTH, value);
            }
            let mut response = Response::new(body);
            *response.status_mut() = StatusCode::OK;
            response.headers_mut().extend(base);
            Ok(response)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(kind: JobKind) -> Job {
        Job {
            id: "11111111-1111-4111-8111-111111111111".to_owned(),
            kind,
            status: JobStatus::Done,
            connection_id: "c1".to_owned(),
            connection_name: "Demo".to_owned(),
            database: "shop".to_owned(),
            format: "sql".to_owned(),
            content: (kind == JobKind::Export).then_some(powview_core::dump::ExportContent::All),
            atomic: (kind == JobKind::Restore).then_some(true),
            clean: (kind == JobKind::Restore).then_some(false),
            created_at: "2026-01-01T00:00:00.000Z".to_owned(),
            started_at: Some("2026-01-01T00:00:01.000Z".to_owned()),
            finished_at: Some("2026-01-01T00:00:02.000Z".to_owned()),
            bytes: Some(10),
            errors: (kind == JobKind::Restore).then_some(0),
            exit_code: Some(0),
            message: None,
            filename: (kind == JobKind::Export).then(|| "shop.sql".to_owned()),
            log: Some("log".to_owned()),
        }
    }

    #[test]
    fn export_jobs_keep_the_reference_key_order() {
        let value = job_json(&job(JobKind::Export), true, false);
        let keys: Vec<&str> = value
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            [
                "id",
                "kind",
                "status",
                "connectionId",
                "connectionName",
                "database",
                "format",
                "content",
                "createdAt",
                "filename",
                "startedAt",
                "bytes",
                "exitCode",
                "finishedAt",
                "log"
            ]
        );
    }

    #[test]
    fn restore_jobs_put_bytes_before_started_at() {
        let value = job_json(&job(JobKind::Restore), true, false);
        let keys: Vec<&str> = value
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            [
                "id",
                "kind",
                "status",
                "connectionId",
                "connectionName",
                "database",
                "format",
                "atomic",
                "clean",
                "createdAt",
                "bytes",
                "startedAt",
                "errors",
                "exitCode",
                "finishedAt",
                "log"
            ]
        );
    }

    #[test]
    fn splat_paths_decode_and_split_like_the_reference() {
        assert_eq!(job_path_parts("/api/jobs").expect("path"), Some(Vec::new()));
        assert_eq!(
            job_path_parts("/api/jobs/").expect("path"),
            Some(Vec::new())
        );
        assert_eq!(
            job_path_parts("/api/jobs/a//b").expect("path"),
            Some(vec!["a".to_owned(), "b".to_owned()])
        );
        assert_eq!(
            job_path_parts("/api/jobs/a%2Fb").expect("path"),
            Some(vec!["a".to_owned(), "b".to_owned()])
        );
        assert_eq!(
            job_path_parts("/api/jobs/%31x").expect("path"),
            Some(vec!["1x".to_owned()])
        );
        assert!(job_path_parts("/api/jobs/%zz").is_err());
        assert_eq!(job_path_parts("/elsewhere").expect("path"), None);
    }
}
