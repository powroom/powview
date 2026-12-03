//! The one error type shared by every route group.
//!
//! Port of `HttpError`, `RateLimitError` handling and `errorToResponse` in
//! `src/server/http/util.server.ts`. A handler returns [`ApiError`]; it is
//! turned into the reference's JSON body exactly once:
//!
//! ```json
//! { "error": { "code": "not_found", "message": "No such endpoint." } }
//! ```
//!
//! Unknown failures are 500 `internal` and are logged with secrets redacted,
//! never the other way around.

use std::fmt;

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use powview_core::store::{MANAGED_ERROR, StoreError, redact_secrets};
use serde::Serialize;
use utoipa::ToSchema;

/// The JSON body of every error response.
#[derive(Debug, Serialize, ToSchema)]
pub struct ErrorBody {
    /// The `{ code, message }` pair.
    pub error: ErrorDetail,
}

/// The code and human-readable message of an error.
#[derive(Debug, Serialize, ToSchema)]
pub struct ErrorDetail {
    /// A stable machine-readable code, such as `unauthenticated`.
    pub code: String,
    /// The message shown to the caller.
    pub message: String,
}

/// A failure that becomes an HTTP response.
#[derive(Debug)]
pub enum ApiError {
    /// A deliberate status, code, message and extra headers.
    Http {
        /// The response status.
        status: StatusCode,
        /// The stable error code.
        code: String,
        /// The message shown to the caller.
        message: String,
        /// Extra response headers (for example `Allow` or `Retry-After`).
        headers: HeaderMap,
    },
    /// A refused sign-in: 429 with `Retry-After`.
    RateLimited {
        /// Seconds until the oldest failure leaves the window.
        retry_after_sec: i64,
    },
    /// A managed `powview.yaml` connection: 409 `managed`.
    Managed,
    /// An unexpected failure: 500 `internal`, message redacted and logged.
    Internal(String),
}

impl ApiError {
    /// Builds a deliberate error response.
    pub fn new(status: StatusCode, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Http {
            status,
            code: code.into(),
            message: message.into(),
            headers: HeaderMap::new(),
        }
    }

    /// Adds response headers to a deliberate error. Other variants ignore them.
    #[must_use]
    pub fn with_headers(mut self, headers: HeaderMap) -> Self {
        if let Self::Http { headers: own, .. } = &mut self {
            own.extend(headers);
        }
        self
    }

    /// 400 `invalid_request`.
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_request", message)
    }

    /// 401 `unauthenticated`.
    pub fn unauthenticated(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthenticated", message)
    }

    /// 403 `forbidden`.
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, "forbidden", message)
    }

    /// 403 `cross_origin`, the same-origin check's refusal.
    pub fn cross_origin() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            "cross_origin",
            "Requests from another site are not allowed.",
        )
    }

    /// 400 `content_type`, the session-cookie mutation rule.
    pub fn content_type() -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "content_type",
            "Send this request with Content-Type: application/json.",
        )
    }

    /// 400 `body_too_large`.
    pub fn body_too_large() -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "body_too_large",
            "The request body is larger than 1 MB.",
        )
    }

    /// 400 `invalid_json`.
    pub fn invalid_json() -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "invalid_json",
            "The request body is not valid JSON.",
        )
    }

    /// 404 `not_found`.
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }

    /// 405 `method_not_allowed` with the reference's `Allow` header.
    pub fn method_not_allowed(allowed: &[&str]) -> Self {
        let mut headers = HeaderMap::new();
        if let Ok(value) = HeaderValue::from_str(&allowed.join(", ")) {
            headers.insert(header::ALLOW, value);
        }
        Self::new(
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
            format!("Use {} for this endpoint.", allowed.join(" or ")),
        )
        .with_headers(headers)
    }

    /// The status this error maps to.
    pub fn status(&self) -> StatusCode {
        match self {
            Self::Http { status, .. } => *status,
            Self::RateLimited { .. } => StatusCode::TOO_MANY_REQUESTS,
            Self::Managed => StatusCode::CONFLICT,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// The response for this error, logging unexpected failures once.
    pub fn into_response(self) -> Response {
        match self {
            Self::Http {
                status,
                code,
                message,
                headers,
            } => error_response(status, &code, &message, headers),
            Self::RateLimited { retry_after_sec } => {
                let mut headers = HeaderMap::new();
                if let Ok(value) = HeaderValue::from_str(&retry_after_sec.to_string()) {
                    headers.insert(header::RETRY_AFTER, value);
                }
                error_response(
                    StatusCode::TOO_MANY_REQUESTS,
                    "rate_limited",
                    "Too many failed sign-in attempts. Try again later.",
                    headers,
                )
            }
            Self::Managed => error_response(
                StatusCode::CONFLICT,
                "managed",
                MANAGED_ERROR,
                HeaderMap::new(),
            ),
            Self::Internal(message) => {
                let message = redact_secrets(&message, &[]);
                tracing::error!("[powview] request failed: {message}");
                error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    &message,
                    HeaderMap::new(),
                )
            }
        }
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http { message, .. } | Self::Internal(message) => formatter.write_str(message),
            Self::RateLimited { .. } => {
                formatter.write_str("Too many failed sign-in attempts. Try again later.")
            }
            Self::Managed => formatter.write_str(MANAGED_ERROR),
        }
    }
}

