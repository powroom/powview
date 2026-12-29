//! Checks that look for wrong data in the rows of tables.
//!
//! [`check_data`] reads the catalog once, then runs each check on each table. Every check reads
//! with [`Steps`], so a part that takes too long is named and the others still run. The rules of
//! each check are written at the top of its module.

mod days;
mod duplicates;
mod misspellings;
mod odd_values;
mod orphans;

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use postgres_types::{ToSql, Type};

use crate::admin::error::AdminError;
use crate::admin::introspect::{RelationKind, USER_SCHEMAS, no_user_schema, not_extension_member};
use crate::admin::lookup::require_relation;
use crate::postgres::{Connection, PgError, Query, Row};
use crate::query::literal::{qualified_name, quote_ident};
use crate::query::steps::{Skipped, Steps};

/// What [`check_data`] looks at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope<'a> {
    /// Every table of the user schemas.
    Database,
    /// The tables of one schema.
    Schema(&'a str),
    /// One table, as SQL names it. With a schema, the name is looked up in that schema.
    Table {
        /// The schema, or none for the search path of the connection.
        schema: Option<&'a str>,
        /// The table, as SQL writes it.
        name: &'a str,
    },
}

/// A check of [`check_data`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Check {
    /// Text values that repeat when case and outer spaces are ignored.
    Duplicates,
    /// Values that point to no row of the table they name.
    OrphanedRows,
    /// Numbers far outside the usual range of their column.
    OddValues,
    /// Negative numbers that are rare in their column.
    NegativeAmounts,
    /// Rare text values that are nearly the same as a common one.
    MisspelledValues,
    /// Days with an unusual number of rows.
    UnusualDays,
}

impl Check {
    /// Every check, in the order that they run and are reported.
    pub const ALL: [Self; 6] = [
        Self::Duplicates,
        Self::OrphanedRows,
        Self::OddValues,
        Self::NegativeAmounts,
        Self::MisspelledValues,
        Self::UnusualDays,
    ];

    /// The name of the check in a report.
    pub fn name(self) -> &'static str {
        match self {
            Self::Duplicates => "duplicates",
            Self::OrphanedRows => "orphaned rows",
            Self::OddValues => "odd values",
            Self::NegativeAmounts => "negative amounts",
            Self::MisspelledValues => "misspelled values",
            Self::UnusualDays => "unusual days",
        }
    }
}

/// The result of [`check_data`].
#[derive(Debug, Default, PartialEq)]
pub struct DataReport {
    /// The problems, ordered by table, check and column.
    pub findings: Vec<Finding>,
    /// The checks that ran on the tables where they apply, found nothing, and were never skipped.
    pub clean: Vec<Check>,
    /// The parts that were not checked, and why.
    pub skipped: Vec<Skip>,
    /// The number of tables that were looked at.
    pub tables: usize,
}

/// One problem that a check found.
#[derive(Debug, Clone, PartialEq)]
pub struct Finding {
    /// The check that found it.
    pub check: Check,
    /// The schema of the table.
    pub schema: String,
    /// The name of the table.
    pub table: String,
    /// The column that has the problem.
    pub column: String,
    /// The name of the single-column primary key of the table, which the samples show.
    pub key: Option<String>,
    /// What was found.
    pub detail: Detail,
}

