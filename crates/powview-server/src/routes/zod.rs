//! The subset of the reference's schema helper (`src/lib/schema.ts`) the REST
//! routes need for their request bodies and query parameters.
//!
//! The reference's server functions validate their input with the schemas in
//! `src/api/validators.ts`; a failure becomes `parseBody`'s 400
//! `invalid_request` with the **first** issue, formatted as
//! `path: message` (`path` omitted at the root). The helpers here produce the
//! same messages, in the same order, so a ported frontend sees no change.
//!
//! Only the types used by this phase are covered: strings (with `trim`, `min`,
//! `max`), numbers (`int`, `min`, `max`, `positive`), booleans, literals,
//! enums, arrays and objects. Unknown object keys are ignored, like
//! `s.object` (never `s.strictObject`).

use powview_core::text::javascript_trim;
use serde_json::{Map, Value};

use crate::http::error::ApiError;

/// The largest integer JavaScript represents exactly (`Number.MAX_SAFE_INTEGER`).
pub(crate) const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// One validation problem. `cont` is zod's `continue`: a `false` issue stops
/// the checks that follow it, which decides how a union reports the failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Issue {
    /// The complete message, including its path.
    pub message: String,
    /// Whether later checks of the same value still run (zod's `continue`).
    pub cont: bool,
}

impl Issue {
    /// An issue that stops the remaining checks of its value.
    pub fn stop(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            cont: false,
        }
    }

    /// An issue that lets the remaining checks run.
    pub fn cont(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            cont: true,
        }
    }

    /// The 400 `invalid_request` response this issue produces.
    pub fn into_error(self) -> ApiError {
        ApiError::bad_request(self.message)
    }
}

/// What zod calls the received type.
pub(crate) fn received(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// `path: message`, or just `message` at the root.
pub(crate) fn at(path: &str, message: impl AsRef<str>) -> String {
    if path.is_empty() {
        message.as_ref().to_owned()
    } else {
        format!("{path}: {}", message.as_ref())
    }
}

/// A field path below `parent`.
pub(crate) fn join(parent: &str, key: &str) -> String {
    if parent.is_empty() {
        key.to_owned()
    } else {
        format!("{parent}.{key}")
    }
}

/// The object at `value`, or the reference's invalid-type issue.
pub(crate) fn object<'a>(value: &'a Value, path: &str) -> Result<&'a Map<String, Value>, ApiError> {
    value.as_object().ok_or_else(|| {
        ApiError::bad_request(at(
            path,
            format!(
                "Invalid input: expected object, received {}",
                received(value)
            ),
        ))
    })
}

/// `map[key]`, or `None` when the key is absent. A present `null` is a value.
pub(crate) fn get<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    map.get(key)
}

/// A required string field (`s.string()`).
pub(crate) fn string<'a>(
    map: &'a Map<String, Value>,
    key: &str,
    path: &str,
) -> Result<&'a str, ApiError> {
    let field = join(path, key);
    match get(map, key) {
        Some(Value::String(text)) => Ok(text),
        Some(other) => Err(ApiError::bad_request(at(
            &field,
            format!(
                "Invalid input: expected string, received {}",
                received(other)
            ),
        ))),
        None => Err(ApiError::bad_request(at(
            &field,
            "Invalid input: expected string, received undefined",
        ))),
    }
}

/// An optional string field (`s.string().optional()`): absent passes, `null`
/// does not.
pub(crate) fn optional_string<'a>(
    map: &'a Map<String, Value>,
    key: &str,
    path: &str,
) -> Result<Option<&'a str>, ApiError> {
    match get(map, key) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(other) => Err(ApiError::bad_request(at(
            &join(path, key),
            format!(
                "Invalid input: expected string, received {}",
                received(other)
            ),
        ))),
    }
}

/// A required boolean field.
pub(crate) fn boolean(map: &Map<String, Value>, key: &str, path: &str) -> Result<bool, ApiError> {
    let field = join(path, key);
    match get(map, key) {
        Some(Value::Bool(value)) => Ok(*value),
        Some(other) => Err(ApiError::bad_request(at(
            &field,
            format!(
                "Invalid input: expected boolean, received {}",
                received(other)
            ),
        ))),
        None => Err(ApiError::bad_request(at(
            &field,
            "Invalid input: expected boolean, received undefined",
        ))),
    }
}

