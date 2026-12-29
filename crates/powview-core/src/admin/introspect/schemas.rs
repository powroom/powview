//! Schemas, the relations, functions, sequences and types of a schema, and the completion schema.

use postgres_types::Type;
use serde::{Deserialize, Serialize};

use super::{RelationKind, USER_SCHEMAS, not_extension_member};
use crate::admin::error::AdminError;
use crate::postgres::{Connection, Letter, PgError, Query, Row};

/// The most tables and views the completion schema returns. It only helps while the user types, so
/// a longer list is cut and nothing says so. Relations that the command palette and the agents list
/// have no such limit: [`list_relations`] returns all of them.
const COMPLETION_LIMIT: u32 = 3000;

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

/// A relation in the sidebar, palette or diagram.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RelationInfo {
    /// Object ID.
    pub oid: u32,
    /// Schema name.
    pub schema: String,
    /// Relation name.
    pub name: String,
    /// Relation kind.
    pub kind: RelationKind,
    /// Estimated row count, or `null` when unknown.
    pub estimated_rows: Option<i64>,
    /// The relation comment.
    pub comment: Option<String>,
    /// Whether this is a partition.
    pub is_partition: bool,
    /// The partitioned table this is a partition of, or `null`.
    pub partition_of: Option<String>,
}

/// A function, procedure, aggregate or window function.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FunctionInfo {
    /// Object ID.
    pub oid: u32,
    /// Schema name.
    pub schema: String,
    /// Function name.
    pub name: String,
    /// Identity arguments.
    pub args: String,
    /// Result type, or `null`.
    pub result: Option<String>,
    /// Kind of the function.
    pub kind: FunctionKind,
    /// Implementation language.
    pub language: String,
    /// The function comment.
    pub comment: Option<String>,
}

/// The kind of a `pg_proc` entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FunctionKind {
    /// Function (`f`).
    #[serde(rename = "f")]
    Function,
    /// Procedure (`p`).
    #[serde(rename = "p")]
    Procedure,
    /// Aggregate (`a`).
    #[serde(rename = "a")]
    Aggregate,
    /// Window function (`w`).
    #[serde(rename = "w")]
    Window,
}

/// A sequence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SequenceInfo {
    /// Object ID.
    pub oid: u32,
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
    pub oid: u32,
    /// Schema name.
    pub schema: String,
    /// Type name.
    pub name: String,
    /// Kind of the type.
    pub kind: TypeKind,
    /// Enum labels, for enum types.
    pub labels: Option<Vec<String>>,
    /// The type comment.
    pub comment: Option<String>,
}

/// The kind of a user-defined `pg_type` entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TypeKind {
    /// Enum (`e`).
    #[serde(rename = "e")]
    Enum,
    /// Domain (`d`).
    #[serde(rename = "d")]
    Domain,
    /// Composite (`c`).
    #[serde(rename = "c")]
    Composite,
    /// Range (`r`).
    #[serde(rename = "r")]
    Range,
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

/// Lists schemas with their owners and relation counts, system schemas last.
///
/// # Errors
/// [`AdminError`] when PostgreSQL refuses the query.
pub async fn list_schemas(connection: &mut Connection) -> Result<Vec<SchemaInfo>, AdminError> {
    let relations = not_extension_member("c.oid", "pg_class");
    let sql = format!(
        r#"SELECT n.nspname AS name,
                pg_get_userbyid(n.nspowner) AS owner,
                obj_description(n.oid, 'pg_namespace') AS comment,
                (n.nspname IN ('pg_catalog', 'information_schema')) AS is_system,
                (SELECT count(*)::int FROM pg_class c
                  WHERE c.relnamespace = n.oid AND c.relkind IN ('r', 'p', 'v', 'm', 'f')
                    AND {relations}) AS relation_count
           FROM pg_namespace n
          WHERE n.nspname !~ '^pg_toast' AND n.nspname !~ '^pg_temp_'
          ORDER BY is_system, (n.nspname = 'public') DESC, n.nspname"#
    );
    let rows = connection.query(&sql, &[]).await?;
    let schemas = rows
        .iter()
        .map(|row| {
            Ok::<_, PgError>(SchemaInfo {
                name: row.get("name")?,
                owner: row.get("owner")?,
                comment: row.get("comment")?,
                is_system: row.get("is_system")?,
                relation_count: row.get("relation_count")?,
            })
        })
        .collect::<Result<Vec<_>, PgError>>()?;
    Ok(schemas)
}