/// What a finding says, with the counts that the text needs.
#[derive(Debug, Clone, PartialEq)]
pub enum Detail {
    /// Values that repeat when case and outer spaces are ignored. `groups` counts the values, and
    /// `samples` shows at most three of them.
    Duplicates {
        /// The number of values that repeat.
        groups: i64,
        /// Some of them, with the keys of their rows.
        samples: Vec<Sample>,
    },
    /// Values with no row in the table they point to.
    Orphans {
        /// The number of rows.
        rows: i64,
        /// The schema of the table they point to.
        target_schema: String,
        /// The name of the table they point to.
        target_name: String,
        /// Some of the rows, with their values.
        samples: Vec<Sample>,
    },
    /// Negative numbers that are rare in the column.
    Negative {
        /// The number of negative values.
        values: i64,
        /// The number of values that are not NULL.
        filled: i64,
        /// Some of the values.
        samples: Vec<Sample>,
    },
    /// Numbers outside the usual range of the column, on a logarithmic scale.
    FarOutside {
        /// The number of values outside the range.
        values: i64,
        /// How many of them are above the range.
        above: i64,
        /// The lowest value of the usual range.
        low: f64,
        /// The highest value of the usual range.
        high: f64,
        /// Some of the values.
        samples: Vec<Sample>,
    },
    /// Rare values that are nearly the same as a common value.
    Misspelled {
        /// The number of rare values.
        values: usize,
        /// Some of them.
        samples: Vec<Misspelling>,
    },
    /// Days with an unusual number of rows, in UTC.
    UnusualDays {
        /// Every unusual day, in order.
        days: Vec<UnusualDay>,
    },
}

/// A row that a finding shows: its value and the key of its row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sample {
    /// The value, as PostgreSQL writes it. Empty when the check shows keys only.
    pub value: Option<String>,
    /// The key of the row, as text. Empty when the table has no single-column primary key.
    pub key: Option<String>,
}

/// A rare value and the common value that it looks like.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Misspelling {
    /// The rare value.
    pub value: String,
    /// The number of rows with the rare value.
    pub rows: i64,
    /// The common value.
    pub usual: String,
    /// The number of rows with the common value.
    pub usual_rows: i64,
}

/// A day with an unusual number of rows.
#[derive(Debug, Clone, PartialEq)]
pub struct UnusualDay {
    /// The day, in UTC.
    pub day: NaiveDate,
    /// The number of rows on that day.
    pub rows: i64,
    /// The median of the same weekday in the weeks around it.
    pub usual: f64,
}

/// A part of the report that was not checked.
#[derive(Debug, Clone, PartialEq)]
pub struct Skip {
    /// The checks that were not run on the table.
    pub checks: Vec<Check>,
    /// The schema of the table.
    pub schema: String,
    /// The name of the table.
    pub table: String,
    /// The column, when only one column was left out.
    pub column: Option<String>,
    /// Why.
    pub reason: Reason,
}

/// Why a part of the report was not checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// PostgreSQL stopped the statement, or the role may not read the table.
    Steps(Skipped),
    /// The checks need the statistics of the table, and it has none.
    NoStatistics,
    /// The column has more than 1,000 distinct values, which is too many to count.
    TooManyValues,
}

/// Looks for wrong data in the tables of `scope`.
///
/// The checks run in one read-only statement per table and check, or one per table for the checks
/// with a statement of their own. See the modules of the checks for their rules.
///
/// # Errors
/// [`AdminError::NotFound`] when the schema or the table does not exist, [`AdminError::Refused`]
/// when the table is not one that is read (a view, a partition, or a table of PostgreSQL or an
/// extension), and the errors of the statements that are not skips.
pub async fn check_data(steps: &mut Steps<'_>, scope: Scope<'_>) -> Result<DataReport, AdminError> {
    let catalog = Catalog::load(steps.connection(), scope).await?;
    let mut report = DataReport {
        tables: catalog.tables.len(),
        ..DataReport::default()
    };
    let mut ran = BTreeSet::new();
    let mut skipped = BTreeSet::new();
    for table in &catalog.tables {
        let mut without_statistics = Vec::new();
        for check in Check::ALL {
            let outcome = match check {
                Check::Duplicates => duplicates::run(steps, table).await?,
                Check::OrphanedRows => orphans::run(steps, &catalog, table).await?,
                Check::OddValues => odd_values::far(steps, table).await?,
                Check::NegativeAmounts => odd_values::negative(steps, table).await?,
                Check::MisspelledValues => misspellings::run(steps, table).await?,
                Check::UnusualDays => days::run(steps, table).await?,
            };
            match outcome {
                Outcome::NotApplicable => {}
                Outcome::Ran { findings, left_out } => {
                    ran.insert(check);
                    report.findings.extend(findings);
                    for column in left_out {
                        skipped.insert(check);
                        report.skipped.push(Skip::new(
                            vec![check],
                            table,
                            Some(column),
                            Reason::TooManyValues,
                        ));
                    }
                }
                Outcome::Skipped(reason) => {
                    skipped.insert(check);
                    report
                        .skipped
                        .push(Skip::new(vec![check], table, None, Reason::Steps(reason)));
                }
                Outcome::NoStatistics => without_statistics.push(check),
            }
        }
        if !without_statistics.is_empty() {
            skipped.extend(without_statistics.iter().copied());
            report.skipped.push(Skip::new(
                without_statistics,
                table,
                None,
                Reason::NoStatistics,
            ));
        }
    }
    report.findings.sort_by(|a, b| {
        (&a.schema, &a.table, a.check, &a.column).cmp(&(&b.schema, &b.table, b.check, &b.column))
    });
    let with_findings: BTreeSet<Check> = report
        .findings
        .iter()
        .map(|finding| finding.check)
        .collect();
    report.clean = ran
        .difference(&with_findings)
        .copied()
        .filter(|check| !skipped.contains(check))
        .collect();
    Ok(report)
}

