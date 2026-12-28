//! Readers for the fields of a JSON object, for `#[serde(deserialize_with = "…")]`.
//!
//! They say what serde's `Option` alone does not: whether a key may be missing, whether it may be
//! `null`, and whether an empty text is a value. The data files and the request bodies share them.

use serde::{Deserialize, Deserializer};

/// Reads a field that must be present and may be `null`: `null` and a value both read as the
/// `Option`. Without a serde default, a missing key is a `missing field` error.
///
/// # Errors
/// The deserializer's error when the value has another type.
pub fn required_nullable<'de, T, D>(deserializer: D) -> Result<Option<T>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer)
}

/// Reads a field that may be missing but not `null`: a `null` is a type error, like any other wrong
/// type. Use it with `#[serde(default)]`, so a missing key is `None`.
///
/// # Errors
/// The deserializer's error when the value has another type.
pub fn optional_non_null<'de, T, D>(deserializer: D) -> Result<Option<T>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// Reads a field where a missing key and `null` mean different things: `null` is an inner `None`,
/// and with `#[serde(default)]` a missing key is an outer `None`.
///
/// # Errors
/// The deserializer's error when the value has another type.
pub fn present_or_null<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// The one rule for a text that may be empty: an empty text is no value.
///
/// Passwords, SSH secrets, comments and the names of environment variables and files use it, so an
/// empty text means "not set" wherever it is read. Spaces are a value: a secret of spaces is a
/// secret.
pub fn text_or_none(text: String) -> Option<String> {
    (!text.is_empty()).then_some(text)
}

/// Reads a text where `null` and an empty text both mean "not set", see [`text_or_none`]. A missing
/// key is an error, or `None` with `#[serde(default)]`.
///
/// # Errors
/// The deserializer's error when the value is not a text or `null`.
pub fn empty_text_as_none<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(|text| text.and_then(text_or_none))
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use serde_json::json;

    use super::*;

    #[derive(Debug, PartialEq, Deserialize)]
    struct Fields {
        #[serde(deserialize_with = "required_nullable")]
        required: Option<u8>,
        #[serde(default, deserialize_with = "optional_non_null")]
        optional: Option<u8>,
        #[serde(default, deserialize_with = "present_or_null")]
        patch: Option<Option<u8>>,
        #[serde(deserialize_with = "empty_text_as_none")]
        text: Option<String>,
    }

    fn read(value: serde_json::Value) -> Result<Fields, String> {
        serde_json::from_value(value).map_err(|error| error.to_string())
    }

    #[test]
    fn null_and_a_missing_key_are_told_apart() {
        let empty = Fields {
            required: None,
            optional: None,
            patch: None,
            text: None,
        };
        assert_eq!(read(json!({ "required": null, "text": null })), Ok(empty));
        assert_eq!(
            read(json!({ "required": 1, "optional": 2, "patch": null, "text": " " })),
            Ok(Fields {
                required: Some(1),
                optional: Some(2),
                patch: Some(None),
                text: Some(" ".to_owned()),
            })
        );
        assert_eq!(
            read(json!({ "required": 1, "patch": 3, "text": "" })),
            Ok(Fields {
                required: Some(1),
                optional: None,
                patch: Some(Some(3)),
                text: None,
            })
        );
    }

    #[test]
    fn a_missing_required_key_and_a_null_optional_are_refused() {
        let error = read(json!({ "text": null })).expect_err("no `required`");
        assert_eq!(error, "missing field `required`");
        let error = read(json!({ "required": null })).expect_err("no `text`");
        assert_eq!(error, "missing field `text`");
        let error =
            read(json!({ "required": 1, "text": "", "optional": null })).expect_err("a null");
        assert_eq!(error, "invalid type: null, expected u8");
    }
}
