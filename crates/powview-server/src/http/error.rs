//! The one error type shared by every route group.
//!
//! A handler returns [`ApiError`]. The error becomes the API's JSON error body in one place, the
//! `IntoResponse` impl of [`ApiError`]:
//!
//! ```json
//! { "error": { "code": "not_found", "message": "No such endpoint." } }
//! ```
//!
//! Every code is an [`ErrorCode`]. A failure with no deliberate answer is an
//! [`ApiError::Internal`]: it is answered with 500 `internal` and logged. Its text is redacted
//! in one place, [`ApiError::public_message`], before it is sent or logged, so a password in a
//! connection string never leaves the server.

use std::error::Error;
use std::fmt;

use axum::Json;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use powview_core::admin::error::AdminError;
use powview_core::auth::limiter::RateLimitError;
use powview_core::connections::pool::PoolError;
use powview_core::connections::redact::redact_secrets;
use powview_core::connections::ssh::MergeError;
use powview_core::connections::store::{MANAGED_ERROR, ReferenceError, StoreError};
use powview_core::connections::types::ReadOnlyConnection;
use powview_core::postgres::PgError;
use powview_core::query::lookup::LookupError;
use powview_core::query::view::ViewError;
use powview_core::saved::queries::SavedQueryError;
use powview_core::saved::views::SavedViewError;
use serde::{Serialize, Serializer};
use utoipa::ToSchema;

use super::util::MAX_BODY_BYTES;

/// The JSON body of every error response.
#[derive(Debug, Serialize, ToSchema)]
pub struct ErrorBody<'a> {
    /// The `{ code, message }` pair.
    pub error: ErrorDetail<'a>,
}

/// The code and human-readable message of an error.
#[derive(Debug, Serialize, ToSchema)]
pub struct ErrorDetail<'a> {
    /// A stable machine-readable code, such as `unauthenticated`.
    pub code: &'a str,
    /// The message shown to the caller.
    pub message: &'a str,
}

/// The error codes the API sends. [`ErrorCode::as_str`] is the one place that writes each code,
/// and a test pins the whole list, so a code cannot change by accident.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    /// 409: a run with this `executionId` has not ended yet.
    AlreadyRunning,
    /// 400: an upload was cancelled, or the client stopped sending the request body.
    Aborted,
    /// 400: the client went away before a query it started had finished.
    ClientDisconnected,
    /// 403: an agent asked to loosen a connection's AI limits.
    AgentLoosening,
    /// 409: more than one connection has the name.
    AmbiguousConnection,
    /// 400: the request body is larger than the limit.
    BodyTooLarge,
    /// 400: a session-cookie change was sent without `Content-Type: application/json`.
    ContentType,
    /// 403: the request comes from another site.
    CrossOrigin,
    /// 400: PostgreSQL refused a request.
    DatabaseError,
    /// 409: a view with this name already exists.
    DuplicateName,
    /// 410: the backup file of a job is no longer on the server.
    FileGone,
    /// 403: the caller may not use this route.
    Forbidden,
    /// 422: PostgreSQL refused a row of an import.
    ImportFailed,
    /// 500: a failure of the server. The text is redacted.
    Internal,
    /// 400: a connection of this kind is not valid for the request.
    InvalidConnection,
    /// 400: a value of the request is not valid.
    InvalidInput,
    /// 400: the request body is not JSON.
    InvalidJson,
    /// 400: the request, or one of its values, is not valid.
    InvalidRequest,
    /// 400: the connection URL is not a PostgreSQL URL.
    InvalidUrl,
    /// 409: the connection comes from `powview.yaml` and cannot be changed here.
    Managed,
    /// 405: the path does not take this method.
    MethodNotAllowed,
    /// 403: the token has no access to the connection.
    NoAccess,
    /// 409: the job is queued or running, so it cannot be removed.
    NotFinished,
    /// 404: the object does not exist.
    NotFound,
    /// 409: the backup is not ready to download.
    NotReady,
    /// 501: `pg_dump` is not installed.
    PgDumpMissing,
    /// 501: the PostgreSQL client tools are not installed.
    PgToolsMissing,
    /// 400: a query of the `/api/v1` API failed.
    QueryFailed,
    /// 429: too many failed sign-in attempts. The response has `Retry-After`.
    RateLimited,
    /// 403: the connection is read-only. 400: only a statement that reads can be explained here.
    ReadOnly,
    /// 408: the request body stood still for too long.
    RequestTimeout,
    /// 503: the server is stopping.
    ServerStopping,
    /// 413: the uploaded file is larger than its limit.
    TooLarge,
    /// 409: the table of saved views is full.
    TooManyViews,
    /// 401: the request has no valid sign-in or token.
    Unauthenticated,
    /// 403: the token's scope does not allow the write.
    WriteDenied,
}

