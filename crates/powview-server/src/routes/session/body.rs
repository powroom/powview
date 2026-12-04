//! The browser sign-in wire bodies and their zod-backed parsing.
//!
//! Re-exported from the parent module so the OpenAPI document keeps naming
//! `Credentials` and `PasswordChange`.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::http::error::ApiError;
use crate::routes::{input, zod};

/// The `signInFn` / `completeSetupFn` body.
#[derive(Debug, Deserialize, Serialize, ToSchema)]
#[serde(try_from = "input::Json")]
pub(crate) struct Credentials {
    /// The admin username; the server trims it.
    pub username: String,
    /// The password.
    pub password: String,
}

impl TryFrom<input::Json> for Credentials {
    type Error = ApiError;

    fn try_from(value: input::Json) -> Result<Self, Self::Error> {
        credentials_from_json(&value.0)
    }
}

/// The `changePasswordFn` body.
#[derive(Debug, Deserialize, Serialize, ToSchema)]
#[serde(try_from = "input::Json")]
pub(crate) struct PasswordChange {
    /// The current password.
    pub current: String,
    /// The new password; at least 8 characters.
    pub next: String,
}

impl TryFrom<input::Json> for PasswordChange {
    type Error = ApiError;

    fn try_from(value: input::Json) -> Result<Self, Self::Error> {
        password_change_from_json(&value.0)
    }
}

/// The `credentials` schema: two required strings, unknown keys ignored.
fn credentials_from_json(value: &serde_json::Value) -> Result<Credentials, ApiError> {
    let object = zod::object(value, "")?;
    Ok(Credentials {
        username: zod::string(object, "username", "")?.to_owned(),
        password: zod::string(object, "password", "")?.to_owned(),
    })
}

/// The `passwordChange` schema.
fn password_change_from_json(value: &serde_json::Value) -> Result<PasswordChange, ApiError> {
    let object = zod::object(value, "")?;
    Ok(PasswordChange {
        current: zod::string(object, "current", "")?.to_owned(),
        next: zod::string(object, "next", "")?.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use serde_json::json;

    use super::super::{SignInError, sign_in_error};
    use super::*;

    #[test]
    fn credential_bodies_use_the_zod_messages() {
        assert_eq!(
            credentials_from_json(&json!({ "username": "a", "password": "b" }))
                .expect("valid")
                .username,
            "a"
        );
        assert_eq!(
            credentials_from_json(&json!({ "username": "a" }))
                .expect_err("missing")
                .to_string(),
            "password: Invalid input: expected string, received undefined"
        );
        assert_eq!(
            credentials_from_json(&json!([]))
                .expect_err("array")
                .to_string(),
            "Invalid input: expected object, received array"
        );
        assert_eq!(
            password_change_from_json(&json!({ "current": "a", "next": 1 }))
                .expect_err("type")
                .to_string(),
            "next: Invalid input: expected string, received number"
        );
    }

    #[test]
    fn disabled_sign_in_is_a_400_like_the_auth_api() {
        let error = sign_in_error(SignInError::Disabled);
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            error.to_string(),
            "Sign-in is turned off (POWVIEW_AUTH=off)."
        );
        let error = sign_in_error(SignInError::WrongCredentials);
        assert_eq!(error.status(), StatusCode::UNAUTHORIZED);
    }
}
