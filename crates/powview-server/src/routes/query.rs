//! SQL execution and cancellation: `POST /api/query` and `POST /api/cancel`.
//!
//! The statement loop, read-only rule, `statement`/`from`/`to` offsets and
//! `cancelled`/`rolledBack` fields all come from [`powview_core::query::execute`];
//! this module only validates the request, registers the run under its id and
//! gives the run's cancel signal to core.

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use powview_core::query::execute::{ExecuteResult, execute_sql};
use serde::{Deserialize, Serialize};

use crate::http::error::ApiError;
use crate::http::extract::{ApiJson, at_most_chars};
use crate::http::principal::BrowserUser;
use crate::http::state::ApiState;
use crate::http::values::{Identifier, Reference};
use crate::routes::data_common;

/// The row limit when `maxRows` is omitted.
const DEFAULT_MAX_ROWS: usize = 1_000;
/// The largest `maxRows` the browser may ask for. A larger request is refused. This is the
/// server's own limit for its web client, not a released contract: `/api/v1` and MCP have their
/// own rules (see `routes::v1::body` and `routes::mcp`).
const MAX_ROWS_LIMIT: usize = 50_000;

/// The `POST /api/query` body.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ExecuteBody {
    /// The saved connection id or exact name; not empty.
    connection_id: Reference,
    /// The database on that connection; not empty.
    database: Identifier,
    /// The SQL script, at most 5,000,000 characters.
    sql: String,
    /// Rows to return, 1 to 50,000; defaults to 1,000.
    max_rows: Option<i64>,
    /// The id the cancel route uses for this execution.
    execution_id: String,
}

/// The `POST /api/cancel` body.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CancelBody {
    /// The `executionId` of the running execution.
    execution_id: String,
}

/// An execute body after its value rules.
#[derive(Debug)]
struct ValidExecute {
    connection_id: Reference,
    database: Identifier,
    sql: String,
    max_rows: usize,
    execution_id: String,
}

impl ExecuteBody {
    /// Applies the value rules: the SQL length and the `maxRows` range.
    ///
    /// # Errors
    /// [`ApiError`] 400 `invalid_request` naming the field that is out of range.
    fn validate(self) -> Result<ValidExecute, ApiError> {
        at_most_chars("sql", &self.sql, data_common::SQL_MAX_CHARS)?;
        let max_rows = match self.max_rows {
            None => DEFAULT_MAX_ROWS,
            Some(rows) => usize::try_from(rows)
                .ok()
                .filter(|rows| (1..=MAX_ROWS_LIMIT).contains(rows))
                .ok_or_else(|| {
                    ApiError::bad_request(format!("`maxRows` must be from 1 to {MAX_ROWS_LIMIT}."))
                })?,
        };
        Ok(ValidExecute {
            connection_id: self.connection_id,
            database: self.database,
            sql: self.sql,
            max_rows,
            execution_id: self.execution_id,
        })
    }
}

/// Runs one SQL script.
#[utoipa::path(
    post,
    path = "/api/query",
    tag = "data",
    responses(
        (status = 200, description = "ExecuteResult; SQL failures are in the body"),
        (status = 400, description = "Invalid request, or PostgreSQL refused the connection"),
        (status = 401, description = "No principal"),
        (status = 409, description = "A run with this executionId has not ended yet"),
    )
)]
pub(crate) async fn query(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiJson(body): ApiJson<ExecuteBody>,
) -> Result<Json<ExecuteResult>, ApiError> {
    let request = body.validate()?;
    let execution = state.executions().register(request.execution_id)?;
    let pooled =
        data_common::pool_for(&state, &request.connection_id, Some(&request.database)).await?;
    let result = execute_sql(
        pooled.pool(),
        &request.sql,
        request.max_rows,
        execution.signal(),
    )
    .await?;
    Ok(Json(result))
}

/// Asks one running execution to stop.
#[utoipa::path(
    post,
    path = "/api/cancel",
    tag = "data",
    responses(
        (status = 200, description = "{ cancelled: boolean }. true means the run was asked to stop; false means no run with this id is running"),
        (status = 401, description = "No principal"),
    )
)]
pub(crate) async fn cancel_request(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiJson(body): ApiJson<CancelBody>,
) -> Result<Json<CancelAnswer>, ApiError> {
    let cancelled = state.executions().cancel(&body.execution_id);
    Ok(Json(CancelAnswer { cancelled }))
}

/// The `POST /api/cancel` answer: whether a run with the id was asked to stop.
#[derive(Debug, Serialize)]
pub(crate) struct CancelAnswer {
    /// `true` when the run was asked to stop; `false` when no run with this id is running.
    cancelled: bool,
}

/// The group's routes. Each path lists the one method the client calls; a
/// wrong method is answered by the router's fallback (see `lib.rs`).
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/query", post(query))
        .route("/api/cancel", post(cancel_request))
}
