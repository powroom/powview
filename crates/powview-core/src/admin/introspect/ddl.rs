//! Generated DDL: the statements that create a relation, its sequences, indexes, triggers and comments,
//! and the definitions of functions and types. The text is shown to the user, who can run it as it is.

use postgres_types::Type;

use super::relation::relation_details;
use super::{
    ColumnInfo, ConstraintInfo, ConstraintKind, Generated, Identity, RelationDetails, RelationKind,
    TypeKind,
};
use crate::admin::error::AdminError;
use crate::postgres::{Connection, Letter, PgError, Row};
use crate::query::literal::{qualified_name, quote_ident, quote_literal};

/// What a `CREATE` statement of a relation needs besides its columns and constraints: the partition
/// key, the parents and the bound of a partition, the server and the options of a foreign table,
/// whether a table is unlogged, whether a materialized view is populated, and the options of a view.
const RELATION_DDL_SQL: &str = r#"SELECT pg_get_partkeydef(c.oid) AS partition_key,
       pg_get_expr(c.relpartbound, c.oid) AS partition_bound,
       c.relpersistence = 'u' AS is_unlogged, c.relispopulated AS is_populated,
       ARRAY(SELECT pn.nspname::text FROM pg_inherits i
               JOIN pg_class p ON p.oid = i.inhparent JOIN pg_namespace pn ON pn.oid = p.relnamespace
              WHERE i.inhrelid = c.oid ORDER BY i.inhseqno) AS parent_schemas,
       ARRAY(SELECT p.relname::text FROM pg_inherits i JOIN pg_class p ON p.oid = i.inhparent
              WHERE i.inhrelid = c.oid ORDER BY i.inhseqno) AS parent_names,
       s.srvname AS server,
       (SELECT string_agg(quote_ident(o.option_name) || ' ' || quote_literal(o.option_value), ', ' ORDER BY o.option_name)
          FROM pg_options_to_table(ft.ftoptions) o) AS options,
       CASE WHEN c.relkind = 'v' THEN
         (SELECT string_agg(quote_ident(o.option_name) || ' = ' || quote_literal(o.option_value), ', ' ORDER BY o.option_name)
            FROM pg_options_to_table(c.reloptions) o)
       END AS view_options
  FROM pg_class c
  LEFT JOIN pg_foreign_table ft ON ft.ftrelid = c.oid
  LEFT JOIN pg_foreign_server s ON s.oid = ft.ftserver
 WHERE c.oid = $1"#;

/// What the statements of the columns of a table need beyond [`ColumnInfo`], one row per column in
/// `attnum` order. The parent of an inherited column is the first parent, by `inhseqno`, that has a
/// column of its name. The sequence of an identity column has the dependency `i` on the column, and
/// the sequence that a column owns, as a `serial` column does, has the dependency `a`.
const COLUMN_DDL_SQL: &str = r#"SELECT a.attnum::int AS position, a.attislocal AS is_local,
       (SELECT string_agg(quote_ident(o.option_name) || ' ' || quote_literal(o.option_value), ', ' ORDER BY o.option_name)
          FROM pg_options_to_table(a.attfdwoptions) o) AS options,
       CASE WHEN a.attcollation <> t.typcollation AND a.attcollation <> 0 THEN cn.nspname::text END AS collation_schema,
       CASE WHEN a.attcollation <> t.typcollation AND a.attcollation <> 0 THEN co.collname::text END AS collation_name,
       nn.conname::text AS not_null_name, nn.connoinherit AS not_null_no_inherit,
       parent.not_null IS NOT NULL AS has_parent, parent.not_null AS parent_not_null,
       parent.default_value AS parent_default,
       identity_seq.type_oid AS identity_type, identity_seq.type_name AS identity_type_name,
       identity_seq.start_value AS identity_start, identity_seq.increment_by AS identity_increment,
       identity_seq.min_value AS identity_min, identity_seq.max_value AS identity_max,
       identity_seq.cache_size AS identity_cache, identity_seq.is_cycle AS identity_cycle,
       owned_seq.schema AS owned_schema, owned_seq.name AS owned_name,
       owned_seq.type_oid AS owned_type, owned_seq.type_name AS owned_type_name,
       owned_seq.start_value AS owned_start, owned_seq.increment_by AS owned_increment,
       owned_seq.min_value AS owned_min, owned_seq.max_value AS owned_max,
       owned_seq.cache_size AS owned_cache, owned_seq.is_cycle AS owned_cycle
  FROM pg_attribute a
  JOIN pg_type t ON t.oid = a.atttypid
  LEFT JOIN pg_collation co ON co.oid = a.attcollation
  LEFT JOIN pg_namespace cn ON cn.oid = co.collnamespace
  LEFT JOIN pg_constraint nn ON nn.conrelid = a.attrelid AND nn.contype = 'n' AND nn.conkey = ARRAY[a.attnum]
  LEFT JOIN LATERAL (
    SELECT pa.attnotnull AS not_null, pg_get_expr(pad.adbin, pad.adrelid) AS default_value
      FROM pg_inherits i
      JOIN pg_attribute pa ON pa.attrelid = i.inhparent AND pa.attname = a.attname
                          AND pa.attnum > 0 AND NOT pa.attisdropped
      LEFT JOIN pg_attrdef pad ON pad.adrelid = pa.attrelid AND pad.adnum = pa.attnum
     WHERE i.inhrelid = a.attrelid
     ORDER BY i.inhseqno
     LIMIT 1
  ) parent ON true
  LEFT JOIN LATERAL (
    SELECT s.seqtypid AS type_oid, format_type(s.seqtypid, NULL) AS type_name,
           s.seqstart AS start_value, s.seqincrement AS increment_by, s.seqmin AS min_value,
           s.seqmax AS max_value, s.seqcache AS cache_size, s.seqcycle AS is_cycle
      FROM pg_depend d JOIN pg_sequence s ON s.seqrelid = d.objid
     WHERE d.classid = 'pg_class'::regclass AND d.refclassid = 'pg_class'::regclass
       AND d.refobjid = a.attrelid AND d.refobjsubid = a.attnum AND d.deptype = 'i'
  ) identity_seq ON true
  LEFT JOIN LATERAL (
    SELECT sn.nspname::text AS schema, sc.relname::text AS name,
           s.seqtypid AS type_oid, format_type(s.seqtypid, NULL) AS type_name,
           s.seqstart AS start_value, s.seqincrement AS increment_by, s.seqmin AS min_value,
           s.seqmax AS max_value, s.seqcache AS cache_size, s.seqcycle AS is_cycle
      FROM pg_depend d
      JOIN pg_class sc ON sc.oid = d.objid AND sc.relkind = 'S'
      JOIN pg_namespace sn ON sn.oid = sc.relnamespace
      JOIN pg_sequence s ON s.seqrelid = sc.oid
     WHERE d.classid = 'pg_class'::regclass AND d.refclassid = 'pg_class'::regclass
       AND d.refobjid = a.attrelid AND d.refobjsubid = a.attnum AND d.deptype = 'a'
  ) owned_seq ON true
 WHERE a.attrelid = $1 AND a.attnum > 0 AND NOT a.attisdropped
 ORDER BY a.attnum"#;

