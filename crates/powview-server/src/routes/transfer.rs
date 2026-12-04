//! The backup, restore and whole-table transfer routes.
//!
//! Port of `src/server/jobs-http.server.ts`'s export/restore handlers and of
//! `handleExportRequest` in `src/server/export.server.ts`:
//!
//! * `POST /api/export/database` starts a database backup job (202 with its
//!   summary, already `running` when a slot is free).
//! * `POST /api/import/restore` streams the upload into the job's file, then
//!   queues the restore.
//! * `GET /api/export/table` streams one table (the CLI's `export`).
//!
//! A method the reference route does not implement falls through to the SPA
//! document, exactly as TanStack Start does; only `/api/jobs` answers a JSON
//! 405 for its own methods.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::Response;
use axum::routing::any;
use http_body::{Body as _, Frame};
use powview_core::data::{Filter, FilterOperator, Sort, SortDirection, TableView};
use powview_core::dump::{
    DatabaseExportRequest, ExportContent, ExportFormat, ExportTable, PG_DUMP_MISSING_MESSAGE,
    locate_pg_dump, parse_export_params, pg_dump_version,
};
use powview_core::export::{ExportError, TableExportFormat, TableExportRequest};
use powview_core::jobs::{BegunRestore, RestoreJobInput};
use powview_core::restore::{
    PgTool, RESTORE_SNIFF_BYTES, RestoreFormat, UploadError, parse_restore_params, receive_upload,
    require_tool, restore_format_mismatch, restore_limit_mb, target_predates_transaction_timeout,
    tool_for,
};
use powview_core::store::StoreError;
use powview_core::text::javascript_length;
use powview_core::token::Principal;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;

use crate::http::error::{ApiError, json_response_with};
use crate::http::principal::{authenticate_parts, require_user};
use crate::http::state::ApiState;
use crate::http::util::{guard_mutation, guard_origin, query_pairs, query_param, read_json};
use crate::routes::frontend;
use crate::routes::jobs::job_summary_json;

/// The 401 action name for the database export, like `EXPORT_SIGN_IN`.
const EXPORT_SIGN_IN: &str = "export a database";
/// The 403 text for API tokens, like `EXPORT_TOKENS`.
const EXPORT_TOKENS: &str =
    "Database exports are for signed-in users only. API tokens cannot export.";
/// The 401 text for a table export without any credentials.
const TABLE_SIGN_IN: &str = "Sign in, or send the local key.";
/// The 403 text for API tokens on the table export.
const TABLE_TOKENS: &str = "API tokens and AI agents cannot export whole tables. Sign in to pow/view, or use the local key.";

/// A `Cache-Control: no-store` header map for the job responses.
pub(crate) fn no_store() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers
}

/// The group's routes.
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/export/database", any(export_database_dispatch))
        .route("/api/export/database/status", any(export_database_status))
        .route("/api/import/restore", any(restore_dispatch))
        .route("/api/export/table", any(export_table_dispatch))
}

// ---------------------------------------------------------------------------
// GET /api/export/database/status
// ---------------------------------------------------------------------------

