//! `/api/activity`: the running-queries panel.
//!
//! Listing the backends, and cancelling or terminating one, is in
//! [`powview_core::admin::activity`].
//!
//! Paths:
//!
//! | Operation | Method and path                                            |
//! |-----------|------------------------------------------------------------|
//! | List      | `GET  /api/activity?connectionId=&database=&allDatabases=` |
//! | Signal    | `POST /api/activity/signal`                                |
//!
//! The GET input has one query parameter per field; `allDatabases` is the literal
//! `true` or `false`.

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use powview_core::admin::activity::{self, ActivityRow};

use self::query::ListActivityQuery;
use crate::http::error::{ApiError, ErrorBody};
use crate::http::extract::{ApiJson, ApiQuery};
use crate::http::principal::BrowserUser;
use crate::http::state::ApiState;
use crate::routes::data_common::session_for;

mod body;
mod query;
pub(crate) use self::body::{SignalAction, SignalBackendBody};

/// `GET /api/activity` → `ActivityRow[]`.
#[utoipa::path(
    get,
    path = "/api/activity",
    tag = "activity",
    params(
        ("connectionId" = String, Query, description = "The connection id"),
        ("database" = String, Query, description = "The database to scope to"),
        ("allDatabases" = bool, Query, description = "List every database instead of one"),
    ),
    responses(
        (status = 200, description = "The client backends, active ones first"),
        (status = 400, description = "Invalid query parameters", body = ErrorBody),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 404, description = "No such connection", body = ErrorBody),
    )
)]
pub(crate) async fn list(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiQuery(query): ApiQuery<ListActivityQuery>,
) -> Result<Json<Vec<ActivityRow>>, ApiError> {
    let mut session = session_for(&state, &query.connection_id, Some(&query.database)).await?;
    let database = (!query.all_databases).then_some(&*query.database);
    let rows = activity::list_activity(&mut session, database).await?;
    Ok(Json(rows))
}

/// `POST /api/activity/signal` `{ connectionId, database, pid, action }`.
#[utoipa::path(
    post,
    path = "/api/activity/signal",
    tag = "activity",
    request_body = SignalBackendBody,
    responses(
        (status = 204, description = "The backend was cancelled or terminated"),
        (status = 400, description = "Invalid input, or the process has already finished or may not be stopped", body = ErrorBody),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 403, description = "The connection is read-only", body = ErrorBody),
        (status = 404, description = "No such connection", body = ErrorBody),
    )
)]
pub(crate) async fn signal(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiJson(body): ApiJson<SignalBackendBody>,
) -> Result<StatusCode, ApiError> {
    let body = body.validate()?;
    let connection = state.connections().get(&body.connection_id).await?;
    let signal = match body.action {
        SignalAction::Cancel => activity::Signal::Cancel,
        SignalAction::Terminate => activity::Signal::Terminate,
    };
    activity::signal_backend(state.pools(), &connection, &body.database, body.pid, signal).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The group's routes. Each path lists its methods; the router answers any other
/// method with the shared 405 (see `lib.rs`).
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/activity", get(list))
        .route("/api/activity/signal", post(signal))
}