/// The query of a view or materialized view.
const VIEW_DEFINITION_SQL: &str = "SELECT pg_get_viewdef($1::oid, true) AS def";

/// The definition of a function. The definition is missing for an aggregate.
const FUNCTION_SQL: &str = r#"SELECT CASE WHEN p.prokind <> 'a' THEN pg_get_functiondef(p.oid) END AS definition,
       p.proname AS name, pg_get_function_identity_arguments(p.oid) AS args, n.nspname AS schema
  FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
 WHERE p.oid = $1"#;

/// The parts of a type that its statement needs. Every array is never NULL.
const TYPE_SQL: &str = r#"SELECT n.nspname AS schema, t.typname AS name, t.typtype AS kind,
       ARRAY(SELECT e.enumlabel::text FROM pg_enum e WHERE e.enumtypid = t.oid ORDER BY e.enumsortorder) AS labels,
       format_type(nullif(t.typbasetype, 0), t.typtypmod) AS base, t.typnotnull AS not_null, t.typdefault AS default_value,
       CASE WHEN t.typtype = 'd' AND t.typcollation <> bt.typcollation THEN cn.nspname::text END AS collation_schema,
       CASE WHEN t.typtype = 'd' AND t.typcollation <> bt.typcollation THEN co.collname::text END AS collation_name,
       ARRAY(SELECT c.conname::text FROM pg_constraint c
              WHERE c.contypid = t.oid AND c.contype = 'c' ORDER BY c.conname) AS check_names,
       ARRAY(SELECT pg_get_constraintdef(c.oid, true) FROM pg_constraint c
              WHERE c.contypid = t.oid AND c.contype = 'c' ORDER BY c.conname) AS checks,
       ARRAY(SELECT c.convalidated FROM pg_constraint c
              WHERE c.contypid = t.oid AND c.contype = 'c' ORDER BY c.conname) AS checks_valid,
       ARRAY(SELECT quote_ident(a.attname) || ' ' || format_type(a.atttypid, a.atttypmod)
                      || coalesce(' COLLATE ' || quote_ident(an.nspname) || '.' || quote_ident(ac.collname), '')
               FROM pg_attribute a
               JOIN pg_type at ON at.oid = a.atttypid
               LEFT JOIN pg_collation ac ON ac.oid = a.attcollation AND a.attcollation <> at.typcollation
               LEFT JOIN pg_namespace an ON an.oid = ac.collnamespace
              WHERE a.attrelid = t.typrelid AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum) AS attributes,
       (SELECT format_type(r.rngsubtype, NULL) FROM pg_range r WHERE r.rngtypid = t.oid) AS subtype
  FROM pg_type t
  JOIN pg_namespace n ON n.oid = t.typnamespace
  LEFT JOIN pg_type bt ON bt.oid = t.typbasetype
  LEFT JOIN pg_collation co ON co.oid = t.typcollation
  LEFT JOIN pg_namespace cn ON cn.oid = co.collnamespace
 WHERE t.oid = $1 AND t.typtype IN ('e', 'd', 'c', 'r')"#;

/// Builds the DDL of a relation: the sequences that its columns own, the `CREATE` statement with its
/// columns and constraints, the `ALTER SEQUENCE` statements that give the sequences their owner, the
/// `ALTER` statements of inherited columns, then the indexes that no constraint owns, the triggers and
/// the comments. The parts are separated by an empty line, and the text ends with a line break. A part
/// that is empty is left out.
///
/// A partition is written as `PARTITION OF` its parent, so what it has from the parent is not
/// repeated. A table that inherits from parents is written with its own columns and constraints and
/// with `INHERITS`, and its parents provide the rest. A default or NOT NULL that an inherited column
/// has changed is set again after the `CREATE`.
///
/// The text leaves out privileges, row security and policies, storage parameters and access methods of
/// tables and materialized views, tablespaces, the names of identity sequences, and the comments of indexes,
/// triggers and constraints. A constraint that is `NOT VALID` keeps these words. PostgreSQL accepts
/// them and ignores them for a new table, because a new table has no rows.
///
/// # Errors
/// [`AdminError::NotFound`] when the relation does not exist, and [`AdminError::Postgres`] when PostgreSQL
/// refuses a query. [`AdminError::Refused`] when a sequence cannot be written as the text needs it.
pub async fn relation_ddl(
    connection: &mut Connection,
    schema: &str,
    name: &str,
) -> Result<String, AdminError> {
    let details = relation_details(connection, schema, name).await?;
    let qualified = qualified_name(schema, name);
    let mut parts: Vec<String> = Vec::new();
    match details.kind {
        RelationKind::View | RelationKind::MaterializedView => {
            parts.push(create_view_sql(connection, &details, &qualified).await?);
        }
        RelationKind::Table | RelationKind::PartitionedTable | RelationKind::ForeignTable => {
            let table = create_table_sql(connection, &details, &qualified).await?;
            parts.push(table.sequences.join("\n"));
            parts.push(table.create);
            parts.push(table.owners.join("\n"));
            parts.push(table.alters.join("\n"));
        }
    }
    let indexes: Vec<String> = details
        .indexes
        .iter()
        .filter(|index| !index.is_constraint && !index.is_inherited)
        .map(|index| format!("{};", index.definition))
        .collect();
    let triggers: Vec<String> = details
        .triggers
        .iter()
        .filter(|trigger| !trigger.is_inherited)
        .map(|trigger| format!("{};", trigger.definition))
        .collect();
    parts.push(indexes.join("\n"));
    parts.push(triggers.join("\n"));
    parts.push(comment_statements(&details, &qualified).join("\n"));
    let parts: Vec<String> = parts.into_iter().filter(|part| !part.is_empty()).collect();
    Ok(parts.join("\n\n") + "\n")
}

