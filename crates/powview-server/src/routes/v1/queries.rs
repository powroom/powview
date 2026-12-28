//! `/api/v1/query`: the audited REST query path.

use axum::Json;
use axum::extract::State;
use powview_core::auth::audit::AuditSource;
use powview_core::query::agent::AgentQueryResult;

use crate::http::error::{ApiError, ErrorBody};
use crate::http::extract::ApiJson;
use crate::http::principal::Authenticated;
use crate::http::state::ApiState;
use crate::routes::v1::access::run_query;
use crate::routes::v1::body::QueryBody;

/// `POST /api/v1/query`.
///
/// # Errors
/// [`ApiError`] 400 for a bad body or a failed query, 403 for a refused
/// write, 404 for an unknown connection.
#[utoipa::path(
    post,
    path = "/api/v1/query",
    tag = "query",
    request_body = QueryBody,
    responses(
        (status = 200, description = "The result of the statement"),
        (status = 400, description = "Invalid input, or the database rejected the query", body = ErrorBody),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 403, description = "No access, or a write the connection does not allow", body = ErrorBody),
        (status = 404, description = "No such connection", body = ErrorBody),
    )
)]
pub(crate) async fn query(
    State(state): State<ApiState>,
    Authenticated(principal): Authenticated,
    ApiJson(body): ApiJson<QueryBody>,
) -> Result<Json<AgentQueryResult>, ApiError> {
    let input = body.validate()?;
    let result = run_query(&state, &principal, AuditSource::Api, &input).await?;
    Ok(Json(result))
}
