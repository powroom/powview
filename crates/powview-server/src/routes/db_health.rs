//! `/api/database-health`: the database Health tab.
//!
//! Port of `databaseHealthFn` in `src/api/explorer.functions.ts` and
//! `src/server/health.server.ts`. The report itself is
//! [`powview_core::health::get_database_health`]; this module validates the
//! target and resolves the connection's pool.
//!
//! `routes/health.rs` is the liveness probe (`GET /healthz`) from Phase 5 A, so
//! this group lives in its own module.
//!
//! Path: `GET /api/database-health?connectionId=&database=`.

use axum::Router;
use axum::body::Body;
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use axum::routing::any;
use powview_core::health;

use crate::http::error::{ApiError, json_response};
use crate::http::principal::UNAUTHENTICATED_MESSAGE;
use crate::http::state::ApiState;
use crate::http::util::{empty_response, guard_mutation, query_param};
use crate::routes::activity::pool_error;
use crate::routes::zod;

/// One `/api/database-health` request.
pub(crate) async fn handle(
    State(state): State<ApiState>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Response {
    match route(state, &uri, &method, &headers, body).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn route(
    state: ApiState,
    uri: &axum::http::Uri,
    method: &Method,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let _ = body;
    let tail = uri
        .path()
        .strip_prefix("/api/database-health")
        .unwrap_or(uri.path());
    let Some(decoded) = crate::http::util::decode_path(tail) else {
        return Ok(empty_response(StatusCode::BAD_REQUEST));
    };
    if !decoded.trim_matches('/').is_empty() {
        return Err(ApiError::not_found("No such health endpoint."));
    }
    if *method != Method::GET {
        return Err(ApiError::method_not_allowed(&["GET"]));
    }
    guard_mutation(method, headers, uri)?;
    require_auth(&state, headers).await?;
    health(state, uri).await
}

/// Requires a resolved principal after the endpoint and mutation checks.
async fn require_auth(state: &ApiState, headers: &HeaderMap) -> Result<(), ApiError> {
    match crate::http::principal::authenticate_parts(headers, false, state).await? {
        // The reference's browser gate checks the session cookie only: an
        // API token is not a credential here, whatever its scope.
        Some(powview_core::token::Principal::User { .. }) => Ok(()),
        Some(_) | None => Err(ApiError::unauthenticated(UNAUTHENTICATED_MESSAGE)),
    }
}

/// `GET /api/database-health` → `DatabaseHealth`.
#[utoipa::path(
    get,
    path = "/api/database-health",
    tag = "health",
    params(
        ("connectionId" = String, Query, description = "The connection id"),
        ("database" = String, Query, description = "The database to inspect"),
    ),
    responses(
        (status = 200, description = "The database health report"),
        (status = 400, description = "Invalid query parameters", body = crate::http::error::ErrorBody),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
        (status = 404, description = "No such connection", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn health(state: ApiState, uri: &axum::http::Uri) -> Result<Response, ApiError> {
    let mut object = serde_json::Map::new();
    if let Some(value) = query_param(uri, "connectionId") {
        object.insert("connectionId".to_owned(), serde_json::Value::String(value));
    }
    if let Some(value) = query_param(uri, "database") {
        object.insert("database".to_owned(), serde_json::Value::String(value));
    }
    let value = serde_json::Value::Object(object);
    let object = zod::object(&value, "")?;
    let connection_id = zod::string(object, "connectionId", "")?;
    let database = zod::string(object, "database", "")?;
    let pooled = state
        .pools()
        .pool_for(connection_id, Some(database))
        .await
        .map_err(pool_error)?;
    let report = health::get_database_health(pooled.pool())
        .await
        .map_err(|error| ApiError::Internal(error.to_string()))?;
    json_response(&report, StatusCode::OK)
}

/// The group's routes.
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/database-health", any(handle))
        .route("/api/database-health/", any(handle))
        .route("/api/database-health/{*splat}", any(handle))
}