impl ErrorCode {
    /// The code as the API sends it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AlreadyRunning => "already_running",
            Self::Aborted => "aborted",
            Self::ClientDisconnected => "client_disconnected",
            Self::AgentLoosening => "agent_loosening",
            Self::AmbiguousConnection => "ambiguous_connection",
            Self::BodyTooLarge => "body_too_large",
            Self::ContentType => "content_type",
            Self::CrossOrigin => "cross_origin",
            Self::DatabaseError => "database_error",
            Self::DuplicateName => "duplicate_name",
            Self::FileGone => "file_gone",
            Self::Forbidden => "forbidden",
            Self::ImportFailed => "import_failed",
            Self::Internal => "internal",
            Self::InvalidConnection => "invalid_connection",
            Self::InvalidInput => "invalid_input",
            Self::InvalidJson => "invalid_json",
            Self::InvalidRequest => "invalid_request",
            Self::InvalidUrl => "invalid_url",
            Self::Managed => "managed",
            Self::MethodNotAllowed => "method_not_allowed",
            Self::NoAccess => "no_access",
            Self::NotFinished => "not_finished",
            Self::NotFound => "not_found",
            Self::NotReady => "not_ready",
            Self::PgDumpMissing => "pg_dump_missing",
            Self::PgToolsMissing => "pg_tools_missing",
            Self::QueryFailed => "query_failed",
            Self::RateLimited => "rate_limited",
            Self::ReadOnly => "read_only",
            Self::RequestTimeout => "request_timeout",
            Self::ServerStopping => "server_stopping",
            Self::TooLarge => "too_large",
            Self::TooManyViews => "too_many_views",
            Self::Unauthenticated => "unauthenticated",
            Self::WriteDenied => "write_denied",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl Serialize for ErrorCode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// A failure that becomes an HTTP response.
#[derive(Debug)]
pub enum ApiError {
    /// A deliberate status, code and message.
    Http {
        /// The response status.
        status: StatusCode,
        /// The stable error code.
        code: ErrorCode,
        /// The message shown to the caller.
        message: String,
    },
    /// A refused sign-in: 429 with `Retry-After`.
    RateLimited(RateLimitError),
    /// A managed `powview.yaml` connection: 409 `managed`.
    Managed,
    /// An unexpected failure: 500 `internal`. The source is kept for the log. The text that is
    /// sent and logged is [`ApiError::public_message`], which has secrets redacted.
    Internal(Box<dyn Error + Send + Sync>),
}

impl ApiError {
    /// Builds a deliberate error response.
    pub fn new(status: StatusCode, code: ErrorCode, message: impl Into<String>) -> Self {
        Self::Http {
            status,
            code,
            message: message.into(),
        }
    }

    /// An unexpected failure, answered as 500 `internal`. The text of `source` is redacted before
    /// it is sent or logged.
    pub fn internal(source: impl Into<Box<dyn Error + Send + Sync>>) -> Self {
        Self::Internal(source.into())
    }

