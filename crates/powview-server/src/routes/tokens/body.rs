//! The `createToken` wire body and its zod-backed parsing.
//!
//! The union rules for `connections` and `expiresInDays` live here, so the
//! route handler only sees the validated [`CreateTokenInput`].

use powview_core::auth_file::TokenScope;
use powview_core::token::{self, TokenExpiry};
use serde::Deserialize;

use crate::http::error::ApiError;
use crate::routes::{input, zod};

/// The validated create body.
#[derive(Debug, Deserialize)]
#[serde(try_from = "input::Json")]
pub(crate) struct CreateTokenInput {
    pub(crate) name: String,
    pub(crate) scope: TokenScope,
    pub(crate) connections: Option<Vec<String>>,
    pub(crate) expires_in_days: TokenExpiry,
}

impl TryFrom<input::Json> for CreateTokenInput {
    type Error = ApiError;

    fn try_from(value: input::Json) -> Result<Self, Self::Error> {
        create_token_from_json(&value.0)
    }
}

/// The `createToken` schema, including the union rules for `connections` and
/// `expiresInDays`.
fn create_token_from_json(value: &serde_json::Value) -> Result<CreateTokenInput, ApiError> {
    let object = zod::object(value, "")?;
    let name = zod::trimmed(zod::string(object, "name", "")?);
    zod::min_chars(name, 1, "name", None)?;
    zod::max_chars(name, 80, "name")?;

    let scope = match zod::optional_enum_field(object, "scope", &["read", "write", "admin"], "")? {
        Some(scope) => token::parse_scope(scope)
            .map_err(|error| ApiError::bad_request(format!("scope: {error}")))?,
        None => TokenScope::Read,
    };

    let connections = match zod::get(object, "connections") {
        None => None,
        Some(value) => Some(connections_from_json(value)?),
    };

    let expires_in_days = match zod::get(object, "expiresInDays") {
        None => TokenExpiry::Default,
        Some(value) => expires_in_days_from_json(value)?,
    };

    Ok(CreateTokenInput {
        name: name.to_owned(),
        scope,
        connections,
        expires_in_days,
    })
}

/// The `connections` union: `'all'` or a non-empty array of trimmed strings.
///
/// The union reports the array's issue only when every issue lets the checks
/// continue (a length failure); a type failure inside the array makes both
/// options fail and reports the generic `Invalid input`, like `schema.ts`.
fn connections_from_json(value: &serde_json::Value) -> Result<Vec<String>, ApiError> {
    let literal_fails = value.as_str() != Some("all");
    if !literal_fails {
        return Ok(Vec::new());
    }
    match value {
        serde_json::Value::Array(items) => {
            if items.is_empty() {
                return Err(ApiError::bad_request(
                    "connections: Too small: expected array to have >=1 items",
                ));
            }
            let mut refs = Vec::with_capacity(items.len());
            let mut first_cont: Option<String> = None;
            for (index, item) in items.iter().enumerate() {
                let path = format!("connections.{index}");
                match item {
                    serde_json::Value::String(text) => {
                        let text = zod::trimmed(text);
                        if text.is_empty() {
                            first_cont.get_or_insert(format!(
                                "{path}: Too small: expected string to have >=1 characters"
                            ));
                        }
                        refs.push(text.to_owned());
                    }
                    other => {
                        // A non-continuing failure: the array option is not the
                        // single option that got past its type check.
                        let _ = other;
                        return Err(ApiError::bad_request("connections: Invalid input"));
                    }
                }
            }
            match first_cont {
                Some(message) => Err(ApiError::bad_request(message)),
                None => Ok(refs),
            }
        }
        _ => Err(ApiError::bad_request("connections: Invalid input")),
    }
}