/// The catalog facts of a relation that its `CREATE` statement needs, from [`RELATION_DDL_SQL`].
struct RelationDdl {
    /// The partition key clause, such as `RANGE (at)`, of a partitioned table.
    partition_key: Option<String>,
    /// The bound of a partition, such as `FOR VALUES FROM (…) TO (…)`.
    partition_bound: Option<String>,
    /// Whether the table is unlogged.
    is_unlogged: bool,
    /// Whether a materialized view has been populated.
    is_populated: bool,
    /// The parents of an inherited table or a partition, qualified, in `inhseqno` order.
    parents: Vec<String>,
    /// The server of a foreign table.
    server: Option<String>,
    /// The options of a foreign table.
    options: Option<String>,
    /// The options of a view, such as `security_invoker = 'true'`.
    view_options: Option<String>,
}

/// The catalog facts of one column that the statements need, from [`COLUMN_DDL_SQL`].
struct ColumnDdl {
    /// Position (`attnum`) of the column, which matches [`ColumnInfo::position`].
    position: i32,
    /// Whether the table defines the column itself, and does not inherit it.
    is_local: bool,
    /// The options of a column of a foreign table.
    options: Option<String>,
    /// The schema and the name of a collation that differs from the default one of the type.
    collation: Option<(String, String)>,
    /// The NOT NULL constraint of the column, when PostgreSQL stores one (version 18 and later).
    not_null: Option<NotNullConstraint>,
    /// The default and the NOT NULL of the parent column, when the column has a parent.
    parent: Option<ParentColumn>,
    /// The settings of the sequence of an identity column.
    identity: Option<SequenceSettings>,
    /// The sequence that the column owns, as a `serial` column does.
    owned: Option<OwnedSequence>,
}

/// A NOT NULL constraint of a column.
struct NotNullConstraint {
    /// Constraint name.
    name: String,
    /// Whether the constraint is `NO INHERIT`.
    no_inherit: bool,
}

/// The default and the NOT NULL of the parent column that an inherited column comes from.
struct ParentColumn {
    /// Whether the parent column is NOT NULL.
    not_null: bool,
    /// The default expression of the parent column.
    default_value: Option<String>,
}

/// The settings of a sequence, as `pg_sequence` stores them.
struct SequenceSettings {
    /// The type of the sequence, as an OID.
    type_oid: u32,
    /// The type of the sequence, as written in a statement, such as `integer`.
    type_name: String,
    /// The first value.
    start: i64,
    /// The step.
    increment: i64,
    /// The smallest value.
    min_value: i64,
    /// The largest value.
    max_value: i64,
    /// The number of values that are cached.
    cache: i64,
    /// Whether the sequence wraps around.
    cycle: bool,
}

/// A sequence that a column owns, and its settings.
struct OwnedSequence {
    /// Schema of the sequence.
    schema: String,
    /// Name of the sequence.
    name: String,
    /// The settings of the sequence.
    settings: SequenceSettings,
}

/// The statements of a table, partitioned table, partition or foreign table, in the order they run.
struct TableSql {
    /// The `CREATE SEQUENCE` statements of the sequences that the columns own.
    sequences: Vec<String>,
    /// The `CREATE` statement of the table.
    create: String,
    /// The `ALTER SEQUENCE … OWNED BY` statements of the sequences that the columns own.
    owners: Vec<String>,
    /// The `ALTER` statements that give inherited columns their own default and NOT NULL.
    alters: Vec<String>,
}

/// The `CREATE` statement of a view or materialized view.
async fn create_view_sql(
    connection: &mut Connection,
    details: &RelationDetails,
    qualified: &str,
) -> Result<String, AdminError> {
    let relation = relation_ddl_row(connection, details.oid).await?;
    let row = connection
        .query_one(VIEW_DEFINITION_SQL, &[(&details.oid, Type::OID)])
        .await?;
    let definition: String = row.get("def")?;
    let query = definition.trim();
    let query = query.strip_suffix(';').unwrap_or(query);
    Ok(if details.kind == RelationKind::View {
        let options = relation
            .view_options
            .map(|options| format!(" WITH ({options})"))
            .unwrap_or_default();
        format!("CREATE OR REPLACE VIEW {qualified}{options} AS\n{query};")
    } else {
        let data = if relation.is_populated {
            "WITH DATA"
        } else {
            "WITH NO DATA"
        };
        format!("CREATE MATERIALIZED VIEW {qualified} AS\n{query}\n{data};")
    })
}

