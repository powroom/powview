//! The `POST /api/tokens` body: its wire shape and the value rules serde cannot
//! express.
//!
//! [`CreateTokenBody`] is what the handler deserializes. Its field types carry
//! the type rules: the scope is [`TokenScope`], the connections are
//! [`ConnectionRefs`] (each one a [`Reference`]), and the expiry is an optional
//! nullable number. The handler receives a [`ValidCreateToken`] from
//! [`CreateTokenBody::validate`], which trims the label once, counts it in
//! characters, and turns the expiry into a [`TokenExpiry`].

use std::fmt;

use powview_core::auth::file::TokenScope;
use powview_core::auth::token::TokenExpiry;
use powview_core::json_fields::present_or_null;
use serde::de::{self, SeqAccess, Unexpected, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use utoipa::ToSchema;

use crate::http::error::ApiError;
use crate::http::values::{Reference, label};

/// The longest label, in characters after trimming.
const NAME_MAX_CHARS: usize = 80;

/// The longest lifetime a caller may ask for, in whole days.
const EXPIRY_MAX_DAYS: u32 = 3650;

/// The create body as sent by the client.
#[derive(Debug, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateTokenBody {
    /// The label; trimmed, 1 to 80 characters.
    pub name: String,
    /// `read`, `write` or `admin`; defaults to `read`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<TokenScope>,
    /// `all`, or at least one connection id or exact name.
    #[schema(value_type = serde_json::Value)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connections: Option<ConnectionRefs>,
    /// Whole days, or `null` for a token that never expires; omitted = 90.
    #[serde(
        default,
        deserialize_with = "present_or_null",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<u32>, minimum = 1, maximum = 3650)]
    pub expires_in_days: Option<Option<u32>>,
}

/// The `connections` union: the word `all`, or a list of connection ids or
/// exact names.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ConnectionRefs {
    /// Every connection.
    All,
    /// Connection ids or exact names, as sent.
    Refs(Vec<Reference>),
}

impl Serialize for ConnectionRefs {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::All => serializer.serialize_str("all"),
            Self::Refs(refs) => refs.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for ConnectionRefs {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct RefsVisitor;

        impl<'de> Visitor<'de> for RefsVisitor {
            type Value = ConnectionRefs;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("\"all\" or a list of connection ids or names")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                if value == "all" {
                    Ok(ConnectionRefs::All)
                } else {
                    Err(E::invalid_value(Unexpected::Str(value), &self))
                }
            }

            fn visit_seq<A>(self, sequence: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let refs =
                    Vec::<Reference>::deserialize(de::value::SeqAccessDeserializer::new(sequence))?;
                Ok(ConnectionRefs::Refs(refs))
            }
        }

        deserializer.deserialize_any(RefsVisitor)
    }
}

/// The create body after its value rules: everything the handler needs.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ValidCreateToken {
    /// The trimmed label.
    pub(crate) name: String,
    /// The scope; `read` when omitted.
    pub(crate) scope: TokenScope,
    /// The connection refs as sent, or `None` for every connection.
    pub(crate) connections: Option<Vec<String>>,
    /// The lifetime the caller asked for.
    pub(crate) expires_in_days: TokenExpiry,
}

impl CreateTokenBody {
    /// Applies the value rules to a parsed body.
    ///
    /// # Errors
    /// [`ApiError`] 400 `invalid_request` with the rule that failed: the label
    /// length, an empty connection list, or an expiry outside 1 to 3650 days.
    pub(crate) fn validate(self) -> Result<ValidCreateToken, ApiError> {
        let name = label("name", &self.name, NAME_MAX_CHARS)?;
        let connections = match self.connections {
            None | Some(ConnectionRefs::All) => None,
            Some(ConnectionRefs::Refs(refs)) => Some(validate_refs(refs)?),
        };
        let expires_in_days = match self.expires_in_days {
            None => TokenExpiry::Default,
            Some(None) => TokenExpiry::Never,
            Some(Some(days)) if (1..=EXPIRY_MAX_DAYS).contains(&days) => TokenExpiry::Days(days),
            Some(Some(_)) => {
                return Err(ApiError::bad_request(format!(
                    "`expiresInDays` must be from 1 to {EXPIRY_MAX_DAYS}."
                )));
            }
        };
        Ok(ValidCreateToken {
            name,
            scope: self.scope.unwrap_or(TokenScope::Read),
            connections,
            expires_in_days,
        })
    }
}

