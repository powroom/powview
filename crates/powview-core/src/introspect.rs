//! Catalog introspection and generated DDL.
//!
//! Port of `src/server/introspect.server.ts` (catalog reads and object
//! definitions) and the read-only parts of `src/server/database-admin.server.ts`
//! that live in that module (`listDatabases`, `listRoles`, `serverVersionNum`,
//! `getDatabaseCreateOptions`). DDL that changes a database belongs to a
//! different task.
//!
//! Every query is the reference's query. The values are bound with the extended
//! protocol and decoded to the shape the frontend expects; dynamic result sets
//! are not used here because all catalog queries have known shapes. Identifiers
//! that appear in generated DDL are quoted with [`crate::literal::quote_ident`],
//! exactly like `quoteIdent` in the reference. The only values interpolated into
//! a query string are internal constants (`NOT_EXTENSION_MEMBER`), never user
//! input.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use sqlx::postgres::types::Oid;
use sqlx::{PgPool, Row};

use crate::literal::{qualified_name, quote_ident};
use crate::pg_types::{ValueKind, kind_from_pg_type};
use crate::text::javascript_trim;

/// Reading the catalog failed.
#[derive(Debug)]
pub enum DbError {
    /// The database driver returned an error.
    Sql(sqlx::Error),
    /// An explicit message from the reference (`throw new Error(...)`).
    Message(String),
}

impl std::fmt::Display for DbError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sql(error) => formatter.write_str(&crate::pg_error::to_error_message(error)),
            Self::Message(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for DbError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sql(error) => Some(error),
            Self::Message(_) => None,
        }
    }
}

impl From<sqlx::Error> for DbError {
    fn from(error: sqlx::Error) -> Self {
        Self::Sql(error)
    }
}

impl DbError {
    /// The primary message, without detail and hint.
    ///
    /// The reference reads `err.message` in a few places (for example the
    /// health page), where `toError` is not involved.
    pub fn primary_message(&self) -> String {
        match self {
            Self::Sql(sqlx::Error::Database(database)) => database.message().to_owned(),
            Self::Sql(error) => error.to_string(),
            Self::Message(message) => message.clone(),
        }
    }
}

/// The `pg_depend` test that leaves out objects owned by an extension.
///
/// `oid_expr` and `catalog` are SQL fragments written in this module, never
/// user input.
pub(crate) fn not_extension_member(oid_expr: &str, catalog: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM pg_depend dep
                WHERE dep.objid = {oid_expr} AND dep.classid = '{catalog}'::regclass AND dep.deptype = 'e')"
    )
}

/// A server's version, role, encoding and size.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerInfo {
    /// `version()`.
    pub version: String,
    /// `server_version`, such as `17.2`.
    pub version_short: String,
    /// `current_user`.
    pub user: String,
    /// `current_database()`.
    pub database: String,
    /// The database encoding, such as `UTF8`.
    pub encoding: String,
    /// The session time zone.
    pub timezone: String,
    /// `pg_postmaster_start_time()` as PostgreSQL prints it.
    pub started_at: String,
    /// `pg_database_size(current_database())`.
    pub database_size: i64,
    /// Whether the current role is a superuser.
    pub is_superuser: bool,
    /// Whether the role may run `CREATE DATABASE` (superuser or CREATEDB).
    pub can_create_db: bool,
    /// Whether the session is read-only by default.
    pub read_only: bool,
}

/// One database-level setting from `ALTER DATABASE ... SET`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatabaseSetting {
    /// The setting name.
    pub name: String,
    /// The setting value.
    pub value: String,
}

/// A database on the server, with its settings and size.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseInfo {
    /// Database name.
    pub name: String,
    /// Size in bytes, or `null` when the role may not see it.
    pub size: Option<i64>,
    /// Owning role.
    pub owner: String,
    /// Whether this is the database of the current session.
    pub is_current: bool,
    /// Encoding, such as `UTF8`.
    pub encoding: String,
    /// Collation.
    pub collate: String,
    /// Character classification.
    pub ctype: String,
    /// Tablespace name.
    pub tablespace: String,
    /// Connection limit, or `null` for no limit.
    pub connection_limit: Option<i32>,
    /// Whether connections are allowed.
    pub allow_connections: bool,
    /// Whether this is a template.
    pub is_template: bool,
    /// The database comment.
    pub comment: Option<String>,
    /// Sessions connected to the database.
    pub sessions: i32,
    /// Whether the current role may change or drop the database.
    pub can_manage: bool,
    /// Settings set for the whole database.
    pub settings: Vec<DatabaseSetting>,
}

/// What a copy of `template1` inherits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateDefaults {
    /// Encoding.
    pub encoding: String,
    /// Collation.
    pub collate: String,
    /// Character classification.
    pub ctype: String,
    /// Locale provider: `libc`, `icu` or `builtin`.
    pub locale_provider: String,
}

/// The choices for the New database dialog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseCreateOptions {
    /// `server_version_num`, such as `170002`.
    pub version_num: i32,
    /// Tablespaces a database can use.
    pub tablespaces: Vec<String>,
    /// Encodings `CREATE DATABASE` accepts.
    pub encodings: Vec<String>,
    /// libc locales, including `C` and `POSIX`.
    pub libc_locales: Vec<String>,
    /// ICU locales; empty before PostgreSQL 15.
    pub icu_locales: Vec<String>,
    /// What a copy of `template1` inherits.
    pub template_defaults: TemplateDefaults,
}

/// A relation kind: ordinary table, partitioned table, view, materialized view
/// or foreign table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RelationKind {
    /// Ordinary table (`r`).
    R,
    /// Partitioned table (`p`).
    P,
    /// View (`v`).
    V,
    /// Materialized view (`m`).
    M,
    /// Foreign table (`f`).
    F,
}

impl RelationKind {
    pub(crate) fn parse(value: &str) -> Result<Self, DbError> {
        match value {
            "r" => Ok(Self::R),
            "p" => Ok(Self::P),
            "v" => Ok(Self::V),
            "m" => Ok(Self::M),
            "f" => Ok(Self::F),
            other => Err(DbError::Message(format!(
                "Unsupported relation kind {other}"
            ))),
        }
    }
}

/// A relation in the sidebar, palette or diagram.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RelationInfo {
    /// Object ID.
    pub oid: i32,
    /// Schema name.
    pub schema: String,
    /// Relation name.
    pub name: String,
    /// Relation kind.
    pub kind: RelationKind,
    /// Estimated row count, or `null` when unknown.
    pub estimated_rows: Option<f64>,
    /// The relation comment.
    pub comment: Option<String>,
    /// Whether this is a partition.
    pub is_partition: bool,
    /// The partitioned table this is a partition of.
    ///
    /// The outer option separates the two reference shapes: `None` leaves the
    /// property out (the command-palette listing's `undefined`), while
    /// `Some(None)` writes `null` (the sidebar listing of a relation that is
    /// not a partition) and `Some(Some(name))` writes the parent name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partition_of: Option<Option<String>>,
}

/// A function, procedure, aggregate or window function.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FunctionInfo {
    /// Object ID.
    pub oid: i32,
    /// Schema name.
    pub schema: String,
    /// Function name.
    pub name: String,
    /// Identity arguments.
    pub args: String,
    /// Result type, or `null`.
    pub result: Option<String>,
    /// Kind: `f`, `p`, `a` or `w`.
    pub kind: FunctionKind,
    /// Implementation language.
    pub language: String,
    /// The function comment.
    pub comment: Option<String>,
}

/// The kind of a `pg_proc` entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FunctionKind {
    /// Function (`f`).
    F,
    /// Procedure (`p`).
    P,
    /// Aggregate (`a`).
    A,
    /// Window function (`w`).
    W,
}

impl FunctionKind {
    fn parse(value: &str) -> Result<Self, DbError> {
        match value {
            "f" => Ok(Self::F),
            "p" => Ok(Self::P),
            "a" => Ok(Self::A),
            "w" => Ok(Self::W),
            other => Err(DbError::Message(format!(
                "Unsupported function kind {other}"
            ))),
        }
    }
}

/// A sequence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SequenceInfo {
    /// Object ID.
    pub oid: i32,
    /// Schema name.
    pub schema: String,
    /// Sequence name.
    pub name: String,
}

/// An enum, domain, composite or range type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TypeInfo {
    /// Object ID.
    pub oid: i32,
    /// Schema name.
    pub schema: String,
    /// Type name.
    pub name: String,
    /// Kind: `e`, `d`, `c` or `r`.
    pub kind: TypeKind,
    /// Enum labels, for enum types.
    pub labels: Option<Vec<String>>,
    /// The type comment.
    pub comment: Option<String>,
}

/// The kind of a user-defined `pg_type` entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TypeKind {
    /// Enum (`e`).
    E,
    /// Domain (`d`).
    D,
    /// Composite (`c`).
    C,
    /// Range (`r`).
    R,
}

impl TypeKind {
    fn parse(value: &str) -> Result<Self, DbError> {
        match value {
            "e" => Ok(Self::E),
            "d" => Ok(Self::D),
            "c" => Ok(Self::C),
            "r" => Ok(Self::R),
            other => Err(DbError::Message(format!("Unsupported type kind {other}"))),
        }
    }
}

