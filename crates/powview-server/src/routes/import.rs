//! CSV import: `POST /api/import/csv`.
//!
//! Port of `handleCsvImport` / `parseImportParams` in
//! `src/server/import-csv.server.ts`. Authentication is the reference's
//! `requireUser` (signed-in user or local key, never an API token), the origin
//! check runs only when a session cookie is present, and the body is read with
//! the module's `POWVIEW_MAX_IMPORT_MB` limit before
//! [`powview_core::import_csv`] parses the rows and inserts them in one
//! transaction.

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::Response;
use axum::routing::any;
use http_body_util::BodyExt as _;
use powview_core::import_csv::{ImportMapping, ImportRequest, ImportTarget, import_csv};
use powview_core::text::{javascript_length, javascript_trim};
use serde_json::Value;

use crate::http::error::{ApiError, json_response_with};
use crate::http::principal::authenticate_parts;
use crate::http::state::ApiState;
use crate::http::util::{decode_query_component, guard_origin, read_cookie};
use powview_core::session::SESSION_COOKIE;

/// The reference's `MIB`.
const MIB: f64 = 1024.0 * 1024.0;

/// One request.
#[utoipa::path(
    post,
    path = "/api/import/csv",
    tag = "data",
    responses((status = 200, description = "{ inserted: number }"))
)]
pub(crate) async fn handle(
    State(state): State<ApiState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Response {
    match dispatch(state, method, uri, headers, body).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn dispatch(
    state: ApiState,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Result<Response, ApiError> {
    if method != Method::POST {
        return Err(ApiError::method_not_allowed(&["POST"]));
    }
    // `requireUser`: a missing credential is 401, an API token is 403.
    let Some(principal) = authenticate_parts(&headers, false, &state).await? else {
        return Err(ApiError::unauthenticated(
            "Sign in, or send the local key, to import CSV.",
        ));
    };
    if !matches!(principal, powview_core::token::Principal::User { .. }) {
        return Err(ApiError::forbidden(
            "CSV import is for signed-in users only. API tokens cannot import.",
        ));
    }
    // `checkOrigin`: only a request carrying the session cookie gets the
    // mutation origin rule; the local key and auth-off local user do not.
    if read_cookie(&headers, SESSION_COOKIE).is_some() {
        guard_origin(&headers, &uri)?;
    }
    let params = Params::new(&uri);
    let request = params.import_request()?;
    let connection_id = params.name("connection", 200)?;
    let database = params.name("database", 255)?;
    let schema = params.name("schema", 255)?;
    let table = params.name("table", 255)?;

    let connection = powview_core::store::get_connection(&connection_id).map_err(|error| {
        if matches!(error, powview_core::store::StoreError::ConnectionNotFound) {
            ApiError::not_found("Connection not found. It may have been deleted.")
        } else {
            ApiError::Internal(error.to_string())
        }
    })?;
    if connection.read_only {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "read_only",
            "This connection is read-only.",
        ));
    }

    let limit_mb = powview_core::config::import_limit_mb(
        std::env::var("POWVIEW_MAX_IMPORT_MB").ok().as_deref(),
    );
    check_declared_size(&headers, limit_mb)?;
    let body = read_limited_body(body, limit_mb).await?;

    let pooled = state
        .pools()
        .pool_for(&connection_id, Some(&database))
        .await
        .map_err(|error| ApiError::Internal(error.to_string()))?;
    let target = ImportTarget { schema, table };
    let inserted = import_csv(pooled.pool(), &target, &request, &body, limit_mb)
        .await
        .map_err(import_error)?;

    let mut response_headers = HeaderMap::new();
    response_headers.insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    json_response_with(
        &serde_json::json!({ "inserted": inserted }),
        StatusCode::OK,
        response_headers,
    )
}

/// The reference's error mapping: the status and code from [`ImportError`].
fn import_error(error: powview_core::import_csv::ImportError) -> ApiError {
    let status = StatusCode::from_u16(error.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    if status == StatusCode::INTERNAL_SERVER_ERROR {
        return ApiError::Internal(error.message);
    }
    ApiError::new(status, error.code, error.message)
}

/// `envMegabytes`/`fileTooLarge`: the message names the configured limit.
fn file_too_large(limit_mb: f64) -> ApiError {
    ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        "too_large",
        format!("The file is larger than {limit_mb} MB. Set POWVIEW_MAX_IMPORT_MB to allow more."),
    )
}

/// `checkDeclaredSize`: refuse a `Content-Length` over the limit before reading.
fn check_declared_size(headers: &HeaderMap, limit_mb: f64) -> Result<(), ApiError> {
    let Some(header_value) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
    else {
        return Ok(());
    };
    let declared = javascript_number(header_value);
    if declared.is_finite() && declared > limit_mb * MIB {
        return Err(file_too_large(limit_mb));
    }
    Ok(())
}

/// Reads the raw upload, stopping with the reference's 413 as soon as it
/// passes the limit. An aborted client simply stops the read; nothing has been
/// inserted at that point.
async fn read_limited_body(mut body: axum::body::Body, limit_mb: f64) -> Result<Vec<u8>, ApiError> {
    let limit = limit_mb * MIB;
    let mut bytes = Vec::new();
    let mut seen = 0_f64;
    loop {
        let Some(frame) = body.frame().await else {
            break;
        };
        let frame = frame.map_err(|error| ApiError::Internal(error.to_string()))?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        seen += data.len() as f64;
        if seen > limit {
            return Err(file_too_large(limit_mb));
        }
        bytes.extend_from_slice(&data);
    }
    Ok(bytes)
}

/// JavaScript's `Number(value)` for the `Content-Length` parse. `NaN` for
/// anything that is not a decimal, radix-prefixed or Infinity literal.
fn javascript_number(value: &str) -> f64 {
    let text = javascript_trim(value);
    if text.is_empty() {
        return 0.0;
    }
    match text {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        "NaN" => return f64::NAN,
        _ => {}
    }
    for (prefix, radix) in [
        ("0x", 16),
        ("0X", 16),
        ("0b", 2),
        ("0B", 2),
        ("0o", 8),
        ("0O", 8),
    ] {
        if let Some(digits) = text.strip_prefix(prefix) {
            if digits.is_empty() {
                return f64::NAN;
            }
            let mut number = 0.0_f64;
            for character in digits.chars() {
                let Some(digit) = character.to_digit(radix) else {
                    return f64::NAN;
                };
                number = number * f64::from(radix) + f64::from(digit);
            }
            return number;
        }
    }
    text.parse::<f64>().unwrap_or(f64::NAN)
}

/// The raw query string, with `URLSearchParams` decoding (no trimming).
struct Params {
    pairs: Vec<(String, String)>,
}

impl Params {
    fn new(uri: &Uri) -> Self {
        let mut pairs = Vec::new();
        if let Some(query) = uri.query() {
            for pair in query.split('&') {
                let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                pairs.push((decode_query_component(key), decode_query_component(value)));
            }
        }
        Self { pairs }
    }

    /// `params.get(name)`: the first occurrence, or `None` when absent.
    fn get(&self, name: &str) -> Option<&str> {
        self.pairs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn name(&self, name: &str, max: usize) -> Result<String, ApiError> {
        let value = self.get(name).unwrap_or("");
        if value.is_empty() {
            return Err(ApiError::bad_request(format!("{name} is required.")));
        }
        if javascript_length(value) > max || value.contains('\0') {
            return Err(ApiError::bad_request(format!(
                "{name} is not a valid name."
            )));
        }
        Ok(value.to_owned())
    }

    fn flag(&self, name: &str) -> Result<bool, ApiError> {
        match self.get(name) {
            Some("0") => Ok(false),
            Some("1") => Ok(true),
            _ => Err(ApiError::bad_request(format!("{name} must be 0 or 1."))),
        }
    }

    fn delimiter(&self) -> Result<Option<char>, ApiError> {
        let value = match self.get("delimiter") {
            None | Some("") => return Ok(None),
            Some(value) => value,
        };
        let mut characters = value.chars();
        let Some(character) = characters.next() else {
            return Ok(None);
        };
        if characters.next().is_some()
            || javascript_length(value) != 1
            || matches!(character, '"' | '\r' | '\n')
        {
            return Err(ApiError::bad_request(
                "delimiter must be one character, and not a quote or a line break.",
            ));
        }
        Ok(Some(character))
    }

    fn mapping(&self) -> Result<Vec<ImportMapping>, ApiError> {
        let Some(raw) = self.get("mapping") else {
            return Err(ApiError::bad_request("mapping is required."));
        };
        let value: Value = serde_json::from_str(raw).map_err(|_| {
            ApiError::bad_request("mapping must be a JSON array of {column, source}.")
        })?;
        mapping_value(&value)
    }

    fn import_request(&self) -> Result<ImportRequest, ApiError> {
        Ok(ImportRequest {
            header: self.flag("header")?,
            null_empty: self.flag("nullEmpty")?,
            delimiter: self.delimiter()?,
            mapping: self.mapping()?,
        })
    }
}

/// `MappingSchema` from `import-csv.server.ts`, with `safeParse`'s first
/// issue reported without a path (as `mappingParam` does).
fn mapping_value(value: &Value) -> Result<Vec<ImportMapping>, ApiError> {
    let Value::Array(items) = value else {
        return Err(ApiError::bad_request(invalid_type("array", Some(value))));
    };
    let mut mapping = Vec::with_capacity(items.len());
    for item in items {
        let Value::Object(object) = item else {
            return Err(ApiError::bad_request(invalid_type("object", Some(item))));
        };
        let column = match object.get("column") {
            Some(Value::String(column)) => column.clone(),
            other => {
                return Err(ApiError::bad_request(invalid_type("string", other)));
            }
        };
        // The schema helper's string limits count code points.
        let length = column.chars().count();
        if length < 1 {
            return Err(ApiError::bad_request(
                "Too small: expected string to have >=1 characters",
            ));
        }
        if length > 255 {
            return Err(ApiError::bad_request(
                "Too big: expected string to have <=255 characters",
            ));
        }
        if column.contains('\0') {
            return Err(ApiError::bad_request(
                "Column names cannot contain NUL characters.",
            ));
        }
        let source = match object.get("source") {
            Some(Value::Number(number)) => {
                let Some(number) = number.as_f64() else {
                    return Err(ApiError::bad_request(invalid_type(
                        "number",
                        object.get("source"),
                    )));
                };
                if number.fract() != 0.0 || number.abs() > 9_007_199_254_740_991.0 {
                    return Err(ApiError::bad_request(
                        "Invalid input: expected int, received number",
                    ));
                }
                number as i64
            }
            other => {
                return Err(ApiError::bad_request(invalid_type("number", other)));
            }
        };
        if source < 0 {
            return Err(ApiError::bad_request(
                "Too small: expected number to be >=0",
            ));
        }
        if source > 100_000 {
            return Err(ApiError::bad_request(
                "Too big: expected number to be <=100000",
            ));
        }
        mapping.push(ImportMapping {
            column,
            source: usize::try_from(source).unwrap_or(usize::MAX),
        });
    }
    if mapping.is_empty() {
        return Err(ApiError::bad_request("Map at least one column."));
    }
    if mapping.len() > 1600 {
        return Err(ApiError::bad_request(
            "Too big: expected array to have <=1600 items",
        ));
    }
    Ok(mapping)
}

fn invalid_type(expected: &str, value: Option<&Value>) -> String {
    let received = match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Array(_)) => "array",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Object(_)) => "object",
    };
    format!("Invalid input: expected {expected}, received {received}")
}

/// The group's routes.
pub fn router() -> Router<ApiState> {
    Router::new().route("/api/import/csv", any(handle))
}