/// A connection list: at least one ref. Each ref is a [`Reference`], which refuses an empty one
/// while the body is read.
fn validate_refs(refs: Vec<Reference>) -> Result<Vec<String>, ApiError> {
    if refs.is_empty() {
        return Err(ApiError::bad_request(
            "`connections` must be \"all\" or a list with at least one connection.",
        ));
    }
    Ok(refs.into_iter().map(Reference::into_inner).collect())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn parse(value: serde_json::Value) -> Result<CreateTokenBody, serde_json::Error> {
        serde_json::from_value(value)
    }

    fn validate_message(value: serde_json::Value) -> String {
        let body = parse(value).expect("the wire shape parses");
        body.validate()
            .expect_err("the value rule fails")
            .to_string()
    }

    #[test]
    fn create_body_trims_the_label_and_keeps_the_refs_as_sent() {
        let defaults = parse(json!({ "name": "  Agent  " }))
            .expect("parses")
            .validate()
            .expect("valid");
        assert_eq!(defaults.name, "Agent");
        assert_eq!(defaults.scope, TokenScope::Read);
        assert_eq!(defaults.connections, None);
        assert_eq!(defaults.expires_in_days, TokenExpiry::Default);

        let refs = parse(json!({ "name": "A", "connections": [" a ", "b"] }))
            .expect("parses")
            .validate()
            .expect("valid");
        assert_eq!(
            refs.connections,
            Some(vec![" a ".to_owned(), "b".to_owned()])
        );

        assert_eq!(
            validate_message(json!({ "name": "   " })),
            "`name` is required."
        );
        assert_eq!(
            validate_message(json!({ "name": "A".repeat(81) })),
            "`name` must be at most 80 characters."
        );
        assert_eq!(
            validate_message(json!({ "name": "A", "connections": [] })),
            "`connections` must be \"all\" or a list with at least one connection."
        );
        let spaces = parse(json!({ "name": "A", "connections": ["   "] }))
            .expect("parses")
            .validate()
            .expect("a space is a reference of its own");
        assert_eq!(spaces.connections, Some(vec!["   ".to_owned()]));
        assert_eq!(
            validate_message(json!({ "name": "A", "expiresInDays": 0 })),
            "`expiresInDays` must be from 1 to 3650."
        );
        assert_eq!(
            validate_message(json!({ "name": "A", "expiresInDays": 4000 })),
            "`expiresInDays` must be from 1 to 3650."
        );
    }

    #[test]
    fn a_blank_connection_ref_is_refused_while_the_body_is_read() {
        let error =
            parse(json!({ "name": "A", "connections": ["a", ""] })).expect_err("an empty ref");
        assert!(
            error.to_string().contains("a reference must not be empty."),
            "{error}"
        );
    }

    #[test]
    fn expiry_null_is_never_and_omitted_is_the_default() {
        let never = parse(json!({ "name": "A", "expiresInDays": null }))
            .expect("parses")
            .validate()
            .expect("valid");
        assert_eq!(never.expires_in_days, TokenExpiry::Never);

        let days = parse(json!({ "name": "A", "expiresInDays": 30 }))
            .expect("parses")
            .validate()
            .expect("valid");
        assert_eq!(days.expires_in_days, TokenExpiry::Days(30));
    }

    #[test]
    fn wire_types_fail_with_serde_messages() {
        let missing = parse(json!({})).expect_err("name is required");
        assert!(
            missing.to_string().contains("missing field `name`"),
            "{missing}"
        );

        let scope = parse(json!({ "name": "A", "scope": "root" })).expect_err("unknown scope");
        assert!(
            scope.to_string().contains("unknown variant `root`"),
            "{scope}"
        );

        let all = parse(json!({ "name": "A", "connections": "some" })).expect_err("bad word");
        assert!(
            all.to_string()
                .contains("\"all\" or a list of connection ids or names"),
            "{all}"
        );

        let number = parse(json!({ "name": "A", "connections": 5 })).expect_err("bad union");
        assert!(number.to_string().contains("invalid type"), "{number}");

        let item = parse(json!({ "name": "A", "connections": ["a", 5] })).expect_err("bad item");
        assert!(item.to_string().contains("invalid type"), "{item}");

        let fraction = parse(json!({ "name": "A", "expiresInDays": 1.5 })).expect_err("float");
        assert!(fraction.to_string().contains("expected u32"), "{fraction}");
    }
}
