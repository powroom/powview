//! The parts of one object that `describe_object` shows and that the relation details do not have:
//! the partition and the checks of a table, its triggers, the definition of a view, the settings of a
//! sequence, the table of an index, and the kind of a type.

use postgres_types::{ToSql, Type};

use super::error::AdminError;
use super::introspect::TypeKind;
use crate::postgres::{Connection, Letter, PgError, Query, Row};

/// A trigger of a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriggerRow {
    /// Trigger name.
    pub name: String,
    /// `before`, `after` or `instead of`.
    pub timing: String,
    /// The events that fire it, such as `insert or update of status`.
    pub events: String,
    /// The condition of its `WHEN`, as PostgreSQL writes it.
    pub condition: Option<String>,
    /// The function that runs, with its arguments, such as `audit_row()`.
    pub function: String,
    /// Whether the trigger is enabled.
    pub enabled: bool,
}

/// A check or exclusion constraint of a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConstraintRow {
    /// Constraint name.
    pub name: String,
    /// Whether it is a check constraint (`c`). Otherwise it is an exclusion constraint (`x`).
    pub is_check: bool,
    /// The expression of a check constraint, or the whole definition of an exclusion constraint.
    pub definition: String,
    /// Whether PostgreSQL has checked the existing rows against it.
    pub validated: bool,
}

/// The parts of a table, a partitioned table, a partition or a foreign table that the relation
/// details do not have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableExtras {
    /// The partition key of a partitioned table, such as `RANGE (created_at)`.
    pub partition_key: Option<String>,
    /// The number of partitions of a partitioned table.
    pub partitions: i64,
    /// The schema and the name of the table that a partition belongs to.
    pub parent: Option<(String, String)>,
    /// The bounds of a partition, such as `FOR VALUES IN ('eu')`.
    pub bounds: Option<String>,
    /// The sequences that the columns own, as `serial` columns do: the position of the column and
    /// the sequence, written as PostgreSQL writes it in a default.
    pub owned_sequences: Vec<(i32, String)>,
    /// The check and exclusion constraints, by name.
    pub constraints: Vec<ConstraintRow>,
    /// The triggers that the user made, by name.
    pub triggers: Vec<TriggerRow>,
}

/// The settings of a sequence and the column that owns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SequenceDetails {
    /// Schema of the sequence.
    pub schema: String,
    /// Name of the sequence.
    pub name: String,
    /// The type of the sequence, such as `bigint`.
    pub type_name: String,
    /// The first value.
    pub start: i64,
    /// The step.
    pub increment: i64,
    /// The smallest value.
    pub minimum: i64,
    /// The largest value.
    pub maximum: i64,
    /// The number of values that are cached.
    pub cache: i64,
    /// Whether the sequence wraps around.
    pub cycle: bool,
    /// Whether the current user may read the value.
    pub can_read: bool,
    /// The last value that was given out. `None` when no value was given out, or when the value is
    /// not readable.
    pub last_value: Option<i64>,
    /// The column that the sequence belongs to.
    pub owner: Option<SequenceOwner>,
}

/// The column that a sequence belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SequenceOwner {
    /// Schema of the table.
    pub table_schema: String,
    /// Name of the table.
    pub table: String,
    /// Name of the column.
    pub column: String,
    /// Whether the column is an identity column, rather than one that owns the sequence as a
    /// `serial` column does.
    pub is_identity: bool,
}

/// An index and the table that it indexes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexDetails {
    /// Schema of the index.
    pub schema: String,
    /// Name of the index.
    pub name: String,
    /// Schema of the table.
    pub table_schema: String,
    /// Name of the table.
    pub table: String,
    /// The `CREATE INDEX` statement, from `pg_get_indexdef`.
    pub definition: String,
    /// The comment of the index.
    pub comment: Option<String>,
}

/// The kind and the name of a type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeHeader {
    /// Schema of the type.
    pub schema: String,
    /// Name of the type.
    pub name: String,
    /// Enum, domain, composite or range.
    pub kind: TypeKind,
    /// The comment of the type.
    pub comment: Option<String>,
}