/// Everything the sidebar shows for one schema.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemaObjects {
    /// Tables, partitioned tables, views, materialized views and foreign tables.
    pub relations: Vec<RelationInfo>,
    /// Functions, procedures, aggregates and window functions.
    pub functions: Vec<FunctionInfo>,
    /// Sequences.
    pub sequences: Vec<SequenceInfo>,
    /// User-defined types.
    pub types: Vec<TypeInfo>,
}

/// A schema with its owner and relation count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemaInfo {
    /// Schema name.
    pub name: String,
    /// Owning role.
    pub owner: String,
    /// The schema comment.
    pub comment: Option<String>,
    /// Whether this is `pg_catalog` or `information_schema`.
    pub is_system: bool,
    /// Number of relations (tables, views, matviews, foreign tables).
    pub relation_count: i32,
}

/// A column of a table, view or foreign table.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnInfo {
    /// Position (`attnum`).
    pub position: i32,
    /// Column name.
    pub name: String,
    /// Formatted type, such as `character varying(255)`.
    #[serde(rename = "type")]
    pub type_name: String,
    /// Short type name, such as `varchar` or `order_status`.
    pub udt_name: String,
    /// Type OID.
    pub type_oid: i32,
    /// Rendering/editing category.
    pub kind: ValueKind,
    /// Whether the column accepts NULL.
    pub nullable: bool,
    /// Default expression.
    pub default_value: Option<String>,
    /// Identity: `''`, `a` (always) or `d` (by default).
    pub identity: String,
    /// Generated: `''`, `s` (stored) or `v` (virtual).
    pub generated: String,
    /// The column comment.
    pub comment: Option<String>,
    /// Enum labels, for enum columns.
    pub enum_values: Option<Vec<String>>,
    /// Whether the column is part of the primary key.
    pub is_primary_key: bool,
    /// The single-column foreign key that points from this column, when there is one.
    pub foreign_key: Option<ForeignKey>,
    /// Whether the column has a single-column unique constraint.
    pub is_unique: bool,
}

/// A single-column foreign key target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForeignKey {
    /// Referenced schema.
    pub schema: String,
    /// Referenced table.
    pub table: String,
    /// Referenced column.
    pub column: String,
}

/// A table constraint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConstraintInfo {
    /// Constraint name.
    pub name: String,
    /// Kind: `p`, `f`, `u`, `c`, `x`, `t` or `n`.
    #[serde(rename = "type")]
    pub kind: ConstraintKind,
    /// Definition from `pg_get_constraintdef`.
    pub definition: String,
    /// Constrained columns.
    pub columns: Vec<String>,
    /// Referenced schema, for foreign keys.
    pub ref_schema: Option<String>,
    /// Referenced table, for foreign keys.
    pub ref_table: Option<String>,
    /// Referenced columns, for foreign keys.
    pub ref_columns: Option<Vec<String>>,
}

/// The kind of a `pg_constraint` entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ConstraintKind {
    /// Primary key (`p`).
    P,
    /// Foreign key (`f`).
    F,
    /// Unique (`u`).
    U,
    /// Check (`c`).
    C,
    /// Exclusion (`x`).
    X,
    /// Constraint trigger (`t`).
    T,
    /// Not-null constraint (`n`); never returned by the relation query.
    N,
}

impl ConstraintKind {
    fn parse(value: &str) -> Result<Self, DbError> {
        match value {
            "p" => Ok(Self::P),
            "f" => Ok(Self::F),
            "u" => Ok(Self::U),
            "c" => Ok(Self::C),
            "x" => Ok(Self::X),
            "t" => Ok(Self::T),
            "n" => Ok(Self::N),
            other => Err(DbError::Message(format!(
                "Unsupported constraint kind {other}"
            ))),
        }
    }
}

/// An index on a relation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexInfo {
    /// Index name.
    pub name: String,
    /// Definition from `pg_get_indexdef`.
    pub definition: String,
    /// Whether the index is unique.
    pub is_unique: bool,
    /// Whether the index backs the primary key.
    pub is_primary: bool,
    /// Access method.
    pub method: String,
    /// Size in bytes.
    pub size: i64,
    /// Indexed expressions or columns.
    pub columns: Vec<String>,
    /// Partial-index predicate.
    pub predicate: Option<String>,
    /// Index scans since the statistics were reset.
    pub scans: Option<i64>,
    /// Whether a constraint owns the index.
    pub is_constraint: bool,
}

/// A trigger on a relation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TriggerInfo {
    /// Trigger name.
    pub name: String,
    /// Definition from `pg_get_triggerdef`.
    pub definition: String,
    /// Whether the trigger is enabled (not disabled).
    pub enabled: bool,
}

/// A foreign key that references this relation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceInfo {
    /// Constraint name.
    pub name: String,
    /// Schema of the referencing table.
    pub schema: String,
    /// Referencing table.
    pub table: String,
    /// Referencing columns.
    pub columns: Vec<String>,
    /// Referenced columns.
    pub ref_columns: Vec<String>,
}

/// Table statistics shown on the table page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RelationStats {
    /// Sequential scans.
    pub seq_scan: Option<i64>,
    /// Index scans.
    pub idx_scan: Option<i64>,
    /// Live tuples.
    pub live_tuples: Option<i64>,
    /// Dead tuples.
    pub dead_tuples: Option<i64>,
    /// Last manual vacuum, as PostgreSQL prints it.
    pub last_vacuum: Option<String>,
    /// Last autovacuum, as PostgreSQL prints it.
    pub last_autovacuum: Option<String>,
    /// Last manual analyze, as PostgreSQL prints it.
    pub last_analyze: Option<String>,
    /// Last autoanalyze, as PostgreSQL prints it.
    pub last_autoanalyze: Option<String>,
}

/// How a table's rows are identified for editing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RowIdentity {
    /// By primary key.
    Pk,
    /// By `ctid`.
    Ctid,
    /// Not editable.
    #[serde(rename = "none")]
    NoIdentity,
}

/// Everything the table page shows about one relation.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RelationDetails {
    /// Object ID.
    pub oid: i32,
    /// Schema name.
    pub schema: String,
    /// Relation name.
    pub name: String,
    /// Relation kind.
    pub kind: RelationKind,
    /// Owning role.
    pub owner: String,
    /// The relation comment.
    pub comment: Option<String>,
    /// Estimated row count.
    pub estimated_rows: Option<f64>,
    /// Table size in bytes.
    pub table_bytes: i64,
    /// Index size in bytes.
    pub index_bytes: i64,
    /// Total size in bytes.
    pub total_bytes: i64,
    /// Columns in `attnum` order.
    pub columns: Vec<ColumnInfo>,
    /// Primary-key columns.
    pub primary_key: Vec<String>,
    /// Constraints.
    pub constraints: Vec<ConstraintInfo>,
    /// Indexes.
    pub indexes: Vec<IndexInfo>,
    /// Triggers.
    pub triggers: Vec<TriggerInfo>,
    /// Foreign keys that reference this relation.
    pub referenced_by: Vec<ReferenceInfo>,
    /// Whether rows can be edited.
    pub editable: bool,
    /// How rows are identified.
    pub row_identity: RowIdentity,
    /// Table statistics, when `pg_stat_all_tables` has a row.
    pub stats: Option<RelationStats>,
}

/// Tables and columns for SQL autocompletion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionSchema {
    /// Schema names, in first-seen order.
    pub schemas: Vec<String>,
    /// Relations and their columns.
    pub tables: Vec<CompletionTable>,
}

/// One relation in the completion schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionTable {
    /// Schema name.
    pub schema: String,
    /// Relation name.
    pub name: String,
    /// Column names in `attnum` order.
    pub columns: Vec<String>,
}

/// Counts shown on the database overview page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OverviewCounts {
    /// Ordinary and partitioned tables, without partitions.
    pub tables: i32,
    /// Views.
    pub views: i32,
    /// Materialized views.
    pub matviews: i32,
    /// Functions and procedures.
    pub functions: i32,
    /// User schemas.
    pub schemas: i32,
}

/// One of the largest relations on the database overview page.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LargestRelation {
    /// Schema name.
    pub schema: String,
    /// Relation name.
    pub name: String,
    /// Relation kind.
    pub kind: RelationKind,
    /// Total size in bytes.
    pub bytes: i64,
    /// Row estimate, or `null`.
    pub rows: Option<f64>,
}

/// An installed extension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExtensionInfo {
    /// Extension name.
    pub name: String,
    /// Installed version.
    pub version: String,
}

/// The database overview page.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseOverview {
    /// Object counts.
    pub counts: OverviewCounts,
    /// The largest tables and materialized views.
    pub largest: Vec<LargestRelation>,
    /// Buffer cache hit ratio, or `null` when no blocks were read yet.
    pub cache_hit_ratio: Option<f64>,
    /// Installed extensions.
    pub extensions: Vec<ExtensionInfo>,
}

