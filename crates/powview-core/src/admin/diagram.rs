//! Schema diagram data.
//!
//! The whole diagram is read in exactly two catalog queries: relations (capped at
//! `DIAGRAM_TABLE_LIMIT + 1` by name) with their columns, then the foreign keys whose source table
//! is one of the returned tables. Layout stays in the frontend.

use postgres_types::Type;
use serde::Serialize;

use crate::admin::error::AdminError;
use crate::admin::introspect::{RelationKind, not_extension_member};
use crate::postgres::{Connection, Letter, PgError, Row};

/// The maximum number of relations a diagram shows.
pub(crate) const DIAGRAM_TABLE_LIMIT: usize = 300;

/// A column on a diagram table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagramColumn {
    /// Column name.
    pub name: String,
    /// `format_type()` output, such as `integer` or `character varying(255)`.
    #[serde(rename = "type")]
    pub type_name: String,
    /// Whether the column accepts NULL.
    pub nullable: bool,
    /// Whether the column is part of the primary key.
    pub is_primary_key: bool,
    /// Whether the column is part of a foreign key.
    pub is_foreign_key: bool,
}

/// A relation of the diagrammed schema.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagramTable {
    /// Relation name.
    pub name: String,
    /// Relation kind.
    pub kind: RelationKind,
    /// All non-dropped columns in `attnum` order.
    pub columns: Vec<DiagramColumn>,
    /// Estimated row count, or `null`.
    pub estimated_rows: Option<i64>,
}

/// A foreign key whose source table is one of the diagram tables.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagramForeignKey {
    /// Constraint name.
    pub name: String,
    /// Source table.
    pub from_table: String,
    /// Source columns.
    pub from_columns: Vec<String>,
    /// Target schema; may differ from the diagrammed schema (a ghost node).
    pub to_schema: String,
    /// Target table.
    pub to_table: String,
    /// Target columns.
    pub to_columns: Vec<String>,
}

/// Everything the diagram page needs for one schema.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemaDiagram {
    /// Schema name.
    pub schema: String,
    /// Relations in name order, capped at [`DIAGRAM_TABLE_LIMIT`].
    pub tables: Vec<DiagramTable>,
    /// Foreign keys from the returned tables.
    pub foreign_keys: Vec<DiagramForeignKey>,
    /// Whether the schema had more relations than the cap.
    pub truncated: bool,
}