/// Whether pg_dump is available, and its version. Like the reference, this
/// needs a signed-in user and answers 500s as JSON, never as a throw.
async fn export_database_status(
    State(state): State<ApiState>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    if method != Method::GET {
        return frontend::document_response(state.assets(), &method, StatusCode::OK);
    }
    match export_database_status_inner(&state, &headers).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn export_database_status_inner(
    state: &ApiState,
    headers: &HeaderMap,
) -> Result<Response, ApiError> {
    require_user(headers, state, EXPORT_SIGN_IN, EXPORT_TOKENS).await?;
    let pg_dump = locate_pg_dump();
    let version = match pg_dump {
        Some(binary) => pg_dump_version(&binary).await,
        None => None,
    };
    json_response_with(
        &json!({ "available": version.is_some(), "version": version }),
        StatusCode::OK,
        no_store(),
    )
}

// ---------------------------------------------------------------------------
// POST /api/export/database
// ---------------------------------------------------------------------------

async fn export_database_dispatch(
    State(state): State<ApiState>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if method != Method::POST {
        return frontend::document_response(state.assets(), &method, StatusCode::OK);
    }
    match export_database(state, uri, method, headers, body).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn export_database(
    state: ApiState,
    uri: Uri,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    require_user(&headers, &state, EXPORT_SIGN_IN, EXPORT_TOKENS).await?;
    // The reference authenticates first and runs the mutation guard second.
    guard_mutation(&method, &headers, &uri)?;
    let value = read_json(&headers, body).await?;
    let body = validate_export_body(&value)?;
    let request = body.into_request()?;
    let connection = load_connection(&request.connection).await?;
    let Some(pg_dump) = locate_pg_dump() else {
        return Err(ApiError::new(
            StatusCode::NOT_IMPLEMENTED,
            "pg_dump_missing",
            PG_DUMP_MISSING_MESSAGE,
        ));
    };
    let summary = state
        .jobs()
        .create_export(powview_core::jobs::ExportJobInput {
            connection,
            database: request.database.clone(),
            request,
            pg_dump,
        })
        .await
        .map_err(|error| ApiError::Internal(error.to_string()))?;
    json_response_with(
        &json!({ "job": job_summary_json(&summary, false) }),
        StatusCode::ACCEPTED,
        no_store(),
    )
}

// ---------------------------------------------------------------------------
// POST /api/import/restore
// ---------------------------------------------------------------------------

async fn restore_dispatch(
    State(state): State<ApiState>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if method != Method::POST {
        return frontend::document_response(state.assets(), &method, StatusCode::OK);
    }
    match restore(state, uri, headers, body).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn restore(
    state: ApiState,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    require_user(
        &headers,
        &state,
        "restore a database",
        "Restore is for signed-in users only. API tokens cannot restore.",
    )
    .await?;
    // `checkOrigin`: only a request carrying the session cookie is origin-checked.
    if crate::http::util::read_cookie(&headers, powview_core::session::SESSION_COOKIE).is_some() {
        guard_origin(&headers, &uri)?;
    }
    let params = parse_restore_params(&query_pairs(&uri))
        .map_err(|error| ApiError::new(StatusCode::BAD_REQUEST, error.code(), error.message()))?;
    let connection = load_connection(&params.connection).await?;
    if connection.read_only {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "read_only",
            "This connection is read-only.",
        ));
    }
    let limit_mb = restore_limit_mb();
    check_declared_size(&headers, limit_mb)?;
    let legacy =
        target_predates_transaction_timeout(state.pools(), &connection.id, &params.database).await;
    let format = params.format;
    let drop_timeout = legacy && format != RestoreFormat::Custom;
    let binary = require_tool(tool_for(format)).map_err(tool_error)?;
    let psql = if legacy && format == RestoreFormat::Custom {
        Some(require_tool(PgTool::Psql).map_err(tool_error)?)
    } else {
        None
    };
    let begun = state
        .jobs()
        .begin_restore(RestoreJobInput {
            connection,
            params,
            binary,
            psql,
        })
        .await
        .map_err(|error| ApiError::Internal(error.to_string()))?;
    finish_upload(state, headers, body, begun, format, limit_mb, drop_timeout).await
}

/// Streams the request body into the job's file, then queues the restore.
async fn finish_upload(
    state: ApiState,
    headers: HeaderMap,
    body: Body,
    begun: BegunRestore,
    format: RestoreFormat,
    limit_mb: f64,
    drop_timeout: bool,
) -> Result<Response, ApiError> {
    let id = begun.job.id.clone();
    let (upload, disconnected) = if request_has_body(&headers) {
        let disconnected = Arc::new(AtomicBool::new(false));
        let mut reader = BodyReader::new(body, Arc::clone(&disconnected));
        let result = match format {
            // The reference's format guard runs on the compressed stream,
            // before the gunzip stage. Core's gzip reader decompresses first,
            // so a plain file called `sql-gz` would report "damaged" instead
            // of the format mismatch; sniffing the first bytes here keeps the
            // reference's message.
            RestoreFormat::SqlGz => {
                receive_gunzipped_upload(
                    &mut reader,
                    &begun.file,
                    limit_mb,
                    drop_timeout,
                    &begun.cancel,
                )
                .await
            }
            _ => {
                receive_upload(
                    &mut reader,
                    &begun.file,
                    format,
                    limit_mb,
                    drop_timeout,
                    &begun.cancel,
                )
                .await
            }
        };
        (result, disconnected)
    } else {
        (
            Err(UploadError::BadRequest {
                message: "The request has no file.".to_owned(),
            }),
            Arc::new(AtomicBool::new(false)),
        )
    };

    if let Err(error) = upload {
        let (response, message) = upload_failure(error, disconnected.load(Ordering::SeqCst));
        let _ = state.jobs().upload_failed(&id, &message).await;
        return Err(response);
    }

    // The reference records the size on disk, which is the decompressed size
    // for a gzipped upload.
    let size = match tokio::fs::metadata(&begun.file).await {
        Ok(metadata) => metadata.len(),
        Err(error) => {
            let message = error.to_string();
            let _ = state.jobs().upload_failed(&id, &message).await;
            return Err(ApiError::Internal(message));
        }
    };
    let job = match state.jobs().upload_complete(&id, size).await {
        Ok(job) => job,
        Err(error) => {
            let message = error.to_string();
            let _ = state.jobs().upload_failed(&id, &message).await;
            return Err(ApiError::Internal(message));
        }
    };
    json_response_with(
        &json!({ "job": job.as_ref().map(|job| job_summary_json(job, false)) }),
        StatusCode::ACCEPTED,
        no_store(),
    )
}

/// Sniffs a `sql-gz` upload like the reference's guard, then hands the whole
/// stream (prefix included) to the core receiver.
async fn receive_gunzipped_upload(
    reader: &mut BodyReader,
    file: &std::path::Path,
    limit_mb: f64,
    drop_timeout: bool,
    cancel: &powview_core::run::CancelFlag,
) -> Result<u64, UploadError> {
    let mut head = Vec::with_capacity(RESTORE_SNIFF_BYTES);
    let mut buffer = [0_u8; RESTORE_SNIFF_BYTES];
    while head.len() < RESTORE_SNIFF_BYTES {
        let want = RESTORE_SNIFF_BYTES - head.len();
        let read = tokio::select! {
            () = cancel.cancelled() => return Err(UploadError::Cancelled),
            read = tokio::io::AsyncReadExt::read(reader, &mut buffer[..want]) => {
                read.map_err(|error| UploadError::Io { error })?
            }
        };
        if read == 0 {
            break;
        }
        head.extend_from_slice(&buffer[..read]);
    }
    if head.is_empty() {
        return Err(UploadError::BadRequest {
            message: "The file is empty.".to_owned(),
        });
    }
    if let Some(message) = restore_format_mismatch(&head, RestoreFormat::SqlGz) {
        return Err(UploadError::BadRequest { message });
    }
    let mut chained = PrefixReader::new(head, reader);
    receive_upload(
        &mut chained,
        file,
        RestoreFormat::SqlGz,
        limit_mb,
        drop_timeout,
        cancel,
    )
    .await
}

/// A reader that serves a few already-read bytes before the rest of a stream.
struct PrefixReader<R> {
    prefix: Vec<u8>,
    offset: usize,
    inner: R,
}

impl<R> PrefixReader<R> {
    fn new(prefix: Vec<u8>, inner: R) -> Self {
        Self {
            prefix,
            offset: 0,
            inner,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for PrefixReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.offset < self.prefix.len() {
            let available = self.prefix.len() - self.offset;
            let length = available.min(buffer.remaining());
            let start = self.offset;
            buffer.put_slice(&self.prefix[start..start + length]);
            self.offset += length;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(context, buffer)
    }
}

/// The response and the text `uploadFailed` stores for one upload error.
fn upload_failure(error: UploadError, disconnected: bool) -> (ApiError, String) {
    if disconnected && matches!(error, UploadError::Io { .. }) {
        let message = "The upload was cancelled.".to_owned();
        return (
            ApiError::new(StatusCode::BAD_REQUEST, "aborted", message.clone()),
            message,
        );
    }
    let message = error.message();
    let response = match &error {
        UploadError::BadRequest { .. } => {
            ApiError::new(StatusCode::BAD_REQUEST, "invalid_request", message.clone())
        }
        UploadError::TooLarge { .. } => {
            ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "too_large", message.clone())
        }
        UploadError::Cancelled => {
            ApiError::new(StatusCode::BAD_REQUEST, "aborted", message.clone())
        }
        UploadError::Io { .. } => ApiError::Internal(message.clone()),
    };
    (response, message)
}

fn tool_error(error: powview_core::restore::RequireToolError) -> ApiError {
    ApiError::new(StatusCode::NOT_IMPLEMENTED, error.code(), error.message())
}

/// Whether the request carries a body at all. Bun gives `request.body` `null`
/// for a request with no `Content-Length` and no chunked encoding.
fn request_has_body(headers: &HeaderMap) -> bool {
    if let Some(value) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
    {
        return powview_core::config::js_number(value) > 0.0;
    }
    headers.contains_key(header::TRANSFER_ENCODING)
}

/// Refuses an upload whose declared `Content-Length` is over the limit, before
/// anything is read, like `checkDeclaredSize`.
fn check_declared_size(headers: &HeaderMap, limit_mb: f64) -> Result<(), ApiError> {
    let Some(value) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
    else {
        return Ok(());
    };
    let declared = powview_core::config::js_number(value);
    if declared.is_finite() && declared > limit_mb * 1024.0 * 1024.0 {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "too_large",
            format!(
                "The file is larger than {limit_mb} MB. Set POWVIEW_MAX_RESTORE_MB to allow more."
            ),
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// GET /api/export/table
// ---------------------------------------------------------------------------

async fn export_table_dispatch(
    State(state): State<ApiState>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    headers: HeaderMap,
) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return frontend::document_response(state.assets(), &method, StatusCode::OK);
    }
    let head = method == Method::HEAD;
    match export_table(state, uri, headers, head).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn export_table(
    state: ApiState,
    uri: Uri,
    headers: HeaderMap,
    head: bool,
) -> Result<Response, ApiError> {
    // The reference guards the origin before it authenticates.
    guard_origin(&headers, &uri)?;
    let Some(principal) = authenticate_parts(&headers, false, &state).await? else {
        return Err(ApiError::unauthenticated(TABLE_SIGN_IN));
    };
    if !matches!(principal, Principal::User { .. }) {
        return Err(ApiError::forbidden(TABLE_TOKENS));
    }
    let query = parse_table_query(&uri)?;
    let connection = find_connection(&query.connection).await?;
    let database = query
        .database
        .clone()
        .unwrap_or_else(|| connection.database.clone());
    let pooled = state
        .pools()
        .pool_for_connection(&connection, Some(&database))
        .await
        .map_err(|error| ApiError::Internal(error.to_string()))?;
    let request = TableExportRequest {
        schema: query.schema,
        table: query.table,
        format: query.format,
        view: query.view,
    };
    stream_table(pooled, request, head).await
}

/// One validated table export request, like `TableExportRequest` in the
/// reference's `export.server.ts`.
struct TableExportQuery {
    connection: String,
    database: Option<String>,
    schema: String,
    table: String,
    format: TableExportFormat,
    view: TableView,
}

fn parse_table_query(uri: &Uri) -> Result<TableExportQuery, ApiError> {
    let required = |name: &str| {
        query_param(uri, name).ok_or_else(|| ApiError::bad_request(format!("{name} is required.")))
    };
    let format_text = required("format")?;
    let Some(format) = TableExportFormat::parse(&format_text) else {
        return Err(ApiError::bad_request(
            "format must be csv, json, ndjson or sql.",
        ));
    };
    let where_clause = query_param(uri, "where");
    let search = query_param(uri, "q");
    if let Some(text) = &where_clause
        && javascript_length(text) > 10_000
    {
        return Err(ApiError::bad_request(
            "where is longer than 10000 characters.",
        ));
    }
    if let Some(text) = &search
        && javascript_length(text) > 1_000
    {
        return Err(ApiError::bad_request("q is longer than 1000 characters."));
    }
    let filters = match json_param(uri, "filters")? {
        Some(value) => parse_filters(&value)?,
        None => Vec::new(),
    };
    let sort = match json_param(uri, "sort")? {
        Some(value) => parse_sorts(&value)?,
        None => Vec::new(),
    };
    Ok(TableExportQuery {
        connection: required("connection")?,
        database: query_param(uri, "database"),
        schema: required("schema")?,
        table: required("table")?,
        format,
        view: TableView {
            filters,
            where_clause,
            search,
            sort,
        },
    })
}

fn json_param(uri: &Uri, name: &str) -> Result<Option<Value>, ApiError> {
    let Some(raw) = query_param(uri, name) else {
        return Ok(None);
    };
    serde_json::from_str(&raw)
        .map(Some)
        .map_err(|_| ApiError::bad_request(format!("{name} is not valid JSON.")))
}

fn parse_filters(value: &Value) -> Result<Vec<Filter>, ApiError> {
    let Value::Array(items) = value else {
        return Err(ApiError::bad_request(format!(
            "filters: Invalid input: expected array, received {}",
            received_value(value)
        )));
    };
    let mut filters = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let Value::Object(object) = item else {
            return Err(ApiError::bad_request(format!(
                "filters.{index}: Invalid input: expected object, received {}",
                received_value(item)
            )));
        };
        let column = required_string(object, "column", &format!("filters.{index}"))?;
        let op = match object.get("op") {
            Some(Value::String(op)) => filter_operator(op).ok_or_else(|| {
                ApiError::bad_request(format!(
                    "filters.{index}.op: {}",
                    enum_message(&FILTER_OPERATORS)
                ))
            })?,
            _ => {
                return Err(ApiError::bad_request(format!(
                    "filters.{index}.op: {}",
                    enum_message(&FILTER_OPERATORS)
                )));
            }
        };
        let value = match object.get("value") {
            None => None,
            Some(Value::String(value)) => Some(value.clone()),
            Some(other) => {
                return Err(ApiError::bad_request(format!(
                    "filters.{index}.value: Invalid input: expected string, received {}",
                    received_value(other)
                )));
            }
        };
        filters.push(Filter { column, op, value });
    }
    if filters.len() > 100 {
        return Err(ApiError::bad_request(
            "filters: Too big: expected array to have <=100 items",
        ));
    }
    Ok(filters)
}

fn parse_sorts(value: &Value) -> Result<Vec<Sort>, ApiError> {
    let Value::Array(items) = value else {
        return Err(ApiError::bad_request(format!(
            "sort: Invalid input: expected array, received {}",
            received_value(value)
        )));
    };
    let mut sorts = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let Value::Object(object) = item else {
            return Err(ApiError::bad_request(format!(
                "sort.{index}: Invalid input: expected object, received {}",
                received_value(item)
            )));
        };
        let column = required_string(object, "column", &format!("sort.{index}"))?;
        let direction = match object.get("direction") {
            Some(Value::String(direction)) => match direction.as_str() {
                "asc" => SortDirection::Asc,
                "desc" => SortDirection::Desc,
                _ => {
                    return Err(ApiError::bad_request(format!(
                        "sort.{index}.direction: {}",
                        enum_message(&["asc", "desc"])
                    )));
                }
            },
            _ => {
                return Err(ApiError::bad_request(format!(
                    "sort.{index}.direction: {}",
                    enum_message(&["asc", "desc"])
                )));
            }
        };
        sorts.push(Sort { column, direction });
    }
    if sorts.len() > 20 {
        return Err(ApiError::bad_request(
            "sort: Too big: expected array to have <=20 items",
        ));
    }
    Ok(sorts)
}

fn required_string(object: &Map<String, Value>, key: &str, path: &str) -> Result<String, ApiError> {
    match object.get(key) {
        None => Err(ApiError::bad_request(format!(
            "{path}.{key}: Invalid input: expected string, received undefined"
        ))),
        Some(Value::String(value)) => Ok(value.clone()),
        Some(other) => Err(ApiError::bad_request(format!(
            "{path}.{key}: Invalid input: expected string, received {}",
            received_value(other)
        ))),
    }
}

const FILTER_OPERATORS: [&str; 13] = [
    "eq",
    "neq",
    "gt",
    "gte",
    "lt",
    "lte",
    "contains",
    "not_contains",
    "starts_with",
    "ends_with",
    "in",
    "is_null",
    "not_null",
];

fn filter_operator(value: &str) -> Option<FilterOperator> {
    Some(match value {
        "eq" => FilterOperator::Eq,
        "neq" => FilterOperator::Neq,
        "gt" => FilterOperator::Gt,
        "gte" => FilterOperator::Gte,
        "lt" => FilterOperator::Lt,
        "lte" => FilterOperator::Lte,
        "contains" => FilterOperator::Contains,
        "not_contains" => FilterOperator::NotContains,
        "starts_with" => FilterOperator::StartsWith,
        "ends_with" => FilterOperator::EndsWith,
        "in" => FilterOperator::In,
        "is_null" => FilterOperator::IsNull,
        "not_null" => FilterOperator::NotNull,
        _ => return None,
    })
}

/// `Invalid option: expected one of "a"|"b"`, like the reference schema.
fn enum_message(values: &[&str]) -> String {
    let list = values
        .iter()
        .map(|value| format!("\"{value}\""))
        .collect::<Vec<_>>()
        .join("|");
    if values.len() == 1 {
        format!("Invalid input: expected {list}")
    } else {
        format!("Invalid option: expected one of {list}")
    }
}

/// What a schema error calls the received JSON value.
fn received_value(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

// ---------------------------------------------------------------------------
// Streaming one table
// ---------------------------------------------------------------------------

/// A body item: bytes, or the error that ended the export.
type ExportItem = Result<Bytes, ApiError>;

async fn stream_table(
    pooled: powview_core::pool::Pooled,
    request: TableExportRequest,
    head: bool,
) -> Result<Response, ApiError> {
    let pool = pooled.pool().clone();
    let format = request.format;
    let table = request.table.clone();
    let (sender, mut receiver) = mpsc::channel::<ExportItem>(4);
    tokio::spawn(async move {
        let mut writer = ChannelWriter::new(sender.clone());
        let result = powview_core::export::export_table(&pool, &request, &mut writer).await;
        drop(writer);
        if let Err(error) = result {
            let _ = sender.send(Err(export_error(error))).await;
        }
    });
    match receiver.recv().await {
        // A HEAD request gets the headers the reference sends: an empty body
        // with an explicit `Content-Length: 0`.
        Some(Ok(_first)) if head => Ok(export_response(format, &table, Body::empty(), true)),
        Some(Ok(first)) => Ok(export_response(
            format,
            &table,
            Body::new(ExportBody {
                first: Some(first),
                receiver,
                label: table.clone(),
            }),
            false,
        )),
        Some(Err(error)) => Err(error),
        // Nothing was written at all (`ndjson` with no rows): the reference
        // sends `Content-Length: 0`.
        None => Ok(export_response(format, &table, Body::empty(), false)),
    }
}

fn export_response(format: TableExportFormat, table: &str, body: Body, head: bool) -> Response {
    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    if head {
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
    }
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(format.content_type()),
    );
    let disposition = format!(
        "attachment; filename=\"{}\"",
        powview_core::export::export_file_name(table, format.ext())
    );
    if let Ok(value) = HeaderValue::from_str(&disposition) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        axum::http::HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    response
}

/// Maps an export failure like `handleExportRequest`: a missing relation is a
/// 404, a rejected view a 400, a PostgreSQL error a 400 `query_failed`, and
/// anything else a 500.
fn export_error(error: ExportError) -> ApiError {
    if let ExportError::Data(powview_core::data::DataError::RelationNotFound(message)) = &error {
        return ApiError::not_found(message.clone());
    }
    if let ExportError::Data(data) = &error
        && matches!(
            data,
            powview_core::data::DataError::UnknownColumn(_)
                | powview_core::data::DataError::Literal(_)
        )
    {
        return ApiError::bad_request(error.message());
    }
    if error.is_pg_error() {
        return ApiError::new(StatusCode::BAD_REQUEST, "query_failed", error.message());
    }
    ApiError::Internal(error.message())
}

/// The HTTP body for a streaming export: the first chunk already received,
/// then the channel. An error after the head is logged and aborts the body,
/// like the reference's `controller.error`.
struct ExportBody {
    first: Option<Bytes>,
    receiver: mpsc::Receiver<ExportItem>,
    label: String,
}

impl http_body::Body for ExportBody {
    type Data = Bytes;
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        if let Some(first) = self.first.take() {
            return Poll::Ready(Some(Ok(Frame::data(first))));
        }
        match self.receiver.poll_recv(context) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Ready(Some(Ok(bytes))) => Poll::Ready(Some(Ok(Frame::data(bytes)))),
            Poll::Ready(Some(Err(error))) => {
                tracing::error!("[powview] export of {} failed: {error}", self.label);
                Poll::Ready(Some(Err(Box::new(std::io::Error::other(
                    error.to_string(),
                )))))
            }
        }
    }
}

