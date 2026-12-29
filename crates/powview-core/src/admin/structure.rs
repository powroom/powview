//! Problems in the structure of a database: foreign keys without an index, duplicate indexes,
//! tables without a primary key and sequences that are almost used up.
//!
//! Only the catalogs are read; no table row is read. The checks leave out the system schemas, the
//! objects that belong to an extension and the temporary objects of every session.

use postgres_types::Type;

use crate::admin::error::AdminError;
use crate::admin::introspect::{USER_SCHEMAS, not_extension_member};
use crate::postgres::{Connection, PgError, Query, Row};

/// The share of a sequence's range that is used, from which the sequence is reported.
///
/// Why a limit at all: a report of every sequence would bury the few that are near their end. A
/// sequence that reaches its last value stops with an error, so 75% leaves time to change the
/// column type or the sequence before inserts fail.
const SEQUENCE_SHARE: f64 = 0.75;

/// The problems in the structure of one database.
#[derive(Debug, Clone, PartialEq)]
pub struct StructureReport {
    /// Foreign keys that no index starts with, the largest tables first.
    pub foreign_keys_without_index: Vec<ForeignKeyWithoutIndex>,
    /// Groups of two or more indexes that do the same thing.
    pub duplicate_indexes: Vec<DuplicateIndexes>,
    /// Ordinary and partitioned tables that have no primary key.
    pub without_primary_key: Vec<TableName>,
    /// Sequences that are at least [`SEQUENCE_SHARE`] used, the most used first.
    pub sequences: Vec<SequenceUse>,
}

/// A foreign key whose columns no index starts with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKeyWithoutIndex {
    /// Schema of the table with the key.
    pub schema: String,
    /// The table with the key.
    pub table: String,
    /// The columns of the key, in the order of the key.
    pub columns: Vec<String>,
    /// Schema of the table that the key points to.
    pub referenced_schema: String,
    /// The table that the key points to.
    pub referenced_table: String,
    /// The estimated rows of the table, or `None` when it was never analyzed.
    pub estimated_rows: Option<i64>,
}

/// Indexes on the same table that do the same thing: the same columns, operator classes,
/// collations, options, expressions, predicate, access method, uniqueness and storage options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateIndexes {
    /// Schema of the table.
    pub schema: String,
    /// The table.
    pub table: String,
    /// The key columns, as `pg_get_indexdef` writes each one, separated by commas.
    pub columns: String,
    /// The names of the indexes. An index that enforces a constraint comes first.
    pub indexes: Vec<String>,
}

/// A table or other relation, by schema and name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableName {
    /// Schema name.
    pub schema: String,
    /// Table name.
    pub table: String,
}

/// A sequence that is used up to at least [`SEQUENCE_SHARE`] of its range.
#[derive(Debug, Clone, PartialEq)]
pub struct SequenceUse {
    /// Schema of the sequence.
    pub schema: String,
    /// Name of the sequence.
    pub name: String,
    /// The column that owns the sequence, such as a serial column, or `None` when no column owns it.
    pub owner: Option<SequenceOwner>,
    /// The last value that the sequence gave.
    pub last_value: i64,
    /// The last value that the sequence can give: its own limit, or the largest value of the type
    /// of the owning column when that is smaller. For a descending sequence, its smallest value.
    pub limit: i64,
    /// The part of the range that is used, from 0 to 1. The range runs from the start value to
    /// the limit.
    pub share: f64,
}

/// The column that owns a sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SequenceOwner {
    /// Schema of the table.
    pub schema: String,
    /// The table of the column.
    pub table: String,
    /// The column.
    pub column: String,
    /// The type of the column, as PostgreSQL writes it, such as `integer`.
    pub column_type: String,
}