/// An optional boolean field: absent passes, `null` does not.
pub(crate) fn optional_boolean(
    map: &Map<String, Value>,
    key: &str,
    path: &str,
) -> Result<Option<bool>, ApiError> {
    match get(map, key) {
        None => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(other) => Err(ApiError::bad_request(at(
            &join(path, key),
            format!(
                "Invalid input: expected boolean, received {}",
                received(other)
            ),
        ))),
    }
}

/// A number's type check (`s.number()`); `value` must be a JSON number.
pub(crate) fn number(value: &Value, path: &str) -> Result<f64, Issue> {
    match value {
        Value::Number(number) => number.as_f64().ok_or_else(|| {
            Issue::stop(at(
                path,
                format!(
                    "Invalid input: expected number, received {}",
                    received(value)
                ),
            ))
        }),
        other => Err(Issue::stop(at(
            path,
            format!(
                "Invalid input: expected number, received {}",
                received(other)
            ),
        ))),
    }
}

/// `Number.isInteger` plus zod's safe-integer bounds (`s.number().int()`).
///
/// A non-integer stops the checks; a whole number outside the safe range is a
/// bound issue and the remaining checks still run, exactly like zod.
pub(crate) fn integer(value: &Value, path: &str) -> Result<i64, Issue> {
    let number = number(value, path)?;
    if !number.is_finite() || number.fract() != 0.0 {
        return Err(Issue::stop(at(
            path,
            "Invalid input: expected int, received number",
        )));
    }
    if number > MAX_SAFE_INTEGER as f64 {
        return Err(Issue::cont(at(
            path,
            format!("Too big: expected int to be <={MAX_SAFE_INTEGER}"),
        )));
    }
    if number < -MAX_SAFE_INTEGER as f64 {
        return Err(Issue::cont(at(
            path,
            format!("Too small: expected int to be >=-{MAX_SAFE_INTEGER}"),
        )));
    }
    Ok(number as i64)
}

/// `s.number().int().min(min).max(max)`.
///
/// The `int` check runs first and stops on a non-integer; bounds do not stop,
/// so the first bound (min before max) is the reported issue.
pub(crate) fn int_range(value: &Value, path: &str, min: i64, max: i64) -> Result<i64, Issue> {
    let number = integer(value, path)?;
    if number < min {
        return Err(Issue::cont(at(
            path,
            format!("Too small: expected number to be >={min}"),
        )));
    }
    if number > max {
        return Err(Issue::cont(at(
            path,
            format!("Too big: expected number to be <={max}"),
        )));
    }
    Ok(number)
}

/// [`int_range`] as an `ApiError`, for callers outside a union.
pub(crate) fn int_range_api(
    value: &Value,
    path: &str,
    min: i64,
    max: i64,
) -> Result<i64, ApiError> {
    int_range(value, path, min, max).map_err(Issue::into_error)
}

/// `s.number().int().positive()`.
pub(crate) fn positive_integer(value: &Value, path: &str) -> Result<i64, ApiError> {
    let number = integer(value, path).map_err(Issue::into_error)?;
    if number <= 0 {
        return Err(ApiError::bad_request(at(
            path,
            "Too small: expected number to be >0",
        )));
    }
    Ok(number)
}

/// `s.string().trim()`; the returned slice is the trimmed text.
pub(crate) fn trimmed(value: &str) -> &str {
    javascript_trim(value)
}

/// `s.string().min(n)`: `chars` counts code points, like zod's string length.
pub(crate) fn min_chars(
    value: &str,
    min: usize,
    path: &str,
    message: Option<&str>,
) -> Result<(), ApiError> {
    if value.chars().count() >= min {
        return Ok(());
    }
    Err(ApiError::bad_request(at(
        path,
        message.map_or_else(
            || format!("Too small: expected string to have >={min} characters"),
            str::to_owned,
        ),
    )))
}

/// `s.string().max(n)`: `chars` counts code points, like zod's string length.
pub(crate) fn max_chars(value: &str, max: usize, path: &str) -> Result<(), ApiError> {
    if value.chars().count() <= max {
        return Ok(());
    }
    Err(ApiError::bad_request(at(
        path,
        format!("Too big: expected string to have <={max} characters"),
    )))
}

