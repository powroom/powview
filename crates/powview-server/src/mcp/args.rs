//! The arguments that several MCP tools take.
//!
//! Each argument is a type that checks its value while it is read, and that brings its own
//! description for the input schema. A wrong value is a tool error that names the argument, so the
//! agent can correct it.

use std::borrow::Cow;

use powview_core::query::agent::{DEFAULT_ROWS, MAX_ROWS};
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::Deserialize;

use super::text::{Budget, DEFAULT_CHARS, MAX_CHARS, MIN_CHARS};
use crate::http::values::{Identifier, Reference};

/// Defines a text argument: its type, its name in the input schema, its description, and the type
/// that checks it.
macro_rules! text_argument {
    ($(#[$doc:meta])* $name:ident, $field:literal, $rule:ident, $description:expr) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
        #[serde(try_from = "String")]
        pub(super) struct $name(String);

        impl TryFrom<String> for $name {
            type Error = crate::http::error::ApiError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                $rule::parse($field, &value).map(|value| Self(value.into_inner()))
            }
        }

        impl std::ops::Deref for $name {
            type Target = str;

            fn deref(&self) -> &str {
                &self.0
            }
        }

        impl JsonSchema for $name {
            fn inline_schema() -> bool {
                true
            }

            fn schema_name() -> Cow<'static, str> {
                stringify!($name).into()
            }

            fn json_schema(_: &mut SchemaGenerator) -> Schema {
                json_schema!({ "type": "string", "minLength": 1, "description": $description })
            }
        }
    };
}

text_argument!(
    /// The connection that a tool works on.
    ConnectionArg,
    "connection",
    Reference,
    "Connection name, or its id."
);
text_argument!(
    /// A database on the server of the connection.
    DatabaseArg,
    "database",
    Identifier,
    "Another database on the same server. Default: the database of the connection."
);
text_argument!(
    /// A schema of the database.
    SchemaArg,
    "schema",
    Identifier,
    "Only this schema. Default: every schema except the system schemas."
);
text_argument!(
    /// A table, as SQL names it.
    TableArg,
    "table",
    Reference,
    "Table name as in SQL, with its schema when it is not on the search path: sales.orders."
);
text_argument!(
    /// Any object of a database, as SQL names it.
    ObjectArg,
    "name",
    Reference,
    "Name as in SQL, with its schema when it is not on the search path: sales.orders. A function can have its argument types: total(bigint)."
);

/// The size limit of an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(try_from = "i64")]
pub(super) struct MaxChars(Budget);

impl MaxChars {
    /// The budget of a call: the one it asks for, or the default.
    pub(super) fn budget(value: Option<Self>) -> Budget {
        value.map_or_else(Budget::default, |Self(budget)| budget)
    }
}

impl TryFrom<i64> for MaxChars {
    type Error = String;

    fn try_from(value: i64) -> Result<Self, String> {
        number_argument("max_chars", value, MIN_CHARS, MAX_CHARS)
            .map(|chars| Self(Budget::new(chars)))
    }
}

impl JsonSchema for MaxChars {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        "MaxChars".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "integer",
            "minimum": MIN_CHARS,
            "maximum": MAX_CHARS,
            "description": format!("Size limit of the answer in characters. Default: {DEFAULT_CHARS}."),
        })
    }
}

/// The most rows that a query returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(try_from = "i64")]
pub(super) struct MaxRows(pub(super) usize);

impl TryFrom<i64> for MaxRows {
    type Error = String;

    fn try_from(value: i64) -> Result<Self, String> {
        number_argument("max_rows", value, 1, MAX_ROWS).map(Self)
    }
}

impl JsonSchema for MaxRows {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        "MaxRows".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "integer",
            "minimum": 1,
            "maximum": MAX_ROWS,
            "description": format!("The most rows to read. Default: {DEFAULT_ROWS}."),
        })
    }
}

/// A number from `least` to `most`, or the message that names the argument.
pub(super) fn number_argument(
    field: &str,
    value: i64,
    least: usize,
    most: usize,
) -> Result<usize, String> {
    usize::try_from(value)
        .ok()
        .filter(|value| (least..=most).contains(value))
        .ok_or_else(|| format!("`{field}` must be from {least} to {most}."))
}
