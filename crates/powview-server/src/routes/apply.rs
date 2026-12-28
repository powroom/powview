//! Transactional grid edits: `POST /api/apply`.
//!
//! The statement order, the row checks and the transaction live in [`powview_core::query::apply`].
//! This module reads the target and the staged change set, and refuses a read-only connection.

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use powview_core::query::apply::{ApplyChangesResult, RowChanges, apply_changes};
use serde::Deserialize;

use crate::http::error::ApiError;
use crate::http::extract::ApiJson;
use crate::http::principal::BrowserUser;
use crate::http::state::ApiState;

/// The `POST /api/apply` body: the target, then the staged changes.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ApplyBody {
    /// The saved connection id.
    connection_id: String,
    /// The database on that connection.
    database: String,
    /// The schema, the table, and the rows to update, insert and delete.
    #[serde(flatten)]
    changes: RowChanges,
}

/// Applies one staged change set in one transaction.
#[utoipa::path(
    post,
    path = "/api/apply",
    tag = "data",
    responses(
        (status = 200, description = "ApplyChangesResult"),
        (status = 401, description = "No principal"),
        (status = 403, description = "The connection is read-only"),
    )
)]
pub(crate) async fn apply(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiJson(body): ApiJson<ApplyBody>,
) -> Result<Json<ApplyChangesResult>, ApiError> {
    let connection = state.connections().get(&body.connection_id).await?;
    connection.require_writable()?;
    let pooled = state
        .pools()
        .pool_for_connection(&connection, Some(&body.database))
        .await?;
    let result = apply_changes(pooled.pool(), &body.changes).await?;
    Ok(Json(result))
}

/// The group's routes.
pub fn router() -> Router<ApiState> {
    Router::new().route("/api/apply", post(apply))
}