/// `s.enum([...])`; the message lists every accepted value.
pub(crate) fn enum_value<'a>(
    value: &'a str,
    allowed: &[&'a str],
    path: &str,
) -> Result<&'a str, ApiError> {
    if allowed.contains(&value) {
        return Ok(value);
    }
    let message = if allowed.len() == 1 {
        format!("Invalid input: expected \"{}\"", allowed[0])
    } else {
        let list = allowed
            .iter()
            .map(|value| format!("\"{value}\""))
            .collect::<Vec<_>>()
            .join("|");
        format!("Invalid option: expected one of {list}")
    };
    Err(ApiError::bad_request(at(path, message)))
}

/// A required enum field: a missing key or a wrong type reports the enum's own
/// message, like the reference.
pub(crate) fn enum_field<'a>(
    map: &'a Map<String, Value>,
    key: &str,
    allowed: &[&'a str],
    path: &str,
) -> Result<&'a str, ApiError> {
    match get(map, key) {
        Some(Value::String(text)) => enum_value(text, allowed, &join(path, key)),
        _ => {
            Err(enum_value("", allowed, &join(path, key))
                .expect_err("the empty probe never matches"))
        }
    }
}

/// A required-but-nullable string field (`s.string().nullable()`): the key must
/// be present, `null` becomes `None`, anything else runs the string check —
/// including a missing key, which reports `undefined` like the inner schema.
pub(crate) fn nullable_string<'a>(
    map: &'a Map<String, Value>,
    key: &str,
    path: &str,
) -> Result<Option<&'a str>, ApiError> {
    match get(map, key) {
        None => Err(ApiError::bad_request(at(
            &join(path, key),
            "Invalid input: expected string, received undefined",
        ))),
        Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(other) => Err(ApiError::bad_request(at(
            &join(path, key),
            format!(
                "Invalid input: expected string, received {}",
                received(other)
            ),
        ))),
    }
}

/// A patch string field (`s.string().nullable().optional()`): absent keeps the
/// value, `null` clears it, a string sets it.
pub(crate) fn patch_string(
    map: &Map<String, Value>,
    key: &str,
    path: &str,
) -> Result<Option<Option<String>>, ApiError> {
    match get(map, key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(text)) => Ok(Some(Some(text.clone()))),
        Some(other) => Err(ApiError::bad_request(at(
            &join(path, key),
            format!(
                "Invalid input: expected string, received {}",
                received(other)
            ),
        ))),
    }
}

/// A required-but-nullable enum field (`s.enum([...]).nullable()`): `null`
/// becomes `None`, anything else runs the enum check — including a missing key
/// or a wrong type, which report the enum's own message like the reference.
pub(crate) fn nullable_enum_field<'a>(
    map: &'a Map<String, Value>,
    key: &str,
    allowed: &[&'a str],
    path: &str,
) -> Result<Option<&'a str>, ApiError> {
    // `""` never matches, so this always builds the reference's invalid-option error.
    let invalid = || enum_value("", allowed, &join(path, key)).expect_err("empty probe is invalid");
    match get(map, key) {
        None => Err(invalid()),
        Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => enum_value(text, allowed, &join(path, key)).map(Some),
        Some(_) => Err(invalid()),
    }
}

/// A `s.union([s.null(), s.number().int().min(min).max(max)])` field: `null`
/// becomes `None`, a number runs the range check, and anything else — or a
/// number that fails the integer check — is the bare `Invalid input` the
/// reference reports. A bound failure (`Too small`/`Too big`) passes through.
pub(crate) fn nullable_int_union(
    map: &Map<String, Value>,
    key: &str,
    path: &str,
    min: i64,
    max: i64,
) -> Result<Option<i64>, ApiError> {
    let field = join(path, key);
    let bare = || ApiError::bad_request(format!("{field}: Invalid input"));
    match get(map, key) {
        None => Err(bare()),
        Some(Value::Null) => Ok(None),
        Some(value @ Value::Number(_)) => match int_range(value, &field, min, max) {
            Ok(number) => Ok(Some(number)),
            Err(issue) if issue.cont => Err(issue.into_error()),
            Err(_) => Err(bare()),
        },
        Some(_) => Err(bare()),
    }
}

