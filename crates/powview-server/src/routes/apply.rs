//! Transactional grid edits: `POST /api/apply`.
//!
//! Port of `applyChangesFn` / `applyChanges` in `src/server/data.server.ts`.
//! The statement order, per-row `assertOne` rules, transaction and the
//! `failed` change pointer come from [`powview_core::apply`]; this module
//! validates the staged change set like `explorerValidators().applyChanges`.

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use axum::routing::any;

use crate::http::error::{ApiError, json_response};
use crate::http::principal::{UNAUTHENTICATED_MESSAGE, authenticate_parts};
use crate::http::state::ApiState;
use crate::http::util::guard_mutation;
use crate::routes::{data_common, validate};

/// One request.
#[utoipa::path(
    post,
    path = "/api/apply",
    tag = "data",
    responses((status = 200, description = "ApplyChangesResult"))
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
    guard_mutation(&method, &headers, &uri)?;
    if authenticate_parts(&headers, false, &state).await?.is_none() {
        return Err(ApiError::unauthenticated(UNAUTHENTICATED_MESSAGE));
    }
    let object = validate::read_object(&headers, body).await?;
    let (connection_id, database, changes) = validate::row_changes(&object)?;
    let pooled = data_common::pool_for(&state, &connection_id, &database).await?;
    let result = powview_core::apply::apply_changes(pooled.pool(), &changes)
        .await
        .map_err(|error| ApiError::Internal(powview_core::pg_error::to_error_message(&error)))?;
    json_response(&result, StatusCode::OK)
}

/// The group's routes.
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/apply", any(handle))
        .route("/api/apply-changes", any(handle))
}
