//! `EXPLAIN (FORMAT JSON)` for one statement: `POST /api/explain`.
//!
//! The plan, the `generic` plan for `$n` statements, `unavailable` reasons and the lock-wait
//! message all come from [`powview_core::query::explain`]; this module validates the request,
//! registers the run under its id and gives the run's cancel signal to core.

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use powview_core::query::explain::{ExplainResult, explain_sql};
use serde::Deserialize;

use crate::http::error::ApiError;
use crate::http::extract::{ApiJson, at_most_chars};
use crate::http::principal::BrowserUser;
use crate::http::state::ApiState;
use crate::http::values::{Identifier, Reference};
use crate::routes::data_common;

/// The `POST /api/explain` body.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ExplainBody {
    /// The saved connection id or exact name; not empty.
    connection_id: Reference,
    /// The database on that connection; not empty.
    database: Identifier,
    /// The statement to plan, at most 5,000,000 characters.
    sql: String,
    /// `true` runs the statement (EXPLAIN ANALYZE); `false` only plans it.
    analyze: bool,
    /// The id the cancel route uses for this request.
    execution_id: String,
}

/// An explain body after its value rules.
#[derive(Debug)]
struct ValidExplain {
    connection_id: Reference,
    database: Identifier,
    sql: String,
    analyze: bool,
    execution_id: String,
}

impl ExplainBody {
    /// Applies the value rules: the SQL length.
    ///
    /// # Errors
    /// [`ApiError`] 400 `invalid_request` when the SQL is too long.
    fn validate(self) -> Result<ValidExplain, ApiError> {
        at_most_chars("sql", &self.sql, data_common::SQL_MAX_CHARS)?;
        Ok(ValidExplain {
            connection_id: self.connection_id,
            database: self.database,
            sql: self.sql,
            analyze: self.analyze,
            execution_id: self.execution_id,
        })
    }
}

/// Plans one statement, running it too when `analyze` is set.
#[utoipa::path(
    post,
    path = "/api/explain",
    tag = "data",
    responses(
        (status = 200, description = "ExplainResult"),
        (status = 400, description = "Invalid request, or PostgreSQL refused the connection"),
        (status = 401, description = "No principal"),
        (status = 409, description = "A run with this executionId has not ended yet"),
    )
)]
pub(crate) async fn explain(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiJson(body): ApiJson<ExplainBody>,
) -> Result<Json<ExplainResult>, ApiError> {
    let request = body.validate()?;
    let execution = state.executions().register(request.execution_id)?;
    let pooled =
        data_common::pool_for(&state, &request.connection_id, Some(&request.database)).await?;
    let result = explain_sql(
        pooled.pool(),
        &request.sql,
        request.analyze,
        execution.signal(),
    )
    .await?;
    Ok(Json(result))
}

/// The group's routes.
pub fn router() -> Router<ApiState> {
    Router::new().route("/api/explain", post(explain))
}
