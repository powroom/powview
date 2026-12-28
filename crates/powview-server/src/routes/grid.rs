//! Grid reads: `POST /api/grid` and `POST /api/count`.
//!
//! Paging (`LIMIT` and `OFFSET` over the shared view query), filters, sort, the row addresses,
//! `hasMore` and the count estimate and timeout rules live in [`powview_core::query::data`]. The
//! request bodies are the core request types flattened next to the connection target; the page
//! and page-size ranges are this module's value rules.

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use powview_core::query::data::{
    CountRequest, CountResult, RowsRequest, RowsResult, count_rows, fetch_rows,
};
use serde::Deserialize;

use crate::http::error::ApiError;
use crate::http::extract::ApiJson;
use crate::http::principal::BrowserUser;
use crate::http::state::ApiState;
use crate::http::values::{Identifier, Reference};
use crate::routes::data_common;

/// The largest page size a grid request may ask for.
const PAGE_SIZE_MAX: usize = 5_000;

/// The `POST /api/grid` body: the target, then the page request.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RowsBody {
    /// The saved connection id or exact name; not empty.
    connection_id: Reference,
    /// The database on that connection; not empty.
    database: Identifier,
    /// The page request: relation, page, page size and view.
    #[serde(flatten)]
    request: RowsRequest,
}

/// The `POST /api/count` body: the target, then the count request.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CountBody {
    /// The saved connection id or exact name; not empty.
    connection_id: Reference,
    /// The database on that connection; not empty.
    database: Identifier,
    /// The relation and the view to count.
    #[serde(flatten)]
    request: CountRequest,
}

impl RowsBody {
    /// Applies the value rules: the page is 1 or more and the page size is 1 to 5,000. The types
    /// already refuse negative numbers.
    ///
    /// # Errors
    /// [`ApiError`] 400 `invalid_request` naming the field that is out of range.
    fn validate(&self) -> Result<(), ApiError> {
        if self.request.page < 1 {
            return Err(ApiError::bad_request("`page` must be 1 or more."));
        }
        if !(1..=PAGE_SIZE_MAX).contains(&self.request.page_size) {
            return Err(ApiError::bad_request(format!(
                "`pageSize` must be from 1 to {PAGE_SIZE_MAX}."
            )));
        }
        Ok(())
    }
}

/// One page of a table view.
#[utoipa::path(
    post,
    path = "/api/grid",
    tag = "data",
    responses(
        (status = 200, description = "RowsResult"),
        (status = 400, description = "A value is out of range, a column is unknown, or PostgreSQL refuses the query"),
        (status = 401, description = "No principal"),
        (status = 404, description = "The relation does not exist"),
    )
)]
pub(crate) async fn rows_request(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiJson(body): ApiJson<RowsBody>,
) -> Result<Json<RowsResult>, ApiError> {
    body.validate()?;
    let pooled = data_common::pool_for(&state, &body.connection_id, Some(&body.database)).await?;
    let result = fetch_rows(pooled.pool(), &body.request).await?;
    Ok(Json(result))
}

/// The filtered row count.
#[utoipa::path(
    post,
    path = "/api/count",
    tag = "data",
    responses(
        (status = 200, description = "CountResult"),
        (status = 400, description = "A column is unknown, or PostgreSQL refuses the condition"),
        (status = 401, description = "No principal"),
        (status = 404, description = "The relation does not exist"),
    )
)]
pub(crate) async fn count_request(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiJson(body): ApiJson<CountBody>,
) -> Result<Json<CountResult>, ApiError> {
    let pooled = data_common::pool_for(&state, &body.connection_id, Some(&body.database)).await?;
    let result = count_rows(pooled.pool(), &body.request).await?;
    Ok(Json(result))
}

/// The group's routes.
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/grid", post(rows_request))
        .route("/api/count", post(count_request))
}
