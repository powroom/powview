//! `EXPLAIN (FORMAT JSON)` for one statement: `POST /api/explain`.
//!
//! Port of `explainSqlFn` / `explainSql` in `src/server/execute.server.ts`.
//! The plan, the `generic` retry for `$n` statements, `unavailable` reasons,
//! lock-wait message and the wrapper transaction all come from
//! [`powview_core::explain`]; this module validates the request, resolves the
//! pool and gives an aborted request the same cancel token as a query.

use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use axum::routing::any;
use powview_core::execute::CancelToken;
use powview_core::explain::explain_sql;
use powview_core::pg_error::to_error_message;

use crate::http::error::{ApiError, json_response};
use crate::http::principal::{UNAUTHENTICATED_MESSAGE, authenticate_parts};
use crate::http::state::ApiState;
use crate::http::util::guard_mutation;
use crate::routes::{data_common, validate};

/// One request.
#[utoipa::path(
    post,
    path = "/api/explain",
    tag = "data",
    responses((status = 200, description = "ExplainResult"))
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
    let (connection_id, database, sql, analyze, execution_id) = validate::explain_sql(&object)?;
    let pooled = data_common::pool_for(&state, &connection_id, &database).await?;
    let config = state
        .pools()
        .connect_config(&pooled.conn, Some(&database))
        .await
        .map_err(|error| ApiError::Internal(error.to_string()))?;

    let token = CancelToken::new();
    // Core's `explain_sql` does not record its backend pid (unlike
    // `execute_sql`). A one-connection pool with the same connect options lets
    // this route record it, so `POST /api/cancel` and a client abort can stop
    // an EXPLAIN ANALYZE statement just like the reference.
    let pid = Arc::new(AtomicI32::new(0));
    let pid_for_pool = Arc::clone(&pid);
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .min_connections(0)
        .acquire_timeout(powview_core::pool::CONNECT_TIMEOUT)
        .after_connect(move |connection, _metadata| {
            let pid = Arc::clone(&pid_for_pool);
            Box::pin(async move {
                let backend: i32 = sqlx::query_scalar("SELECT pg_backend_pid() AS pid")
                    .fetch_one(&mut *connection)
                    .await?;
                pid.store(backend, Ordering::SeqCst);
                Ok(())
            })
        })
        .connect_with(config.options.clone())
        .await
        .map_err(|error| ApiError::Internal(to_error_message(&error)))?;

    let mut guard = state.executions().register(
        execution_id,
        config.options.clone(),
        token.clone(),
        Some(Arc::clone(&pid)),
    );
    let result = explain_sql(&pool, pooled.conn.read_only, &sql, analyze, &token).await;
    pool.close().await;
    let result = result.map_err(|error| ApiError::Internal(to_error_message(&error)))?;
    guard.finish();
    json_response(&result, StatusCode::OK)
}

/// The group's routes.
pub fn router() -> Router<ApiState> {
    Router::new().route("/api/explain", any(handle))
}