/// Encodings `CREATE DATABASE` accepts (PostgreSQL docs, "Server Character
/// Sets"), in the order the dialog shows them.
pub const DATABASE_ENCODINGS: [&str; 35] = [
    "UTF8",
    "SQL_ASCII",
    "LATIN1",
    "LATIN2",
    "LATIN3",
    "LATIN4",
    "LATIN5",
    "LATIN6",
    "LATIN7",
    "LATIN8",
    "LATIN9",
    "LATIN10",
    "WIN1250",
    "WIN1251",
    "WIN1252",
    "WIN1253",
    "WIN1254",
    "WIN1255",
    "WIN1256",
    "WIN1257",
    "WIN1258",
    "EUC_JP",
    "EUC_KR",
    "EUC_CN",
    "EUC_TW",
    "EUC_JIS_2004",
    "ISO_8859_5",
    "ISO_8859_6",
    "ISO_8859_7",
    "ISO_8859_8",
    "KOI8R",
    "KOI8U",
    "MULE_INTERNAL",
    "WIN866",
    "WIN874",
];

/// Splits the `name=value` entries of `pg_db_role_setting` at the first `=`.
///
/// The reference sorts with `localeCompare`, which depends on the runtime
/// locale; this port sorts by code point. Setting names are lower-case ASCII in
/// practice, where both orders agree.
pub fn parse_settings(entries: Option<&[String]>) -> Vec<DatabaseSetting> {
    let mut settings: Vec<DatabaseSetting> = entries
        .unwrap_or_default()
        .iter()
        .map(|entry| match entry.split_once('=') {
            Some((name, value)) => DatabaseSetting {
                name: name.to_owned(),
                value: value.to_owned(),
            },
            None => DatabaseSetting {
                name: entry.clone(),
                value: String::new(),
            },
        })
        .collect();
    settings.sort_by(|left, right| left.name.cmp(&right.name));
    settings
}

/// Reads `version()`, the role, encoding and size of the current database.
pub async fn get_server_info(pool: &PgPool) -> Result<ServerInfo, DbError> {
    let rows = sqlx::query(
        r#"SELECT version() AS version,
                current_setting('server_version') AS version_short,
                current_user AS "user",
                current_database() AS database,
                pg_encoding_to_char(d.encoding) AS encoding,
                current_setting('TimeZone') AS timezone,
                pg_postmaster_start_time()::text AS started_at,
                pg_database_size(current_database()) AS size,
                coalesce((SELECT rolsuper FROM pg_roles WHERE rolname = current_user), false) AS is_superuser,
                coalesce((SELECT rolsuper OR rolcreatedb FROM pg_roles WHERE rolname = current_user), false) AS can_create_db,
                current_setting('default_transaction_read_only') AS read_only
           FROM pg_database d WHERE d.datname = current_database()"#,
    )
    .fetch_all(pool)
    .await?;
    let row = rows
        .first()
        .ok_or_else(|| DbError::Message("Could not read server information".to_owned()))?;
    let read_only: String = row.try_get("read_only")?;
    Ok(ServerInfo {
        version: row.try_get("version")?,
        version_short: row.try_get("version_short")?,
        user: row.try_get("user")?,
        database: row.try_get("database")?,
        encoding: row.try_get("encoding")?,
        timezone: row.try_get("timezone")?,
        started_at: row.try_get("started_at")?,
        database_size: row.try_get("size")?,
        is_superuser: row.try_get("is_superuser")?,
        can_create_db: row.try_get("can_create_db")?,
        read_only: read_only == "on",
    })
}

/// Lists databases with their settings and sizes.
///
/// By default only databases that accept connections and are not templates.
/// `all` adds templates and closed databases; `template0` is always hidden.
pub async fn list_databases(pool: &PgPool, all: bool) -> Result<Vec<DatabaseInfo>, DbError> {
    let filter = if all {
        "d.datname <> 'template0'"
    } else {
        "d.datallowconn AND NOT d.datistemplate"
    };
    let sql = format!(
        r#"SELECT d.datname AS name,
                CASE WHEN has_database_privilege(d.datname, 'CONNECT') THEN pg_database_size(d.datname) END AS size,
                pg_get_userbyid(d.datdba) AS owner,
                d.datname = current_database() AS is_current,
                pg_encoding_to_char(d.encoding) AS encoding,
                d.datcollate AS collate,
                d.datctype AS ctype,
                t.spcname AS tablespace,
                CASE WHEN d.datconnlimit = -1 THEN NULL ELSE d.datconnlimit END AS connection_limit,
                d.datallowconn AS allow_connections,
                d.datistemplate AS is_template,
                shobj_description(d.oid, 'pg_database') AS comment,
                (SELECT count(*)::int FROM pg_stat_activity a WHERE a.datname = d.datname) AS sessions,
                (EXISTS (SELECT 1 FROM pg_roles r WHERE r.rolname = current_user AND r.rolsuper)
                  OR pg_has_role(current_user, d.datdba, 'MEMBER')) AS can_manage,
                (SELECT s.setconfig FROM pg_db_role_setting s WHERE s.setdatabase = d.oid AND s.setrole = 0) AS settings
           FROM pg_database d
           JOIN pg_tablespace t ON t.oid = d.dattablespace
          WHERE {filter}
          ORDER BY d.datname"#
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
        .fetch_all(pool)
        .await?;
    let mut databases = Vec::with_capacity(rows.len());
    for row in &rows {
        let settings: Option<Vec<String>> = row.try_get("settings")?;
        databases.push(DatabaseInfo {
            name: row.try_get("name")?,
            size: row.try_get("size")?,
            owner: row.try_get("owner")?,
            is_current: row.try_get("is_current")?,
            encoding: row.try_get("encoding")?,
            collate: row.try_get("collate")?,
            ctype: row.try_get("ctype")?,
            tablespace: row.try_get("tablespace")?,
            connection_limit: row.try_get("connection_limit")?,
            allow_connections: row.try_get("allow_connections")?,
            is_template: row.try_get("is_template")?,
            comment: row.try_get("comment")?,
            sessions: row.try_get("sessions")?,
            can_manage: row.try_get("can_manage")?,
            settings: parse_settings(settings.as_deref()),
        });
    }
    Ok(databases)
}

/// Lists every database, including templates and closed ones.
///
/// `template0` stays hidden because it can never be changed. This is the
/// `listAllDatabasesFn` call in `src/api/explorer.functions.ts`.
pub async fn list_all_databases(pool: &PgPool) -> Result<Vec<DatabaseInfo>, DbError> {
    list_databases(pool, true).await
}

/// Role names that can own a database, without PostgreSQL's built-in `pg_`
/// roles.
pub async fn list_roles(pool: &PgPool) -> Result<Vec<String>, DbError> {
    let rows = sqlx::query(
        r#"SELECT rolname AS name FROM pg_roles WHERE rolname !~ '^pg_' ORDER BY rolname"#,
    )
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|row| Ok(row.try_get::<String, _>("name")?))
        .collect()
}

