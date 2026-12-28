//! PostgreSQL names, references and text values, checked where they enter the server.
//!
//! [`Identifier`] and [`Reference`] are read from JSON bodies, from the query string and from MCP
//! arguments. A wrong value is a 400 that names the field, so a handler only sees checked values.
//! [`label`] and [`checked_host`] are the text rules of the same kind.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use super::error::ApiError;

/// The longest PostgreSQL name, in bytes. PostgreSQL cuts a longer identifier to this
/// length when it reads a statement, so a changing statement that quotes a longer name
/// could act on another object. The limit is the default `NAMEDATALEN` (64) minus the
/// terminating NUL. A server built with another `NAMEDATALEN` keeps names of another length.
const NAME_MAX_BYTES: usize = 63;

/// Why a text is not a valid name or reference. The `Display` text follows the name of the field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NameProblem {
    /// The text is empty.
    Empty,
    /// The text holds a NUL character.
    ContainsNul,
    /// The text is longer than [`NAME_MAX_BYTES`].
    TooLong,
}

impl fmt::Display for NameProblem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Empty => "must not be empty",
            Self::ContainsNul => "must not contain a NUL character",
            Self::TooLong => "must be at most 63 bytes",
        })
    }
}

impl std::error::Error for NameProblem {}

/// Why a text cannot be a name or a reference, or `None`. A name and a reference share these rules.
fn presence_problem(value: &str) -> Option<NameProblem> {
    if value.is_empty() {
        Some(NameProblem::Empty)
    } else if value.contains('\0') {
        Some(NameProblem::ContainsNul)
    } else {
        None
    }
}

/// The problem with a PostgreSQL name, or `None`.
///
/// The text is compared as it is: PostgreSQL keeps a space in a name, so nothing is trimmed.
fn identifier_problem(value: &str) -> Option<NameProblem> {
    presence_problem(value)
        .or_else(|| (value.len() > NAME_MAX_BYTES).then_some(NameProblem::TooLong))
}

/// A PostgreSQL object name: a database, schema, table, view, column, function, type, role,
/// owner, or the user of a connection.
///
/// The text is used exactly as it was sent. It must not be empty, must not hold a NUL
/// character and must be at most 63 bytes (see [`NAME_MAX_BYTES`]). A name that breaks a rule
/// is a 400 that names the field, because the type is read with the request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Identifier(String);

impl Identifier {
    /// Checks a name that did not come in as JSON, such as an MCP argument. `field` names the
    /// argument in the message.
    ///
    /// # Errors
    /// [`ApiError`] 400 `invalid_request` naming `field` when the name breaks a rule.
    pub(crate) fn parse(field: &str, value: &str) -> Result<Self, ApiError> {
        match identifier_problem(value) {
            None => Ok(Self(value.to_owned())),
            Some(problem) => Err(ApiError::bad_request(format!("`{field}` {problem}."))),
        }
    }

    /// The name as text, for the calls that take the name by value.
    pub(crate) fn into_inner(self) -> String {
        self.0
    }
}

impl<'de> Deserialize<'de> for Identifier {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let text = String::deserialize(deserializer)?;
        Self::from_str(&text)
            .map_err(|problem| serde::de::Error::custom(format!("a name {problem}.")))
    }
}

/// Checks a name. Paths, query strings and JSON bodies read their names with it.
impl FromStr for Identifier {
    type Err = NameProblem;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match identifier_problem(text) {
            None => Ok(Self(text.to_owned())),
            Some(problem) => Err(problem),
        }
    }
}

impl std::ops::Deref for Identifier {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

/// A reference to a saved connection or a token: a connection id, an exact connection name, or
/// a token id. These are not PostgreSQL names and never reach a statement, so they have no
/// length limit. The text is used as it was sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Reference(String);

impl Reference {
    /// Checks a reference that did not come in as JSON, such as an MCP argument. `field` names
    /// the argument in the message.
    ///
    /// # Errors
    /// [`ApiError`] 400 `invalid_request` naming `field` when the reference is empty or holds a
    /// NUL character.
    pub(crate) fn parse(field: &str, value: &str) -> Result<Self, ApiError> {
        match presence_problem(value) {
            None => Ok(Self(value.to_owned())),
            Some(problem) => Err(ApiError::bad_request(format!("`{field}` {problem}."))),
        }
    }

    /// The reference as text, for the calls that take it by value.
    pub(crate) fn into_inner(self) -> String {
        self.0
    }
}

impl<'de> Deserialize<'de> for Reference {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let text = String::deserialize(deserializer)?;
        match presence_problem(&text) {
            None => Ok(Self(text)),
            Some(problem) => Err(serde::de::Error::custom(format!("a reference {problem}."))),
        }
    }
}

/// Reads a reference from the command line.
impl FromStr for Reference {
    type Err = NameProblem;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match presence_problem(text) {
            None => Ok(Self(text.to_owned())),
            Some(problem) => Err(problem),
        }
    }
}