/// What one check found on one table.
pub(super) enum Outcome {
    /// No column of the table is one that the check looks at.
    NotApplicable,
    /// The check ran. `left_out` names the columns that it could not count.
    Ran {
        /// The problems, which may be none.
        findings: Vec<Finding>,
        /// The columns that were left out.
        left_out: Vec<String>,
    },
    /// The statement was stopped, or the role may not read the table.
    Skipped(Skipped),
    /// The check needs statistics, and the table has none.
    NoStatistics,
}

impl Skip {
    /// A skip of `checks` on `table`.
    fn new(checks: Vec<Check>, table: &Table, column: Option<String>, reason: Reason) -> Self {
        Self {
            checks,
            schema: table.schema.clone(),
            table: table.name.clone(),
            column,
            reason,
        }
    }
}

/// A table of the scope, with what the checks need to know about it.
#[derive(Debug)]
pub(super) struct Table {
    /// The schema.
    pub(super) schema: String,
    /// The name.
    pub(super) name: String,
    /// The estimated number of rows. PostgreSQL sets it to -1 until the table is analyzed.
    pub(super) reltuples: f64,
    /// The name of the primary key, when it has exactly one column.
    pub(super) primary_key: Option<String>,
    /// The columns, in their order in the table.
    pub(super) columns: Vec<Column>,
}

impl Table {
    /// Whether PostgreSQL has analyzed the table, so that its statistics are there.
    pub(super) fn has_statistics(&self) -> bool {
        self.reltuples >= 0.0
    }
}

/// The kind of a column, for the checks that look at one kind of value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    /// `text`, `varchar` or `bpchar`.
    Text,
    /// `int2`, `int4` or `int8`.
    Integer,
    /// `numeric`, `float4` or `float8`: these can hold NaN.
    Numeric,
    /// `uuid`.
    Uuid,
    /// `date`.
    Date,
    /// `timestamp`.
    Timestamp,
    /// `timestamptz`.
    TimestampTz,
    /// Any other type, including types of extensions.
    Other,
}

impl Kind {
    /// The kind of a column from its type. Only the types of `pg_catalog` count.
    fn of(builtin: bool, type_name: &str) -> Self {
        if !builtin {
            return Self::Other;
        }
        match type_name {
            "text" | "varchar" | "bpchar" => Self::Text,
            "int2" | "int4" | "int8" => Self::Integer,
            "numeric" | "float4" | "float8" => Self::Numeric,
            "uuid" => Self::Uuid,
            "date" => Self::Date,
            "timestamp" => Self::Timestamp,
            "timestamptz" => Self::TimestampTz,
            _ => Self::Other,
        }
    }

    /// Whether the values are numbers.
    fn is_number(self) -> bool {
        matches!(self, Self::Integer | Self::Numeric)
    }
}