    /// 400 `invalid_request`.
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, ErrorCode::InvalidRequest, message)
    }

    /// 401 `unauthenticated`.
    pub fn unauthenticated(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            ErrorCode::Unauthenticated,
            message,
        )
    }

    /// 403 `forbidden`.
    pub(crate) fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, ErrorCode::Forbidden, message)
    }

    /// 403 `cross_origin`, the same-origin check's refusal.
    pub fn cross_origin() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            ErrorCode::CrossOrigin,
            "Requests from another site are not allowed.",
        )
    }

    /// 400 `content_type`, the session-cookie mutation rule.
    pub fn content_type() -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::ContentType,
            "Send this request with Content-Type: application/json.",
        )
    }

    /// 400 `body_too_large`. The message gives the limit in megabytes, from [`MAX_BODY_BYTES`].
    pub fn body_too_large() -> Self {
        const MEGABYTE: usize = 1024 * 1024;
        Self::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::BodyTooLarge,
            format!(
                "The request body is larger than {} MB.",
                MAX_BODY_BYTES / MEGABYTE
            ),
        )
    }

    /// 404 `not_found`.
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, ErrorCode::NotFound, message)
    }

    /// The same failure with the part of the request that it is about in front of its message, such
    /// as `left: No connection matches "x".`
    #[must_use]
    pub(crate) fn about(self, part: &str) -> Self {
        let message = format!("{part}: {}", self.public_message());
        match self {
            Self::Http { status, code, .. } => Self::new(status, code, message),
            Self::Internal(_) => Self::internal(message),
            Self::RateLimited(_) | Self::Managed => self,
        }
    }

    /// The status this error maps to.
    pub fn status(&self) -> StatusCode {
        match self {
            Self::Http { status, .. } => *status,
            Self::RateLimited(_) => StatusCode::TOO_MANY_REQUESTS,
            Self::Managed => StatusCode::CONFLICT,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// The message the caller sees in the response, and the one the audit log and the server log
    /// record. An unexpected failure shows its text with secrets redacted; this is the only place
    /// that redacts.
    pub fn public_message(&self) -> String {
        match self {
            Self::Http { message, .. } => message.clone(),
            Self::RateLimited(error) => error.to_string(),
            Self::Managed => MANAGED_ERROR.to_owned(),
            Self::Internal(source) => redact_secrets(&source.to_string(), &[]),
        }
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.public_message())
    }
}

impl Error for ApiError {}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = self.status();
        let message = self.public_message();
        match &self {
            Self::Http { code, .. } => error_response(status, *code, &message, HeaderMap::new()),
            Self::RateLimited(error) => {
                let mut headers = HeaderMap::new();
                headers.insert(
                    header::RETRY_AFTER,
                    HeaderValue::from(error.retry_after_sec),
                );
                error_response(status, ErrorCode::RateLimited, &message, headers)
            }
            Self::Managed => error_response(status, ErrorCode::Managed, &message, HeaderMap::new()),
            Self::Internal(_) => {
                tracing::error!("[powview] request failed: {message}");
                error_response(status, ErrorCode::Internal, &message, HeaderMap::new())
            }
        }
    }
}

/// A connection that does not exist is a 404, one from `powview.yaml` a 409 and an SSH tunnel
/// without a secret a 400.
impl From<StoreError> for ApiError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::NotFound => Self::not_found(error.to_string()),
            StoreError::Managed => Self::Managed,
            StoreError::Ssh(MergeError::PasswordRequired | MergeError::KeyRequired) => Self::new(
                StatusCode::BAD_REQUEST,
                ErrorCode::InvalidConnection,
                error.to_string(),
            ),
            _ => Self::internal(error),
        }
    }
}

/// A connection reference that matches no connection is a 404; one that names several is a 409.
impl From<ReferenceError> for ApiError {
    fn from(error: ReferenceError) -> Self {
        match error {
            ReferenceError::NotFound(_) => Self::not_found(error.to_string()),
            ReferenceError::Ambiguous(_) => Self::new(
                StatusCode::CONFLICT,
                ErrorCode::AmbiguousConnection,
                error.to_string(),
            ),
        }
    }
}

impl From<PoolError> for ApiError {
    fn from(error: PoolError) -> Self {
        match error {
            PoolError::Store(error) => error.into(),
            PoolError::Postgres(error) => error.into(),
            PoolError::Tunnel(_) => Self::internal(error),
        }
    }
}

/// A request to PostgreSQL failed. A refusal by PostgreSQL is 400 `database_error`: the server did
/// its work and PostgreSQL said no, so nothing failed on our side. Text that cannot be sent, such as
/// a name with a NUL character, is 400 `invalid_request`. Any other failure, such as a connection
/// that cannot be opened or that broke, is 500 `internal`.
impl From<PgError> for ApiError {
    fn from(error: PgError) -> Self {
        match error {
            PgError::Server(_) => Self::new(
                StatusCode::BAD_REQUEST,
                ErrorCode::DatabaseError,
                error.to_string(),
            ),
            PgError::Request(_) => Self::bad_request(error.to_string()),
            _ => Self::internal(error),
        }
    }
}

/// A change was asked for on a read-only connection: 403 `read_only`.
impl From<ReadOnlyConnection> for ApiError {
    fn from(error: ReadOnlyConnection) -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            ErrorCode::ReadOnly,
            error.to_string(),
        )
    }
}