/// Reads the structure problems of the connection's database.
///
/// All four checks are read in one round trip. A check finds nothing when its list is empty.
///
/// # Errors
/// [`AdminError::Postgres`] when PostgreSQL refuses one of the catalog queries.
pub async fn structure_report(connection: &mut Connection) -> Result<StructureReport, AdminError> {
    let foreign_keys = foreign_keys_sql();
    let duplicates = duplicates_sql();
    let without_key = without_primary_key_sql();
    let sequences = sequences_sql();
    let [foreign_keys, duplicates, without_key, sequences] = connection
        .query_all([
            Query {
                sql: &foreign_keys,
                params: &[],
            },
            Query {
                sql: &duplicates,
                params: &[],
            },
            Query {
                sql: &without_key,
                params: &[],
            },
            Query {
                sql: &sequences,
                params: &[(&SEQUENCE_SHARE, Type::FLOAT8)],
            },
        ])
        .await?;
    Ok(StructureReport {
        foreign_keys_without_index: foreign_keys
            .iter()
            .map(foreign_key)
            .collect::<Result<_, PgError>>()?,
        duplicate_indexes: duplicates
            .iter()
            .map(duplicate_indexes)
            .collect::<Result<_, PgError>>()?,
        without_primary_key: without_key
            .iter()
            .map(table_name)
            .collect::<Result<_, PgError>>()?,
        sequences: sequences
            .iter()
            .map(sequence_use)
            .collect::<Result<_, PgError>>()?,
    })
}

/// The foreign keys of ordinary and partitioned tables whose columns no index starts with. An
/// index starts with the key when its first columns are the columns of the key, in any order, and
/// it is valid and not partial. A key of a partition is a copy of its parent's key, so it is left
/// out too.
fn foreign_keys_sql() -> String {
    let table_ok = not_extension_member("c.oid", "pg_class");
    format!(
        r#"SELECT n.nspname::text AS schema, c.relname::text AS table, cols.columns,
       rn.nspname::text AS referenced_schema, rc.relname::text AS referenced_table,
       CASE WHEN c.reltuples >= 0 THEN c.reltuples::bigint END AS estimated_rows
  FROM pg_constraint k
  JOIN pg_class c ON c.oid = k.conrelid
  JOIN pg_namespace n ON n.oid = c.relnamespace
  JOIN pg_class rc ON rc.oid = k.confrelid
  JOIN pg_namespace rn ON rn.oid = rc.relnamespace
  CROSS JOIN LATERAL (
    SELECT array_agg(a.attname::text ORDER BY u.pos) AS columns
      FROM unnest(k.conkey) WITH ORDINALITY AS u(num, pos)
      JOIN pg_attribute a ON a.attrelid = k.conrelid AND a.attnum = u.num
  ) cols
 WHERE k.contype = 'f' AND k.conparentid = 0
   AND {USER_SCHEMAS} AND {table_ok}
   AND NOT EXISTS (
     SELECT 1 FROM pg_index i
      WHERE i.indrelid = k.conrelid AND i.indisvalid AND i.indpred IS NULL
        AND i.indnkeyatts >= cardinality(k.conkey)
        -- Every column of the key must be one of the first key columns of the index.
        AND NOT EXISTS (
          SELECT 1 FROM unnest(k.conkey) AS fk(num)
           WHERE fk.num NOT IN (
             SELECT ik.num FROM unnest(i.indkey) WITH ORDINALITY AS ik(num, pos)
              WHERE ik.pos <= cardinality(k.conkey)))
   )
 ORDER BY estimated_rows DESC NULLS LAST, n.nspname, c.relname, k.conname"#
    )
}