/// Reads [`RELATION_DDL_SQL`] for one relation.
async fn relation_ddl_row(
    connection: &mut Connection,
    oid: u32,
) -> Result<RelationDdl, AdminError> {
    let row = connection
        .query_one(RELATION_DDL_SQL, &[(&oid, Type::OID)])
        .await?;
    let parent_schemas: Vec<String> = row.get("parent_schemas")?;
    let parent_names: Vec<String> = row.get("parent_names")?;
    Ok(RelationDdl {
        partition_key: row.get("partition_key")?,
        partition_bound: row.get("partition_bound")?,
        is_unlogged: row.get("is_unlogged")?,
        is_populated: row.get("is_populated")?,
        parents: parent_schemas
            .iter()
            .zip(&parent_names)
            .map(|(schema, name)| qualified_name(schema, name))
            .collect(),
        server: row.get("server")?,
        options: row.get("options")?,
        view_options: row.get("view_options")?,
    })
}

/// Reads [`COLUMN_DDL_SQL`] for the columns of a table, in `attnum` order.
async fn column_ddls(connection: &mut Connection, oid: u32) -> Result<Vec<ColumnDdl>, AdminError> {
    let rows = connection
        .query(COLUMN_DDL_SQL, &[(&oid, Type::OID)])
        .await?;
    Ok(rows
        .iter()
        .map(column_ddl)
        .collect::<Result<Vec<_>, PgError>>()?)
}

/// Reads one row of [`COLUMN_DDL_SQL`].
fn column_ddl(row: &Row) -> Result<ColumnDdl, PgError> {
    let collation_schema: Option<String> = row.get("collation_schema")?;
    let collation_name: Option<String> = row.get("collation_name")?;
    let not_null_name: Option<String> = row.get("not_null_name")?;
    let not_null_no_inherit: Option<bool> = row.get("not_null_no_inherit")?;
    let has_parent: bool = row.get("has_parent")?;
    Ok(ColumnDdl {
        position: row.get("position")?,
        is_local: row.get("is_local")?,
        options: row.get("options")?,
        collation: collation_schema.zip(collation_name),
        not_null: not_null_name
            .zip(not_null_no_inherit)
            .map(|(name, no_inherit)| NotNullConstraint { name, no_inherit }),
        parent: if has_parent {
            Some(ParentColumn {
                not_null: row.get("parent_not_null")?,
                default_value: row.get("parent_default")?,
            })
        } else {
            None
        },
        identity: sequence_settings(row, "identity")?,
        owned: match sequence_settings(row, "owned")? {
            Some(settings) => Some(OwnedSequence {
                schema: row.get("owned_schema")?,
                name: row.get("owned_name")?,
                settings,
            }),
            None => None,
        },
    })
}

/// The settings of the sequence whose columns of [`COLUMN_DDL_SQL`] start with `prefix`, or none when
/// the column has no such sequence.
fn sequence_settings(row: &Row, prefix: &str) -> Result<Option<SequenceSettings>, PgError> {
    let type_oid: Option<u32> = row.get(&format!("{prefix}_type"))?;
    let Some(type_oid) = type_oid else {
        return Ok(None);
    };
    Ok(Some(SequenceSettings {
        type_oid,
        type_name: row.get(&format!("{prefix}_type_name"))?,
        start: row.get(&format!("{prefix}_start"))?,
        increment: row.get(&format!("{prefix}_increment"))?,
        min_value: row.get(&format!("{prefix}_min"))?,
        max_value: row.get(&format!("{prefix}_max"))?,
        cache: row.get(&format!("{prefix}_cache"))?,
        cycle: row.get(&format!("{prefix}_cycle"))?,
    }))
}

/// The `CREATE` statement of a table, partitioned table, partition or foreign table, with the
/// statements that go before and after it.
async fn create_table_sql(
    connection: &mut Connection,
    details: &RelationDetails,
    qualified: &str,
) -> Result<TableSql, AdminError> {
    let relation = relation_ddl_row(connection, details.oid).await?;
    let ddls = column_ddls(connection, details.oid).await?;
    let mut columns: Vec<(&ColumnInfo, &ColumnDdl)> = Vec::with_capacity(details.columns.len());
    for column in &details.columns {
        let ddl = ddls
            .iter()
            .find(|ddl| ddl.position == column.position)
            .ok_or_else(|| {
                AdminError::Refused(format!(
                    "The columns of {qualified} changed while its definition was read. Read it again."
                ))
            })?;
        columns.push((column, ddl));
    }

    let keyword = if details.kind == RelationKind::ForeignTable {
        "CREATE FOREIGN TABLE"
    } else if relation.is_unlogged {
        "CREATE UNLOGGED TABLE"
    } else {
        "CREATE TABLE"
    };
    let mut sequences = Vec::new();
    let mut owners = Vec::new();
    for (column, ddl) in &columns {
        let Some(owned) = &ddl.owned else {
            continue;
        };
        let sequence = qualified_name(&owned.schema, &owned.name);
        let mut create = format!("CREATE SEQUENCE {sequence} AS {}", owned.settings.type_name);
        for option in sequence_options(&owned.settings)? {
            create.push(' ');
            create.push_str(&option);
        }
        create.push(';');
        sequences.push(create);
        owners.push(format!(
            "ALTER SEQUENCE {sequence} OWNED BY {qualified}.{};",
            quote_ident(&column.name)
        ));
    }
    let mut statement = format!("{keyword} {qualified}");
    if let Some(bound) = &relation.partition_bound {
        let parent = relation.parents.first().ok_or_else(|| {
            AdminError::Refused(format!("{qualified} is a partition without a parent"))
        })?;
        statement.push_str(&format!(" PARTITION OF {parent}"));
        let own = details
            .constraints
            .iter()
            .filter(|constraint| !constraint.is_inherited);
        let lines: Vec<String> = own.filter_map(constraint_line).collect();
        if !lines.is_empty() {
            statement.push_str(&format!(" (\n{}\n)", lines.join(",\n")));
        }
        statement.push_str(&format!(" {bound}"));
    } else {
        let mut lines = Vec::new();
        for (column, ddl) in &columns {
            if !ddl.is_local {
                continue;
            }
            lines.push(described_column_sql(&details.name, column, ddl)?);
        }
        lines.extend(
            details
                .constraints
                .iter()
                .filter(|constraint| !constraint.is_inherited)
                .filter_map(constraint_line),
        );
        statement.push_str(&format!(" (\n{}\n)", lines.join(",\n")));
        if !relation.parents.is_empty() {
            statement.push_str(&format!("\nINHERITS ({})", relation.parents.join(", ")));
        }
    }
    if let Some(partition_key) = &relation.partition_key {
        statement.push_str(&format!("\nPARTITION BY {partition_key}"));
    }
    if let Some(server) = &relation.server {
        statement.push_str(&format!("\nSERVER {}", quote_ident(server)));
    }
    if let Some(options) = &relation.options {
        statement.push_str(&format!("\nOPTIONS ({options})"));
    }
    statement.push(';');

    // A partition takes every column from its parent. Another table takes only the columns that it
    // does not define itself.
    let target = if details.kind == RelationKind::ForeignTable {
        format!("ALTER FOREIGN TABLE ONLY {qualified}")
    } else {
        format!("ALTER TABLE ONLY {qualified}")
    };
    let mut alters = Vec::new();
    let partition = relation.partition_bound.is_some();
    for (column, ddl) in &columns {
        if ddl.is_local && !partition {
            continue;
        }
        let parent = ddl.parent.as_ref().ok_or_else(|| {
            AdminError::Refused(format!(
                "Column {} of {qualified} is inherited, but no parent has it",
                column.name
            ))
        })?;
        alters.extend(inherited_column_alters(&target, column, parent));
    }

    Ok(TableSql {
        sequences,
        create: statement,
        owners,
        alters,
    })
}

