//! `GET /api/v1/audit`: the audit log, newest first.

use axum::Json;
use axum::extract::State;
use powview_core::auth::audit::AuditEntry;
use serde::Deserialize;

use crate::http::error::{ApiError, ErrorBody};
use crate::http::extract::{ApiQuery, empty_as_none};
use crate::http::state::ApiState;
use crate::routes::v1::access::TokenAdmin;

/// The most entries one audit request may ask for. Both audit routes and the command line share it.
pub(crate) const LIMIT_MAX: u16 = 1000;

/// The entries a request gets when it does not name a limit.
const LIMIT_DEFAULT: u16 = 100;

/// The `GET /api/v1/audit` query string.
#[derive(Debug, Deserialize)]
pub(crate) struct AuditQuery {
    /// How many entries, from 1 to 1000. Defaults to 100. An empty value is absent.
    #[serde(default, deserialize_with = "empty_as_none")]
    limit: Option<u16>,
}

impl AuditQuery {
    /// Fills in the default and checks the limit range.
    ///
    /// # Errors
    /// [`ApiError`] 400 `invalid_request` when the limit is 0 or above 1000.
    fn validate(self) -> Result<u16, ApiError> {
        check_limit(self.limit.unwrap_or(LIMIT_DEFAULT))
    }
}

/// The limit of an audit request, which must be from 1 to [`LIMIT_MAX`]. Both `/api/audit` and
/// `/api/v1/audit` use this rule.
///
/// # Errors
/// [`ApiError`] 400 `invalid_request` when the limit is 0 or above [`LIMIT_MAX`].
pub(crate) fn check_limit(limit: u16) -> Result<u16, ApiError> {
    if !(1..=LIMIT_MAX).contains(&limit) {
        return Err(ApiError::bad_request(format!(
            "`limit` must be from 1 to {LIMIT_MAX}."
        )));
    }
    Ok(limit)
}

/// `GET /api/v1/audit?limit=N`, with `limit` defaulting to 100.
///
/// # Errors
/// [`ApiError`] 400 `invalid_request` for a bad limit, 403 for API-token
/// principals.
#[utoipa::path(
    get,
    path = "/api/v1/audit",
    tag = "audit",
    params((
        "limit" = Option<u16>,
        Query,
        minimum = 1,
        maximum = 1000,
        description = "How many entries, 1 to 1000; default 100"
    )),
    responses(
        (status = 200, description = "The audit entries, newest first"),
        (status = 400, description = "Invalid limit", body = ErrorBody),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 403, description = "An API token; only the signed-in admin may read the log", body = ErrorBody),
    )
)]
pub(crate) async fn list(
    State(state): State<ApiState>,
    _: TokenAdmin,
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

#[cfg(test)]
mod tests {
    use super::*;
    use powview_core::auth::audit::AuditAccess;
    use serde_json::{Number, Value, json};

    /// The limit of a query string with these values, as the handler reads it.
    fn limit(value: Value) -> Result<u16, String> {
        serde_json::from_value::<AuditQuery>(value)
            .map_err(|error| error.to_string())
            .and_then(|query| query.validate().map_err(|error| error.to_string()))
    }

    #[test]
    fn limits_are_whole_numbers_from_1_to_1000() {
        assert_eq!(limit(json!({})).expect("default"), 100);
        assert_eq!(limit(json!({ "limit": "" })).expect("empty is absent"), 100);
        assert_eq!(limit(json!({ "limit": "1" })).expect("one"), 1);
        assert_eq!(limit(json!({ "limit": "1000" })).expect("maximum"), 1000);
        assert_eq!(
            limit(json!({ "limit": "0" })).expect_err("zero"),
            "`limit` must be from 1 to 1000."
        );
        assert_eq!(
            limit(json!({ "limit": "1001" })).expect_err("too big"),
            "`limit` must be from 1 to 1000."
        );
        assert!(limit(json!({ "limit": "1.5" })).is_err());
        assert!(limit(json!({ "limit": "-1" })).is_err());
        assert!(limit(json!({ "limit": "abc" })).is_err());
    }

    #[test]
    fn durations_are_serialized_as_whole_numbers() {
        let entry = AuditEntry {
            at: "2026-12-03T00:00:00.000Z".parse().expect("a time"),
            source: powview_core::auth::audit::AuditSource::Api,
            actor: "reader".to_owned(),
            token_id: None,
            connection_id: "c".to_owned(),
            connection_name: "C".to_owned(),
            database: "d".to_owned(),
            access: AuditAccess::Read,
            sql: "select 1".to_owned(),
            ok: true,
            error: None,
            row_count: Some(1),
            duration_ms: 5,
        };
        let value = serde_json::to_value(&[entry]).expect("serializes");
        assert_eq!(value[0]["durationMs"], Value::Number(Number::from(5)));
        assert_eq!(
            serde_json::to_string(&value).expect("text"),
            "[{\"at\":\"2026-12-03T00:00:00.000Z\",\"source\":\"api\",\"actor\":\"reader\",\"connectionId\":\"c\",\"connectionName\":\"C\",\"database\":\"d\",\"access\":\"read\",\"sql\":\"select 1\",\"ok\":true,\"rowCount\":1,\"durationMs\":5}]"
        );
    }
}