/// The groups of indexes that do the same thing. Two indexes are the same when they are on the
/// same table with the same key, operator classes, collations, options, expressions, predicate,
/// access method, uniqueness and storage options. An index of a partition is left out: it is a
/// copy of its parent's index.
///
/// Expressions and predicates are compared as `pg_get_expr` writes them. Before PostgreSQL 17 their
/// stored form also holds the position in the `CREATE INDEX` statement, which differs with the length
/// of the name of the index.
fn duplicates_sql() -> String {
    let table_ok = not_extension_member("t.oid", "pg_class");
    let index_ok = not_extension_member("ic.oid", "pg_class");
    format!(
        r#"WITH indexes AS (
  SELECT n.nspname::text AS schema_name, t.relname::text AS table_name, ic.relname::text AS name,
         i.indrelid, i.indisunique, i.indnkeyatts, i.indkey::text AS keys, i.indclass::text AS classes,
         i.indcollation::text AS collations, i.indoption::text AS options,
         coalesce(pg_get_expr(i.indexprs, i.indrelid), '') AS expressions,
         coalesce(pg_get_expr(i.indpred, i.indrelid), '') AS predicate,
         ic.relam, coalesce(ic.reloptions::text, '') AS reloptions,
         EXISTS (SELECT 1 FROM pg_constraint k WHERE k.conindid = i.indexrelid) AS enforces,
         (SELECT string_agg(pg_get_indexdef(i.indexrelid, p, true), ', ' ORDER BY p)
            FROM generate_series(1, i.indnkeyatts) AS p) AS columns
    FROM pg_index i
    JOIN pg_class ic ON ic.oid = i.indexrelid
    JOIN pg_class t ON t.oid = i.indrelid
    JOIN pg_namespace n ON n.oid = t.relnamespace
   WHERE {USER_SCHEMAS} AND {table_ok} AND {index_ok}
     AND NOT EXISTS (SELECT 1 FROM pg_inherits inh WHERE inh.inhrelid = i.indexrelid)
)
SELECT schema_name AS schema, table_name AS table, min(columns) AS columns,
       array_agg(name ORDER BY enforces DESC, name) AS indexes
  FROM indexes
 GROUP BY indrelid, schema_name, table_name, indisunique, indnkeyatts, keys, classes, collations,
          options, expressions, predicate, relam, reloptions
HAVING count(*) > 1
 ORDER BY schema_name, table_name, min(name)"#
    )
}

/// The ordinary and partitioned tables that have no primary key. A partition is left out: its
/// parent has the key.
fn without_primary_key_sql() -> String {
    let table_ok = not_extension_member("c.oid", "pg_class");
    format!(
        r#"SELECT n.nspname::text AS schema, c.relname::text AS table
  FROM pg_class c
  JOIN pg_namespace n ON n.oid = c.relnamespace
 WHERE c.relkind IN ('r', 'p') AND NOT c.relispartition
   AND {USER_SCHEMAS} AND {table_ok}
   AND NOT EXISTS (SELECT 1 FROM pg_index i WHERE i.indrelid = c.oid AND i.indisprimary)
 ORDER BY n.nspname, c.relname"#
    )
}

