//! PostgreSQL type names and value kinds.
//!
//! Port of `src/lib/pg-types.ts`, shared by result fields (which resolve by
//! OID) and catalog columns (which read `pg_type` rows).

use serde::Serialize;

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

/// Well-known built-in type OIDs, ported from `src/lib/pg-types.ts`.
const BUILTIN: &[(u32, &str, ValueKind)] = &[
    (16, "bool", ValueKind::Boolean),
    (17, "bytea", ValueKind::Binary),
    (18, "char", ValueKind::Text),
    (19, "name", ValueKind::Text),
    (20, "int8", ValueKind::Number),
    (21, "int2", ValueKind::Number),
    (23, "int4", ValueKind::Number),
    (24, "regproc", ValueKind::Text),
    (25, "text", ValueKind::Text),
    (26, "oid", ValueKind::Number),
    (27, "tid", ValueKind::Text),
    (28, "xid", ValueKind::Number),
    (114, "json", ValueKind::Json),
    (142, "xml", ValueKind::Text),
    (194, "pg_node_tree", ValueKind::Text),
    (600, "point", ValueKind::Other),
    (650, "cidr", ValueKind::Network),
    (700, "float4", ValueKind::Number),
    (701, "float8", ValueKind::Number),
    (705, "unknown", ValueKind::Text),
    (774, "macaddr8", ValueKind::Network),
    (790, "money", ValueKind::Number),
    (829, "macaddr", ValueKind::Network),
    (869, "inet", ValueKind::Network),
    (1033, "aclitem", ValueKind::Text),
    (1042, "bpchar", ValueKind::Text),
    (1043, "varchar", ValueKind::Text),
    (1082, "date", ValueKind::Date),
    (1083, "time", ValueKind::Time),
    (1114, "timestamp", ValueKind::Timestamp),
    (1184, "timestamptz", ValueKind::Timestamp),
    (1186, "interval", ValueKind::Interval),
    (1266, "timetz", ValueKind::Time),
    (1560, "bit", ValueKind::Text),
    (1562, "varbit", ValueKind::Text),
    (1700, "numeric", ValueKind::Number),
    (2205, "regclass", ValueKind::Text),
    (2206, "regtype", ValueKind::Text),
    (2950, "uuid", ValueKind::Uuid),
    (3220, "pg_lsn", ValueKind::Text),
    (3614, "tsvector", ValueKind::Text),
    (3615, "tsquery", ValueKind::Text),
    (3802, "jsonb", ValueKind::Json),
    (4089, "regnamespace", ValueKind::Text),
    (4096, "regrole", ValueKind::Text),
];

pub(crate) fn builtin_type(oid: u32) -> Option<(&'static str, ValueKind)> {
    BUILTIN
        .iter()
        .find(|(candidate, _, _)| *candidate == oid)
        .map(|(_, name, kind)| (*name, *kind))
}

/// Kind from a `pg_type` row (`typname` + `typcategory` + `typtype`).
///
/// Port of `kindFromPgType` in `src/lib/pg-types.ts`.
pub(crate) fn kind_from_pg_type(typname: &str, category: &str, typtype: &str) -> ValueKind {
    if typtype == "e" {
        return ValueKind::Enum;
    }
    match category {
        "A" => ValueKind::Array,
        "B" => ValueKind::Boolean,
        "N" if typname.starts_with("reg") => ValueKind::Text,
        "N" => ValueKind::Number,
        "S" => ValueKind::Text,
        "I" => ValueKind::Network,
        "E" => ValueKind::Enum,
        "T" => ValueKind::Interval,
        "D" if typname == "date" => ValueKind::Date,
        "D" if typname == "time" || typname == "timetz" => ValueKind::Time,
        "D" => ValueKind::Timestamp,
        _ => match typname {
            "json" | "jsonb" => ValueKind::Json,
            "uuid" => ValueKind::Uuid,
            "bytea" => ValueKind::Binary,
            _ => ValueKind::Other,
        },
    }
}
