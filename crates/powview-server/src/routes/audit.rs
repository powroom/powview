//! `/api/audit`: the AI access audit log.
//!
//! Port of `listAuditFn` in `src/api/activity.functions.ts` and
//! `src/server/audit.server.ts`. Reading and rotation live in
//! [`powview_core::audit`]; this module validates the limit and maps the
//! errors.
//!
//! Path: `GET /api/audit?limit=100`, with `limit` from 1 to 1000.

use axum::Router;
use axum::body::Body;
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use axum::routing::any;
use powview_core::audit::{self, AuditAccess, AuditEntry, AuditSource, RowCount};
use serde::Serialize;

use crate::http::error::{ApiError, json_response};
use crate::http::principal::require_browser_user;
use crate::http::state::ApiState;
use crate::http::util::{empty_response, guard_mutation};
use crate::routes::input;

/// One `/api/audit` request.
pub(crate) async fn handle(
    State(state): State<ApiState>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Response {
    match route(state, &uri, &method, &headers, body).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn route(
    state: ApiState,
    uri: &axum::http::Uri,
    method: &Method,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let _ = body;
    let tail = uri.path().strip_prefix("/api/audit").unwrap_or(uri.path());
    let Some(decoded) = crate::http::util::decode_path(tail) else {
        return Ok(empty_response(StatusCode::BAD_REQUEST));
    };
    if !decoded.trim_matches('/').is_empty() {
        return Err(ApiError::not_found("No such audit endpoint."));
    }
    if *method != Method::GET {
        return Err(ApiError::method_not_allowed(&["GET"]));
    }
    guard_mutation(method, headers, uri)?;
    require_browser_user(&state, headers).await?;
    list(uri).await
}

/// `GET /api/audit` → `AuditEntry[]`, newest first.
#[utoipa::path(
    get,
    path = "/api/audit",
    tag = "audit",
    params(("limit" = i64, Query, description = "How many entries, 1 to 1000")),
    responses(
        (status = 200, description = "The newest audit entries, newest first"),
        (status = 400, description = "Invalid limit", body = crate::http::error::ErrorBody),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn list(uri: &axum::http::Uri) -> Result<Response, ApiError> {
    let limit = limit_from_query(uri)?;
    let entries = audit::read_audit(limit)
        .await
        .map_err(|error| ApiError::Internal(error.to_string()))?;
    let entries: Vec<AuditEntryBody> = entries.iter().map(AuditEntryBody::from).collect();
    json_response(&entries, StatusCode::OK)
}

/// The `listAudit` schema: a required whole number from 1 to 1000.
fn limit_from_query(uri: &axum::http::Uri) -> Result<usize, ApiError> {
    Ok(input::int_js(uri, "limit", 1, 1000)? as usize)
}

/// One audit entry in the reference's field order.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AuditEntryBody {
    at: String,
    source: AuditSource,
    actor: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    token_id: Option<String>,
    connection_id: String,
    connection_name: String,
    database: String,
    access: AuditAccess,
    sql: String,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "row_count_is_absent")]
    row_count: RowCount,
    duration_ms: JsNumber,
}

impl From<&AuditEntry> for AuditEntryBody {
    fn from(entry: &AuditEntry) -> Self {
        Self {
            at: entry.at.clone(),
            source: entry.source,
            actor: entry.actor.clone(),
            token_id: entry.token_id.clone(),
            connection_id: entry.connection_id.clone(),
            connection_name: entry.connection_name.clone(),
            database: entry.database.clone(),
            access: entry.access,
            sql: entry.sql.clone(),
            ok: entry.ok,
            error: entry.error.clone(),
            row_count: entry.row_count,
            duration_ms: JsNumber(entry.duration_ms),
        }
    }
}

fn row_count_is_absent(value: &RowCount) -> bool {
    matches!(value, RowCount::Absent)
}

/// A number printed the way `JSON.stringify` prints JavaScript numbers: an
/// integral value has no decimal point, so `3.0` is `3`.
#[derive(Debug)]
struct JsNumber(f64);

impl Serialize for JsNumber {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let value = self.0;
        if value.is_finite()
            && value.fract() == 0.0
            && let Ok(integer) = i64::try_from(value as i128)
        {
            return serializer.serialize_i64(integer);
        }
        serializer.serialize_f64(value)
    }
}

/// The group's routes.
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/audit", any(handle))
        .route("/api/audit/", any(handle))
        .route("/api/audit/{*splat}", any(handle))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uri(query: &str) -> axum::http::Uri {
        format!("http://localhost/api/audit?{query}")
            .parse()
            .expect("uri")
    }

    #[test]
    fn limit_is_validated_like_the_reference() {
        assert_eq!(limit_from_query(&uri("limit=100")).expect("valid"), 100);
        assert_eq!(
            limit_from_query(&uri("limit=0"))
                .expect_err("zero")
                .to_string(),
            "limit: Too small: expected number to be >=1"
        );
        assert_eq!(
            limit_from_query(&uri("limit=1001"))
                .expect_err("high")
                .to_string(),
            "limit: Too big: expected number to be <=1000"
        );
        assert_eq!(
            limit_from_query(&uri("limit=1.5"))
                .expect_err("float")
                .to_string(),
            "limit: Invalid input: expected int, received number"
        );
        assert_eq!(
            limit_from_query(&uri("")).expect_err("missing").to_string(),
            "limit: Invalid input: expected number, received undefined"
        );
    }
}