/// A column of a table, with what the checks need to know about it.
#[derive(Debug)]
pub(super) struct Column {
    /// The name.
    pub(super) name: String,
    /// The kind of its values.
    pub(super) kind: Kind,
    /// Whether a unique index covers this column alone.
    pub(super) unique_alone: bool,
    /// Whether more of the values are in upper case than in lower case, from the statistics. Only
    /// for text columns that a unique index covers alone.
    pub(super) upper_case: bool,
    /// Whether a unique index or a primary key covers this column.
    pub(super) in_key: bool,
    /// Whether a foreign key of another table points to this column.
    pub(super) referenced: bool,
    /// Whether a foreign key of this table starts at this column.
    pub(super) has_foreign_key: bool,
    /// The number of distinct values from the statistics. A negative number is a share of the
    /// rows, as PostgreSQL writes it.
    pub(super) n_distinct: Option<f64>,
    /// The histogram bounds from the statistics, for number columns.
    pub(super) bounds: Option<Vec<f64>>,
}

/// A table with a single-column primary key, which a foreign key can point to.
#[derive(Debug)]
pub(super) struct Target {
    /// The schema.
    pub(super) schema: String,
    /// The name.
    pub(super) name: String,
    /// The primary key column.
    pub(super) key: String,
    /// The kind of the primary key column.
    pub(super) key_kind: Kind,
}

/// The tables of the scope, and the primary keys of all the tables that a name can point to.
pub(super) struct Catalog {
    /// The tables that are checked, the tables with the fewest rows first.
    pub(super) tables: Vec<Table>,
    /// The tables with a single-column primary key, in all user schemas.
    pub(super) targets: Vec<Target>,
}

impl Catalog {
    /// Reads the tables of `scope`, their columns, and the primary keys.
    async fn load(connection: &mut Connection, scope: Scope<'_>) -> Result<Self, AdminError> {
        let tables_sql = format!(
            "SELECT c.oid AS oid, n.nspname AS schema, c.relname AS name, c.reltuples::float8 AS reltuples
               FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
              WHERE c.relkind IN ('r', 'p') AND NOT c.relispartition AND {USER_SCHEMAS}
                AND {}
              ORDER BY c.reltuples, n.nspname, c.relname",
            not_extension_member("c.oid", "pg_class")
        );
        let keys_sql = format!(
            "SELECT c.oid AS oid, n.nspname AS schema, c.relname AS name,
                    a.attname AS column_name, t.typname AS type, (tn.nspname = 'pg_catalog') AS builtin
               FROM pg_class c
               JOIN pg_namespace n ON n.oid = c.relnamespace
               JOIN pg_index i ON i.indrelid = c.oid AND i.indisprimary AND i.indnkeyatts = 1
               JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum = i.indkey[0]
               JOIN pg_type t ON t.oid = a.atttypid
               JOIN pg_namespace tn ON tn.oid = t.typnamespace
              WHERE c.relkind IN ('r', 'p') AND NOT c.relispartition AND {USER_SCHEMAS}
                AND {}",
            not_extension_member("c.oid", "pg_class")
        );
        let [table_rows, key_rows] = connection
            .query_all([
                Query {
                    sql: &tables_sql,
                    params: &[],
                },
                Query {
                    sql: &keys_sql,
                    params: &[],
                },
            ])
            .await?;

        let mut all = Vec::with_capacity(table_rows.len());
        for row in &table_rows {
            all.push(FoundTable {
                oid: row.get("oid")?,
                schema: row.get("schema")?,
                name: row.get("name")?,
                reltuples: row.get("reltuples")?,
            });
        }
        let mut keys = BTreeMap::new();
        let mut targets = Vec::with_capacity(key_rows.len());
        for row in &key_rows {
            let oid: u32 = row.get("oid")?;
            let schema: String = row.get("schema")?;
            let name: String = row.get("name")?;
            let key: String = row.get("column_name")?;
            let kind = Kind::of(row.get("builtin")?, &row.get::<String>("type")?);
            keys.insert(oid, key.clone());
            targets.push(Target {
                schema,
                name,
                key,
                key_kind: kind,
            });
        }

        let selected = match scope {
            Scope::Database => all,
            Scope::Schema(schema) => {
                let found: Vec<FoundTable> = all
                    .into_iter()
                    .filter(|table| table.schema == schema)
                    .collect();
                if found.is_empty() && !schema_exists(connection, schema).await? {
                    return Err(no_user_schema(schema));
                }
                found
            }
            Scope::Table { schema, name } => {
                let written = match schema {
                    Some(schema) => format!("{}.{name}", quote_ident(schema)),
                    None => name.to_owned(),
                };
                let relation = require_relation(connection, &written).await?;
                if !matches!(
                    relation.kind,
                    RelationKind::Table | RelationKind::PartitionedTable
                ) {
                    return Err(AdminError::Refused(format!(
                        "{} is not a table. check_data reads tables only, so check the table behind it.",
                        qualified_name(&relation.schema, &relation.name)
                    )));
                }
                let found: Vec<FoundTable> = all
                    .into_iter()
                    .filter(|table| table.oid == relation.oid)
                    .collect();
                if found.is_empty() {
                    return Err(AdminError::Refused(format!(
                        "{} is not checked, because it is a partition or belongs to PostgreSQL or an extension. check_data reads a partitioned table as a whole, so check the parent of a partition.",
                        qualified_name(&relation.schema, &relation.name)
                    )));
                }
                found
            }
        };

        let oids: Vec<u32> = selected.iter().map(|table| table.oid).collect();
        let column_rows = connection
            .query(COLUMNS_SQL, &[(&oids, Type::OID_ARRAY)])
            .await?;
        let mut columns: BTreeMap<u32, Vec<Column>> = BTreeMap::new();
        for row in &column_rows {
            let oid: u32 = row.get("table_oid")?;
            columns.entry(oid).or_default().push(Column {
                name: row.get("name")?,
                kind: Kind::of(row.get("builtin")?, &row.get::<String>("type")?),
                unique_alone: row.get("unique_alone")?,
                upper_case: row.get("upper_case")?,
                in_key: row.get("in_key")?,
                referenced: row.get("referenced")?,
                has_foreign_key: row.get("has_foreign_key")?,
                n_distinct: row.get("n_distinct")?,
                bounds: row.get("bounds")?,
            });
        }

        let tables = selected
            .into_iter()
            .map(|table| Table {
                columns: columns.remove(&table.oid).unwrap_or_default(),
                primary_key: keys.get(&table.oid).cloned(),
                schema: table.schema,
                name: table.name,
                reltuples: table.reltuples,
            })
            .collect();
        Ok(Self { tables, targets })
    }
}

