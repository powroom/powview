//! Catalog reads for the sidebar, the table page, the database pages, the completion and the agents.
//!
//! Every function takes the connection of the request and reads the system catalogs with fixed
//! statements. Nothing here changes a database. Values are bound as parameters; the only text that
//! is put into a statement is written in this module, such as the filters below. Identifiers in
//! generated DDL are quoted with [`crate::query::literal::quote_ident`] and values with
//! [`crate::query::literal::quote_literal`].

mod ddl;
mod relation;
mod schemas;
mod server;

use postgres_types::Type;
use serde::{Deserialize, Serialize};

use crate::admin::error::AdminError;
use crate::postgres::{Connection, PgError};

pub use ddl::{function_definition, relation_ddl, type_definition};
pub use relation::{
    ColumnInfo, ConstraintInfo, ConstraintKind, ForeignKey, Generated, Identity, IndexInfo,
    ReferenceInfo, RelationDetails, RelationStats, RowIdentity, TriggerInfo, relation_details,
};
pub use schemas::{
    CompletionSchema, CompletionTable, FunctionInfo, FunctionKind, RelationInfo, SchemaInfo,
    SchemaObjects, SequenceInfo, TypeInfo, TypeKind, completion_schema, list_relations,
    list_schema_objects, list_schemas, selected_schemas,
};
pub(crate) use server::parse_settings;
pub use server::{
    DatabaseCreateOptions, DatabaseInfo, DatabaseOverview, DatabaseSetting, ExtensionInfo,
    LargestRelation, OverviewCounts, ServerInfo, TemplateDefaults, database_create_options,
    database_overview, list_databases, list_roles, server_info,
};

/// The `pg_depend` test that leaves out objects owned by an extension.
///
/// `oid_expr` and `catalog` are SQL fragments written in this module, never user input.
pub(crate) fn not_extension_member(oid_expr: &str, catalog: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM pg_depend dep
                WHERE dep.objid = {oid_expr} AND dep.classid = '{catalog}'::regclass AND dep.deptype = 'e')"
    )
}

/// The functions that the user made, for a query over `pg_proc p`. It leaves out the ones of an
/// extension and the ones that PostgreSQL made for a type, such as the constructors of a range type.
pub(crate) const USER_FUNCTIONS: &str = "NOT EXISTS (SELECT 1 FROM pg_depend dep
                WHERE dep.objid = p.oid AND dep.classid = 'pg_proc'::regclass AND dep.deptype IN ('e', 'i'))";

/// The schemas of the user, for a query over `pg_namespace n`.
pub(crate) const USER_SCHEMAS: &str = "n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname !~ '^pg_toast' AND n.nspname !~ '^pg_temp_'";

/// The schema of an installed extension, or `None` when the extension is not installed in the
/// database. The schema need not be on the search path.
///
/// # Errors
/// [`PgError`] when the catalog cannot be read.
pub(crate) async fn extension_schema(
    connection: &mut Connection,
    extension: &str,
) -> Result<Option<String>, PgError> {
    let rows = connection
        .query(
            "SELECT n.nspname AS schema FROM pg_extension e JOIN pg_namespace n ON n.oid = e.extnamespace WHERE e.extname = $1",
            &[(&extension, Type::TEXT)],
        )
        .await?;
    rows.first().map(|row| row.get("schema")).transpose()
}

/// The error of a schema that a caller names and that is not a schema of the user.
pub(crate) fn no_user_schema(name: &str) -> AdminError {
    AdminError::NotFound(format!("There is no user schema \"{name}\"."))
}

/// Whether all rows of the relation `pg_class c` are stored in `heap`, the table access method of
/// PostgreSQL itself. The partitions and the child tables of the relation count too.
///
/// Only there `ctid` and `xmin` are known to name a version of a row. The access method of an
/// extension, such as a columnar one, need not have them, and a statement that reads them fails.
pub(crate) const HEAP_ONLY: &str = "NOT EXISTS (
         WITH RECURSIVE tree AS (
           SELECT c.oid AS id
           UNION ALL
           SELECT i.inhrelid FROM tree JOIN pg_catalog.pg_inherits i ON i.inhparent = tree.id)
         SELECT FROM tree
           JOIN pg_catalog.pg_class t ON t.oid = tree.id
           LEFT JOIN pg_catalog.pg_am am ON am.oid = t.relam
          WHERE t.relkind <> 'p' AND am.amname IS DISTINCT FROM 'heap')";

/// A point in time as the client reads it, whatever `DateStyle` and `TimeZone` are.
pub(crate) fn iso_time(expression: &str) -> String {
    format!(r#"to_char({expression} AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"')"#)
}

/// A relation kind: ordinary table, partitioned table, view, materialized view or foreign table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RelationKind {
    /// Ordinary table (`r`).
    #[serde(rename = "r")]
    Table,
    /// Partitioned table (`p`).
    #[serde(rename = "p")]
    PartitionedTable,
    /// View (`v`).
    #[serde(rename = "v")]
    View,
    /// Materialized view (`m`).
    #[serde(rename = "m")]
    MaterializedView,
    /// Foreign table (`f`).
    #[serde(rename = "f")]
    ForeignTable,
}
