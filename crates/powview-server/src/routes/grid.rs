//! Cursor-backed grid reads: `POST /api/grid` and `POST /api/count`.
//!
//! Port of `fetchRowsFn` / `countRowsFn` in `src/api/explorer.functions.ts`.
//! Paging (a `FETCH`-style `LIMIT` over the shared view query), filters, sort,
//! the `ctid` handling, `hasMore` and the count estimate/timeout rules live in
//! [`powview_core::data`]; this module validates the request exactly like
//! `explorerValidators().rowsRequest` / `.countRows`.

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

/// One page of a table view.
#[utoipa::path(
    post,
    path = "/api/grid",
    tag = "data",
    responses((status = 200, description = "RowsResult"))
)]
pub(crate) async fn rows_request(
    State(state): State<ApiState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Response {
    handle(state, method, uri, headers, body, false).await
}

/// The filtered row count.
#[utoipa::path(
    post,
    path = "/api/count",
    tag = "data",
    responses((status = 200, description = "CountResult"))
)]
pub(crate) async fn count_request(
    State(state): State<ApiState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Response {
    handle(state, method, uri, headers, body, true).await
}

/// The shared request path; `count_only` selects the count body.
async fn handle(
    state: ApiState,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: axum::body::Body,
    count_only: bool,
) -> Response {
    match dispatch(state, method, uri, headers, body, count_only).await {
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
    count_only: bool,
) -> Result<Response, ApiError> {
    if method != Method::POST {
        return Err(ApiError::method_not_allowed(&["POST"]));
    }
    guard_mutation(&method, &headers, &uri)?;
    if authenticate_parts(&headers, false, &state).await?.is_none() {
        return Err(ApiError::unauthenticated(UNAUTHENTICATED_MESSAGE));
    }
    let object = validate::read_object(&headers, body).await?;
    if count_only {
        count(&state, &object).await
    } else {
        rows(&state, &object).await
    }
}

async fn rows(
    state: &ApiState,
    object: &serde_json::Map<String, serde_json::Value>,
) -> Result<Response, ApiError> {
    let (connection_id, database, request) = validate::rows_request(object)?;
    let pooled = data_common::pool_for(state, &connection_id, &database).await?;
    let result = powview_core::data::fetch_rows(pooled.pool(), &request)
        .await
        .map_err(|error| ApiError::Internal(error.message()))?;
    json_response(&result, StatusCode::OK)
}

async fn count(
    state: &ApiState,
    object: &serde_json::Map<String, serde_json::Value>,
) -> Result<Response, ApiError> {
    let (connection_id, database, request) = validate::count_request(object)?;
    let pooled = data_common::pool_for(state, &connection_id, &database).await?;
    let result = powview_core::data::count_rows(pooled.pool(), &request)
        .await
        .map_err(|error| ApiError::Internal(error.message()))?;
    json_response(&result, StatusCode::OK)
}

/// The group's routes.
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/grid", any(rows_request))
        .route("/api/rows", any(rows_request))
        .route("/api/fetch-rows", any(rows_request))
        .route("/api/count", any(count_request))
        .route("/api/count-rows", any(count_request))
}