/// The `expiresInDays` union: `null` or a whole number from 1 to 3650.
fn expires_in_days_from_json(value: &serde_json::Value) -> Result<TokenExpiry, ApiError> {
    if value.is_null() {
        return Ok(TokenExpiry::Never);
    }
    let number = match value {
        serde_json::Value::Number(number) => number,
        _ => return Err(ApiError::bad_request("expiresInDays: Invalid input")),
    };
    let Some(number) = number.as_f64() else {
        return Err(ApiError::bad_request("expiresInDays: Invalid input"));
    };
    if !number.is_finite() || number.fract() != 0.0 {
        return Err(ApiError::bad_request("expiresInDays: Invalid input"));
    }
    if number > zod::MAX_SAFE_INTEGER as f64 {
        return Err(ApiError::bad_request(format!(
            "expiresInDays: Too big: expected int to be <={}",
            zod::MAX_SAFE_INTEGER
        )));
    }
    if number < 1.0 {
        return Err(ApiError::bad_request(
            "expiresInDays: Too small: expected number to be >=1",
        ));
    }
    if number > 3650.0 {
        return Err(ApiError::bad_request(
            "expiresInDays: Too big: expected number to be <=3650",
        ));
    }
    Ok(TokenExpiry::Days(number as u32))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn create_body_defaults_and_validates_like_the_reference() {
        let defaults = create_token_from_json(&json!({ "name": "  Agent  " })).expect("valid");
        assert_eq!(defaults.name, "Agent");
        assert_eq!(defaults.scope, TokenScope::Read);
        assert_eq!(defaults.connections, None);
        assert_eq!(defaults.expires_in_days, TokenExpiry::Default);

        assert_eq!(
            create_token_from_json(&json!({}))
                .expect_err("missing")
                .to_string(),
            "name: Invalid input: expected string, received undefined"
        );
        assert_eq!(
            create_token_from_json(&json!({ "name": "   " }))
                .expect_err("empty")
                .to_string(),
            "name: Too small: expected string to have >=1 characters"
        );
        assert_eq!(
            create_token_from_json(&json!({ "name": "A", "scope": "root" }))
                .expect_err("scope")
                .to_string(),
            "scope: Invalid option: expected one of \"read\"|\"write\"|\"admin\""
        );
        assert_eq!(
            create_token_from_json(&json!({ "name": "A", "connections": [] }))
                .expect_err("empty ids")
                .to_string(),
            "connections: Too small: expected array to have >=1 items"
        );
        assert_eq!(
            create_token_from_json(&json!({ "name": "A", "connections": ["   "] }))
                .expect_err("blank id")
                .to_string(),
            "connections.0: Too small: expected string to have >=1 characters"
        );
        assert_eq!(
            create_token_from_json(&json!({ "name": "A", "connections": ["a", 5] }))
                .expect_err("bad id")
                .to_string(),
            "connections: Invalid input"
        );
        assert_eq!(
            create_token_from_json(&json!({ "name": "A", "connections": 5 }))
                .expect_err("bad union")
                .to_string(),
            "connections: Invalid input"
        );
        assert_eq!(
            create_token_from_json(&json!({ "name": "A", "expiresInDays": 1.5 }))
                .expect_err("float")
                .to_string(),
            "expiresInDays: Invalid input"
        );
        assert_eq!(
            create_token_from_json(&json!({ "name": "A", "expiresInDays": 0 }))
                .expect_err("zero")
                .to_string(),
            "expiresInDays: Too small: expected number to be >=1"
        );
        assert_eq!(
            create_token_from_json(&json!({ "name": "A", "expiresInDays": 4000 }))
                .expect_err("high")
                .to_string(),
            "expiresInDays: Too big: expected number to be <=3650"
        );
        assert_eq!(
            create_token_from_json(&json!({ "name": "A", "expiresInDays": 30 }))
                .expect("days")
                .expires_in_days,
            TokenExpiry::Days(30)
        );
        assert_eq!(
            create_token_from_json(&json!({ "name": "A", "expiresInDays": null }))
                .expect("never")
                .expires_in_days,
            TokenExpiry::Never
        );
    }
}