/// The sequences that are used up to [`SEQUENCE_SHARE`] or more, read from `pg_sequences`.
///
/// The range of a sequence runs from its start value to its limit. The limit of an ascending
/// sequence is its maximum, or the largest value of the type of the column that owns it when that
/// is smaller. A descending sequence runs to its minimum, or the smallest value of the type. A
/// sequence whose range is a single value is used when it has given that value. Cycling sequences
/// and sequences that were never used are left out, since `last_value` is NULL for them.
fn sequences_sql() -> String {
    let sequence_ok = not_extension_member("c.oid", "pg_class");
    format!(
        r#"WITH sequences AS (
  SELECT s.schemaname::text AS schema, s.sequencename::text AS name, c.oid AS seq_oid,
         s.start_value, s.min_value, s.max_value, s.increment_by, s.last_value
    FROM pg_sequences s
    JOIN pg_namespace n ON n.nspname = s.schemaname
    JOIN pg_class c ON c.relnamespace = n.oid AND c.relname = s.sequencename AND c.relkind = 'S'
   WHERE NOT s.cycle AND s.last_value IS NOT NULL
     AND {USER_SCHEMAS} AND {sequence_ok}
),
owners AS (
  SELECT d.objid AS seq_oid, tn.nspname::text AS table_schema, t.relname::text AS table_name,
         a.attname::text AS column_name, format_type(a.atttypid, NULL) AS column_type, a.atttypid
    FROM pg_depend d
    JOIN pg_class t ON t.oid = d.refobjid
    JOIN pg_namespace tn ON tn.oid = t.relnamespace
    JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = d.refobjsubid
   WHERE d.classid = 'pg_class'::regclass AND d.objsubid = 0
     AND d.refclassid = 'pg_class'::regclass AND d.refobjsubid > 0 AND d.deptype IN ('a', 'i')
),
ranges AS (
  SELECT q.*, o.table_schema, o.table_name, o.column_name, o.column_type,
         CASE WHEN q.increment_by > 0 THEN
           least(q.max_value, coalesce(
             CASE o.atttypid WHEN 'int2'::regtype THEN 32767
                             WHEN 'int4'::regtype THEN 2147483647
                             WHEN 'int8'::regtype THEN 9223372036854775807 END,
             q.max_value))
         ELSE
           greatest(q.min_value, coalesce(
             CASE o.atttypid WHEN 'int2'::regtype THEN -32768
                             WHEN 'int4'::regtype THEN -2147483648
                             WHEN 'int8'::regtype THEN '-9223372036854775808'::bigint END,
             q.min_value))
         END AS limit_value
    FROM sequences q
    LEFT JOIN owners o ON o.seq_oid = q.seq_oid
)
SELECT used.schema, used.name, used.table_schema, used.table_name, used.column_name, used.column_type,
       used.last_value, used.limit_value, used.share
  FROM (
    SELECT r.*,
           CASE WHEN r.limit_value = r.start_value THEN 1::float8
                WHEN r.increment_by > 0 THEN
                  ((r.last_value::numeric - r.start_value) / (r.limit_value::numeric - r.start_value))::float8
                ELSE
                  ((r.start_value::numeric - r.last_value) / (r.start_value::numeric - r.limit_value))::float8
           END AS share
      FROM ranges r
  ) used
 WHERE used.share >= $1
 ORDER BY used.share DESC, used.schema, used.name"#
    )
}

/// Reads one row of [`foreign_keys_sql`].
fn foreign_key(row: &Row) -> Result<ForeignKeyWithoutIndex, PgError> {
    Ok(ForeignKeyWithoutIndex {
        schema: row.get("schema")?,
        table: row.get("table")?,
        columns: row.get("columns")?,
        referenced_schema: row.get("referenced_schema")?,
        referenced_table: row.get("referenced_table")?,
        estimated_rows: row.get("estimated_rows")?,
    })
}

/// Reads one row of [`duplicates_sql`].
fn duplicate_indexes(row: &Row) -> Result<DuplicateIndexes, PgError> {
    Ok(DuplicateIndexes {
        schema: row.get("schema")?,
        table: row.get("table")?,
        columns: row.get("columns")?,
        indexes: row.get("indexes")?,
    })
}

/// Reads one row of [`without_primary_key_sql`].
fn table_name(row: &Row) -> Result<TableName, PgError> {
    Ok(TableName {
        schema: row.get("schema")?,
        table: row.get("table")?,
    })
}

/// Reads one row of [`sequences_sql`].
fn sequence_use(row: &Row) -> Result<SequenceUse, PgError> {
    let owner = match row.get::<Option<String>>("table_name")? {
        Some(table) => Some(SequenceOwner {
            schema: row.get("table_schema")?,
            table,
            column: row.get("column_name")?,
            column_type: row.get("column_type")?,
        }),
        None => None,
    };
    Ok(SequenceUse {
        schema: row.get("schema")?,
        name: row.get("name")?,
        owner,
        last_value: row.get("last_value")?,
        limit: row.get("limit_value")?,
        share: row.get("share")?,
    })
}
