//! The `signalBackend` wire body and its zod-backed parsing.

use serde::Deserialize;

use crate::http::error::ApiError;
use crate::routes::{input, zod};

/// The `signalBackend` schema.
pub(super) fn signal_from_json(value: &serde_json::Value) -> Result<SignalBackendInput, ApiError> {
    let object = zod::object(value, "")?;
    let connection_id = zod::string(object, "connectionId", "")?.to_owned();
    let database = zod::string(object, "database", "")?.to_owned();
    let pid = match object.get("pid") {
        Some(value) => zod::positive_integer(value, "pid")?,
        None => {
            return Err(ApiError::bad_request(
                "pid: Invalid input: expected number, received undefined",
            ));
        }
    };
    let action = zod::enum_field(object, "action", &["cancel", "terminate"], "")?.to_owned();
    Ok(SignalBackendInput {
        connection_id,
        database,
        pid,
        action,
    })
}

/// The validated `signalBackend` input.
#[derive(Debug, Deserialize)]
#[serde(try_from = "input::Json")]
pub(crate) struct SignalBackendInput {
    pub(crate) connection_id: String,
    pub(crate) database: String,
    pub(crate) pid: i64,
    pub(crate) action: String,
}

impl TryFrom<input::Json> for SignalBackendInput {
    type Error = ApiError;

    fn try_from(value: input::Json) -> Result<Self, Self::Error> {
        signal_from_json(&value.0)
    }
}
