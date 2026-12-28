//! PostgreSQL type names and value kinds.
//!
//! One rule serves result columns and catalog columns. A built-in type has its name and kind from
//! its OID. Any other type has its kind from the category in `pg_type`, and its name from the
//! catalog.

use std::collections::HashMap;

use postgres_types::{Kind, Type};
use serde::Serialize;

use crate::postgres::{Column, Connection, PgError};

/// The simplified type category used to render and edit values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ValueKind {
    /// A number.
    Number,
    /// A boolean.
    Boolean,
    /// Text.
    Text,
    /// JSON or JSONB.
    Json,
    /// A date.
    Date,
    /// A time.
    Time,
    /// A timestamp.
    Timestamp,
    /// An interval.
    Interval,
    /// A UUID.
    Uuid,
    /// Binary data.
    Binary,
    /// An array.
    Array,
    /// A network address.
    Network,
    /// An enum.
    Enum,
    /// Anything else.
    Other,
}

/// One result column, with its type name and grid kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultField {
    /// Column name.
    pub name: String,
    /// PostgreSQL type OID.
    pub type_oid: u32,
    /// The type's name, with `[]` for an array. A type that is gone has its OID as its name.
    pub type_name: String,
    /// Kind used by the grid.
    pub kind: ValueKind,
}

/// The name and kind of a type that PostgreSQL defines itself, or `None` for any other OID.
///
/// The name is the one PostgreSQL uses, except that an array type is written with `[]`: `int4[]`
/// for `_int4`. `int2vector` is an array type too and keeps its name.
pub(crate) fn builtin_type(oid: u32) -> Option<(String, ValueKind)> {
    let builtin = Type::from_oid(oid)?;
    let is_array = matches!(builtin.kind(), Kind::Array(_));
    let name = match builtin.name().strip_prefix('_') {
        Some(element) if is_array => format!("{element}[]"),
        _ => builtin.name().to_owned(),
    };
    Some((name, builtin_kind(&builtin)))
}

/// The kind of a built-in type. An OID that PostgreSQL does not define has no kind here.
fn builtin_kind(builtin: &Type) -> ValueKind {
    if matches!(builtin.kind(), Kind::Array(_)) {
        return ValueKind::Array;
    }
    match *builtin {
        Type::BOOL => ValueKind::Boolean,
        Type::BYTEA => ValueKind::Binary,
        Type::INT2
        | Type::INT4
        | Type::INT8
        | Type::OID
        | Type::XID
        | Type::XID8
        | Type::CID
        | Type::FLOAT4
        | Type::FLOAT8
        | Type::MONEY
        | Type::NUMERIC => ValueKind::Number,
        Type::JSON | Type::JSONB => ValueKind::Json,
        Type::UUID => ValueKind::Uuid,
        Type::DATE => ValueKind::Date,
        Type::TIME | Type::TIMETZ => ValueKind::Time,
        Type::TIMESTAMP | Type::TIMESTAMPTZ => ValueKind::Timestamp,
        Type::INTERVAL => ValueKind::Interval,
        Type::INET | Type::CIDR | Type::MACADDR | Type::MACADDR8 => ValueKind::Network,
        Type::NAME
        | Type::TEXT
        | Type::BPCHAR
        | Type::VARCHAR
        | Type::CHAR
        | Type::XML
        | Type::BIT
        | Type::VARBIT
        | Type::TS_VECTOR
        | Type::TSQUERY
        | Type::PG_LSN
        | Type::ACLITEM
        | Type::TID
        | Type::PG_NODE_TREE
        | Type::PG_NDISTINCT
        | Type::PG_DEPENDENCIES
        | Type::PG_MCV_LIST
        | Type::PG_BRIN_BLOOM_SUMMARY
        | Type::PG_BRIN_MINMAX_MULTI_SUMMARY
        | Type::UNKNOWN
        | Type::REGPROC
        | Type::REGPROCEDURE
        | Type::REGOPER
        | Type::REGOPERATOR
        | Type::REGCLASS
        | Type::REGTYPE
        | Type::REGCONFIG
        | Type::REGDICTIONARY
        | Type::REGNAMESPACE
        | Type::REGROLE
        | Type::REGCOLLATION => ValueKind::Text,
        _ => ValueKind::Other,
    }
}