/// An array field with a length cap: elements validate first, in order, and
/// the length is checked after them — the reference reports the first element
/// problem before the length problem.
pub(crate) fn check_array<'a>(
    map: &'a Map<String, Value>,
    key: &str,
    path: &str,
    max: usize,
    max_message: Option<&str>,
    each: impl Fn(&'a Value, &str) -> Result<(), ApiError>,
) -> Result<&'a Vec<Value>, ApiError> {
    let field = join(path, key);
    let list = match get(map, key) {
        Some(Value::Array(list)) => list,
        Some(other) => {
            return Err(ApiError::bad_request(at(
                &field,
                format!(
                    "Invalid input: expected array, received {}",
                    received(other)
                ),
            )));
        }
        None => {
            return Err(ApiError::bad_request(at(
                &field,
                "Invalid input: expected array, received undefined",
            )));
        }
    };
    for (index, value) in list.iter().enumerate() {
        each(value, &format!("{field}.{index}"))?;
    }
    if list.len() > max {
        return Err(ApiError::bad_request(at(
            &field,
            max_message.map_or_else(
                || format!("Too big: expected array to have <={max} items"),
                str::to_owned,
            ),
        )));
    }
    Ok(list)
}

/// An optional enum field: absent passes, `null` does not.
pub(crate) fn optional_enum_field<'a>(
    map: &'a Map<String, Value>,
    key: &str,
    allowed: &[&'a str],
    path: &str,
) -> Result<Option<&'a str>, ApiError> {
    if !map.contains_key(key) {
        return Ok(None);
    }
    enum_field(map, key, allowed, path).map(Some)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn message(error: ApiError) -> String {
        error.to_string()
    }

    #[test]
    fn string_and_object_messages_match_zod() {
        let value = json!({ "name": 5, "tags": ["a"], "flag": null });
        assert_eq!(
            message(string(value.as_object().expect("object"), "name", "").expect_err("type")),
            "name: Invalid input: expected string, received number"
        );
        assert_eq!(
            message(
                string(value.as_object().expect("object"), "missing", "").expect_err("missing")
            ),
            "missing: Invalid input: expected string, received undefined"
        );
        assert_eq!(
            message(object(&json!([]), "").expect_err("not an object")),
            "Invalid input: expected object, received array"
        );
        assert_eq!(
            message(
                optional_string(value.as_object().expect("object"), "flag", "").expect_err("null")
            ),
            "flag: Invalid input: expected string, received null"
        );
    }

    #[test]
    fn number_checks_follow_zods_order() {
        assert_eq!(
            message(int_range_api(&json!(5.5), "port", 1, 65535).expect_err("float")),
            "port: Invalid input: expected int, received number"
        );
        assert_eq!(
            message(int_range_api(&json!(0), "port", 1, 65535).expect_err("low")),
            "port: Too small: expected number to be >=1"
        );
        assert_eq!(
            message(int_range_api(&json!(70000), "port", 1, 65535).expect_err("high")),
            "port: Too big: expected number to be <=65535"
        );
        assert_eq!(
            message(int_range_api(&json!("5"), "port", 1, 65535).expect_err("text")),
            "port: Invalid input: expected number, received string"
        );
        assert_eq!(
            message(int_range_api(&json!(u64::MAX), "port", 1, 65535).expect_err("huge")),
            "port: Too big: expected int to be <=9007199254740991"
        );
        assert_eq!(
            message(positive_integer(&json!(0), "pid").expect_err("zero")),
            "pid: Too small: expected number to be >0"
        );
        assert_eq!(
            int_range_api(&json!(65535), "port", 1, 65535).expect("fits"),
            65535
        );
    }

    #[test]
    fn length_and_enum_messages_match_zod() {
        assert_eq!(
            message(max_chars(&"😀".repeat(121), 120, "name").expect_err("long")),
            "name: Too big: expected string to have <=120 characters"
        );
        assert!(max_chars(&"😀".repeat(120), 120, "name").is_ok());
        assert_eq!(
            message(min_chars("", 1, "host", Some("Host is required")).expect_err("empty")),
            "host: Host is required"
        );
        assert_eq!(
            message(enum_value("pink", &["blue", "rose"], "color").expect_err("enum")),
            "color: Invalid option: expected one of \"blue\"|\"rose\""
        );
    }
}