/// The pending `reserve_owned` future of a [`ChannelWriter`].
type ReserveFuture = Pin<
    Box<
        dyn Future<Output = Result<mpsc::OwnedPermit<ExportItem>, mpsc::error::SendError<()>>>
            + Send,
    >,
>;

/// An `AsyncWrite` that frames each write into the response channel, waiting
/// for capacity so a slow client slows `export_table` down.
struct ChannelWriter {
    sender: mpsc::Sender<ExportItem>,
    reserve: Option<ReserveFuture>,
}

impl ChannelWriter {
    fn new(sender: mpsc::Sender<ExportItem>) -> Self {
        Self {
            sender,
            reserve: None,
        }
    }
}

impl AsyncWrite for ChannelWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if buffer.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if self.reserve.is_none() {
            let sender = self.sender.clone();
            self.reserve = Some(Box::pin(sender.reserve_owned()));
        }
        let Some(reserve) = self.reserve.as_mut() else {
            return Poll::Ready(Err(std::io::Error::other(
                "the export stream lost its reservation",
            )));
        };
        let permit = match reserve.as_mut().poll(context) {
            Poll::Ready(Ok(permit)) => permit,
            Poll::Ready(Err(_)) => {
                self.reserve = None;
                return Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "the export stream closed",
                )));
            }
            Poll::Pending => return Poll::Pending,
        };
        self.reserve = None;
        let length = buffer.len();
        permit.send(Ok(Bytes::copy_from_slice(buffer)));
        Poll::Ready(Ok(length))
    }

    fn poll_flush(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        _context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// The request body as an `AsyncRead`, flagging a source error (a client that
/// went away) so the route can report it as a cancelled upload.
struct BodyReader {
    body: Pin<Box<Body>>,
    current: Option<Bytes>,
    done: bool,
    disconnected: Arc<AtomicBool>,
}

impl BodyReader {
    fn new(body: Body, disconnected: Arc<AtomicBool>) -> Self {
        Self {
            body: Box::pin(body),
            current: None,
            done: false,
            disconnected,
        }
    }
}

impl AsyncRead for BodyReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        loop {
            if let Some(current) = self.current.as_mut() {
                if current.is_empty() {
                    self.current = None;
                } else {
                    let length = current.len().min(buffer.remaining());
                    let rest = current.split_off(length);
                    buffer.put_slice(current);
                    self.current = Some(rest);
                    return Poll::Ready(Ok(()));
                }
            }
            if self.done {
                return Poll::Ready(Ok(()));
            }
            match self.body.as_mut().poll_frame(context) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => {
                    self.done = true;
                    return Poll::Ready(Ok(()));
                }
                Poll::Ready(Some(Err(error))) => {
                    self.disconnected.store(true, Ordering::SeqCst);
                    self.done = true;
                    return Poll::Ready(Err(std::io::Error::other(error.to_string())));
                }
                Poll::Ready(Some(Ok(frame))) => {
                    if let Ok(data) = frame.into_data() {
                        self.current = Some(data);
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Connections
// ---------------------------------------------------------------------------

/// The connections file, read off the async runtime.
async fn all_connections() -> Result<Vec<powview_core::types::ConnectionConfig>, ApiError> {
    let read = tokio::task::spawn_blocking(powview_core::store::list_connections)
        .await
        .map_err(|error| ApiError::Internal(error.to_string()))?;
    read.map_err(store_error)
}

fn store_error(error: StoreError) -> ApiError {
    match error {
        StoreError::Managed => ApiError::Managed,
        other => ApiError::Internal(other.to_string()),
    }
}

/// `loadConnection`: an id must exist, else the reference's 404.
async fn load_connection(id: &str) -> Result<powview_core::types::ConnectionConfig, ApiError> {
    all_connections()
        .await?
        .into_iter()
        .find(|connection| connection.id == id)
        .ok_or_else(|| ApiError::not_found("Connection not found. It may have been deleted."))
}

/// `findConnection`: an id first, then an exact unique name.
async fn find_connection(
    reference: &str,
) -> Result<powview_core::types::ConnectionConfig, ApiError> {
    let connections = all_connections().await?;
    if let Some(connection) = connections
        .iter()
        .find(|connection| connection.id == reference)
    {
        return Ok(connection.clone());
    }
    let named: Vec<_> = connections
        .iter()
        .filter(|connection| connection.name == reference)
        .collect();
    match named.as_slice() {
        [] => Err(ApiError::not_found(format!(
            "No connection matches \"{reference}\"."
        ))),
        [only] => Ok((*only).clone()),
        _ => Err(ApiError::new(
            StatusCode::CONFLICT,
            "ambiguous_connection",
            format!("More than one connection is named \"{reference}\". Use its id instead."),
        )),
    }
}

// ---------------------------------------------------------------------------
// POST /api/export/database body
// ---------------------------------------------------------------------------

/// The validated fields of the export body, like `exportBodySchema`.
struct ExportBodyValues {
    connection: String,
    database: String,
    content: ExportContent,
    format: ExportFormat,
    schemas: Vec<String>,
    tables: Vec<ExportTable>,
}

impl ExportBodyValues {
    /// Builds the URLSearchParams the reference passes to `parseExportParams`.
    fn into_request(self) -> Result<DatabaseExportRequest, ApiError> {
        let mut pairs = vec![
            ("connection".to_owned(), self.connection),
            ("database".to_owned(), self.database),
            ("content".to_owned(), self.content.as_str().to_owned()),
            ("format".to_owned(), self.format.as_str().to_owned()),
        ];
        if !self.schemas.is_empty() {
            pairs.push(("schemas".to_owned(), self.schemas.join(",")));
        }
        if !self.tables.is_empty() {
            pairs.push((
                "tables".to_owned(),
                self.tables
                    .iter()
                    .map(|table| format!("{}.{}", table.schema, table.name))
                    .collect::<Vec<_>>()
                    .join(","),
            ));
        }
        parse_export_params(&pairs)
            .map_err(|error| ApiError::new(StatusCode::BAD_REQUEST, error.code(), error.message()))
    }
}

/// Validates the export body with the reference schema's order and messages.
fn validate_export_body(value: &Value) -> Result<ExportBodyValues, ApiError> {
    let Value::Object(object) = value else {
        return Err(ApiError::bad_request(format!(
            "Invalid input: expected object, received {}",
            received_value(value)
        )));
    };
    let connection = required_body_string(object, "connection", true)?;
    let database = required_body_string(object, "database", true)?;
    let content = export_content(object.get("content"))?;
    let format = export_format(object.get("format"))?;
    let schemas = body_strings(object.get("schemas"), "schemas")?;
    let tables = body_tables(object.get("tables"))?;
    Ok(ExportBodyValues {
        connection,
        database,
        content,
        format,
        schemas,
        tables,
    })
}

fn required_body_string(
    object: &Map<String, Value>,
    key: &str,
    min_one: bool,
) -> Result<String, ApiError> {
    match object.get(key) {
        None => Err(ApiError::bad_request(format!(
            "{key}: Invalid input: expected string, received undefined"
        ))),
        Some(Value::String(value)) => {
            if min_one && value.is_empty() {
                return Err(ApiError::bad_request(format!(
                    "{key}: Too small: expected string to have >=1 characters"
                )));
            }
            Ok(value.clone())
        }
        Some(other) => Err(ApiError::bad_request(format!(
            "{key}: Invalid input: expected string, received {}",
            received_value(other)
        ))),
    }
}

fn export_content(value: Option<&Value>) -> Result<ExportContent, ApiError> {
    let Some(Value::String(text)) = value else {
        return Err(ApiError::bad_request(format!(
            "content: {}",
            enum_message(&["all", "schema", "data"])
        )));
    };
    match text.as_str() {
        "all" => Ok(ExportContent::All),
        "schema" => Ok(ExportContent::Schema),
        "data" => Ok(ExportContent::Data),
        _ => Err(ApiError::bad_request(format!(
            "content: {}",
            enum_message(&["all", "schema", "data"])
        ))),
    }
}

fn export_format(value: Option<&Value>) -> Result<ExportFormat, ApiError> {
    let Some(Value::String(text)) = value else {
        return Err(ApiError::bad_request(format!(
            "format: {}",
            enum_message(&["sql", "sql-gz", "custom"])
        )));
    };
    match text.as_str() {
        "sql" => Ok(ExportFormat::Sql),
        "sql-gz" => Ok(ExportFormat::SqlGz),
        "custom" => Ok(ExportFormat::Custom),
        _ => Err(ApiError::bad_request(format!(
            "format: {}",
            enum_message(&["sql", "sql-gz", "custom"])
        ))),
    }
}

fn body_strings(value: Option<&Value>, key: &str) -> Result<Vec<String>, ApiError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let Value::Array(items) = value else {
        return Err(ApiError::bad_request(format!(
            "{key}: Invalid input: expected array, received {}",
            received_value(value)
        )));
    };
    let mut values = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        match item {
            Value::String(text) => values.push(text.clone()),
            other => {
                return Err(ApiError::bad_request(format!(
                    "{key}.{index}: Invalid input: expected string, received {}",
                    received_value(other)
                )));
            }
        }
    }
    Ok(values)
}

fn body_tables(value: Option<&Value>) -> Result<Vec<ExportTable>, ApiError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let Value::Array(items) = value else {
        return Err(ApiError::bad_request(format!(
            "tables: Invalid input: expected array, received {}",
            received_value(value)
        )));
    };
    let mut tables = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let Value::Object(object) = item else {
            return Err(ApiError::bad_request(format!(
                "tables.{index}: Invalid input: expected object, received {}",
                received_value(item)
            )));
        };
        let schema = required_string(object, "schema", &format!("tables.{index}"))?;
        let name = required_string(object, "name", &format!("tables.{index}"))?;
        tables.push(ExportTable { schema, name });
    }
    Ok(tables)
}
