//! The foreign keys of a database, with what happens when a row is deleted.

use postgres_types::Type;
use serde::Deserialize;

use crate::admin::error::AdminError;
use crate::admin::introspect::{USER_SCHEMAS, not_extension_member};
use crate::postgres::{Connection, Letter, PgError, Row};

/// What happens to the rows that refer to a row when that row is deleted (`confdeltype`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum DeleteRule {
    /// Fails at the end of the statement when a row still refers to the deleted one (`a`). The
    /// default.
    #[serde(rename = "a")]
    NoAction,
    /// Fails at once when a row still refers to the deleted one (`r`).
    #[serde(rename = "r")]
    Restrict,
    /// Deletes the rows that refer to the deleted one (`c`).
    #[serde(rename = "c")]
    Cascade,
    /// Sets the referring columns to NULL (`n`).
    #[serde(rename = "n")]
    SetNull,
    /// Sets the referring columns to their defaults (`d`).
    #[serde(rename = "d")]
    SetDefault,
}

/// A foreign key: the columns of one table that refer to the key of another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKeyInfo {
    /// Constraint name.
    pub name: String,
    /// Schema of the referring table.
    pub from_schema: String,
    /// The referring table.
    pub from_table: String,
    /// The referring columns, in the order of the key.
    pub from_columns: Vec<String>,
    /// Schema of the referenced table.
    pub to_schema: String,
    /// The referenced table.
    pub to_table: String,
    /// The referenced columns, in the same order as `from_columns`.
    pub to_columns: Vec<String>,
    /// What happens to the referring rows when a referenced row is deleted.
    pub on_delete: DeleteRule,
    /// Whether PostgreSQL has checked the existing rows against the key.
    pub validated: bool,
}

/// The foreign keys whose referring table is in `schema`, or in any user schema when `schema` is
/// `None`. Only the keys that the user wrote: a partition repeats the key of its parent, and that
/// one is left out. Objects that an extension owns are left out. Ordered by schema, table and name.
///
/// # Errors
/// [`AdminError::Postgres`] when PostgreSQL refuses the query.
pub async fn list_foreign_keys(
    connection: &mut Connection,
    schema: Option<&str>,
) -> Result<Vec<ForeignKeyInfo>, AdminError> {
    let condition = format!(
        "{USER_SCHEMAS} AND ($1::text IS NULL OR n.nspname = $1) AND {}",
        not_extension_member("c.oid", "pg_class")
    );
    let rows = connection
        .query(&foreign_keys_sql(&condition), &[(&schema, Type::TEXT)])
        .await?;
    Ok(rows
        .iter()
        .map(foreign_key_info)
        .collect::<Result<Vec<_>, PgError>>()?)
}

/// The foreign keys that a table has, and those that refer to it, in the order of
/// [`list_foreign_keys`].
///
/// # Errors
/// [`AdminError::Postgres`] when PostgreSQL refuses the query.
pub async fn foreign_keys_of(
    connection: &mut Connection,
    relation: u32,
) -> Result<Vec<ForeignKeyInfo>, AdminError> {
    let rows = connection
        .query(
            &foreign_keys_sql("(con.conrelid = $1 OR con.confrelid = $1)"),
            &[(&relation, Type::OID)],
        )
        .await?;
    Ok(rows
        .iter()
        .map(foreign_key_info)
        .collect::<Result<Vec<_>, PgError>>()?)
}

/// The statement of the foreign keys that match `condition`. The condition is SQL written in this
/// module, and it binds `$1`.
fn foreign_keys_sql(condition: &str) -> String {
    format!(
        r#"SELECT con.conname AS name, n.nspname AS from_schema, c.relname AS from_table,
       ARRAY(SELECT a.attname::text FROM unnest(con.conkey) WITH ORDINALITY AS k(attnum, ord)
               JOIN pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = k.attnum ORDER BY k.ord) AS from_columns,
       fn.nspname AS to_schema, fc.relname AS to_table,
       ARRAY(SELECT a.attname::text FROM unnest(con.confkey) WITH ORDINALITY AS k(attnum, ord)
               JOIN pg_attribute a ON a.attrelid = con.confrelid AND a.attnum = k.attnum ORDER BY k.ord) AS to_columns,
       con.confdeltype AS on_delete, con.convalidated AS validated
  FROM pg_constraint con
  JOIN pg_class c ON c.oid = con.conrelid
  JOIN pg_namespace n ON n.oid = c.relnamespace
  JOIN pg_class fc ON fc.oid = con.confrelid
  JOIN pg_namespace fn ON fn.oid = fc.relnamespace
 WHERE con.contype = 'f' AND con.conparentid = 0 AND {condition}
 ORDER BY n.nspname, c.relname, con.conname"#
    )
}

/// Reads one row of [`foreign_keys_sql`].
fn foreign_key_info(row: &Row) -> Result<ForeignKeyInfo, PgError> {
    Ok(ForeignKeyInfo {
        name: row.get("name")?,
        from_schema: row.get("from_schema")?,
        from_table: row.get("from_table")?,
        from_columns: row.get("from_columns")?,
        to_schema: row.get("to_schema")?,
        to_table: row.get("to_table")?,
        to_columns: row.get("to_columns")?,
        on_delete: row.get::<Letter<DeleteRule>>("on_delete")?.0,
        validated: row.get("validated")?,
    })
}