impl std::error::Error for ApiError {}

impl From<StoreError> for ApiError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::Managed => Self::Managed,
            other => Self::Internal(other.to_string()),
        }
    }
}

impl From<powview_core::auth_file::AuthFileError> for ApiError {
    fn from(error: powview_core::auth_file::AuthFileError) -> Self {
        Self::Internal(error.to_string())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        ApiError::into_response(self)
    }
}

/// Builds a JSON error response with an explicit Content-Length, like `errorResponse`.
fn error_response(status: StatusCode, code: &str, message: &str, headers: HeaderMap) -> Response {
    let body = serde_json::json!({
        "error": {
            "code": code,
            "message": message,
        }
    });
    let bytes = match serde_json::to_vec(&body) {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::error!("[powview] could not serialize an error response: {error}");
            b"{\"error\":{\"code\":\"internal\",\"message\":\"Unexpected error.\"}}".to_vec()
        }
    };
    let length = bytes.len();
    let mut response = Response::new(axum::body::Body::from(bytes));
    *response.status_mut() = status;
    let response_headers = response.headers_mut();
    response_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json;charset=utf-8"),
    );
    if let Ok(value) = HeaderValue::from_str(&length.to_string()) {
        response_headers.insert(header::CONTENT_LENGTH, value);
    }
    response_headers.extend(headers);
    response
}

/// A JSON success response with an explicit Content-Length, like `jsonResponse`.
///
/// # Errors
/// Fails with an internal error only when the value cannot be serialized.
pub fn json_response<T: Serialize>(value: &T, status: StatusCode) -> Result<Response, ApiError> {
    json_response_with(value, status, HeaderMap::new())
}

/// [`json_response`] with extra headers.
///
/// # Errors
/// Fails with an internal error only when the value cannot be serialized.
pub fn json_response_with<T: Serialize>(
    value: &T,
    status: StatusCode,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let bytes = serde_json::to_vec(value).map_err(|error| {
        ApiError::Internal(format!("could not serialize the response: {error}"))
    })?;
    let length = bytes.len();
    let mut response = Response::new(axum::body::Body::from(bytes));
    *response.status_mut() = status;
    let response_headers = response.headers_mut();
    response_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json;charset=utf-8"),
    );
    if let Ok(value) = HeaderValue::from_str(&length.to_string()) {
        response_headers.insert(header::CONTENT_LENGTH, value);
    }
    response_headers.extend(headers);
    Ok(response)
}