/// A table as the first catalog read gives it.
struct FoundTable {
    /// The object id.
    oid: u32,
    /// The schema.
    schema: String,
    /// The name.
    name: String,
    /// The estimated number of rows.
    reltuples: f64,
}

/// Whether a user schema of this name exists.
async fn schema_exists(connection: &mut Connection, schema: &str) -> Result<bool, AdminError> {
    let row = connection
        .query_one(
            &format!(
                "SELECT EXISTS (SELECT 1 FROM pg_namespace n WHERE n.nspname = $1 AND {USER_SCHEMAS}) AS found"
            ),
            &[(&schema, Type::TEXT)],
        )
        .await?;
    Ok(row.get("found")?)
}

/// The columns of the tables with the given object ids, with their constraints and statistics.
const COLUMNS_SQL: &str = "SELECT a.attrelid AS table_oid, a.attname AS name, t.typname AS type,
        (tn.nspname = 'pg_catalog') AS builtin,
        only_key.yes AS unique_alone,
        only_key.yes AND tn.nspname = 'pg_catalog' AND t.typname IN ('text', 'varchar', 'bpchar')
          AND (SELECT count(*) FILTER (WHERE v = upper(btrim(v))) > count(*) FILTER (WHERE v = lower(btrim(v)))
                 FROM unnest(s.histogram_bounds::text::text[]) AS v) AS upper_case,
        EXISTS (SELECT 1 FROM pg_index i
                 WHERE i.indrelid = a.attrelid AND i.indisunique AND a.attnum = ANY (i.indkey::int2[])) AS in_key,
        EXISTS (SELECT 1 FROM pg_constraint k
                 WHERE k.contype = 'f' AND k.confrelid = a.attrelid AND a.attnum = ANY (k.confkey)) AS referenced,
        EXISTS (SELECT 1 FROM pg_constraint k
                 WHERE k.contype = 'f' AND k.conrelid = a.attrelid AND a.attnum = ANY (k.conkey)) AS has_foreign_key,
        s.n_distinct::float8 AS n_distinct,
        CASE WHEN tn.nspname = 'pg_catalog' AND t.typname IN ('int2', 'int4', 'int8', 'numeric', 'float4', 'float8')
             THEN s.histogram_bounds::text::float8[] END AS bounds
   FROM pg_attribute a
   JOIN pg_class c ON c.oid = a.attrelid
   JOIN pg_namespace n ON n.oid = c.relnamespace
   JOIN pg_type t ON t.oid = a.atttypid
   JOIN pg_namespace tn ON tn.oid = t.typnamespace
  CROSS JOIN LATERAL (
        SELECT EXISTS (SELECT 1 FROM pg_index i
                        WHERE i.indrelid = a.attrelid AND i.indisunique AND i.indnkeyatts = 1
                          AND i.indkey[0] = a.attnum AND i.indexprs IS NULL AND i.indpred IS NULL) AS yes) only_key
   LEFT JOIN pg_stats s ON s.schemaname = n.nspname AND s.tablename = c.relname
                       AND s.attname = a.attname AND s.inherited = (c.relkind = 'p')
  WHERE a.attrelid = ANY ($1::oid[]) AND a.attnum > 0 AND NOT a.attisdropped
  ORDER BY a.attrelid, a.attnum";