/// The partition, checks, exclusions, triggers and owned sequences of a table.
///
/// # Errors
/// [`AdminError::NotFound`] when the relation does not exist, and [`AdminError::Postgres`] when
/// PostgreSQL refuses a query.
pub async fn table_extras(
    connection: &mut Connection,
    oid: u32,
) -> Result<TableExtras, AdminError> {
    let params: &[(&(dyn ToSql + Sync), Type)] = &[(&oid, Type::OID)];
    let [partition_rows, owned_rows, constraint_rows, trigger_rows] = connection
        .query_all(
            [
                PARTITION_SQL,
                OWNED_SEQUENCES_SQL,
                CONSTRAINTS_SQL,
                TRIGGERS_SQL,
            ]
            .map(|sql| Query { sql, params }),
        )
        .await?;
    let partition = first(partition_rows, "The table")?;
    let parent_schema: Option<String> = partition.get("parent_schema")?;
    let parent_name: Option<String> = partition.get("parent_name")?;
    let parent = parent_schema.zip(parent_name);

    let owned_sequences = owned_rows
        .iter()
        .map(|row| Ok((row.get("position")?, row.get("sequence")?)))
        .collect::<Result<Vec<_>, PgError>>()?;

    let constraints = constraint_rows
        .iter()
        .map(|row| {
            Ok(ConstraintRow {
                name: row.get("name")?,
                is_check: row.get("is_check")?,
                definition: row.get("definition")?,
                validated: row.get("validated")?,
            })
        })
        .collect::<Result<Vec<_>, PgError>>()?;

    let triggers = trigger_rows
        .iter()
        .map(|row| {
            Ok(TriggerRow {
                name: row.get("name")?,
                timing: row.get("timing")?,
                events: row.get("events")?,
                condition: row.get("condition")?,
                function: row.get("function")?,
                enabled: row.get("enabled")?,
            })
        })
        .collect::<Result<Vec<_>, PgError>>()?;

    Ok(TableExtras {
        partition_key: partition.get("partition_key")?,
        partitions: partition.get("partitions")?,
        parent,
        bounds: partition.get("bounds")?,
        owned_sequences,
        constraints,
        triggers,
    })
}

/// The query of a view or materialized view, as PostgreSQL shows it, with line breaks.
///
/// # Errors
/// [`AdminError::NotFound`] when the view does not exist, and [`AdminError::Postgres`] when
/// PostgreSQL refuses the query.
pub async fn view_definition(connection: &mut Connection, oid: u32) -> Result<String, AdminError> {
    let row = first(
        connection.query(VIEW_SQL, &[(&oid, Type::OID)]).await?,
        "The view",
    )?;
    Ok(row.get("definition")?)
}

/// The settings of a sequence and the column that owns it.
///
/// # Errors
/// [`AdminError::NotFound`] when the sequence does not exist, and [`AdminError::Postgres`] when
/// PostgreSQL refuses a query.
pub async fn sequence_details(
    connection: &mut Connection,
    oid: u32,
) -> Result<SequenceDetails, AdminError> {
    let params: &[(&(dyn ToSql + Sync), Type)] = &[(&oid, Type::OID)];
    let [sequence_rows, owner_rows] = connection
        .query_all([SEQUENCE_SQL, SEQUENCE_OWNER_SQL].map(|sql| Query { sql, params }))
        .await?;
    let row = first(sequence_rows, "The sequence")?;
    let owner = match owner_rows.first() {
        Some(owner) => Some(SequenceOwner {
            table_schema: owner.get("table_schema")?,
            table: owner.get("table_name")?,
            column: owner.get("column_name")?,
            is_identity: owner.get("is_identity")?,
        }),
        None => None,
    };
    Ok(SequenceDetails {
        schema: row.get("schema")?,
        name: row.get("name")?,
        type_name: row.get("type_name")?,
        start: row.get("start_value")?,
        increment: row.get("increment_by")?,
        minimum: row.get("min_value")?,
        maximum: row.get("max_value")?,
        cache: row.get("cache_size")?,
        cycle: row.get("is_cycle")?,
        can_read: row.get("can_read")?,
        last_value: row.get("last_value")?,
        owner,
    })
}