/// Reads a schema's diagram in two catalog queries.
///
/// # Errors
/// [`AdminError`] when PostgreSQL refuses a query.
pub async fn schema_diagram(
    connection: &mut Connection,
    schema: &str,
) -> Result<SchemaDiagram, AdminError> {
    let relations = not_extension_member("c.oid", "pg_class");
    let relations_sql = format!(
        r#"WITH rels AS (
           SELECT c.oid, c.relname, c.relkind, c.reltuples
             FROM pg_class c
            WHERE c.relnamespace = (SELECT oid FROM pg_namespace WHERE nspname = $1)
              AND c.relkind IN ('r', 'p', 'v', 'm', 'f')
              AND NOT c.relispartition
              -- objects of an extension (such as the pg_stat_statements views) are left out, as in the sidebar
              AND {relations}
            ORDER BY c.relname
            LIMIT {DIAGRAM_TABLE_LIMIT_PLUS_ONE}
         )
         SELECT r.relname AS table_name,
                r.relkind AS kind,
                CASE WHEN r.reltuples >= 0 THEN r.reltuples::bigint END AS estimated_rows,
                a.attname AS column_name,
                format_type(a.atttypid, a.atttypmod) AS column_type,
                NOT a.attnotnull AS nullable,
                EXISTS (SELECT 1 FROM pg_constraint con
                         WHERE con.conrelid = r.oid AND con.contype = 'p' AND a.attnum = ANY(con.conkey)) AS is_primary_key,
                EXISTS (SELECT 1 FROM pg_constraint con
                         WHERE con.conrelid = r.oid AND con.contype = 'f' AND a.attnum = ANY(con.conkey)) AS is_foreign_key
           FROM rels r
           LEFT JOIN pg_attribute a ON a.attrelid = r.oid AND a.attnum > 0 AND NOT a.attisdropped
          ORDER BY r.relname, a.attnum"#,
        DIAGRAM_TABLE_LIMIT_PLUS_ONE = DIAGRAM_TABLE_LIMIT + 1
    );
    let relation_rows = connection
        .query(&relations_sql, &[(&schema, Type::TEXT)])
        .await?;

    // The rows come in table name order, so the columns of a table follow its first row.
    let mut all_tables: Vec<DiagramTable> = Vec::new();
    for row in &relation_rows {
        let table_name: String = row.get("table_name")?;
        if all_tables
            .last()
            .is_none_or(|table| table.name != table_name)
        {
            all_tables.push(DiagramTable {
                name: table_name,
                kind: row.get::<Letter<RelationKind>>("kind")?.0,
                columns: Vec::new(),
                estimated_rows: row.get("estimated_rows")?,
            });
        }
        // A row without a column is a relation without columns. A column comes with the four
        // facts that the LEFT JOIN fills in with it.
        if let Some(column_name) = row.get::<Option<String>>("column_name")? {
            let column = DiagramColumn {
                name: column_name,
                type_name: row.get("column_type")?,
                nullable: row.get("nullable")?,
                is_primary_key: row.get("is_primary_key")?,
                is_foreign_key: row.get("is_foreign_key")?,
            };
            all_tables
                .last_mut()
                .expect("the table of the row was added above")
                .columns
                .push(column);
        }
    }

    let truncated = all_tables.len() > DIAGRAM_TABLE_LIMIT;
    if truncated {
        all_tables.truncate(DIAGRAM_TABLE_LIMIT);
    }
    let table_names: Vec<String> = all_tables.iter().map(|table| table.name.clone()).collect();

    let foreign_keys_sql = r#"SELECT con.conname AS name,
            c.relname AS from_table,
            fn.nspname AS to_schema,
            fc.relname AS to_table,
            array_agg(fa.attname::text ORDER BY k.ord) AS from_columns,
            array_agg(ta.attname::text ORDER BY k.ord) AS to_columns
       FROM pg_constraint con
       JOIN pg_class c ON c.oid = con.conrelid
       JOIN pg_class fc ON fc.oid = con.confrelid
       JOIN pg_namespace fn ON fn.oid = fc.relnamespace
       CROSS JOIN LATERAL unnest(con.conkey, con.confkey) WITH ORDINALITY AS k(fnum, tnum, ord)
       JOIN pg_attribute fa ON fa.attrelid = con.conrelid AND fa.attnum = k.fnum
       JOIN pg_attribute ta ON ta.attrelid = con.confrelid AND ta.attnum = k.tnum
      WHERE con.contype = 'f'
        AND con.conrelid IN (
              SELECT c2.oid FROM pg_class c2
               WHERE c2.relnamespace = (SELECT oid FROM pg_namespace WHERE nspname = $1)
                 AND c2.relname = ANY($2::text[]))
      GROUP BY con.oid, con.conname, c.relname, fn.nspname, fc.relname
      ORDER BY c.relname, con.conname"#;
    let foreign_key_rows = connection
        .query(
            foreign_keys_sql,
            &[(&schema, Type::TEXT), (&table_names, Type::TEXT_ARRAY)],
        )
        .await?;
    let foreign_keys = foreign_key_rows
        .iter()
        .map(foreign_key)
        .collect::<Result<Vec<_>, PgError>>()?;

    Ok(SchemaDiagram {
        schema: schema.to_owned(),
        tables: all_tables,
        foreign_keys,
        truncated,
    })
}

/// Reads one row of the foreign keys of the diagram.
fn foreign_key(row: &Row) -> Result<DiagramForeignKey, PgError> {
    Ok(DiagramForeignKey {
        name: row.get("name")?,
        from_table: row.get("from_table")?,
        from_columns: row.get("from_columns")?,
        to_schema: row.get("to_schema")?,
        to_table: row.get("to_table")?,
        to_columns: row.get("to_columns")?,
    })
}