/// An administration request failed: 404 `not_found` for a missing object, 400 `invalid_request`
/// for a change that is refused, and the errors of PostgreSQL and of the connection as they are.
impl From<AdminError> for ApiError {
    fn from(error: AdminError) -> Self {
        let message = error.to_string();
        match error {
            AdminError::NotFound(_) => Self::not_found(message),
            AdminError::Refused(_) => Self::bad_request(message),
            AdminError::ReadOnly(error) => error.into(),
            AdminError::Postgres(error) => error.into(),
            AdminError::Pool(error) => error.into(),
            AdminError::NoMaintenanceDatabase { .. } => Self::internal(error),
        }
    }
}

/// A foreign-key lookup failed: 404 `not_found` for a missing key column, a PostgreSQL error as
/// [`PgError`] maps it.
impl From<LookupError> for ApiError {
    fn from(error: LookupError) -> Self {
        match error {
            LookupError::ColumnNotFound { .. } => Self::not_found(error.to_string()),
            LookupError::Postgres(error) => error.into(),
        }
    }
}

/// A table view cannot be read: 404 `not_found` for a missing relation, 400 `invalid_request` for a
/// column that the relation does not have or a page out of range, and a PostgreSQL error as
/// [`PgError`] maps it.
impl From<ViewError> for ApiError {
    fn from(error: ViewError) -> Self {
        match error {
            ViewError::NotFound { .. } => Self::not_found(error.to_string()),
            ViewError::UnknownColumn(_) | ViewError::PageOutOfRange => {
                Self::bad_request(error.to_string())
            }
            ViewError::Postgres(error) => error.into(),
        }
    }
}

impl From<powview_core::auth::file::AuthFileError> for ApiError {
    fn from(error: powview_core::auth::file::AuthFileError) -> Self {
        Self::internal(error)
    }
}

/// Saved-query failures: the name and SQL rules are a 400 with the core's message, a missing id is
/// a 404, and file or random-source failures are 500.
impl From<SavedQueryError> for ApiError {
    fn from(error: SavedQueryError) -> Self {
        match error {
            error @ (SavedQueryError::NameRequired
            | SavedQueryError::NameTooLong
            | SavedQueryError::SqlTooLong) => Self::bad_request(error.to_string()),
            error @ SavedQueryError::NotFound => Self::not_found(error.to_string()),
            other => Self::internal(other),
        }
    }
}

/// Saved-view failures: the name and state limits are a 400 with the core's message, and a missing
/// id is a 404. A duplicate name and a full table are 409 conflicts: the request is well formed,
/// but it clashes with the views already saved, and renaming or deleting one clears it. Everything
/// else is 500.
impl From<SavedViewError> for ApiError {
    fn from(error: SavedViewError) -> Self {
        match error {
            error @ (SavedViewError::NameRequired
            | SavedViewError::NameTooLong
            | SavedViewError::TooManySorts
            | SavedViewError::TooManyFilters
            | SavedViewError::SqlConditionTooLong
            | SavedViewError::SearchTextTooLong
            | SavedViewError::TooManyHiddenColumns) => Self::bad_request(error.to_string()),
            error @ SavedViewError::DuplicateName(_) => Self::new(
                StatusCode::CONFLICT,
                ErrorCode::DuplicateName,
                error.to_string(),
            ),
            error @ SavedViewError::TooManyViews => Self::new(
                StatusCode::CONFLICT,
                ErrorCode::TooManyViews,
                error.to_string(),
            ),
            error @ SavedViewError::NotFound => Self::not_found(error.to_string()),
            other => Self::internal(other),
        }
    }
}

/// The 405 answer of an axum method router's fallback. axum adds the `Allow`
/// header, which lists the methods the path accepts.
pub(crate) async fn method_not_allowed_fallback() -> ApiError {
    ApiError::new(
        StatusCode::METHOD_NOT_ALLOWED,
        ErrorCode::MethodNotAllowed,
        "Use one of the methods listed in Allow for this endpoint.",
    )
}