/// The index and the table that it indexes.
///
/// # Errors
/// [`AdminError::NotFound`] when the index does not exist, and [`AdminError::Postgres`] when
/// PostgreSQL refuses the query.
pub async fn index_details(
    connection: &mut Connection,
    oid: u32,
) -> Result<IndexDetails, AdminError> {
    let row = first(
        connection.query(INDEX_SQL, &[(&oid, Type::OID)]).await?,
        "The index",
    )?;
    Ok(IndexDetails {
        schema: row.get("schema")?,
        name: row.get("name")?,
        table_schema: row.get("table_schema")?,
        table: row.get("table_name")?,
        definition: row.get("definition")?,
        comment: row.get("comment")?,
    })
}

/// The schema, name, kind and comment of a type.
///
/// # Errors
/// [`AdminError::NotFound`] when the type does not exist, and [`AdminError::Postgres`] when
/// PostgreSQL refuses the query.
pub async fn type_header(connection: &mut Connection, oid: u32) -> Result<TypeHeader, AdminError> {
    let row = first(
        connection.query(TYPE_SQL, &[(&oid, Type::OID)]).await?,
        "The type",
    )?;
    Ok(TypeHeader {
        schema: row.get("schema")?,
        name: row.get("name")?,
        kind: row.get::<Letter<TypeKind>>("kind")?.0,
        comment: row.get("comment")?,
    })
}

/// The first row of a query that must return one. `what` names the object in the message.
fn first(rows: Vec<Row>, what: &str) -> Result<Row, AdminError> {
    rows.into_iter()
        .next()
        .ok_or_else(|| AdminError::NotFound(format!("{what} does not exist any more.")))
}

/// The partition key, the number of partitions, and the table and the bounds of a partition.
const PARTITION_SQL: &str = r#"SELECT pg_get_partkeydef(c.oid) AS partition_key,
       pg_get_expr(c.relpartbound, c.oid) AS bounds,
       (SELECT count(*) FROM pg_inherits i WHERE i.inhparent = c.oid) AS partitions,
       pn.nspname AS parent_schema, pc.relname AS parent_name
  FROM pg_class c
  LEFT JOIN pg_inherits pi ON pi.inhrelid = c.oid AND c.relispartition
  LEFT JOIN pg_class pc ON pc.oid = pi.inhparent
  LEFT JOIN pg_namespace pn ON pn.oid = pc.relnamespace
 WHERE c.oid = $1"#;

/// The sequences that the columns of a table own, as `serial` columns do.
const OWNED_SEQUENCES_SQL: &str = r#"SELECT d.refobjsubid::int AS position, d.objid::regclass::text AS sequence
  FROM pg_depend d
  JOIN pg_class s ON s.oid = d.objid AND s.relkind = 'S'
 WHERE d.classid = 'pg_class'::regclass AND d.refclassid = 'pg_class'::regclass
   AND d.refobjid = $1 AND d.refobjsubid > 0 AND d.deptype = 'a'
 ORDER BY d.refobjsubid"#;

/// The check and exclusion constraints of a table, by name.
const CONSTRAINTS_SQL: &str = r#"SELECT con.conname AS name, con.contype = 'c' AS is_check,
       CASE WHEN con.contype = 'c' THEN pg_get_expr(con.conbin, con.conrelid, true)
            ELSE pg_get_constraintdef(con.oid, true) END AS definition,
       con.convalidated AS validated
  FROM pg_constraint con
 WHERE con.conrelid = $1 AND con.contype IN ('c', 'x')
 ORDER BY con.conname"#;

