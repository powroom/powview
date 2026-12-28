//! The `POST /api/activity/signal` body and its value rules.

use serde::Deserialize;
use utoipa::ToSchema;

use crate::http::error::ApiError;
use crate::http::values::{Identifier, Reference};

/// The signal action: cancel the running query, or terminate the backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub(crate) enum SignalAction {
    /// Cancel the running query, keeping the connection.
    Cancel,
    /// Terminate the backend.
    Terminate,
}

/// The signal body.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SignalBackendBody {
    /// The connection id.
    #[schema(value_type = String)]
    pub connection_id: Reference,
    /// The database whose `pg_stat_activity` the pid belongs to.
    #[schema(value_type = String)]
    pub database: Identifier,
    /// The backend process id, a whole number from 1 up.
    pub pid: i32,
    /// `cancel` or `terminate`.
    pub action: SignalAction,
}

impl SignalBackendBody {
    /// Checks the pid is positive. PostgreSQL process ids are 32-bit integers,
    /// so the type bounds the largest value.
    ///
    /// # Errors
    /// [`ApiError`] 400 when the pid is zero or negative.
    pub(crate) fn validate(self) -> Result<Self, ApiError> {
        if self.pid < 1 {
            return Err(ApiError::bad_request(
                "`pid` must be a positive whole number.",
            ));
        }
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn parse(value: serde_json::Value) -> Result<SignalBackendBody, serde_json::Error> {
        serde_json::from_value(value)
    }

    #[test]
    fn pid_must_be_positive_and_fit_postgres_integers() {
        let body = |pid: i64| {
            parse(json!({ "connectionId": "c", "database": "d", "pid": pid, "action": "cancel" }))
                .expect("parses")
                .validate()
        };
        assert!(body(1).is_ok());
        assert!(body(i64::from(i32::MAX)).is_ok());
        assert_eq!(
            body(0).expect_err("zero").to_string(),
            "`pid` must be a positive whole number."
        );
        assert!(body(-1).is_err());
        // Above the 32-bit range the value is refused while it is read.
        assert!(
            serde_json::from_value::<SignalBackendBody>(json!({
                "connectionId": "c", "database": "d",
                "pid": i64::from(i32::MAX) + 1, "action": "cancel",
            }))
            .is_err()
        );
    }

    #[test]
    fn action_is_cancel_or_terminate() {
        let error = parse(json!({
            "connectionId": "c", "database": "d", "pid": 1, "action": "kill",
        }))
        .expect_err("unknown action");
        assert!(
            error.to_string().contains("unknown variant `kill`"),
            "{error}"
        );
        let error = parse(json!({ "connectionId": "c", "database": "d", "pid": 1 }))
            .expect_err("missing action");
        assert!(
            error.to_string().contains("missing field `action`"),
            "{error}"
        );
    }
}
