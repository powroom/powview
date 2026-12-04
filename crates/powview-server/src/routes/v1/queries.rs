//! `/api/v1/query`: the audited REST query path.

use axum::body::Body;
use axum::http::{HeaderMap, StatusCode};
use powview_core::audit::AuditSource;

use crate::http::error::{ApiError, json_response};
use crate::http::state::ApiState;
use crate::http::util::read_json;
use crate::routes::v1::access::{QueryInput, run_query};
use crate::routes::v1::body::query_body;

/// `POST /api/v1/query`.
///
/// # Errors
/// [`ApiError`] 400 for a bad body or a failed query, 403 for a refused
/// write, 404 for an unknown connection.
pub(crate) async fn query(
    state: &ApiState,
    principal: &powview_core::token::Principal,
    headers: &HeaderMap,
    body: Body,
) -> Result<axum::response::Response, ApiError> {
    let parsed = query_body(&read_json(headers, body).await?)?;
    let result = run_query(
        state,
        principal,
        AuditSource::Api,
        &QueryInput {
            connection: parsed.connection,
            sql: parsed.sql,
            database: parsed.database,
            max_rows: parsed.max_rows,
            write: parsed.write,
            explain: None,
        },
    )
    .await?;
    json_response(&result, StatusCode::OK)
}