/// The schemas that a report is about: the one that the caller names, or every schema of the user.
///
/// # Errors
/// [`AdminError::NotFound`] when there is no schema with that name, and the errors of
/// [`list_schemas`].
pub async fn selected_schemas(
    connection: &mut Connection,
    name: Option<&str>,
) -> Result<Vec<SchemaInfo>, AdminError> {
    let mut schemas = list_schemas(connection).await?;
    match name {
        None => schemas.retain(|schema| !schema.is_system),
        Some(name) => {
            schemas.retain(|schema| schema.name == name);
            if schemas.is_empty() {
                return Err(AdminError::NotFound(format!(
                    "There is no schema \"{name}\"."
                )));
            }
        }
    }
    Ok(schemas)
}

/// Lists relations, functions, sequences and types of one schema, system schemas included.
///
/// # Errors
/// [`AdminError`] when PostgreSQL refuses a query.
pub async fn list_schema_objects(
    connection: &mut Connection,
    schema: &str,
) -> Result<SchemaObjects, AdminError> {
    let relations_sql = relations_query("n.nspname = $1", "ORDER BY c.relname");
    let functions = not_extension_member("p.oid", "pg_proc");
    let functions_sql = format!(
        r#"SELECT p.oid AS oid, p.proname AS name,
                pg_get_function_identity_arguments(p.oid) AS args,
                pg_get_function_result(p.oid) AS result,
                p.prokind AS kind, l.lanname AS language,
                obj_description(p.oid, 'pg_proc') AS comment
           FROM pg_proc p
           JOIN pg_namespace n ON n.oid = p.pronamespace
           JOIN pg_language l ON l.oid = p.prolang
          WHERE n.nspname = $1
            AND {functions}
          ORDER BY p.proname, args"#
    );
    let sequences = not_extension_member("c.oid", "pg_class");
    let sequences_sql = format!(
        r#"SELECT c.oid AS oid, c.relname AS name
           FROM pg_class c
           JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE n.nspname = $1 AND c.relkind = 'S'
            AND {sequences}
          ORDER BY c.relname"#
    );
    let types = not_extension_member("t.oid", "pg_type");
    let types_sql = format!(
        r#"SELECT t.oid AS oid, t.typname AS name, t.typtype AS kind,
                CASE WHEN t.typtype = 'e' THEN
                  ARRAY(SELECT e.enumlabel::text FROM pg_enum e WHERE e.enumtypid = t.oid ORDER BY e.enumsortorder)
                END AS labels,
                obj_description(t.oid, 'pg_type') AS comment
           FROM pg_type t
           JOIN pg_namespace n ON n.oid = t.typnamespace
          WHERE n.nspname = $1
            AND (t.typtype IN ('e', 'd', 'r')
                 OR (t.typtype = 'c' AND (SELECT relkind FROM pg_class WHERE oid = t.typrelid) = 'c'))
            AND {types}
          ORDER BY t.typname"#
    );

    let [relation_rows, function_rows, sequence_rows, type_rows] = connection
        .query_all([
            Query {
                sql: &relations_sql,
                params: &[(&schema, Type::TEXT)],
            },
            Query {
                sql: &functions_sql,
                params: &[(&schema, Type::TEXT)],
            },
            Query {
                sql: &sequences_sql,
                params: &[(&schema, Type::TEXT)],
            },
            Query {
                sql: &types_sql,
                params: &[(&schema, Type::TEXT)],
            },
        ])
        .await?;

    let relations = relation_rows
        .iter()
        .map(relation_info)
        .collect::<Result<Vec<_>, PgError>>()?;
    let functions = function_rows
        .iter()
        .map(|row| {
            Ok::<_, PgError>(FunctionInfo {
                oid: row.get("oid")?,
                schema: schema.to_owned(),
                name: row.get("name")?,
                args: row.get("args")?,
                result: row.get("result")?,
                kind: row.get::<Letter<FunctionKind>>("kind")?.0,
                language: row.get("language")?,
                comment: row.get("comment")?,
            })
        })
        .collect::<Result<Vec<_>, PgError>>()?;
    let sequences = sequence_rows
        .iter()
        .map(|row| {
            Ok::<_, PgError>(SequenceInfo {
                oid: row.get("oid")?,
                schema: schema.to_owned(),
                name: row.get("name")?,
            })
        })
        .collect::<Result<Vec<_>, PgError>>()?;
    let types = type_rows
        .iter()
        .map(|row| {
            Ok::<_, PgError>(TypeInfo {
                oid: row.get("oid")?,
                schema: schema.to_owned(),
                name: row.get("name")?,
                kind: row.get::<Letter<TypeKind>>("kind")?.0,
                labels: row.get("labels")?,
                comment: row.get("comment")?,
            })
        })
        .collect::<Result<Vec<_>, PgError>>()?;

    Ok(SchemaObjects {
        relations,
        functions,
        sequences,
        types,
    })
}

