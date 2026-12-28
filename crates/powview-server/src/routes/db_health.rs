//! `/api/database-health`: the database Health tab.
//!
//! The report itself is [`powview_core::admin::health::database_health`]; this module reads the
//! target and takes a connection of its pool.
//!
//! `routes/health.rs` is the liveness probe (`GET /healthz`), so this group lives
//! in its own module.
//!
//! Path: `GET /api/database-health?connectionId=&database=`.

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use powview_core::admin::health::{self, DatabaseHealth};
use serde::Deserialize;

use crate::http::error::{ApiError, ErrorBody};
use crate::http::extract::ApiQuery;
use crate::http::principal::BrowserUser;
use crate::http::state::ApiState;
use crate::http::values::{Identifier, Reference};
use crate::routes::data_common::session_for;

/// The connection and database to inspect.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HealthQuery {
    connection_id: Reference,
    database: Identifier,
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
        (status = 400, description = "Invalid query parameters", body = ErrorBody),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 404, description = "No such connection", body = ErrorBody),
    )
)]
pub(crate) async fn health(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiQuery(query): ApiQuery<HealthQuery>,
) -> Result<Json<DatabaseHealth>, ApiError> {
    let mut session = session_for(&state, &query.connection_id, Some(&query.database)).await?;
    let report = health::database_health(&mut session).await?;
    Ok(Json(report))
}

/// The group's routes. The path lists its method; the router answers any other
/// method with the shared 405 (see `lib.rs`).
pub fn router() -> Router<ApiState> {
    Router::new().route("/api/database-health", get(health))
}