/// The `ALTER` statements that give an inherited column its own default and NOT NULL, when they differ
/// from the ones of the parent column. The default of a generated column is its expression, which
/// PostgreSQL can change from version 17 on. `target` is the start of the statement.
fn inherited_column_alters(
    target: &str,
    column: &ColumnInfo,
    parent: &ParentColumn,
) -> Vec<String> {
    let column_name = quote_ident(&column.name);
    let mut alters = Vec::new();
    let default = column
        .default_value
        .as_deref()
        .filter(|value| !value.is_empty());
    let parent_default = parent
        .default_value
        .as_deref()
        .filter(|value| !value.is_empty());
    if default != parent_default {
        match default {
            Some(expression) if column.generated != Generated::NotGenerated => alters.push(
                format!("{target} ALTER COLUMN {column_name} SET EXPRESSION AS ({expression});"),
            ),
            Some(default) => alters.push(format!(
                "{target} ALTER COLUMN {column_name} SET DEFAULT {default};"
            )),
            None => alters.push(format!("{target} ALTER COLUMN {column_name} DROP DEFAULT;")),
        }
    }
    let not_null = !column.nullable;
    if not_null != parent.not_null {
        let action = if not_null { "SET" } else { "DROP" };
        alters.push(format!(
            "{target} ALTER COLUMN {column_name} {action} NOT NULL;"
        ));
    }
    alters
}

/// The line of a constraint in a `CREATE TABLE`. A constraint trigger has none: it is made by its
/// `CREATE CONSTRAINT TRIGGER` statement.
fn constraint_line(constraint: &ConstraintInfo) -> Option<String> {
    (constraint.kind != ConstraintKind::Trigger).then(|| {
        format!(
            "  CONSTRAINT {} {}",
            quote_ident(&constraint.name),
            constraint.definition
        )
    })
}

/// The `COMMENT ON` statements of a relation and its columns.
fn comment_statements(details: &RelationDetails, qualified: &str) -> Vec<String> {
    let what = match details.kind {
        RelationKind::View => "VIEW",
        RelationKind::MaterializedView => "MATERIALIZED VIEW",
        RelationKind::ForeignTable => "FOREIGN TABLE",
        RelationKind::Table | RelationKind::PartitionedTable => "TABLE",
    };
    let relation = details.comment.iter().map(|comment| {
        format!(
            "COMMENT ON {what} {qualified} IS {};",
            quote_literal(comment)
        )
    });
    let columns = details.columns.iter().filter_map(|column| {
        let comment = column.comment.as_deref()?;
        Some(format!(
            "COMMENT ON COLUMN {qualified}.{} IS {};",
            quote_ident(&column.name),
            quote_literal(comment)
        ))
    });
    relation.chain(columns).collect()
}

/// One column line of a `CREATE TABLE`, rebuilt from the catalog. `table` is the name of the table,
/// which the default name of a NOT NULL constraint is made from.
fn described_column_sql(
    table: &str,
    column: &ColumnInfo,
    ddl: &ColumnDdl,
) -> Result<String, AdminError> {
    let mut line = format!("  {} {}", quote_ident(&column.name), column.type_name);
    if let Some(options) = &ddl.options {
        line.push_str(&format!(" OPTIONS ({options})"));
    }
    if let Some((schema, name)) = &ddl.collation {
        line.push_str(&format!(" COLLATE {}", qualified_name(schema, name)));
    }
    match column.identity {
        Identity::Always | Identity::ByDefault => {
            let mode = if column.identity == Identity::Always {
                "ALWAYS"
            } else {
                "BY DEFAULT"
            };
            line.push_str(&format!(" GENERATED {mode} AS IDENTITY"));
            let settings = ddl.identity.as_ref().ok_or_else(|| {
                AdminError::Refused(format!("Identity column {} has no sequence", column.name))
            })?;
            if settings.type_oid != column.type_oid {
                return Err(AdminError::Refused(format!(
                    "The identity sequence of column {} has another type than the column. \
                     A statement cannot write that type.",
                    column.name
                )));
            }
            let options = sequence_options(settings)?;
            if !options.is_empty() {
                line.push_str(&format!(" ({})", options.join(" ")));
            }
        }
        Identity::NotIdentity => {
            let default = column
                .default_value
                .as_deref()
                .filter(|value| !value.is_empty());
            match (column.generated, default) {
                (Generated::Stored | Generated::Virtual, Some(default)) => {
                    line.push_str(&format!(" GENERATED ALWAYS AS ({default})"));
                    if column.generated == Generated::Stored {
                        line.push_str(" STORED");
                    }
                }
                (_, Some(default)) => line.push_str(&format!(" DEFAULT {default}")),
                (_, None) => {}
            }
        }
    }
    if !column.nullable {
        // The default name of a NOT NULL constraint is left out, so that PostgreSQL makes it again.
        let default_name = format!("{table}_{}_not_null", column.name);
        match &ddl.not_null {
            Some(not_null) if not_null.name != default_name => line.push_str(&format!(
                " CONSTRAINT {} NOT NULL",
                quote_ident(&not_null.name)
            )),
            _ => line.push_str(" NOT NULL"),
        }
        if ddl
            .not_null
            .as_ref()
            .is_some_and(|not_null| not_null.no_inherit)
        {
            line.push_str(" NO INHERIT");
        }
    }
    Ok(line)
}

