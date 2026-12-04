//! `GET /api/v1/audit`: the audit log, newest first.

use axum::http::{StatusCode, Uri};
use powview_core::audit::{self, AuditEntry};
use serde_json::{Number, Value};

use crate::http::error::{ApiError, json_response};
use crate::http::state::ApiState;
use crate::http::util::query_param;
use crate::routes::v1::access::require_admin_user;

/// `GET /api/v1/audit?limit=N`, with `limit` defaulting to 100.
///
/// # Errors
/// [`ApiError`] 400 `invalid_request` for a bad limit, 403 for API-token
/// principals.
pub(crate) async fn list(
    _state: &ApiState,
    principal: &powview_core::token::Principal,
    uri: &Uri,
) -> Result<axum::response::Response, ApiError> {
    require_admin_user(principal)?;
    let limit = match query_param(uri, "limit") {
        Some(raw) => parse_limit(&raw)?,
        None => 100,
    };
    let entries = audit::read_audit(limit)
        .await
        .map_err(|error| ApiError::Internal(error.to_string()))?;
    let value = audit_value(&entries)?;
    json_response(&value, StatusCode::OK)
}

/// The audit limit rule: a whole number from 1 to 1000.
fn parse_limit(raw: &str) -> Result<usize, ApiError> {
    let invalid = || ApiError::bad_request("limit must be a whole number from 1 to 1000.");
    let Some(number) = javascript_number(raw) else {
        return Err(invalid());
    };
    if !number.is_finite() || number.fract() != 0.0 {
        return Err(invalid());
    }
    if !(1.0..=1000.0).contains(&number) {
        return Err(invalid());
    }
    Ok(number as usize)
}

/// `Number(text)`, including the radix prefixes and `Infinity`.
fn javascript_number(text: &str) -> Option<f64> {
    let text = text.trim();
    if text.is_empty() {
        return Some(0.0);
    }
    for (prefix, radix) in [
        ("0x", 16),
        ("0X", 16),
        ("0b", 2),
        ("0B", 2),
        ("0o", 8),
        ("0O", 8),
    ] {
        if let Some(rest) = text.strip_prefix(prefix) {
            if rest.is_empty() {
                return None;
            }
            let mut value = 0.0;
            for character in rest.chars() {
                let digit = character.to_digit(radix)?;
                value = value * f64::from(radix) + f64::from(digit);
            }
            return Some(value);
        }
    }
    match text {
        "Infinity" | "+Infinity" => return Some(f64::INFINITY),
        "-Infinity" => return Some(f64::NEG_INFINITY),
        _ => {}
    }
    // `f64::from_str` also accepts "inf" and "NaN", which `Number` does not.
    if !text.chars().all(|character| {
        character.is_ascii_digit() || matches!(character, '+' | '-' | '.' | 'e' | 'E')
    }) {
        return None;
    }
    text.parse::<f64>().ok()
}

/// Entries as the reference returns them.
///
/// `durationMs` is a whole number in every entry the reference writes, and
/// `JSON.stringify` prints it without a fraction. Rust stores the duration as
/// `f64`, so whole values are emitted as integers; a hand-edited fractional
/// value keeps its fraction.
fn audit_value(entries: &[AuditEntry]) -> Result<Value, ApiError> {
    let mut value = serde_json::to_value(entries).map_err(|error| {
        ApiError::Internal(format!("could not serialize the audit log: {error}"))
    })?;
    if let Value::Array(items) = &mut value {
        for item in items {
            let Some(object) = item.as_object_mut() else {
                continue;
            };
            let Some(Value::Number(number)) = object.get("durationMs") else {
                continue;
            };
            if let Some(duration) = number.as_f64()
                && duration.fract() == 0.0
                && duration >= 0.0
                && duration <= i64::MAX as f64
            {
                object.insert(
                    "durationMs".to_owned(),
                    Value::Number(Number::from(duration as i64)),
                );
            }
        }
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use powview_core::audit::{AuditAccess, RowCount};

    #[test]
    fn limits_follow_javascript_number() {
        assert_eq!(parse_limit("1").expect("one"), 1);
        assert_eq!(parse_limit("+5").expect("plus"), 5);
        assert_eq!(parse_limit("5.").expect("trailing dot"), 5);
        assert_eq!(parse_limit("1e2").expect("exponent"), 100);
        assert_eq!(parse_limit("0x10").expect("hex"), 16);
        assert_eq!(parse_limit("0b101").expect("binary"), 5);
        assert_eq!(parse_limit("0o10").expect("octal"), 8);
        for bad in ["0", "1001", "abc", "1.5", "NaN", "inf", "-1"] {
            let error = parse_limit(bad).expect_err(bad);
            assert_eq!(
                error.to_string(),
                "limit must be a whole number from 1 to 1000."
            );
        }
    }

    #[test]
    fn whole_durations_are_serialized_without_a_fraction() {
        let entry = AuditEntry {
            at: "2026-12-03T00:00:00.000Z".to_owned(),
            source: powview_core::audit::AuditSource::Api,
            actor: "reader".to_owned(),
            token_id: None,
            connection_id: "c".to_owned(),
            connection_name: "C".to_owned(),
            database: "d".to_owned(),
            access: AuditAccess::Read,
            sql: "select 1".to_owned(),
            ok: true,
            error: None,
            row_count: RowCount::Value(1),
            duration_ms: 5.0,
        };
        let value = audit_value(&[entry]).expect("serializes");
        assert_eq!(value[0]["durationMs"], Value::Number(Number::from(5)));
        assert_eq!(
            serde_json::to_string(&value).expect("text"),
            "[{\"at\":\"2026-12-03T00:00:00.000Z\",\"source\":\"api\",\"actor\":\"reader\",\"connectionId\":\"c\",\"connectionName\":\"C\",\"database\":\"d\",\"access\":\"read\",\"sql\":\"select 1\",\"ok\":true,\"rowCount\":1,\"durationMs\":5}]"
        );
    }
}