/// The OID of `regdatabase`, a built-in type since PostgreSQL 19 that `postgres-types` does not have.
const REGDATABASE: u32 = 6490;

/// The kind of a type from its OID and its `pg_type` category: the built-in kind when there is
/// one, else the kind that the category says.
pub(crate) fn kind_of(oid: u32, category: &str) -> ValueKind {
    if let Some(builtin) = Type::from_oid(oid) {
        return builtin_kind(&builtin);
    }
    // Its value is the name of a database. PostgreSQL counts such names as numbers.
    if oid == REGDATABASE {
        return ValueKind::Text;
    }
    match category {
        "A" => ValueKind::Array,
        "B" => ValueKind::Boolean,
        "D" => ValueKind::Timestamp,
        "E" => ValueKind::Enum,
        "I" => ValueKind::Network,
        "N" => ValueKind::Number,
        "S" => ValueKind::Text,
        "T" => ValueKind::Interval,
        _ => ValueKind::Other,
    }
}

/// The names and categories of types that are not built in. An array type has the name of its
/// elements with `[]`.
const TYPES_SQL: &str = "SELECT t.oid, coalesce(e.typname || '[]', t.typname) AS name,
       t.typcategory::text AS category
  FROM pg_catalog.pg_type t LEFT JOIN pg_catalog.pg_type e ON e.typarray = t.oid
 WHERE t.oid = ANY($1)";

/// The name and kind of every column of a result. Built-in types need no query. The others are
/// looked up with one query on the same connection, because a transaction may have created the
/// type itself.
///
/// # Errors
/// [`PgError`] when the catalog query fails.
pub(crate) async fn result_fields(
    connection: &mut Connection,
    columns: &[Column],
) -> Result<Vec<ResultField>, PgError> {
    let other: Vec<u32> = columns
        .iter()
        .map(|column| column.type_oid)
        .filter(|oid| Type::from_oid(*oid).is_none())
        .collect();
    let mut types = HashMap::new();
    if !other.is_empty() {
        for row in connection
            .query(TYPES_SQL, &[(&other, Type::OID_ARRAY)])
            .await?
        {
            let oid = row.get("oid")?;
            let kind = kind_of(oid, &row.get::<String>("category")?);
            types.insert(oid, (row.get::<String>("name")?, kind));
        }
    }
    Ok(columns
        .iter()
        .map(|column| {
            let (type_name, kind) = builtin_type(column.type_oid)
                .or_else(|| types.get(&column.type_oid).cloned())
                .unwrap_or_else(|| (column.type_oid.to_string(), ValueKind::Other));
            ResultField {
                name: column.name.clone(),
                type_oid: column.type_oid,
                type_name,
                kind,
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_types_have_their_names_and_kinds() {
        for (builtin, name, kind) in [
            (Type::TEXT, "text", ValueKind::Text),
            (Type::INT4, "int4", ValueKind::Number),
            (Type::INT4_ARRAY, "int4[]", ValueKind::Array),
            (Type::INT2_VECTOR, "int2vector", ValueKind::Array),
            (Type::MACADDR, "macaddr", ValueKind::Network),
            (Type::XID, "xid", ValueKind::Number),
            (Type::TS_VECTOR, "tsvector", ValueKind::Text),
            (Type::BIT, "bit", ValueKind::Text),
            (Type::REGCLASS, "regclass", ValueKind::Text),
            (Type::POINT, "point", ValueKind::Other),
        ] {
            assert_eq!(builtin_type(builtin.oid()), Some((name.to_owned(), kind)));
        }
        assert_eq!(builtin_type(999_999), None);
    }

    #[test]
    fn other_types_take_their_kind_from_the_category() {
        for (category, kind) in [
            ("E", ValueKind::Enum),
            ("A", ValueKind::Array),
            ("N", ValueKind::Number),
            ("U", ValueKind::Other),
            ("C", ValueKind::Other),
        ] {
            assert_eq!(kind_of(999_999, category), kind);
        }
        // A built-in type keeps its own kind whatever the category says.
        assert_eq!(kind_of(Type::REGCLASS.oid(), "N"), ValueKind::Text);
        assert_eq!(kind_of(REGDATABASE, "N"), ValueKind::Text);
        assert_eq!(kind_of(Type::JSON.oid(), "U"), ValueKind::Json);
    }
}