/// The SQL name of a table.
pub(super) fn relation(table: &Table) -> String {
    qualified_name(&table.schema, &table.name)
}

/// The primary key of a table as text in a statement that reads the table as `t`, or NULL when
/// the table has none.
pub(super) fn key_sql(table: &Table) -> String {
    match &table.primary_key {
        Some(key) => format!("t.{}::text", quote_ident(key)),
        None => "NULL::text".to_owned(),
    }
}

/// Runs one statement. The rows, or the reason it was skipped.
pub(super) async fn read(
    steps: &mut Steps<'_>,
    sql: &str,
    params: &[(&(dyn ToSql + Sync), Type)],
) -> Result<Result<Vec<Row>, Skipped>, AdminError> {
    Ok(steps.read(Query { sql, params }).await?)
}

/// The rows of a statement, grouped by the name of their column.
pub(super) fn by_column(rows: &[Row]) -> Result<BTreeMap<String, Vec<&Row>>, PgError> {
    let mut grouped: BTreeMap<String, Vec<&Row>> = BTreeMap::new();
    for row in rows {
        grouped
            .entry(row.get("column_name")?)
            .or_default()
            .push(row);
    }
    Ok(grouped)
}

/// The sample rows of a statement, as [`Sample`]s with their value and key.
pub(super) fn samples(rows: &[&Row]) -> Result<Vec<Sample>, PgError> {
    rows.iter()
        .map(|row| {
            Ok(Sample {
                value: row.get("value")?,
                key: row.get("key")?,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_check_has_one_name_and_the_order_of_the_report() {
        let names: Vec<&str> = Check::ALL.iter().map(|check| check.name()).collect();
        assert_eq!(
            names,
            [
                "duplicates",
                "orphaned rows",
                "odd values",
                "negative amounts",
                "misspelled values",
                "unusual days",
            ]
        );
        let mut sorted = Check::ALL;
        sorted.sort();
        assert_eq!(sorted, Check::ALL);
    }

    #[test]
    fn only_catalog_types_have_a_kind() {
        assert_eq!(Kind::of(true, "varchar"), Kind::Text);
        assert_eq!(Kind::of(true, "int8"), Kind::Integer);
        assert_eq!(Kind::of(true, "float8"), Kind::Numeric);
        assert_eq!(Kind::of(false, "text"), Kind::Other);
        assert_eq!(Kind::of(true, "citext"), Kind::Other);
    }
}
