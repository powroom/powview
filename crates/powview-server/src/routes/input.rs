//! Typed request bodies and query strings for the REST route groups.
//!
//! The reference's client sends already-deserialized objects to its server
//! functions. The REST port receives JSON and query strings instead, so these
//! helpers turn them into the route modules' DTOs while keeping the reference
//! validator's messages: every failure is the `path: message` text `zod.rs`
//! produces (`Invalid input: expected …, received …`, `Too small`, …).
//!
//! [`read_json_body`] accepts a type whose `Deserialize` validates through
//! [`crate::routes::zod`], normally with `#[serde(try_from = "Json")]` on the
//! request struct. `serde_json::from_value` reports a custom deserialization
//! error without a line or column, so its `Display` is byte-identical to the
//! zod message.
//!
//! The query helpers mirror how the reference's query deserializer hands a
//! value to the validator: strings stay strings, `true`/`false` become
//! booleans, and numeric parameters are read as JSON numbers. A value that is
//! not a number stays the string it was and fails the number check, exactly
//! like the reference.

use axum::body::Body;
use axum::http::{HeaderMap, Uri};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::http::error::ApiError;
use crate::http::util::{query_param, read_json};
use crate::routes::zod;

/// The raw JSON value a request body starts as.
///
/// Routing request structs write `#[serde(try_from = "Json")]` and implement
/// `TryFrom<Json>` by running the zod validator; this keeps `serde_json::Value`
/// confined to the wire boundary instead of the handlers.
#[derive(Debug)]
pub(crate) struct Json(pub serde_json::Value);

impl<'de> serde::Deserialize<'de> for Json {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        serde_json::Value::deserialize(deserializer).map(Self)
    }
}

/// Reads a JSON body into a typed request DTO.
///
/// # Errors
/// [`ApiError`] 400 `invalid_json` for malformed JSON, `body_too_large`, or the
/// DTO's own `invalid_request` message. The DTO must only fail with a zod
/// message; `#[serde(try_from = "Json")]` guarantees that.
pub(crate) async fn read_json_body<T>(headers: &HeaderMap, body: Body) -> Result<T, ApiError>
where
    T: DeserializeOwned,
{
    let value = read_json(headers, body).await?;
    serde_json::from_value(value).map_err(|error| ApiError::bad_request(error.to_string()))
}

/// A required query-string field (`s.string()`). An absent or empty value is
/// the validator's `received undefined`.
pub(crate) fn string(uri: &Uri, key: &str) -> Result<String, ApiError> {
    query_param(uri, key).ok_or_else(|| zod::type_error(key, "string", None))
}

/// A required query-string enum (`s.enum([...])`), used for parameters such as
/// `kind=function|type`.
pub(crate) fn enum_field(uri: &Uri, key: &str, allowed: &[&str]) -> Result<String, ApiError> {
    match query_param(uri, key) {
        Some(text) if allowed.contains(&text.as_str()) => Ok(text),
        _ => Err(zod::enum_expected(key, allowed)),
    }
}

/// A required query-string boolean (`s.boolean()`): only the literals `true`
/// and `false` are booleans; anything else stays a string and fails the check.
pub(crate) fn boolean(uri: &Uri, key: &str) -> Result<bool, ApiError> {
    let Some(text) = query_param(uri, key) else {
        return Err(zod::type_error(key, "boolean", None));
    };
    let value = match text.as_str() {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        _ => Value::String(text),
    };
    match value {
        Value::Bool(value) => Ok(value),
        other => Err(zod::type_error(key, "boolean", Some(&other))),
    }
}

/// The JSON value a numeric query parameter denotes, or the string it was.
///
/// `?limit=10` is the number 10; `?limit=abc` stays a string and fails the
/// number check, like the deserialized reference input.
fn query_number(uri: &Uri, key: &str) -> Result<Option<Value>, ApiError> {
    let Some(raw) = query_param(uri, key) else {
        return Ok(None);
    };
    Ok(Some(
        serde_json::from_str::<Value>(&raw).unwrap_or(Value::String(raw)),
    ))
}

/// A query-string whole number that defaults when absent (`s.number().int().min().max().default(n)`).
pub(crate) fn int_or(
    uri: &Uri,
    key: &str,
    min: i64,
    max: i64,
    default: i64,
) -> Result<i64, ApiError> {
    match query_number(uri, key)? {
        None => Ok(default),
        Some(value @ Value::Number(_)) => zod::int_range_api(&value, key, min, max),
        Some(other) => Err(zod::type_error(key, "number", Some(&other))),
    }
}

/// A required query-string integer with no bounds (`s.number().int()`), used by
/// the explorer's `oid`.
pub(crate) fn integer(uri: &Uri, key: &str) -> Result<i64, ApiError> {
    match query_number(uri, key)? {
        None => Err(zod::type_error(key, "number", None)),
        Some(value) => zod::integer(&value, key).map_err(zod::Issue::into_error),
    }
}

/// A required query-string whole number, read like `Number(text)` first.
///
/// The audit limit's ported reader accepted JavaScript's looser numeric text
/// (`+1`, `1.`) before falling back to a string, so this helper keeps that
/// behaviour instead of [`int`]'s strict JSON-number rule.
pub(crate) fn int_js(uri: &Uri, key: &str, min: i64, max: i64) -> Result<i64, ApiError> {
    let Some(raw) = query_param(uri, key) else {
        return Err(zod::type_error(key, "number", None));
    };
    let value = match raw.parse::<f64>() {
        Ok(number) if number.is_finite() => serde_json::json!(number),
        _ => Value::String(raw),
    };
    match value {
        Value::Number(_) => zod::int_range_api(&value, key, min, max),
        other => Err(zod::type_error(key, "number", Some(&other))),
    }
}
