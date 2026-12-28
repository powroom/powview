//! The query strings of `/api/explorer/*`.
//!
//! Each struct holds one endpoint's parameters. Serde reads the names and the
//! types: the names are [`Identifier`]s, `limit` and `oid` are numbers, and `kind`
//! is an enum. The search text is checked for its length and the limit for its range
//! in [`LookupReferencesQuery::validate`], which applies the bounds serde cannot express.

use serde::Deserialize;

use crate::http::error::ApiError;
use crate::http::values::{Identifier, Reference};

/// The longest search text, in characters.
const SEARCH_MAX_CHARS: usize = 200;

/// The row limit of a lookup: 1 to this many.
const LOOKUP_LIMIT_MAX: u32 = 100;

/// `kind` of `object-definition`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ObjectKind {
    /// A function or procedure.
    Function,
    /// A composite, enum, domain or range type.
    Type,
}

/// The `connectionId` and `database` every explorer read needs.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TargetQuery {
    pub(crate) connection_id: Reference,
    pub(crate) database: Identifier,
}

/// The target plus a schema (`schema-objects`, `diagram`).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SchemaQuery {
    pub(crate) connection_id: Reference,
    pub(crate) database: Identifier,
    pub(crate) schema: Identifier,
}

/// The target plus a relation (`relation-details`, `relation-ddl`).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RelationQuery {
    pub(crate) connection_id: Reference,
    pub(crate) database: Identifier,
    pub(crate) schema: Identifier,
    pub(crate) table: Identifier,
}

/// The `object-definition` query: the target, the object kind and its oid.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ObjectDefinitionQuery {
    pub(crate) connection_id: Reference,
    pub(crate) database: Identifier,
    pub(crate) kind: ObjectKind,
    /// A PostgreSQL object id, an unsigned 32-bit integer.
    pub(crate) oid: u32,
}

/// The `lookup-references` query.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LookupReferencesQuery {
    pub(crate) connection_id: Reference,
    pub(crate) database: Identifier,
    pub(crate) schema: Identifier,
    pub(crate) table: Identifier,
    pub(crate) column: Identifier,
    /// The search text, kept as sent. The empty text matches every row: the picker sends it to show
    /// the first rows before anything is typed.
    pub(crate) search: String,
    /// The row limit, 1 to 100; the handler uses its default when this is `None`.
    pub(crate) limit: Option<u32>,
}

impl LookupReferencesQuery {
    /// Checks the search length and the limit range.
    ///
    /// # Errors
    /// [`ApiError`] 400 when the search text is longer than 200 characters, or the limit is outside
    /// 1 to 100.
    pub(crate) fn validate(&self) -> Result<(), ApiError> {
        if self.search.chars().count() > SEARCH_MAX_CHARS {
            return Err(ApiError::bad_request(format!(
                "`search` must be {SEARCH_MAX_CHARS} characters or fewer."
            )));
        }
        if let Some(limit) = self.limit
            && !(1..=LOOKUP_LIMIT_MAX).contains(&limit)
        {
            return Err(ApiError::bad_request(format!(
                "`limit` must be from 1 to {LOOKUP_LIMIT_MAX}."
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn parse<T: serde::de::DeserializeOwned>(value: serde_json::Value) -> T {
        serde_json::from_value(value).expect("parses")
    }

    #[test]
    fn oid_is_an_unsigned_32_bit_integer() {
        let ok = parse::<ObjectDefinitionQuery>(json!({
            "connectionId": "c", "database": "d", "kind": "type", "oid": u32::MAX,
        }));
        assert_eq!(ok.oid, u32::MAX);

        for bad in [json!(-1), json!(u64::from(u32::MAX) + 1), json!(1.5)] {
            let value = json!({
                "connectionId": "c", "database": "d", "kind": "type", "oid": bad,
            });
            assert!(
                serde_json::from_value::<ObjectDefinitionQuery>(value).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn lookup_limit_and_search_bounds() {
        let base = |extra: serde_json::Value| {
            let mut value = json!({
                "connectionId": "c", "database": "d", "schema": "s", "table": "t",
                "column": "id", "search": "x",
            });
            value
                .as_object_mut()
                .expect("object")
                .extend(extra.as_object().expect("object").clone());
            parse::<LookupReferencesQuery>(value)
        };
        assert_eq!(base(json!({})).limit, None);
        assert!(base(json!({})).validate().is_ok());
        assert_eq!(
            base(json!({ "limit": 0 }))
                .validate()
                .expect_err("low")
                .to_string(),
            "`limit` must be from 1 to 100."
        );
        assert_eq!(
            base(json!({ "limit": 101 }))
                .validate()
                .expect_err("high")
                .to_string(),
            "`limit` must be from 1 to 100."
        );
        assert_eq!(
            base(json!({ "search": "x".repeat(201) }))
                .validate()
                .expect_err("long")
                .to_string(),
            "`search` must be 200 characters or fewer."
        );
        base(json!({ "search": "" }))
            .validate()
            .expect("an empty search matches every row");
    }

    #[test]
    fn kind_is_an_enum_and_names_are_kept_as_sent() {
        let error = serde_json::from_value::<ObjectDefinitionQuery>(json!({
            "connectionId": "c", "database": "d", "kind": "nope", "oid": 1,
        }))
        .expect_err("unknown kind");
        assert!(
            error.to_string().contains("unknown variant `nope`"),
            "{error}"
        );

        let target = parse::<TargetQuery>(json!({ "connectionId": " c ", "database": " d" }));
        assert_eq!(&*target.connection_id, " c ");
        assert_eq!(&*target.database, " d");
    }
}