/// The JSON error response with the given status and extra headers.
fn error_response(
    status: StatusCode,
    code: ErrorCode,
    message: &str,
    headers: HeaderMap,
) -> Response {
    let body = ErrorBody {
        error: ErrorDetail {
            code: code.as_str(),
            message,
        },
    };
    (status, headers, Json(body)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_response_and_the_audit_message_are_the_same_public_text() {
        let secret_text = "connect postgres://app:hunter2secret@db.internal/shop failed";
        let internal = ApiError::internal(secret_text);
        let public = internal.public_message();
        assert!(!public.contains("hunter2secret"), "{public}");
        assert_eq!(public, redact_secrets(secret_text, &[]));

        let response = ApiError::internal(secret_text).into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body reads");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("JSON");
        assert_eq!(body["error"]["code"], "internal");
        assert_eq!(body["error"]["message"], public);
    }

    #[test]
    fn display_writes_the_public_message_of_every_kind() {
        let secret_text = "connect postgres://app:hunter2secret@db.internal/shop failed";
        let internal = ApiError::internal(secret_text);
        assert_eq!(internal.to_string(), internal.public_message());
        assert!(!internal.to_string().contains("hunter2secret"));
        let deliberate = ApiError::bad_request("Name is required.");
        assert_eq!(deliberate.to_string(), "Name is required.");
        assert_eq!(ApiError::Managed.to_string(), MANAGED_ERROR);
    }

    #[test]
    fn public_messages_of_deliberate_errors_are_their_text() {
        let error = ApiError::bad_request("Name is required.");
        assert_eq!(error.public_message(), "Name is required.");
        assert_eq!(ApiError::Managed.public_message(), MANAGED_ERROR.to_owned());
    }

    #[test]
    fn the_body_limit_message_names_the_limit_in_megabytes() {
        assert_eq!(
            ApiError::body_too_large().public_message(),
            format!(
                "The request body is larger than {} MB.",
                MAX_BODY_BYTES / (1024 * 1024)
            )
        );
        assert_eq!(MAX_BODY_BYTES, 1024 * 1024);
    }

    /// Every code the server sends, with its wire text. A change here is a change of the public
    /// contract.
    #[test]
    fn the_wire_codes_are_pinned() {
        let pinned = [
            (ErrorCode::AlreadyRunning, "already_running"),
            (ErrorCode::Aborted, "aborted"),
            (ErrorCode::ClientDisconnected, "client_disconnected"),
            (ErrorCode::AgentLoosening, "agent_loosening"),
            (ErrorCode::AmbiguousConnection, "ambiguous_connection"),
            (ErrorCode::BodyTooLarge, "body_too_large"),
            (ErrorCode::ContentType, "content_type"),
            (ErrorCode::CrossOrigin, "cross_origin"),
            (ErrorCode::DatabaseError, "database_error"),
            (ErrorCode::DuplicateName, "duplicate_name"),
            (ErrorCode::FileGone, "file_gone"),
            (ErrorCode::Forbidden, "forbidden"),
            (ErrorCode::ImportFailed, "import_failed"),
            (ErrorCode::Internal, "internal"),
            (ErrorCode::InvalidConnection, "invalid_connection"),
            (ErrorCode::InvalidInput, "invalid_input"),
            (ErrorCode::InvalidJson, "invalid_json"),
            (ErrorCode::InvalidRequest, "invalid_request"),
            (ErrorCode::InvalidUrl, "invalid_url"),
            (ErrorCode::Managed, "managed"),
            (ErrorCode::MethodNotAllowed, "method_not_allowed"),
            (ErrorCode::NoAccess, "no_access"),
            (ErrorCode::NotFinished, "not_finished"),
            (ErrorCode::NotFound, "not_found"),
            (ErrorCode::NotReady, "not_ready"),
            (ErrorCode::PgDumpMissing, "pg_dump_missing"),
            (ErrorCode::PgToolsMissing, "pg_tools_missing"),
            (ErrorCode::QueryFailed, "query_failed"),
            (ErrorCode::RateLimited, "rate_limited"),
            (ErrorCode::ReadOnly, "read_only"),
            (ErrorCode::RequestTimeout, "request_timeout"),
            (ErrorCode::ServerStopping, "server_stopping"),
            (ErrorCode::TooLarge, "too_large"),
            (ErrorCode::TooManyViews, "too_many_views"),
            (ErrorCode::Unauthenticated, "unauthenticated"),
            (ErrorCode::WriteDenied, "write_denied"),
        ];
        for (code, text) in pinned {
            assert_eq!(code.as_str(), text);
            assert_eq!(code.to_string(), text);
            assert_eq!(serde_json::to_value(code).expect("serializes"), text);
        }
    }
}
