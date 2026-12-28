//! `/api/audit`: the AI access audit log.
//!
//! Reading and rotation live in
//! [`powview_core::auth::audit`]; the limit rule is [`crate::routes::v1::audit::check_limit`],
//! shared with `/api/v1/audit`.
//!
//! Path: `GET /api/audit?limit=100`, with `limit` from 1 to 1000.

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use powview_core::auth::audit::AuditEntry;
use serde::Deserialize;

use crate::http::error::{ApiError, ErrorBody};
use crate::http::extract::ApiQuery;
use crate::http::principal::BrowserUser;
use crate::http::state::ApiState;
use crate::routes::v1::audit::check_limit;

/// The `GET /api/audit` query string.
#[derive(Debug, Deserialize)]
pub(crate) struct AuditQuery {
    /// How many entries, from 1 to 1000.
    limit: u16,
}

impl AuditQuery {
    /// Checks the limit range.
    ///
    /// # Errors
    /// [`ApiError`] 400 when the limit is 0 or above 1000.
    fn validate(self) -> Result<u16, ApiError> {
        check_limit(self.limit)
    }
}

/// `GET /api/audit` → `AuditEntry[]`, newest first.
#[utoipa::path(
    get,
    path = "/api/audit",
    tag = "audit",
    params(("limit" = u16, Query, description = "How many entries, 1 to 1000")),
    responses(
        (status = 200, description = "The newest audit entries, newest first"),
        (status = 400, description = "Invalid limit", body = ErrorBody),
        (status = 401, description = "No principal", body = ErrorBody),
    )
)]
pub(crate) async fn list(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiQuery(query): ApiQuery<AuditQuery>,
) -> Result<Json<Vec<AuditEntry>>, ApiError> {
    let limit = query.validate()?;
    let entries = state
        .audit()
        .read(usize::from(limit))
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(entries))
}

/// The group's routes. The path lists its method; the router answers any other
/// method with the shared 405 (see `lib.rs`).
pub fn router() -> Router<ApiState> {
    Router::new().route("/api/audit", get(list))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn validate(limit: serde_json::Value) -> Result<u16, ApiError> {
        serde_json::from_value::<AuditQuery>(json!({ "limit": limit }))
            .expect("parses")
            .validate()
    }

    #[test]
    fn limit_must_be_from_1_to_1000() {
        assert_eq!(validate(json!(100)).expect("valid"), 100);
        assert_eq!(
            validate(json!(0)).expect_err("zero").to_string(),
            "`limit` must be from 1 to 1000."
        );
        assert_eq!(
            validate(json!(1001)).expect_err("high").to_string(),
            "`limit` must be from 1 to 1000."
        );
    }

    #[test]
    fn limit_is_a_typed_whole_number() {
        let fraction =
            serde_json::from_value::<AuditQuery>(json!({ "limit": 1.5 })).expect_err("fraction");
        assert!(fraction.to_string().contains("invalid type"), "{fraction}");
        let missing = serde_json::from_value::<AuditQuery>(json!({})).expect_err("required");
        assert!(
            missing.to_string().contains("missing field `limit`"),
            "{missing}"
        );
    }
}
