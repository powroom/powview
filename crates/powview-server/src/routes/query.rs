//! SQL execution and cancellation: `POST /api/query` and `POST /api/cancel`.
//!
//! Port of `executeSqlFn`, `cancelSqlFn` and `cancelExecution` in
//! `src/api/explorer.functions.ts` / `src/server/execute.server.ts`. The
//! statement loop, read-only rule, `statement`/`from`/`to` offsets and
//! `cancelled`/`rolledBack` fields all come from [`powview_core::execute`];
//! this module only validates the request, resolves the pool and connects an
//! aborted HTTP request to core's cancel token.

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use axum::routing::any;
use powview_core::execute::{CancelToken, execute_sql};
use powview_core::pg_error::to_error_message;

use crate::http::error::{ApiError, json_response};
use crate::http::executions::cancel_backend;
use crate::http::principal::{UNAUTHENTICATED_MESSAGE, authenticate_parts};
use crate::http::state::ApiState;
use crate::http::util::guard_mutation;
use crate::routes::validate;

/// Runs one SQL script.
#[utoipa::path(
    post,
    path = "/api/query",
    tag = "data",
    responses((status = 200, description = "ExecuteResult; SQL failures are in the body"))
)]
pub(crate) async fn query(
    State(state): State<ApiState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Response {
    handle(state, method, uri, headers, body, false).await
}

/// Cancels one running execution.
#[utoipa::path(
    post,
    path = "/api/cancel",
    tag = "data",
    responses((status = 200, description = "{ cancelled: boolean }"))
)]
pub(crate) async fn cancel_request(
    State(state): State<ApiState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Response {
    handle(state, method, uri, headers, body, true).await
}

/// The shared request path. The endpoint and method are resolved by the
/// router, so the mutation guard runs before authentication and body reading.
async fn handle(
    state: ApiState,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: axum::body::Body,
    cancel_only: bool,
) -> Response {
    match dispatch(state, method, uri, headers, body, cancel_only).await {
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
    cancel_only: bool,
) -> Result<Response, ApiError> {
    if method != Method::POST {
        return Err(ApiError::method_not_allowed(&["POST"]));
    }
    guard_mutation(&method, &headers, &uri)?;
    if authenticate_parts(&headers, false, &state).await?.is_none() {
        return Err(ApiError::unauthenticated(UNAUTHENTICATED_MESSAGE));
    }
    let object = validate::read_object(&headers, body).await?;
    if cancel_only {
        cancel(&state, &object).await
    } else {
        execute(&state, &object).await
    }
}

async fn execute(
    state: &ApiState,
    object: &serde_json::Map<String, serde_json::Value>,
) -> Result<Response, ApiError> {
    let (connection_id, database, sql, max_rows, execution_id) = validate::execute_sql(object)?;
    let pooled = crate::routes::data_common::pool_for(state, &connection_id, &database).await?;
    let config = state
        .pools()
        .connect_config(&pooled.conn, Some(&database))
        .await
        .map_err(|error| ApiError::Internal(error.to_string()))?;

    let token = CancelToken::new();
    let mut guard =
        state
            .executions()
            .register(execution_id, config.options.clone(), token.clone(), None);
    let result = execute_sql(pooled.pool(), pooled.conn.read_only, &sql, max_rows, &token)
        .await
        .map_err(|error| ApiError::Internal(to_error_message(&error)))?;
    guard.finish();
    json_response(&result, StatusCode::OK)
}

async fn cancel(
    state: &ApiState,
    object: &serde_json::Map<String, serde_json::Value>,
) -> Result<Response, ApiError> {
    let execution_id = validate::cancel_sql(object)?;
    let cancelled = match state.executions().cancel(&execution_id).await {
        Some((options, pid)) => cancel_backend(&options, pid)
            .await
            .map_err(|error| ApiError::Internal(to_error_message(&error)))?,
        None => false,
    };
    json_response(
        &serde_json::json!({ "cancelled": cancelled }),
        StatusCode::OK,
    )
}

/// The group's routes.
pub fn router() -> Router<ApiState> {
    Router::new()
        // The data path's names from the brief; the aliases keep the
        // server-function spelling available to the frontend port.
        .route("/api/query", any(query))
        .route("/api/execute", any(query))
        .route("/api/execute-sql", any(query))
        .route("/api/cancel", any(cancel_request))
        .route("/api/cancel-sql", any(cancel_request))
}