/// The options of a sequence that differ from the ones PostgreSQL chooses for its type and direction,
/// in the order of `CREATE SEQUENCE`. An ascending sequence starts at 1 and has the largest value of
/// its type as its maximum. A descending sequence has -1 as its maximum and the smallest value of its
/// type as its minimum, and starts at its maximum. Every sequence has the increment 1, the cache 1 and
/// no cycle, unless it says otherwise.
fn sequence_options(settings: &SequenceSettings) -> Result<Vec<String>, AdminError> {
    let (type_min, type_max) = integer_range(settings.type_oid)?;
    let ascending = settings.increment > 0;
    let (default_min, default_max) = if ascending {
        (1, type_max)
    } else {
        (type_min, -1)
    };
    let default_start = if ascending { default_min } else { default_max };
    let mut options = Vec::new();
    if settings.start != default_start {
        options.push(format!("START WITH {}", settings.start));
    }
    if settings.increment != 1 {
        options.push(format!("INCREMENT BY {}", settings.increment));
    }
    if settings.min_value != default_min {
        options.push(format!("MINVALUE {}", settings.min_value));
    }
    if settings.max_value != default_max {
        options.push(format!("MAXVALUE {}", settings.max_value));
    }
    if settings.cache != 1 {
        options.push(format!("CACHE {}", settings.cache));
    }
    if settings.cycle {
        options.push("CYCLE".to_owned());
    }
    Ok(options)
}

/// The smallest and the largest value of an integer type, as the manual of PostgreSQL gives them for
/// `smallint`, `integer` and `bigint`. A sequence has one of these types.
fn integer_range(type_oid: u32) -> Result<(i64, i64), AdminError> {
    if type_oid == Type::INT2.oid() {
        Ok((i64::from(i16::MIN), i64::from(i16::MAX)))
    } else if type_oid == Type::INT4.oid() {
        Ok((i64::from(i32::MIN), i64::from(i32::MAX)))
    } else if type_oid == Type::INT8.oid() {
        Ok((i64::MIN, i64::MAX))
    } else {
        Err(AdminError::Refused(format!(
            "A sequence of type {type_oid} is not an integer type"
        )))
    }
}

/// Reads the definition of a function, procedure or window function.
///
/// Aggregates have no `pg_get_functiondef` output; a comment saying so is returned instead.
///
/// # Errors
/// [`AdminError::NotFound`] when the function does not exist, and [`AdminError::Postgres`] when PostgreSQL
/// refuses the query.
pub async fn function_definition(
    connection: &mut Connection,
    oid: u32,
) -> Result<String, AdminError> {
    let rows = connection.query(FUNCTION_SQL, &[(&oid, Type::OID)]).await?;
    let row = rows
        .first()
        .ok_or_else(|| AdminError::NotFound("Function not found".to_owned()))?;
    let definition: Option<String> = row.get("definition")?;
    if let Some(definition) = definition.filter(|value| !value.is_empty()) {
        return Ok(format!("{};\n", definition.trim()));
    }
    let schema: String = row.get("schema")?;
    let name: String = row.get("name")?;
    let args: String = row.get("args")?;
    Ok(format!(
        "-- Aggregate {schema}.{name}({args})\n-- Definition is not available via pg_get_functiondef.\n"
    ))
}

/// Reads the definition of an enum, domain, composite or range type. A range type is written with its
/// subtype only, without its operator class, collation, functions and multirange type.
///
/// # Errors
/// [`AdminError::NotFound`] when the type does not exist, and [`AdminError::Postgres`] when PostgreSQL
/// refuses the query.
pub async fn type_definition(connection: &mut Connection, oid: u32) -> Result<String, AdminError> {
    let rows = connection.query(TYPE_SQL, &[(&oid, Type::OID)]).await?;
    let row = rows
        .first()
        .ok_or_else(|| AdminError::NotFound("Type not found".to_owned()))?;
    let schema: String = row.get("schema")?;
    let name: String = row.get("name")?;
    let qualified = qualified_name(&schema, &name);
    match row.get::<Letter<TypeKind>>("kind")?.0 {
        TypeKind::Enum => {
            let labels: Vec<String> = row.get("labels")?;
            Ok(format!(
                "CREATE TYPE {qualified} AS ENUM (\n{}\n);\n",
                list_lines(labels.iter().map(|label| quote_literal(label)))
            ))
        }
        TypeKind::Domain => domain_definition(row, &qualified),
        TypeKind::Composite => {
            let attributes: Vec<String> = row.get("attributes")?;
            Ok(format!(
                "CREATE TYPE {qualified} AS (\n{}\n);\n",
                list_lines(attributes.into_iter())
            ))
        }
        TypeKind::Range => {
            let subtype: String = row.get("subtype")?;
            Ok(format!(
                "CREATE TYPE {qualified} AS RANGE (SUBTYPE = {subtype});\n"
            ))
        }
    }
}