/// Lists every relation of the database for the command palette, the command line and the agents:
/// all user schemas when `schema` is `None`, otherwise only that schema. `public` comes first, then
/// the other schemas by name.
///
/// # Errors
/// [`AdminError`] when PostgreSQL refuses the query.
pub async fn list_relations(
    connection: &mut Connection,
    schema: Option<&str>,
) -> Result<Vec<RelationInfo>, AdminError> {
    let condition = format!("{USER_SCHEMAS} AND ($1::text IS NULL OR n.nspname = $1)");
    let tail = "ORDER BY n.nspname = 'public' DESC, n.nspname, c.relname";
    let sql = relations_query(&condition, tail);
    let rows = connection.query(&sql, &[(&schema, Type::TEXT)]).await?;
    let relations = rows
        .iter()
        .map(relation_info)
        .collect::<Result<Vec<_>, PgError>>()?;
    Ok(relations)
}

/// The statement that lists relations. Both listings use it; `condition` and `tail` are SQL
/// written in this module, and the statement keeps the relations that an extension owns out.
fn relations_query(condition: &str, tail: &str) -> String {
    let relations = not_extension_member("c.oid", "pg_class");
    format!(
        r#"SELECT c.oid AS oid, n.nspname AS schema, c.relname AS name, c.relkind AS kind,
       CASE WHEN c.reltuples >= 0 THEN c.reltuples::bigint END AS estimated_rows,
       obj_description(c.oid, 'pg_class') AS comment, c.relispartition AS is_partition,
       (SELECT p.relname FROM pg_inherits i JOIN pg_class p ON p.oid = i.inhparent
         WHERE i.inhrelid = c.oid AND c.relispartition AND p.relnamespace = c.relnamespace) AS partition_of
  FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
 WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') AND {relations} AND {condition}
 {tail}"#
    )
}

/// Reads one row of [`relations_query`].
fn relation_info(row: &Row) -> Result<RelationInfo, PgError> {
    Ok(RelationInfo {
        oid: row.get("oid")?,
        schema: row.get("schema")?,
        name: row.get("name")?,
        kind: row.get::<Letter<RelationKind>>("kind")?.0,
        estimated_rows: row.get("estimated_rows")?,
        comment: row.get("comment")?,
        is_partition: row.get("is_partition")?,
        partition_of: row.get("partition_of")?,
    })
}

/// Tables and columns for SQL autocompletion, in schema and name order. At most
/// [`COMPLETION_LIMIT`] tables.
///
/// # Errors
/// [`AdminError`] when PostgreSQL refuses the query.
pub async fn completion_schema(
    connection: &mut Connection,
) -> Result<CompletionSchema, AdminError> {
    let sql = format!(
        r#"SELECT n.nspname AS schema, c.relname AS name,
                ARRAY(SELECT a.attname::text FROM pg_attribute a
                       WHERE a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
                       ORDER BY a.attnum) AS columns
           FROM pg_class c
           JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') AND {USER_SCHEMAS}
          ORDER BY n.nspname, c.relname
          LIMIT {COMPLETION_LIMIT}"#
    );
    let rows = connection.query(&sql, &[]).await?;
    let mut schemas: Vec<String> = Vec::new();
    let mut tables = Vec::with_capacity(rows.len());
    for row in &rows {
        let schema: String = row.get("schema")?;
        // The rows are ordered by schema, so a schema is new when it differs from the last one.
        if schemas.last() != Some(&schema) {
            schemas.push(schema.clone());
        }
        tables.push(CompletionTable {
            schema,
            name: row.get("name")?,
            columns: row.get("columns")?,
        });
    }
    Ok(CompletionSchema { schemas, tables })
}