impl std::ops::Deref for Reference {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

/// A label that a person types and that PostgreSQL does not use, such as the name of a
/// connection, of a token or the sign-in name. The text is trimmed of white space at both ends
/// and must not be empty. It is at most `max` characters after trimming.
///
/// Call it once, where the value enters the server. The stored text is the trimmed text.
///
/// # Errors
/// [`ApiError`] 400 `invalid_request` naming `field` when the label is empty or too long.
pub(crate) fn label(field: &str, value: &str, max: usize) -> Result<String, ApiError> {
    let text = optional_label(field, value, max)?;
    if text.is_empty() {
        return Err(ApiError::bad_request(format!("`{field}` is required.")));
    }
    Ok(text)
}

/// A [`label`] that may be empty, such as a connection name that the store fills in when it is
/// empty.
///
/// # Errors
/// [`ApiError`] 400 `invalid_request` naming `field` when the label is longer than `max`.
pub(crate) fn optional_label(field: &str, value: &str, max: usize) -> Result<String, ApiError> {
    let text = value.trim();
    if text.chars().count() > max {
        return Err(ApiError::bad_request(format!(
            "`{field}` must be at most {max} characters."
        )));
    }
    Ok(text.to_owned())
}

/// A host name or address. It is used as it was sent, so it must not hold white space or a
/// control character: such a text is not a host, and it is refused rather than repaired.
///
/// # Errors
/// [`ApiError`] 400 `invalid_request` naming `field` when the host is empty or holds white space
/// or a control character.
pub(crate) fn checked_host(field: &str, value: &str) -> Result<String, ApiError> {
    if value.is_empty() {
        return Err(ApiError::bad_request(format!("`{field}` is required.")));
    }
    if value
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(ApiError::bad_request(format!(
            "`{field}` must not contain spaces or control characters."
        )));
    }
    Ok(value.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_kept_as_sent_and_refused_when_empty_nul_or_longer_than_63_bytes() {
        let spaced: Identifier =
            serde_json::from_value(serde_json::json!(" orders ")).expect("kept");
        assert_eq!(&*spaced, " orders ");
        let space: Identifier =
            serde_json::from_value(serde_json::json!(" ")).expect("a space is a name");
        assert_eq!(&*space, " ");

        let empty = serde_json::from_value::<Identifier>(serde_json::json!("")).expect_err("empty");
        assert!(
            empty.to_string().contains("a name must not be empty."),
            "{empty}"
        );
        let nul =
            serde_json::from_value::<Identifier>(serde_json::json!("a\u{0}b")).expect_err("nul");
        assert!(
            nul.to_string()
                .contains("a name must not contain a NUL character."),
            "{nul}"
        );

        let longest = "x".repeat(63);
        assert!(serde_json::from_value::<Identifier>(serde_json::json!(longest)).is_ok());
        let too_long = "x".repeat(64);
        let error =
            serde_json::from_value::<Identifier>(serde_json::json!(too_long)).expect_err("64");
        assert!(
            error
                .to_string()
                .contains("a name must be at most 63 bytes."),
            "{error}"
        );
        // The limit counts bytes: 32 two-byte characters are 64 bytes.
        let two_byte = "é".repeat(32);
        assert!(serde_json::from_value::<Identifier>(serde_json::json!(two_byte)).is_err());
    }

    #[test]
    fn parse_names_the_argument_and_keeps_the_text() {
        let name = Identifier::parse("table", " t").expect("kept");
        assert_eq!(&*name, " t");
        let error = Identifier::parse("table", "").expect_err("empty");
        assert_eq!(error.to_string(), "`table` must not be empty.");
        let reference = Reference::parse("connection", "").expect_err("empty");
        assert_eq!(reference.to_string(), "`connection` must not be empty.");
        assert_eq!(
            &*Reference::parse("connection", " c ").expect("kept"),
            " c "
        );
    }

    #[test]
    fn a_reference_has_no_length_limit() {
        let long = "c".repeat(120);
        let reference: Reference = serde_json::from_value(serde_json::json!(long)).expect("kept");
        assert_eq!(reference.len(), 120);
    }

    #[test]
    fn a_label_is_trimmed_once_and_checked_for_length() {
        assert_eq!(label("name", "  Shop  ", 80).expect("trimmed"), "Shop");
        assert_eq!(
            label("name", "   ", 80).expect_err("blank").to_string(),
            "`name` is required."
        );
        assert_eq!(
            label("name", &"n".repeat(81), 80)
                .expect_err("long")
                .to_string(),
            "`name` must be at most 80 characters."
        );
        assert_eq!(
            label("name", &"é".repeat(80), 80)
                .expect("80 characters")
                .chars()
                .count(),
            80
        );
        assert_eq!(optional_label("name", "  ", 80).expect("may be empty"), "");
    }

    #[test]
    fn a_host_with_white_space_is_refused_not_repaired() {
        assert_eq!(
            checked_host("host", "db.internal").expect("ok"),
            "db.internal"
        );
        assert_eq!(
            checked_host("host", "").expect_err("empty").to_string(),
            "`host` is required."
        );
        for bad in [" db", "db ", "d b", "db\t", "d\u{0}b"] {
            assert_eq!(
                checked_host("host", bad).expect_err(bad).to_string(),
                "`host` must not contain spaces or control characters.",
                "{bad:?}"
            );
        }
    }

    #[test]
    fn a_name_from_text_follows_the_same_rules_as_the_json_name() {
        assert_eq!(
            "shop".parse::<Identifier>().expect("a name").into_inner(),
            "shop"
        );
        assert_eq!(
            "x".repeat(64).parse::<Identifier>().expect_err("64 bytes"),
            NameProblem::TooLong
        );
        assert_eq!(
            "a\u{0}b".parse::<Identifier>().expect_err("NUL"),
            NameProblem::ContainsNul
        );
    }
}