/// The triggers of a table that the user made. The events are read from the bits of `tgtype`, and
/// the condition and the function from the trigger definition.
const TRIGGERS_SQL: &str = r#"SELECT t.tgname AS name,
       CASE WHEN t.tgtype::int & 2 <> 0 THEN 'before'
            WHEN t.tgtype::int & 64 <> 0 THEN 'instead of'
            ELSE 'after' END AS timing,
       concat_ws(' or ',
                 CASE WHEN t.tgtype::int & 4 <> 0 THEN 'insert' END,
                 CASE WHEN t.tgtype::int & 8 <> 0 THEN 'delete' END,
                 CASE WHEN t.tgtype::int & 16 <> 0 THEN 'update' || coalesce(' of ' || (
                   SELECT string_agg(quote_ident(a.attname), ', ' ORDER BY k.ord)
                     FROM unnest(t.tgattr::int2[]) WITH ORDINALITY AS k(attnum, ord)
                     JOIN pg_attribute a ON a.attrelid = t.tgrelid AND a.attnum = k.attnum), '') END,
                 CASE WHEN t.tgtype::int & 32 <> 0 THEN 'truncate' END) AS events,
       substring(pg_get_triggerdef(t.oid, true) from ' WHEN \((.*)\) EXECUTE (?:FUNCTION|PROCEDURE) ') AS condition,
       substring(pg_get_triggerdef(t.oid, true) from ' EXECUTE (?:FUNCTION|PROCEDURE) (.*)$') AS function,
       t.tgenabled <> 'D' AS enabled
  FROM pg_trigger t
 WHERE t.tgrelid = $1 AND NOT t.tgisinternal
 ORDER BY t.tgname"#;

/// The definition of a view or materialized view.
const VIEW_SQL: &str = "SELECT pg_get_viewdef($1::oid, true) AS definition";

/// The settings of a sequence. `last_value` is NULL when no value was given out, or when the
/// current user may not read it.
const SEQUENCE_SQL: &str = r#"SELECT n.nspname AS schema, c.relname AS name,
       format_type(s.seqtypid, NULL) AS type_name,
       s.seqstart AS start_value, s.seqincrement AS increment_by,
       s.seqmin AS min_value, s.seqmax AS max_value,
       s.seqcache AS cache_size, s.seqcycle AS is_cycle,
       has_sequence_privilege(c.oid, 'SELECT') AS can_read,
       ps.last_value AS last_value
  FROM pg_class c
  JOIN pg_namespace n ON n.oid = c.relnamespace
  JOIN pg_sequence s ON s.seqrelid = c.oid
  LEFT JOIN pg_sequences ps ON ps.schemaname = n.nspname AND ps.sequencename = c.relname
 WHERE c.oid = $1"#;

/// The column that a sequence belongs to: the one that it is an identity of, or the one that owns it.
const SEQUENCE_OWNER_SQL: &str = r#"SELECT tn.nspname AS table_schema, tc.relname AS table_name,
       a.attname AS column_name, d.deptype = 'i' AS is_identity
  FROM pg_depend d
  JOIN pg_class tc ON tc.oid = d.refobjid
  JOIN pg_namespace tn ON tn.oid = tc.relnamespace
  JOIN pg_attribute a ON a.attrelid = d.refobjid AND a.attnum = d.refobjsubid
 WHERE d.classid = 'pg_class'::regclass AND d.refclassid = 'pg_class'::regclass
   AND d.objid = $1 AND d.refobjsubid > 0 AND d.deptype IN ('a', 'i')"#;

/// The index, the table that it indexes and its definition.
const INDEX_SQL: &str = r#"SELECT n.nspname AS schema, c.relname AS name,
       tn.nspname AS table_schema, tc.relname AS table_name,
       pg_get_indexdef(c.oid) AS definition, obj_description(c.oid, 'pg_class') AS comment
  FROM pg_index ix
  JOIN pg_class c ON c.oid = ix.indexrelid
  JOIN pg_namespace n ON n.oid = c.relnamespace
  JOIN pg_class tc ON tc.oid = ix.indrelid
  JOIN pg_namespace tn ON tn.oid = tc.relnamespace
 WHERE ix.indexrelid = $1"#;

/// The schema, name, kind and comment of a type.
const TYPE_SQL: &str = r#"SELECT n.nspname AS schema, t.typname AS name, t.typtype AS kind,
       obj_description(t.oid, 'pg_type') AS comment
  FROM pg_type t
  JOIN pg_namespace n ON n.oid = t.typnamespace
 WHERE t.oid = $1"#;