/// `server_version_num`, for example `170002` for PostgreSQL 17.2.
pub async fn server_version_num(pool: &PgPool) -> Result<i32, DbError> {
    let rows = sqlx::query(r#"SELECT current_setting('server_version_num')::int AS version_num"#)
        .fetch_all(pool)
        .await?;
    let row = rows
        .first()
        .ok_or_else(|| DbError::Message("Could not read the server version".to_owned()))?;
    Ok(row.try_get("version_num")?)
}

/// The choices for the New database dialog.
///
/// Only the options the server version has are useful; the dialog hides the
/// rest. The ICU locale column was renamed in PostgreSQL 17, and ICU collations
/// only exist from 15 on.
pub async fn get_database_create_options(pool: &PgPool) -> Result<DatabaseCreateOptions, DbError> {
    let version_num = server_version_num(pool).await?;
    let icu_column = if version_num >= 170_000 {
        "colllocale"
    } else {
        "colliculocale"
    };
    let provider = if version_num >= 150_000 {
        "CASE datlocprovider WHEN 'i' THEN 'icu' WHEN 'b' THEN 'builtin' ELSE 'libc' END"
    } else {
        "'libc'"
    };

    let tablespaces_sql = r#"SELECT spcname AS name FROM pg_tablespace WHERE spcname <> 'pg_global' ORDER BY spcname"#;
    let libc_sql = r#"SELECT DISTINCT collcollate AS locale FROM pg_collation WHERE collprovider = 'c' AND collcollate IS NOT NULL"#;
    let icu_sql = format!(
        r#"SELECT DISTINCT {icu_column} AS locale FROM pg_collation WHERE collprovider = 'i' AND {icu_column} IS NOT NULL"#
    );
    let template_sql = format!(
        r#"SELECT pg_encoding_to_char(encoding) AS encoding, datcollate AS collate, datctype AS ctype,
                {provider} AS provider
           FROM pg_database WHERE datname = 'template1'"#
    );

    let (tablespace_rows, libc_rows, icu_rows, template_rows) = tokio::try_join!(
        sqlx::query(tablespaces_sql).fetch_all(pool),
        sqlx::query(libc_sql).fetch_all(pool),
        async {
            if version_num >= 150_000 {
                sqlx::query(sqlx::AssertSqlSafe(icu_sql.as_str()))
                    .fetch_all(pool)
                    .await
            } else {
                Ok(Vec::new())
            }
        },
        sqlx::query(sqlx::AssertSqlSafe(template_sql.as_str())).fetch_all(pool),
    )?;

    let mut tablespaces = Vec::with_capacity(tablespace_rows.len());
    for row in &tablespace_rows {
        tablespaces.push(row.try_get::<String, _>("name")?);
    }

    let mut libc_locales: Vec<String> = libc_rows
        .iter()
        .map(|row| row.try_get::<String, _>("locale"))
        .collect::<Result<_, _>>()?;
    libc_locales.push("C".to_owned());
    libc_locales.push("POSIX".to_owned());
    let libc_locales = unique_sorted(libc_locales);

    let icu_locales: Vec<String> = icu_rows
        .iter()
        .map(|row| row.try_get::<String, _>("locale"))
        .collect::<Result<_, _>>()?;
    let icu_locales = unique_sorted(icu_locales);

    let defaults = template_rows
        .first()
        .ok_or_else(|| DbError::Message("Could not read the defaults of template1".to_owned()))?;
    Ok(DatabaseCreateOptions {
        version_num,
        tablespaces,
        encodings: DATABASE_ENCODINGS
            .iter()
            .map(|encoding| (*encoding).to_owned())
            .collect(),
        libc_locales,
        icu_locales,
        template_defaults: TemplateDefaults {
            encoding: defaults.try_get("encoding")?,
            collate: defaults.try_get("collate")?,
            ctype: defaults.try_get("ctype")?,
            locale_provider: defaults.try_get("provider")?,
        },
    })
}

/// Sorts and removes duplicates, like `[...new Set(values)].sort()`.
///
/// JavaScript's default sort compares UTF-16 code units, not Unicode scalar
/// values or bytes; the key does the same so astral characters order
/// identically.
fn unique_sorted(values: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut unique: Vec<String> = values
        .into_iter()
        .filter(|value| seen.insert(value.clone()))
        .collect();
    unique.sort_by_key(|value| value.encode_utf16().collect::<Vec<_>>());
    unique
}

/// Lists schemas with their owners and relation counts.
pub async fn list_schemas(pool: &PgPool) -> Result<Vec<SchemaInfo>, DbError> {
    let sql = format!(
        r#"SELECT n.nspname AS name,
                pg_get_userbyid(n.nspowner) AS owner,
                obj_description(n.oid, 'pg_namespace') AS comment,
                (n.nspname IN ('pg_catalog', 'information_schema')) AS is_system,
                (SELECT count(*)::int FROM pg_class c
                  WHERE c.relnamespace = n.oid AND c.relkind IN ('r', 'p', 'v', 'm', 'f')
                    AND {}) AS relation_count
           FROM pg_namespace n
          WHERE n.nspname !~ '^pg_toast' AND n.nspname !~ '^pg_temp_'
          ORDER BY is_system, (n.nspname = 'public') DESC, n.nspname"#,
        not_extension_member("c.oid", "pg_class")
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
        .fetch_all(pool)
        .await?;
    let mut schemas = Vec::with_capacity(rows.len());
    for row in &rows {
        schemas.push(SchemaInfo {
            name: row.try_get("name")?,
            owner: row.try_get("owner")?,
            comment: row.try_get("comment")?,
            is_system: row.try_get("is_system")?,
            relation_count: row.try_get("relation_count")?,
        });
    }
    Ok(schemas)
}

/// Lists relations, functions, sequences and types of one schema.
pub async fn list_schema_objects(pool: &PgPool, schema: &str) -> Result<SchemaObjects, DbError> {
    let relations_sql = format!(
        r#"SELECT c.oid::int AS oid, c.relname AS name, c.relkind::text AS kind,
                CASE WHEN c.reltuples < 0 THEN NULL ELSE c.reltuples::float8 END AS estimated_rows,
                obj_description(c.oid, 'pg_class') AS comment,
                c.relispartition AS is_partition,
                CASE WHEN c.relispartition THEN
                  (SELECT pc.relname FROM pg_inherits i JOIN pg_class pc ON pc.oid = i.inhparent
                    WHERE i.inhrelid = c.oid AND pc.relnamespace = c.relnamespace LIMIT 1)
                END AS partition_of
           FROM pg_class c
           JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE n.nspname = $1 AND c.relkind IN ('r', 'p', 'v', 'm', 'f')
            AND {}
          ORDER BY c.relname"#,
        not_extension_member("c.oid", "pg_class")
    );
    let functions_sql = format!(
        r#"SELECT p.oid::int AS oid, p.proname AS name,
                pg_get_function_identity_arguments(p.oid) AS args,
                pg_get_function_result(p.oid) AS result,
                p.prokind::text AS kind, l.lanname AS language,
                obj_description(p.oid, 'pg_proc') AS comment
           FROM pg_proc p
           JOIN pg_namespace n ON n.oid = p.pronamespace
           JOIN pg_language l ON l.oid = p.prolang
          WHERE n.nspname = $1
            AND {}
          ORDER BY p.proname, args"#,
        not_extension_member("p.oid", "pg_proc")
    );
    let sequences_sql = format!(
        r#"SELECT c.oid::int AS oid, c.relname AS name
           FROM pg_class c
           JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE n.nspname = $1 AND c.relkind = 'S'
            AND {}
          ORDER BY c.relname"#,
        not_extension_member("c.oid", "pg_class")
    );
    let types_sql = format!(
        r#"SELECT t.oid::int AS oid, t.typname AS name, t.typtype::text AS kind,
                CASE WHEN t.typtype = 'e' THEN
                  (SELECT array_agg(e.enumlabel::text ORDER BY e.enumsortorder) FROM pg_enum e WHERE e.enumtypid = t.oid)
                END AS labels,
                obj_description(t.oid, 'pg_type') AS comment
           FROM pg_type t
           JOIN pg_namespace n ON n.oid = t.typnamespace
          WHERE n.nspname = $1
            AND (t.typtype IN ('e', 'd', 'r')
                 OR (t.typtype = 'c' AND (SELECT relkind FROM pg_class WHERE oid = t.typrelid) = 'c'))
            AND {}
          ORDER BY t.typname"#,
        not_extension_member("t.oid", "pg_type")
    );

    let (relation_rows, function_rows, sequence_rows, type_rows) = tokio::try_join!(
        sqlx::query(sqlx::AssertSqlSafe(relations_sql.as_str()))
            .bind(schema)
            .fetch_all(pool),
        sqlx::query(sqlx::AssertSqlSafe(functions_sql.as_str()))
            .bind(schema)
            .fetch_all(pool),
        sqlx::query(sqlx::AssertSqlSafe(sequences_sql.as_str()))
            .bind(schema)
            .fetch_all(pool),
        sqlx::query(sqlx::AssertSqlSafe(types_sql.as_str()))
            .bind(schema)
            .fetch_all(pool),
    )?;

    let mut relations = Vec::with_capacity(relation_rows.len());
    for row in &relation_rows {
        let kind: String = row.try_get("kind")?;
        relations.push(RelationInfo {
            oid: row.try_get("oid")?,
            schema: schema.to_owned(),
            name: row.try_get("name")?,
            kind: RelationKind::parse(&kind)?,
            estimated_rows: row.try_get("estimated_rows")?,
            comment: row.try_get("comment")?,
            is_partition: row.try_get("is_partition")?,
            partition_of: Some(row.try_get("partition_of")?),
        });
    }

    let mut functions = Vec::with_capacity(function_rows.len());
    for row in &function_rows {
        let kind: String = row.try_get("kind")?;
        functions.push(FunctionInfo {
            oid: row.try_get("oid")?,
            schema: schema.to_owned(),
            name: row.try_get("name")?,
            args: row.try_get("args")?,
            result: row.try_get("result")?,
            kind: FunctionKind::parse(&kind)?,
            language: row.try_get("language")?,
            comment: row.try_get("comment")?,
        });
    }

    let mut sequences = Vec::with_capacity(sequence_rows.len());
    for row in &sequence_rows {
        sequences.push(SequenceInfo {
            oid: row.try_get("oid")?,
            schema: schema.to_owned(),
            name: row.try_get("name")?,
        });
    }

    let mut types = Vec::with_capacity(type_rows.len());
    for row in &type_rows {
        let kind: String = row.try_get("kind")?;
        types.push(TypeInfo {
            oid: row.try_get("oid")?,
            schema: schema.to_owned(),
            name: row.try_get("name")?,
            kind: TypeKind::parse(&kind)?,
            labels: row.try_get("labels")?,
            comment: row.try_get("comment")?,
        });
    }

    Ok(SchemaObjects {
        relations,
        functions,
        sequences,
        types,
    })
}

/// Every relation of the database, for the command palette.
pub async fn list_all_relations(pool: &PgPool) -> Result<Vec<RelationInfo>, DbError> {
    let sql = format!(
        r#"SELECT c.oid::int AS oid, n.nspname AS schema, c.relname AS name, c.relkind::text AS kind,
                CASE WHEN c.reltuples < 0 THEN NULL ELSE c.reltuples::float8 END AS estimated_rows,
                obj_description(c.oid, 'pg_class') AS comment,
                c.relispartition AS is_partition
           FROM pg_class c
           JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f')
            AND n.nspname NOT IN ('pg_catalog', 'information_schema')
            AND n.nspname !~ '^pg_toast' AND n.nspname !~ '^pg_temp_'
            AND {}
          ORDER BY n.nspname = 'public' DESC, n.nspname, c.relname
          LIMIT 5000"#,
        not_extension_member("c.oid", "pg_class")
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
        .fetch_all(pool)
        .await?;
    let mut relations = Vec::with_capacity(rows.len());
    for row in &rows {
        let kind: String = row.try_get("kind")?;
        relations.push(RelationInfo {
            oid: row.try_get("oid")?,
            schema: row.try_get("schema")?,
            name: row.try_get("name")?,
            kind: RelationKind::parse(&kind)?,
            estimated_rows: row.try_get("estimated_rows")?,
            comment: row.try_get("comment")?,
            is_partition: row.try_get("is_partition")?,
            partition_of: None,
        });
    }
    Ok(relations)
}

/// Finds the OID and kind of one relation.
async fn relation_oid(
    pool: &PgPool,
    schema: &str,
    name: &str,
) -> Result<(i32, RelationKind), DbError> {
    let rows = sqlx::query(
        r#"SELECT c.oid::int AS oid, c.relkind::text AS kind
           FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE n.nspname = $1 AND c.relname = $2"#,
    )
    .bind(schema)
    .bind(name)
    .fetch_all(pool)
    .await?;
    let row = rows
        .first()
        .ok_or_else(|| DbError::Message(format!("Relation {schema}.{name} does not exist")))?;
    let kind: String = row.try_get("kind")?;
    Ok((row.try_get("oid")?, RelationKind::parse(&kind)?))
}

/// Reads everything the table page shows about one relation.
pub async fn get_relation_details(
    pool: &PgPool,
    schema: &str,
    name: &str,
) -> Result<RelationDetails, DbError> {
    let (oid, _kind) = relation_oid(pool, schema, name).await?;
    let oid = Oid(oid as u32);

    let info_sql = r#"SELECT c.relkind::text AS kind, pg_get_userbyid(c.relowner) AS owner,
                obj_description(c.oid, 'pg_class') AS comment,
                CASE WHEN c.reltuples < 0 THEN NULL ELSE c.reltuples::float8 END AS estimated_rows,
                CASE WHEN c.relkind IN ('r', 'p', 'm') THEN pg_table_size(c.oid) ELSE 0 END AS table_bytes,
                CASE WHEN c.relkind IN ('r', 'p', 'm') THEN pg_indexes_size(c.oid) ELSE 0 END AS index_bytes,
                CASE WHEN c.relkind IN ('r', 'p', 'm') THEN pg_total_relation_size(c.oid) ELSE 0 END AS total_bytes
           FROM pg_class c WHERE c.oid = $1"#;
    let columns_sql = r#"SELECT a.attnum::int AS position, a.attname AS name,
                format_type(a.atttypid, a.atttypmod) AS type,
                t.typname AS udt_name, a.atttypid::int AS type_oid,
                t.typtype::text AS typtype, t.typcategory::text AS typcategory,
                bt.typname AS base_typname, bt.typcategory::text AS base_category,
                NOT a.attnotnull AS nullable,
                pg_get_expr(ad.adbin, ad.adrelid) AS default_value,
                a.attidentity::text AS identity, a.attgenerated::text AS generated,
                col_description(a.attrelid, a.attnum) AS comment,
                CASE WHEN t.typtype = 'e' THEN
                  (SELECT array_agg(e.enumlabel::text ORDER BY e.enumsortorder) FROM pg_enum e WHERE e.enumtypid = t.oid)
                END AS enum_values
           FROM pg_attribute a
           JOIN pg_type t ON t.oid = a.atttypid
           LEFT JOIN pg_type bt ON t.typtype = 'd' AND bt.oid = t.typbasetype
           LEFT JOIN pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum
          WHERE a.attrelid = $1 AND a.attnum > 0 AND NOT a.attisdropped
          ORDER BY a.attnum"#;
    let constraints_sql = r#"SELECT con.conname AS name, con.contype::text AS type,
                pg_get_constraintdef(con.oid, true) AS definition,
                (SELECT array_agg(att.attname::text ORDER BY k.ord)
                   FROM unnest(con.conkey) WITH ORDINALITY AS k(attnum, ord)
                   JOIN pg_attribute att ON att.attrelid = con.conrelid AND att.attnum = k.attnum) AS columns,
                fn.nspname AS ref_schema, fc.relname AS ref_table,
                (SELECT array_agg(att.attname::text ORDER BY k.ord)
                   FROM unnest(con.confkey) WITH ORDINALITY AS k(attnum, ord)
                   JOIN pg_attribute att ON att.attrelid = con.confrelid AND att.attnum = k.attnum) AS ref_columns
           FROM pg_constraint con
           LEFT JOIN pg_class fc ON fc.oid = con.confrelid
           LEFT JOIN pg_namespace fn ON fn.oid = fc.relnamespace
          WHERE con.conrelid = $1 AND con.contype <> 'n'
          ORDER BY array_position(ARRAY['p', 'u', 'f', 'c', 'x', 't']::"char"[], con.contype), con.conname"#;
    let indexes_sql = r#"SELECT i.relname AS name, pg_get_indexdef(ix.indexrelid) AS definition,
                ix.indisunique AS is_unique, ix.indisprimary AS is_primary,
                am.amname AS method, pg_relation_size(ix.indexrelid) AS size,
                (SELECT array_agg(pg_get_indexdef(ix.indexrelid, k.n, true) ORDER BY k.n)
                   FROM generate_series(1, ix.indnkeyatts) AS k(n)) AS columns,
                pg_get_expr(ix.indpred, ix.indrelid) AS predicate,
                s.idx_scan AS scans,
                EXISTS (SELECT 1 FROM pg_constraint con WHERE con.conindid = ix.indexrelid
                          AND con.conrelid = ix.indrelid AND con.contype IN ('p', 'u', 'x')) AS is_constraint
           FROM pg_index ix
           JOIN pg_class i ON i.oid = ix.indexrelid
           JOIN pg_am am ON am.oid = i.relam
           LEFT JOIN pg_stat_all_indexes s ON s.indexrelid = ix.indexrelid
          WHERE ix.indrelid = $1
          ORDER BY ix.indisprimary DESC, i.relname"#;
    let triggers_sql = r#"SELECT t.tgname AS name, pg_get_triggerdef(t.oid, true) AS definition, t.tgenabled <> 'D' AS enabled
           FROM pg_trigger t WHERE t.tgrelid = $1 AND NOT t.tgisinternal ORDER BY t.tgname"#;
    let referenced_sql = r#"SELECT con.conname AS name, n.nspname AS schema, c.relname AS table,
                (SELECT array_agg(att.attname::text ORDER BY k.ord)
                   FROM unnest(con.conkey) WITH ORDINALITY AS k(attnum, ord)
                   JOIN pg_attribute att ON att.attrelid = con.conrelid AND att.attnum = k.attnum) AS columns,
                (SELECT array_agg(att.attname::text ORDER BY k.ord)
                   FROM unnest(con.confkey) WITH ORDINALITY AS k(attnum, ord)
                   JOIN pg_attribute att ON att.attrelid = con.confrelid AND att.attnum = k.attnum) AS ref_columns
           FROM pg_constraint con
           JOIN pg_class c ON c.oid = con.conrelid
           JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE con.confrelid = $1 AND con.contype = 'f'
          ORDER BY n.nspname, c.relname, con.conname"#;
    let stats_sql = r#"SELECT seq_scan, idx_scan, n_live_tup, n_dead_tup,
                last_vacuum::text, last_autovacuum::text, last_analyze::text, last_autoanalyze::text
           FROM pg_stat_all_tables WHERE relid = $1"#;

    let (
        info_rows,
        column_rows,
        constraint_rows,
        index_rows,
        trigger_rows,
        referenced_rows,
        stats_rows,
    ) = tokio::try_join!(
        sqlx::query(info_sql).bind(oid).fetch_all(pool),
        sqlx::query(columns_sql).bind(oid).fetch_all(pool),
        sqlx::query(constraints_sql).bind(oid).fetch_all(pool),
        sqlx::query(indexes_sql).bind(oid).fetch_all(pool),
        sqlx::query(triggers_sql).bind(oid).fetch_all(pool),
        sqlx::query(referenced_sql).bind(oid).fetch_all(pool),
        sqlx::query(stats_sql).bind(oid).fetch_all(pool),
    )?;

    let info = info_rows
        .first()
        .ok_or_else(|| DbError::Message(format!("Relation {schema}.{name} does not exist")))?;

    let mut constraints = Vec::with_capacity(constraint_rows.len());
    for row in &constraint_rows {
        let kind: String = row.try_get("type")?;
        constraints.push(ConstraintInfo {
            name: row.try_get("name")?,
            kind: ConstraintKind::parse(&kind)?,
            definition: row.try_get("definition")?,
            columns: row
                .try_get::<Option<Vec<String>>, _>("columns")?
                .unwrap_or_default(),
            ref_schema: row.try_get("ref_schema")?,
            ref_table: row.try_get("ref_table")?,
            ref_columns: row.try_get("ref_columns")?,
        });
    }

    let primary_key = constraints
        .iter()
        .find(|constraint| constraint.kind == ConstraintKind::P)
        .map(|constraint| constraint.columns.clone())
        .unwrap_or_default();
    let unique_single: HashSet<&str> = constraints
        .iter()
        .filter(|constraint| constraint.kind == ConstraintKind::U && constraint.columns.len() == 1)
        .filter_map(|constraint| constraint.columns.first().map(String::as_str))
        .collect();
    let mut foreign_keys: std::collections::HashMap<&str, (&str, &str, &str)> =
        std::collections::HashMap::new();
    for constraint in &constraints {
        if constraint.kind == ConstraintKind::F
            && constraint.columns.len() == 1
            && let (Some(ref_table), Some(ref_columns)) =
                (&constraint.ref_table, &constraint.ref_columns)
            && let Some(ref_column) = ref_columns.first()
        {
            foreign_keys.insert(
                &constraint.columns[0],
                (
                    constraint.ref_schema.as_deref().unwrap_or(schema),
                    ref_table,
                    ref_column,
                ),
            );
        }
    }

    let mut columns = Vec::with_capacity(column_rows.len());
    for row in &column_rows {
        let udt_name: String = row.try_get("udt_name")?;
        let base_typname: Option<String> = row.try_get("base_typname")?;
        let typcategory: String = row.try_get("typcategory")?;
        let base_category: Option<String> = row.try_get("base_category")?;
        let typtype: String = row.try_get("typtype")?;
        let udt_name_display = match udt_name.strip_prefix('_') {
            Some(rest) => format!("{rest}[]"),
            None => udt_name.clone(),
        };
        let typname = base_typname.as_deref().unwrap_or(&udt_name);
        let category = base_category.as_deref().unwrap_or(&typcategory);
        let column_name: String = row.try_get("name")?;
        let foreign_key = foreign_keys
            .get(column_name.as_str())
            .map(|(schema, table, column)| ForeignKey {
                schema: (*schema).to_owned(),
                table: (*table).to_owned(),
                column: (*column).to_owned(),
            });
        columns.push(ColumnInfo {
            position: row.try_get("position")?,
            name: column_name.clone(),
            type_name: row.try_get("type")?,
            udt_name: udt_name_display,
            type_oid: row.try_get("type_oid")?,
            kind: kind_from_pg_type(typname, category, &typtype),
            nullable: row.try_get("nullable")?,
            default_value: row.try_get("default_value")?,
            identity: row.try_get("identity")?,
            generated: row.try_get("generated")?,
            comment: row.try_get("comment")?,
            enum_values: row.try_get("enum_values")?,
            is_primary_key: primary_key.contains(&column_name),
            foreign_key,
            is_unique: unique_single.contains(column_name.as_str()),
        });
    }

    let mut indexes = Vec::with_capacity(index_rows.len());
    for row in &index_rows {
        indexes.push(IndexInfo {
            name: row.try_get("name")?,
            definition: row.try_get("definition")?,
            is_unique: row.try_get("is_unique")?,
            is_primary: row.try_get("is_primary")?,
            method: row.try_get("method")?,
            size: row.try_get("size")?,
            columns: row
                .try_get::<Option<Vec<String>>, _>("columns")?
                .unwrap_or_default(),
            predicate: row.try_get("predicate")?,
            scans: row.try_get("scans")?,
            is_constraint: row.try_get("is_constraint")?,
        });
    }

    let mut triggers = Vec::with_capacity(trigger_rows.len());
    for row in &trigger_rows {
        triggers.push(TriggerInfo {
            name: row.try_get("name")?,
            definition: row.try_get("definition")?,
            enabled: row.try_get("enabled")?,
        });
    }

    let mut referenced_by = Vec::with_capacity(referenced_rows.len());
    for row in &referenced_rows {
        referenced_by.push(ReferenceInfo {
            name: row.try_get("name")?,
            schema: row.try_get("schema")?,
            table: row.try_get("table")?,
            columns: row.try_get("columns")?,
            ref_columns: row.try_get("ref_columns")?,
        });
    }

    let stats = stats_rows.first().map(|row| {
        Ok::<_, sqlx::Error>(RelationStats {
            seq_scan: row.try_get("seq_scan")?,
            idx_scan: row.try_get("idx_scan")?,
            live_tuples: row.try_get("n_live_tup")?,
            dead_tuples: row.try_get("n_dead_tup")?,
            last_vacuum: row.try_get("last_vacuum")?,
            last_autovacuum: row.try_get("last_autovacuum")?,
            last_analyze: row.try_get("last_analyze")?,
            last_autoanalyze: row.try_get("last_autoanalyze")?,
        })
    });
    let stats = stats.transpose()?;

    let kind: String = info.try_get("kind")?;
    let kind = RelationKind::parse(&kind)?;
    let is_table = kind == RelationKind::R || kind == RelationKind::P;
    let row_identity = if is_table && !primary_key.is_empty() {
        RowIdentity::Pk
    } else if kind == RelationKind::R {
        RowIdentity::Ctid
    } else {
        RowIdentity::NoIdentity
    };

    Ok(RelationDetails {
        oid: oid.0 as i32,
        schema: schema.to_owned(),
        name: name.to_owned(),
        kind,
        owner: info.try_get("owner")?,
        comment: info.try_get("comment")?,
        estimated_rows: info.try_get("estimated_rows")?,
        table_bytes: info.try_get("table_bytes")?,
        index_bytes: info.try_get("index_bytes")?,
        total_bytes: info.try_get("total_bytes")?,
        columns,
        primary_key,
        constraints,
        indexes,
        triggers,
        referenced_by,
        editable: row_identity != RowIdentity::NoIdentity,
        row_identity,
        stats,
    })
}

/// Builds `CREATE TABLE`/`CREATE VIEW` text from the catalog.
///
/// The reference's exact statement shapes are kept, including the simple
/// single-quote escaping of comments (this text is shown, not executed).
pub async fn get_relation_ddl(pool: &PgPool, schema: &str, name: &str) -> Result<String, DbError> {
    let details = get_relation_details(pool, schema, name).await?;
    let qualified = qualified_name(schema, name);
    let mut output: Vec<String> = Vec::new();

    if details.kind == RelationKind::V || details.kind == RelationKind::M {
        let rows = sqlx::query("SELECT pg_get_viewdef($1::oid, true) AS def")
            .bind(Oid(details.oid as u32))
            .fetch_all(pool)
            .await?;
        let definition: Option<String> = match rows.first() {
            Some(row) => row.try_get("def")?,
            None => None,
        };
        let body = javascript_trim(definition.as_deref().unwrap_or_default());
        let body = body.strip_suffix(';').unwrap_or(body);
        output.push(if details.kind == RelationKind::V {
            format!("CREATE OR REPLACE VIEW {qualified} AS\n{body};")
        } else {
            format!("CREATE MATERIALIZED VIEW {qualified} AS\n{body}\nWITH DATA;")
        });
    } else {
        let part_rows = sqlx::query(
            r#"SELECT pg_get_partkeydef(c.oid) AS partkey,
                    pg_get_expr(c.relpartbound, c.oid) AS bound,
                    (SELECT p.oid::regclass::text FROM pg_inherits i JOIN pg_class p ON p.oid = i.inhparent
                      WHERE i.inhrelid = c.oid LIMIT 1) AS parent
               FROM pg_class c WHERE c.oid = $1"#,
        )
        .bind(Oid(details.oid as u32))
        .fetch_optional(pool)
        .await?;
        let partkey: Option<String> = match &part_rows {
            Some(row) => row.try_get("partkey")?,
            None => None,
        };
        let bound: Option<String> = match &part_rows {
            Some(row) => row.try_get("bound")?,
            None => None,
        };
        let parent: Option<String> = match &part_rows {
            Some(row) => row.try_get("parent")?,
            None => None,
        };

        let mut lines: Vec<String> = Vec::new();
        for column in &details.columns {
            lines.push(described_column_sql(column));
        }
        for constraint in &details.constraints {
            if constraint.kind == ConstraintKind::T {
                continue;
            }
            lines.push(format!(
                "  CONSTRAINT {} {}",
                quote_ident(&constraint.name),
                constraint.definition
            ));
        }
        let mut create = if details.kind == RelationKind::F {
            "CREATE FOREIGN TABLE"
        } else {
            "CREATE TABLE"
        };
        if let (Some(parent), Some(bound)) = (&parent, &bound) {
            create = "CREATE TABLE";
            output.push(format!(
                "{create} {qualified} PARTITION OF {parent} {bound};"
            ));
        } else {
            let mut statement = format!("{create} {qualified} (\n{}\n)", lines.join(",\n"));
            if let Some(partkey) = &partkey {
                statement.push_str(&format!("\nPARTITION BY {partkey}"));
            }
            output.push(format!("{statement};"));
        }

        let extra_indexes: Vec<&IndexInfo> = details
            .indexes
            .iter()
            .filter(|index| !index.is_constraint)
            .collect();
        if !extra_indexes.is_empty() {
            output.push(
                extra_indexes
                    .iter()
                    .map(|index| format!("{};", index.definition))
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
        }
        if !details.triggers.is_empty() {
            output.push(
                details
                    .triggers
                    .iter()
                    .map(|trigger| format!("{};", trigger.definition))
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
        }
    }

    let mut comments: Vec<String> = Vec::new();
    if let Some(comment) = details.comment.as_deref().filter(|value| !value.is_empty()) {
        let what = match details.kind {
            RelationKind::V => "VIEW",
            RelationKind::M => "MATERIALIZED VIEW",
            _ => "TABLE",
        };
        comments.push(format!(
            "COMMENT ON {what} {qualified} IS {};",
            sql_string_literal(comment)
        ));
    }
    for column in &details.columns {
        if let Some(comment) = column.comment.as_deref().filter(|value| !value.is_empty()) {
            comments.push(format!(
                "COMMENT ON COLUMN {qualified}.{} IS {};",
                quote_ident(&column.name),
                sql_string_literal(comment)
            ));
        }
    }
    if !comments.is_empty() {
        output.push(comments.join("\n"));
    }

    Ok(output.join("\n\n") + "\n")
}

/// One column line of a `CREATE TABLE`, rebuilt from the catalog.
///
/// Port of `describedColumnSql` in `src/lib/ddl.ts`.
fn described_column_sql(column: &ColumnInfo) -> String {
    let mut line = format!("  {} {}", quote_ident(&column.name), column.type_name);
    if column.identity == "a" {
        line.push_str(" GENERATED ALWAYS AS IDENTITY");
    } else if column.identity == "d" {
        line.push_str(" GENERATED BY DEFAULT AS IDENTITY");
    } else if (column.generated == "s" || column.generated == "v")
        && let Some(default) = column
            .default_value
            .as_deref()
            .filter(|value| !value.is_empty())
    {
        line.push_str(&format!(" GENERATED ALWAYS AS ({default})"));
        if column.generated == "s" {
            line.push_str(" STORED");
        }
    } else if let Some(default) = column
        .default_value
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        line.push_str(&format!(" DEFAULT {default}"));
    }
    if !column.nullable {
        line.push_str(" NOT NULL");
    }
    line
}

/// The reference's `literal` for generated DDL: single quotes doubled.
fn sql_string_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Reads the definition of a function, procedure or window function.
///
/// Aggregates have no `pg_get_functiondef` output; the reference returns a
/// comment saying so.
pub async fn get_function_definition(pool: &PgPool, oid: i32) -> Result<String, DbError> {
    let rows = sqlx::query(
        r#"SELECT CASE WHEN p.prokind IN ('f', 'p', 'w') THEN pg_get_functiondef(p.oid) END AS def,
                p.prokind::text AS kind, p.proname AS name,
                pg_get_function_identity_arguments(p.oid) AS args, n.nspname AS schema
           FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
          WHERE p.oid = $1"#,
    )
    .bind(Oid(oid as u32))
    .fetch_all(pool)
    .await?;
    let row = rows
        .first()
        .ok_or_else(|| DbError::Message("Function not found".to_owned()))?;
    let definition: Option<String> = row.try_get("def")?;
    if let Some(definition) = definition.filter(|value| !value.is_empty()) {
        return Ok(format!("{};\n", javascript_trim(&definition)));
    }
    let schema: String = row.try_get("schema")?;
    let name: String = row.try_get("name")?;
    let args: String = row.try_get("args")?;
    Ok(format!(
        "-- Aggregate {schema}.{name}({args})\n-- Definition is not available via pg_get_functiondef.\n"
    ))
}

/// Reads the definition of an enum, domain, composite or range type.
pub async fn get_type_definition(pool: &PgPool, oid: i32) -> Result<String, DbError> {
    let rows = sqlx::query(
        r#"SELECT n.nspname AS schema, t.typname AS name, t.typtype::text AS typtype,
                (SELECT array_agg(e.enumlabel::text ORDER BY e.enumsortorder) FROM pg_enum e WHERE e.enumtypid = t.oid) AS labels,
                CASE WHEN t.typtype = 'd' THEN format_type(t.typbasetype, t.typtypmod) END AS base,
                t.typnotnull AS notnull, t.typdefault AS default_value,
                (SELECT array_agg(pg_get_constraintdef(c.oid, true)) FROM pg_constraint c WHERE c.contypid = t.oid) AS checks,
                (SELECT array_agg(quote_ident(a.attname) || ' ' || format_type(a.atttypid, a.atttypmod) ORDER BY a.attnum)
                   FROM pg_attribute a WHERE a.attrelid = t.typrelid AND a.attnum > 0 AND NOT a.attisdropped) AS attrs,
                (SELECT format_type(r.rngsubtype, NULL) FROM pg_range r WHERE r.rngtypid = t.oid) AS subtype
           FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace
          WHERE t.oid = $1"#,
    )
    .bind(Oid(oid as u32))
    .fetch_all(pool)
    .await?;
    let row = rows
        .first()
        .ok_or_else(|| DbError::Message("Type not found".to_owned()))?;
    let schema: String = row.try_get("schema")?;
    let name: String = row.try_get("name")?;
    let typtype: String = row.try_get("typtype")?;
    let qualified = qualified_name(&schema, &name);
    match typtype.as_str() {
        "e" => {
            let labels: Option<Vec<String>> = row.try_get("labels")?;
            let lines: Vec<String> = labels
                .unwrap_or_default()
                .iter()
                .map(|label| format!("  {}", sql_string_literal(label)))
                .collect();
            Ok(format!(
                "CREATE TYPE {qualified} AS ENUM (\n{}\n);\n",
                lines.join(",\n")
            ))
        }
        "d" => {
            let base: Option<String> = row.try_get("base")?;
            let mut statement = format!(
                "CREATE DOMAIN {qualified} AS {}",
                base.as_deref().unwrap_or("null")
            );
            let default_value: Option<String> = row.try_get("default_value")?;
            if let Some(default_value) = default_value.filter(|value| !value.is_empty()) {
                statement.push_str(&format!("\n  DEFAULT {default_value}"));
            }
            if row.try_get::<bool, _>("notnull")? {
                statement.push_str("\n  NOT NULL");
            }
            let checks: Option<Vec<String>> = row.try_get("checks")?;
            for check in checks.unwrap_or_default() {
                statement.push_str(&format!("\n  {check}"));
            }
            Ok(format!("{statement};\n"))
        }
        "c" => {
            let attrs: Option<Vec<String>> = row.try_get("attrs")?;
            let lines: Vec<String> = attrs
                .unwrap_or_default()
                .iter()
                .map(|attribute| format!("  {attribute}"))
                .collect();
            Ok(format!(
                "CREATE TYPE {qualified} AS (\n{}\n);\n",
                lines.join(",\n")
            ))
        }
        "r" => {
            let subtype: Option<String> = row.try_get("subtype")?;
            Ok(format!(
                "CREATE TYPE {qualified} AS RANGE (SUBTYPE = {});\n",
                subtype.as_deref().unwrap_or("null")
            ))
        }
        _ => Ok(format!("-- {qualified}\n")),
    }
}

/// Tables and columns for SQL autocompletion.
pub async fn get_completion_schema(pool: &PgPool) -> Result<CompletionSchema, DbError> {
    let rows = sqlx::query(
        r#"SELECT n.nspname AS schema, c.relname AS name,
                (SELECT array_agg(a.attname::text ORDER BY a.attnum) FROM pg_attribute a
                  WHERE a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped) AS columns
           FROM pg_class c
           JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f')
            AND n.nspname NOT IN ('pg_catalog', 'information_schema')
            AND n.nspname !~ '^pg_toast' AND n.nspname !~ '^pg_temp_'
          ORDER BY n.nspname, c.relname
          LIMIT 3000"#,
    )
    .fetch_all(pool)
    .await?;
    let mut schemas: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    let mut tables = Vec::with_capacity(rows.len());
    for row in &rows {
        let schema: String = row.try_get("schema")?;
        if seen.insert(schema.clone()) {
            schemas.push(schema.clone());
        }
        tables.push(CompletionTable {
            schema,
            name: row.try_get("name")?,
            columns: row
                .try_get::<Option<Vec<String>>, _>("columns")?
                .unwrap_or_default(),
        });
    }
    Ok(CompletionSchema { schemas, tables })
}

/// Counts, largest relations, cache hit ratio and extensions of a database.
pub async fn get_database_overview(pool: &PgPool) -> Result<DatabaseOverview, DbError> {
    let user_schemas = "n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname !~ '^pg_toast' AND n.nspname !~ '^pg_temp_'";
    let counts_sql = format!(
        r#"SELECT
           (SELECT count(*)::int FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind IN ('r', 'p') AND NOT c.relispartition AND {user_schemas}
               AND {}) AS tables,
           (SELECT count(*)::int FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind = 'v' AND {user_schemas}
               AND {}) AS views,
           (SELECT count(*)::int FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind = 'm' AND {user_schemas}
               AND {}) AS matviews,
           (SELECT count(*)::int FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace WHERE {user_schemas}
               AND {}) AS functions,
           (SELECT count(*)::int FROM pg_namespace n WHERE {user_schemas}) AS schemas"#,
        not_extension_member("c.oid", "pg_class"),
        not_extension_member("c.oid", "pg_class"),
        not_extension_member("c.oid", "pg_class"),
        not_extension_member("p.oid", "pg_proc"),
    );
    let largest_sql = format!(
        r#"SELECT n.nspname AS schema, c.relname AS name, c.relkind::text AS kind,
                CASE WHEN c.relkind = 'p' THEN t.bytes ELSE pg_total_relation_size(c.oid) END AS bytes,
                CASE WHEN c.relkind = 'p' THEN t.rows
                     WHEN c.reltuples < 0 THEN NULL ELSE c.reltuples::float8 END AS rows
           FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
           -- a partitioned table counts with all of its partitions (which are not listed on their own)
           CROSS JOIN LATERAL (
             SELECT sum(pg_total_relation_size(p.relid))::bigint AS bytes,
                    sum(greatest(pc.reltuples, 0))::float8 AS rows
               FROM pg_partition_tree(c.oid) p JOIN pg_class pc ON pc.oid = p.relid WHERE p.isleaf
           ) t
          WHERE c.relkind IN ('r', 'p', 'm') AND NOT c.relispartition AND {user_schemas}
          ORDER BY 4 DESC NULLS LAST
          LIMIT 8"#
    );
    let cache_sql = r#"SELECT CASE WHEN blks_hit + blks_read = 0 THEN NULL
                   ELSE round(blks_hit::numeric * 100 / (blks_hit + blks_read), 2)::float8 END AS ratio
           FROM pg_stat_database WHERE datname = current_database()"#;
    let extensions_sql =
        r#"SELECT extname AS name, extversion AS version FROM pg_extension ORDER BY extname"#;

    let (count_rows, largest_rows, cache_rows, extension_rows) = tokio::try_join!(
        sqlx::query(sqlx::AssertSqlSafe(counts_sql.as_str())).fetch_all(pool),
        sqlx::query(sqlx::AssertSqlSafe(largest_sql.as_str())).fetch_all(pool),
        async {
            Ok::<_, sqlx::Error>(
                sqlx::query(cache_sql)
                    .fetch_all(pool)
                    .await
                    .unwrap_or_default(),
            )
        },
        sqlx::query(extensions_sql).fetch_all(pool),
    )?;

    let counts_row = count_rows
        .first()
        .ok_or_else(|| DbError::Message("Could not read the database overview".to_owned()))?;
    let counts = OverviewCounts {
        tables: counts_row.try_get("tables")?,
        views: counts_row.try_get("views")?,
        matviews: counts_row.try_get("matviews")?,
        functions: counts_row.try_get("functions")?,
        schemas: counts_row.try_get("schemas")?,
    };

    let mut largest = Vec::with_capacity(largest_rows.len());
    for row in &largest_rows {
        let kind: String = row.try_get("kind")?;
        largest.push(LargestRelation {
            schema: row.try_get("schema")?,
            name: row.try_get("name")?,
            kind: RelationKind::parse(&kind)?,
            // `sum()` is NULL when a partitioned table has no leaves; the
            // reference's `num()` maps that to 0.
            bytes: row.try_get::<Option<i64>, _>("bytes")?.unwrap_or(0),
            rows: row.try_get("rows")?,
        });
    }

    let cache_hit_ratio: Option<f64> = match cache_rows.first() {
        Some(row) => row.try_get("ratio")?,
        None => None,
    };

    let mut extensions = Vec::with_capacity(extension_rows.len());
    for row in &extension_rows {
        extensions.push(ExtensionInfo {
            name: row.try_get("name")?,
            version: row.try_get("version")?,
        });
    }

    Ok(DatabaseOverview {
        counts,
        largest,
        cache_hit_ratio,
        extensions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_settings_at_the_first_equals_and_sorts() {
        let entries = vec![
            "timezone=UTC".to_owned(),
            "search_path=public, extensions".to_owned(),
            "flag".to_owned(),
            "a=b=c".to_owned(),
        ];
        let settings = parse_settings(Some(&entries));
        assert_eq!(
            settings,
            vec![
                DatabaseSetting {
                    name: "a".to_owned(),
                    value: "b=c".to_owned()
                },
                DatabaseSetting {
                    name: "flag".to_owned(),
                    value: String::new()
                },
                DatabaseSetting {
                    name: "search_path".to_owned(),
                    value: "public, extensions".to_owned()
                },
                DatabaseSetting {
                    name: "timezone".to_owned(),
                    value: "UTC".to_owned()
                },
            ]
        );
        assert!(parse_settings(None).is_empty());
    }

    #[test]
    fn unique_sorted_matches_javascript_unit_order() {
        // U+E000 sorts after U+1F600 in UTF-16 units (0xD83D < 0xE000) but
        // before it in bytes (0xEE < 0xF0): like `[...new Set(v)].sort()`.
        assert_eq!(
            unique_sorted(vec!["\u{E000}".to_owned(), "\u{1F600}".to_owned()]),
            vec!["\u{1F600}".to_owned(), "\u{E000}".to_owned()]
        );
        assert_eq!(
            unique_sorted(vec!["b".to_owned(), "a".to_owned(), "b".to_owned()]),
            vec!["a".to_owned(), "b".to_owned()]
        );
    }

    #[test]
    fn maps_pg_types_like_the_reference() {
        assert_eq!(kind_from_pg_type("status", "E", "e"), ValueKind::Enum);
        assert_eq!(kind_from_pg_type("int4", "N", "b"), ValueKind::Number);
        assert_eq!(kind_from_pg_type("regclass", "N", "b"), ValueKind::Text);
        assert_eq!(kind_from_pg_type("text", "S", "b"), ValueKind::Text);
        assert_eq!(kind_from_pg_type("inet", "I", "b"), ValueKind::Network);
        assert_eq!(kind_from_pg_type("interval", "T", "b"), ValueKind::Interval);
        assert_eq!(kind_from_pg_type("date", "D", "b"), ValueKind::Date);
        assert_eq!(kind_from_pg_type("timetz", "D", "b"), ValueKind::Time);
        assert_eq!(
            kind_from_pg_type("timestamp", "D", "b"),
            ValueKind::Timestamp
        );
        assert_eq!(kind_from_pg_type("jsonb", "U", "b"), ValueKind::Json);
        assert_eq!(kind_from_pg_type("uuid", "U", "b"), ValueKind::Uuid);
        assert_eq!(kind_from_pg_type("bytea", "U", "b"), ValueKind::Binary);
        assert_eq!(kind_from_pg_type("_text", "A", "b"), ValueKind::Array);
        assert_eq!(kind_from_pg_type("pair", "C", "c"), ValueKind::Other);
        assert_eq!(kind_from_pg_type("bool", "B", "b"), ValueKind::Boolean);
    }

    fn column(
        identity: &str,
        generated: &str,
        default_value: Option<&str>,
        nullable: bool,
    ) -> ColumnInfo {
        ColumnInfo {
            position: 1,
            name: "total".to_owned(),
            type_name: "integer".to_owned(),
            udt_name: "int4".to_owned(),
            type_oid: 23,
            kind: ValueKind::Number,
            nullable,
            default_value: default_value.map(str::to_owned),
            identity: identity.to_owned(),
            generated: generated.to_owned(),
            comment: None,
            enum_values: None,
            is_primary_key: false,
            foreign_key: None,
            is_unique: false,
        }
    }

    #[test]
    fn rebuilds_column_lines_like_described_column_sql() {
        assert_eq!(
            described_column_sql(&column("", "", Some("42"), false)),
            "  \"total\" integer DEFAULT 42 NOT NULL"
        );
        assert_eq!(
            described_column_sql(&column("a", "", Some("ignored"), true)),
            "  \"total\" integer GENERATED ALWAYS AS IDENTITY"
        );
        assert_eq!(
            described_column_sql(&column("d", "", None, true)),
            "  \"total\" integer GENERATED BY DEFAULT AS IDENTITY"
        );
        assert_eq!(
            described_column_sql(&column("", "s", Some("a + b"), true)),
            "  \"total\" integer GENERATED ALWAYS AS (a + b) STORED"
        );
        assert_eq!(
            described_column_sql(&column("", "v", Some("a + b"), true)),
            "  \"total\" integer GENERATED ALWAYS AS (a + b)"
        );
        // An empty default is falsy in the reference and is left out.
        assert_eq!(
            described_column_sql(&column("", "", Some(""), true)),
            "  \"total\" integer"
        );
    }

    #[test]
    fn quotes_ddl_strings_like_the_reference() {
        assert_eq!(sql_string_literal("plain"), "'plain'");
        assert_eq!(sql_string_literal("it's"), "'it''s'");
        assert_eq!(sql_string_literal("back\\slash"), "'back\\slash'");
    }
}