/// The `CREATE DOMAIN` statement of a row of [`TYPE_SQL`]. A check that is `NOT VALID` is added after
/// it, because `CREATE DOMAIN` does not take these words.
fn domain_definition(row: &Row, qualified: &str) -> Result<String, AdminError> {
    let base: String = row.get("base")?;
    let mut statement = format!("CREATE DOMAIN {qualified} AS {base}");
    let collation_schema: Option<String> = row.get("collation_schema")?;
    let collation_name: Option<String> = row.get("collation_name")?;
    if let Some((schema, name)) = collation_schema.zip(collation_name) {
        statement.push_str(&format!(" COLLATE {}", qualified_name(&schema, &name)));
    }
    let default_value: Option<String> = row.get("default_value")?;
    if let Some(default_value) = default_value.filter(|value| !value.is_empty()) {
        statement.push_str(&format!("\n  DEFAULT {default_value}"));
    }
    if row.get::<bool>("not_null")? {
        statement.push_str("\n  NOT NULL");
    }
    let check_names: Vec<String> = row.get("check_names")?;
    let checks: Vec<String> = row.get("checks")?;
    let checks_valid: Vec<bool> = row.get("checks_valid")?;
    let mut added = String::new();
    for ((name, check), valid) in check_names.iter().zip(checks).zip(checks_valid) {
        let constraint = format!("CONSTRAINT {} {check}", quote_ident(name));
        if valid {
            statement.push_str(&format!("\n  {constraint}"));
        } else {
            added.push_str(&format!("ALTER DOMAIN {qualified} ADD {constraint};\n"));
        }
    }
    Ok(format!("{statement};\n{added}"))
}

/// The lines of a list in a type statement, each indented and separated from the next by a comma.
fn list_lines(items: impl Iterator<Item = String>) -> String {
    items
        .map(|item| format!("  {item}"))
        .collect::<Vec<_>>()
        .join(",\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(
        identity: Identity,
        generated: Generated,
        default_value: Option<&str>,
        nullable: bool,
    ) -> ColumnInfo {
        ColumnInfo {
            position: 1,
            name: "total".to_owned(),
            type_name: "integer".to_owned(),
            udt_name: "int4".to_owned(),
            type_oid: 23,
            kind: crate::query::pg_types::ValueKind::Number,
            nullable,
            default_value: default_value.map(str::to_owned),
            identity,
            generated,
            comment: None,
            enum_values: None,
            is_primary_key: false,
            foreign_key: None,
            is_unique: false,
        }
    }

    fn plain_ddl() -> ColumnDdl {
        ColumnDdl {
            position: 1,
            is_local: true,
            options: None,
            collation: None,
            not_null: None,
            parent: None,
            identity: None,
            owned: None,
        }
    }

    fn settings(type_oid: u32, start: i64, increment: i64, min: i64, max: i64) -> SequenceSettings {
        SequenceSettings {
            type_oid,
            type_name: "integer".to_owned(),
            start,
            increment,
            min_value: min,
            max_value: max,
            cache: 1,
            cycle: false,
        }
    }

    #[test]
    fn column_lines_are_rebuilt_from_the_catalog() {
        let ddl = plain_ddl();
        assert_eq!(
            described_column_sql(
                "t",
                &column(
                    Identity::NotIdentity,
                    Generated::NotGenerated,
                    Some("42"),
                    false
                ),
                &ddl
            )
            .expect("line"),
            "  \"total\" integer DEFAULT 42 NOT NULL"
        );
        let identity = ColumnDdl {
            identity: Some(settings(23, 1, 1, 1, 2_147_483_647)),
            ..plain_ddl()
        };
        assert_eq!(
            described_column_sql(
                "t",
                &column(
                    Identity::Always,
                    Generated::NotGenerated,
                    Some("ignored"),
                    true
                ),
                &identity
            )
            .expect("line"),
            "  \"total\" integer GENERATED ALWAYS AS IDENTITY"
        );
        assert_eq!(
            described_column_sql(
                "t",
                &column(Identity::ByDefault, Generated::NotGenerated, None, true),
                &identity
            )
            .expect("line"),
            "  \"total\" integer GENERATED BY DEFAULT AS IDENTITY"
        );
        assert_eq!(
            described_column_sql(
                "t",
                &column(
                    Identity::NotIdentity,
                    Generated::Stored,
                    Some("a + b"),
                    true
                ),
                &ddl
            )
            .expect("line"),
            "  \"total\" integer GENERATED ALWAYS AS (a + b) STORED"
        );
        assert_eq!(
            described_column_sql(
                "t",
                &column(
                    Identity::NotIdentity,
                    Generated::Virtual,
                    Some("a + b"),
                    true
                ),
                &ddl
            )
            .expect("line"),
            "  \"total\" integer GENERATED ALWAYS AS (a + b)"
        );
        // An empty default is left out.
        assert_eq!(
            described_column_sql(
                "t",
                &column(
                    Identity::NotIdentity,
                    Generated::NotGenerated,
                    Some(""),
                    true
                ),
                &ddl
            )
            .expect("line"),
            "  \"total\" integer"
        );
    }

    #[test]
    fn foreign_table_column_options_and_collation_come_after_the_type() {
        let ddl = ColumnDdl {
            options: Some("column_name 'it''s'".to_owned()),
            collation: Some(("pg_catalog".to_owned(), "C".to_owned())),
            ..plain_ddl()
        };
        assert_eq!(
            described_column_sql(
                "t",
                &column(
                    Identity::NotIdentity,
                    Generated::NotGenerated,
                    Some("7"),
                    false
                ),
                &ddl
            )
            .expect("line"),
            "  \"total\" integer OPTIONS (column_name 'it''s') COLLATE \"pg_catalog\".\"C\" DEFAULT 7 NOT NULL"
        );
    }

    #[test]
    fn a_named_not_null_constraint_keeps_its_name_and_no_inherit() {
        let named = ColumnDdl {
            not_null: Some(NotNullConstraint {
                name: "amount_is_set".to_owned(),
                no_inherit: true,
            }),
            ..plain_ddl()
        };
        assert_eq!(
            described_column_sql(
                "t",
                &column(Identity::NotIdentity, Generated::NotGenerated, None, false),
                &named
            )
            .expect("line"),
            "  \"total\" integer CONSTRAINT \"amount_is_set\" NOT NULL NO INHERIT"
        );
        // The default name is written as a plain NOT NULL.
        let default_name = ColumnDdl {
            not_null: Some(NotNullConstraint {
                name: "t_total_not_null".to_owned(),
                no_inherit: false,
            }),
            ..plain_ddl()
        };
        assert_eq!(
            described_column_sql(
                "t",
                &column(Identity::NotIdentity, Generated::NotGenerated, None, false),
                &default_name
            )
            .expect("line"),
            "  \"total\" integer NOT NULL"
        );
    }

    #[test]
    fn sequence_options_leave_out_what_postgresql_chooses() {
        // The defaults of an ascending sequence for each integer type. The increment of a descending
        // sequence is written, because the default increment is 1.
        assert!(
            sequence_options(&settings(21, 1, 1, 1, 32_767))
                .expect("options")
                .is_empty()
        );
        assert!(
            sequence_options(&settings(23, 1, 1, 1, 2_147_483_647))
                .expect("options")
                .is_empty()
        );
        assert!(
            sequence_options(&settings(20, 1, 1, 1, i64::MAX))
                .expect("options")
                .is_empty()
        );
        // A descending sequence that starts at its maximum of -1 and has the smallest value of its type.
        for descending in [
            settings(21, -1, -1, -32_768, -1),
            settings(23, -1, -1, -2_147_483_648, -1),
            settings(20, -1, -1, i64::MIN, -1),
        ] {
            assert_eq!(
                sequence_options(&descending).expect("options"),
                vec!["INCREMENT BY -1".to_owned()]
            );
        }
        // A sequence that differs prints only what differs, in the order of CREATE SEQUENCE.
        let changed = SequenceSettings {
            cache: 20,
            cycle: true,
            ..settings(23, 1000, 10, 1, 2_147_483_647)
        };
        assert_eq!(
            sequence_options(&changed).expect("options"),
            vec![
                "START WITH 1000".to_owned(),
                "INCREMENT BY 10".to_owned(),
                "CACHE 20".to_owned(),
                "CYCLE".to_owned(),
            ]
        );
        // A descending sequence that starts at its maximum prints no START WITH.
        let descending = settings(21, -1, -2, -32_768, -1);
        assert_eq!(
            sequence_options(&descending).expect("options"),
            vec!["INCREMENT BY -2".to_owned()]
        );
    }

    #[test]
    fn lists_put_each_item_on_its_own_indented_line() {
        assert_eq!(
            list_lines(["'a'", "'b'"].into_iter().map(str::to_owned)),
            "  'a',\n  'b'"
        );
        assert_eq!(list_lines(std::iter::empty()), "");
    }

    #[test]
    fn inherited_columns_keep_their_own_default_and_not_null() {
        let parent = ParentColumn {
            not_null: false,
            default_value: None,
        };
        assert_eq!(
            inherited_column_alters(
                "ALTER TABLE ONLY \"s\".\"c\"",
                &column(
                    Identity::NotIdentity,
                    Generated::NotGenerated,
                    Some("5"),
                    false
                ),
                &parent
            ),
            vec![
                "ALTER TABLE ONLY \"s\".\"c\" ALTER COLUMN \"total\" SET DEFAULT 5;",
                "ALTER TABLE ONLY \"s\".\"c\" ALTER COLUMN \"total\" SET NOT NULL;",
            ]
        );
        // The same default and NOT NULL write nothing.
        let same = ParentColumn {
            not_null: true,
            default_value: Some("5".to_owned()),
        };
        assert!(
            inherited_column_alters(
                "ALTER TABLE ONLY \"s\".\"c\"",
                &column(
                    Identity::NotIdentity,
                    Generated::NotGenerated,
                    Some("5"),
                    false
                ),
                &same
            )
            .is_empty()
        );
        // A default that the parent has and the child does not is dropped, and a NOT NULL that the
        // parent has and the child does not is dropped too.
        assert_eq!(
            inherited_column_alters(
                "ALTER TABLE ONLY \"s\".\"c\"",
                &column(Identity::NotIdentity, Generated::NotGenerated, None, true),
                &same
            ),
            vec![
                "ALTER TABLE ONLY \"s\".\"c\" ALTER COLUMN \"total\" DROP DEFAULT;",
                "ALTER TABLE ONLY \"s\".\"c\" ALTER COLUMN \"total\" DROP NOT NULL;",
            ]
        );
        // The default of a generated column is its expression.
        assert_eq!(
            inherited_column_alters(
                "ALTER TABLE ONLY \"s\".\"c\"",
                &column(
                    Identity::NotIdentity,
                    Generated::Stored,
                    Some("a + 1"),
                    false
                ),
                &same
            ),
            vec!["ALTER TABLE ONLY \"s\".\"c\" ALTER COLUMN \"total\" SET EXPRESSION AS (a + 1);",]
        );
    }

    #[test]
    fn integer_ranges_are_those_of_the_integer_types() {
        assert_eq!(integer_range(21).expect("smallint"), (-32_768, 32_767));
        assert_eq!(
            integer_range(23).expect("integer"),
            (-2_147_483_648, 2_147_483_647)
        );
        assert_eq!(integer_range(20).expect("bigint"), (i64::MIN, i64::MAX));
        assert!(matches!(integer_range(25), Err(AdminError::Refused(_))));
    }
}
