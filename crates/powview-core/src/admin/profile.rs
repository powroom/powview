//! What the columns of a table contain.
//!
//! Two readers give the same [`TableProfile`]. [`profile_from_statistics`] reads the statistics that
//! ANALYZE keeps in `pg_stats`: it is quick, but its counts are estimates. [`profile_exact`] counts
//! every row, one statement for each column, so that one slow column does not lose the others.

use postgres_types::{ToSql, Type};

use crate::admin::error::AdminError;
use crate::admin::introspect::RelationKind;
use crate::admin::lookup::FoundRelation;
use crate::postgres::{Connection, PgError, Query, Row};
use crate::query::literal::{display_name, qualified_name, quote_ident};
use crate::query::steps::{Skipped, Steps};

/// The most values that a column lists. A column with more distinct values shows its range.
const LISTED_VALUES: usize = 10;
/// The most characters of a value that SQL returns. Longer values are cut there, and the tool cuts
/// them again for its answer.
const KEPT_CHARS: i32 = 200;
/// The SQLSTATE of a function or operator that a type does not have, such as equality for `json`.
const UNDEFINED_FUNCTION: &str = "42883";

/// What the columns of one table or view contain.
#[derive(Debug, Clone, PartialEq)]
pub struct TableProfile {
    /// The schema of the table.
    pub schema: String,
    /// The name of the table.
    pub table: String,
    /// What it is.
    pub kind: RelationKind,
    /// The number of rows: the estimate of PostgreSQL, or the count with `exact`. `None` when the
    /// table was never analyzed, or when no column could be counted.
    pub rows: Option<i64>,
    /// Whether every row was counted.
    pub exact: bool,
    /// Whether PostgreSQL has analyzed the table, so that it has statistics.
    pub analyzed: bool,
    /// The columns, in their order in the table.
    pub columns: Vec<ColumnProfile>,
}

/// What one column contains.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnProfile {
    /// The name of the column.
    pub name: String,
    /// The type, as PostgreSQL writes it in a statement, such as `numeric(14,2)`.
    pub type_name: String,
    /// The share of rows that are NULL, from 0 to 1. `None` when nothing is known about it.
    pub null_share: Option<f64>,
    /// The number of distinct values that are not NULL. `None` when it is not known.
    pub distinct: Option<Distinct>,
    /// Whether the column is unique: a valid unique index on this column alone, or, with `exact`,
    /// values that are all different.
    pub unique: bool,
    /// Every value of the column that is not NULL, with its share of all rows, most frequent first.
    /// Only filled when the values are all known and there are at most ten of them. Otherwise it is
    /// empty.
    pub common: Vec<(String, f64)>,
    /// The smallest value, as text. `None` when it is not known.
    pub low: Option<String>,
    /// The largest value, as text. `None` when it is not known.
    pub high: Option<String>,
    /// Why nothing was counted for the column: the role may not read it, or the time limit ended.
    pub not_read: Option<Skipped>,
}

/// The number of distinct values of a column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Distinct {
    /// PostgreSQL's estimate, from the statistics.
    Estimate(i64),
    /// Counted with `exact`.
    Count(i64),
}

/// The profile of a table from `pg_stats`.
///
/// # Errors
/// [`AdminError::Refused`] for a view, which has no statistics. [`AdminError::Postgres`] when
/// PostgreSQL refuses a catalog read.
pub async fn profile_from_statistics(
    connection: &mut Connection,
    relation: &FoundRelation,
) -> Result<TableProfile, AdminError> {
    if relation.kind == RelationKind::View {
        return Err(AdminError::Refused(format!(
            "{} is a view, and a view has no statistics. Set exact to count its rows.",
            display_name(&relation.schema, &relation.name)
        )));
    }
    let info = connection
        .query_one(RELATION_SQL, &[(&relation.oid, Type::OID)])
        .await?;
    let analyzed: bool = info.get("analyzed")?;
    let rows: Option<i64> = info.get("estimated_rows")?;
    let partitioned: bool = info.get("partitioned")?;
    let unique = unique_columns(connection, relation.oid).await?;
    let statistics = connection
        .query(
            STATISTICS_SQL,
            &[
                (&relation.oid, Type::OID),
                (&relation.schema, Type::TEXT),
                (&relation.name, Type::TEXT),
                (&partitioned, Type::BOOL),
            ],
        )
        .await?;

    let mut columns = Vec::with_capacity(statistics.len());
    let mut bounds = Vec::new();
    for row in &statistics {
        let name: String = row.get("name")?;
        let type_name: String = row.get("type_name")?;
        let is_unique = unique.contains(&name);
        if !row.get::<bool>("readable")? {
            columns.push(ColumnProfile {
                name,
                type_name,
                null_share: None,
                distinct: None,
                unique: false,
                common: Vec::new(),
                low: None,
                high: None,
                not_read: Some(Skipped::NotAllowed),
            });
            continue;
        }
        let null_share = row.get::<Option<f32>>("null_frac")?.map(f64::from);
        let distinct = row
            .get::<Option<f32>>("n_distinct")?
            .and_then(|estimate| estimate_distinct(estimate, rows));
        let values = row
            .get::<Option<Vec<String>>>("common_values")?
            .unwrap_or_default();
        let shares = row
            .get::<Option<Vec<f32>>>("common_shares")?
            .unwrap_or_default();
        let common = match null_share {
            Some(null_share) => listed_values(&values, &shares, null_share, distinct),
            None => Vec::new(),
        };
        // The range needs the common values too, because the histogram leaves them out.
        if common.is_empty()
            && let Some(histogram) = row.get::<Option<Vec<String>>>("histogram")?
        {
            let mut all = values;
            all.extend(histogram);
            bounds.push(Bound {
                column: columns.len(),
                type_name: type_name.clone(),
                values: all,
            });
        }
        columns.push(ColumnProfile {
            name,
            type_name,
            null_share,
            distinct,
            unique: is_unique,
            common,
            low: None,
            high: None,
            not_read: None,
        });
    }
    if !bounds.is_empty() {
        let sql = bounds_sql(&bounds);
        let params: Vec<(&(dyn ToSql + Sync), Type)> = bounds
            .iter()
            .map(|bound| (&bound.values as &(dyn ToSql + Sync), Type::TEXT_ARRAY))
            .collect();
        for row in connection.query(&sql, &params).await? {
            let part: i32 = row.get("part")?;
            let bound = usize::try_from(part)
                .ok()
                .and_then(|part| bounds.get(part))
                .ok_or_else(|| PgError::Value {
                    column: "part".to_owned(),
                    source: format!("there is no part {part}").into(),
                })?;
            let column = &mut columns[bound.column];
            column.low = row.get("low")?;
            column.high = row.get("high")?;
        }
    }
    Ok(TableProfile {
        schema: relation.schema.clone(),
        table: relation.name.clone(),
        kind: relation.kind,
        rows,
        exact: false,
        analyzed,
        columns,
    })
}

/// The profile of a table or view, from a count of every row. The first statement of a column
/// counts its rows, NULLs, values and range. The others count the values of a column with at most
/// ten of them, and only the NULLs for a type that has no equality or no order.
///
/// # Errors
/// [`AdminError::Postgres`] when PostgreSQL refuses a catalog read or a statement for another
/// reason than the time limit or the privileges, which are kept for the column.
pub async fn profile_exact(
    steps: &mut Steps<'_>,
    relation: &FoundRelation,
) -> Result<TableProfile, AdminError> {
    let table = qualified_name(&relation.schema, &relation.name);
    let info = steps
        .connection()
        .query_one(RELATION_SQL, &[(&relation.oid, Type::OID)])
        .await?;
    let analyzed: bool = info.get("analyzed")?;
    let unique = unique_columns(steps.connection(), relation.oid).await?;
    let columns = steps
        .connection()
        .query(COLUMNS_SQL, &[(&relation.oid, Type::OID)])
        .await?;

    let mut counted = Vec::with_capacity(columns.len());
    for row in &columns {
        let name: String = row.get("name")?;
        let type_name: String = row.get("type_name")?;
        let count = count_column(steps, &table, &name).await?;
        counted.push((name, type_name, count));
    }
    // A table without columns has no column statement to count its rows.
    let mut rows = counted.iter().find_map(|(_, _, count)| count.rows);
    if counted.is_empty() {
        rows = match steps
            .read(Query::from(
                format!("SELECT count(*) AS rows FROM {table}").as_str(),
            ))
            .await?
        {
            Ok(found) => found.first().map(|row| row.get("rows")).transpose()?,
            Err(_) => None,
        };
    }

    let mut profiled = Vec::with_capacity(counted.len());
    for (name, type_name, count) in counted {
        let quoted = quote_ident(&name);
        let common = match count.distinct {
            Some(distinct)
                if (1..=LISTED_VALUES as i64).contains(&distinct) && count.not_read.is_none() =>
            {
                list_values(steps, &table, &quoted, count.present, count.rows).await?
            }
            _ => Vec::new(),
        };
        let null_share = match count.rows {
            Some(rows) if rows > 0 => Some(share(rows - count.present, rows)),
            _ => None,
        };
        let is_unique =
            unique.contains(&name) || (count.present > 0 && count.distinct == Some(count.present));
        profiled.push(ColumnProfile {
            name,
            type_name,
            null_share,
            distinct: count.distinct.map(Distinct::Count),
            unique: is_unique,
            common,
            low: count.low,
            high: count.high,
            not_read: count.not_read,
        });
    }
    Ok(TableProfile {
        schema: relation.schema.clone(),
        table: relation.name.clone(),
        kind: relation.kind,
        rows,
        exact: true,
        analyzed,
        columns: profiled,
    })
}

/// What a column of an exact profile counted, before the shares are worked out.
struct Count {
    /// The rows of the table, as this statement counted them.
    rows: Option<i64>,
    /// The rows that are not NULL.
    present: i64,
    /// The values that are not NULL, all different.
    distinct: Option<i64>,
    /// The smallest and the largest value, cut by SQL.
    low: Option<String>,
    high: Option<String>,
    /// Why the column was not counted.
    not_read: Option<Skipped>,
}

impl Count {
    /// A column that was not counted, with the reason.
    fn skipped(reason: Skipped) -> Self {
        Self {
            rows: None,
            present: 0,
            distinct: None,
            low: None,
            high: None,
            not_read: Some(reason),
        }
    }
}

/// Counts the rows, NULLs, values and range of one column.
async fn count_column(
    steps: &mut Steps<'_>,
    table: &str,
    column: &str,
) -> Result<Count, AdminError> {
    let quoted = quote_ident(column);
    // Grouping can use a hash table and several processes. `count(DISTINCT …)` always sorts the
    // whole column. The order names the table: a name alone means a column of the result first, and
    // `left()` gives the result the name `left`.
    let summary = format!(
        "SELECT coalesce(sum(n), 0)::bigint AS rows, coalesce(sum(filled), 0)::bigint AS present, count(value) AS distinct_count,
                (SELECT left({quoted}::text, {KEPT_CHARS}) FROM {table} WHERE {quoted} IS NOT NULL ORDER BY {table}.{quoted} LIMIT 1) AS low,
                (SELECT left({quoted}::text, {KEPT_CHARS}) FROM {table} WHERE {quoted} IS NOT NULL ORDER BY {table}.{quoted} DESC LIMIT 1) AS high
           FROM (SELECT {quoted} AS value, count(*) AS n, count({quoted}) AS filled FROM {table} GROUP BY {quoted}) AS grouped"
    );
    match steps.read(Query::from(summary.as_str())).await {
        Ok(Ok(rows)) => {
            let row = first(&rows)?;
            Ok(Count {
                rows: Some(row.get("rows")?),
                present: row.get("present")?,
                distinct: Some(row.get("distinct_count")?),
                low: row.get("low")?,
                high: row.get("high")?,
                not_read: None,
            })
        }
        Ok(Err(reason)) => Ok(Count::skipped(reason)),
        // A type without equality or without order has no distinct count and no range. Only the
        // NULLs can be counted for it.
        Err(error) if error.code() == Some(UNDEFINED_FUNCTION) => {
            let nulls = format!("SELECT count(*) AS rows, count({quoted}) AS present FROM {table}");
            match steps.read(Query::from(nulls.as_str())).await? {
                Ok(rows) => {
                    let row = first(&rows)?;
                    Ok(Count {
                        rows: Some(row.get("rows")?),
                        present: row.get("present")?,
                        distinct: None,
                        low: None,
                        high: None,
                        not_read: None,
                    })
                }
                Err(reason) => Ok(Count::skipped(reason)),
            }
        }
        Err(error) => Err(error.into()),
    }
}

/// The values of a column that has at most ten distinct values, with their shares of all rows.
/// Empty when the time limit ended, or when the table changed between the statements, so that the
/// counts do not add up.
async fn list_values(
    steps: &mut Steps<'_>,
    table: &str,
    quoted: &str,
    present: i64,
    rows: Option<i64>,
) -> Result<Vec<(String, f64)>, AdminError> {
    let sql = format!(
        "SELECT left({quoted}::text, {KEPT_CHARS}) AS value, count(*) AS n
           FROM {table} WHERE {quoted} IS NOT NULL
          GROUP BY {quoted} ORDER BY count(*) DESC, {quoted}::text LIMIT {LISTED_VALUES}"
    );
    let Ok(found) = steps.read(Query::from(sql.as_str())).await? else {
        return Ok(Vec::new());
    };
    let mut values = Vec::with_capacity(found.len());
    let mut total = 0;
    for row in &found {
        let count: i64 = row.get("n")?;
        total += count;
        values.push((row.get::<String>("value")?, count));
    }
    let Some(rows) = rows.filter(|rows| *rows > 0) else {
        return Ok(Vec::new());
    };
    if total != present {
        return Ok(Vec::new());
    }
    Ok(values
        .into_iter()
        .map(|(value, count)| (value, share(count, rows)))
        .collect())
}

/// Whether PostgreSQL has analyzed a relation, its estimated rows, and whether it is partitioned.
const RELATION_SQL: &str = "SELECT c.reltuples >= 0 AS analyzed,
       CASE WHEN c.reltuples >= 0 THEN c.reltuples::bigint END AS estimated_rows,
       c.relkind = 'p' AS partitioned
  FROM pg_class c
 WHERE c.oid = $1::oid";

/// The columns of a table in their order, without dropped columns.
const COLUMNS_SQL: &str = "SELECT a.attname::text AS name,
       format_type(a.atttypid, a.atttypmod) AS type_name
  FROM pg_attribute a
 WHERE a.attrelid = $1::oid AND a.attnum > 0 AND NOT a.attisdropped
 ORDER BY a.attnum";

/// The columns that a unique index covers alone: one key column, no predicate, and a valid index.
const UNIQUE_SQL: &str = "SELECT a.attname::text AS name
  FROM pg_index x
  JOIN pg_attribute a ON a.attrelid = x.indrelid AND a.attnum = x.indkey[0]
 WHERE x.indrelid = $1::oid AND x.indisunique AND x.indisvalid
   AND x.indpred IS NULL AND x.indnkeyatts = 1";

/// The statistics of each column. `pg_stats` is read, not `pg_statistic`, so PostgreSQL checks the
/// privileges. A partitioned table has statistics only for its whole tree (`inherited`). A table
/// with its own statistics uses those, not the ones of its children.
const STATISTICS_SQL: &str = "WITH own AS (
    SELECT EXISTS (SELECT 1 FROM pg_stats
                    WHERE schemaname = $2 AND tablename = $3 AND NOT inherited) AS has_own
)
SELECT a.attname::text AS name,
       format_type(a.atttypid, a.atttypmod) AS type_name,
       has_column_privilege($1::oid, a.attnum, 'SELECT') AS readable,
       s.null_frac,
       s.n_distinct,
       s.most_common_vals::text::text[] AS common_values,
       s.most_common_freqs AS common_shares,
       s.histogram_bounds::text::text[] AS histogram
  FROM pg_attribute a
  CROSS JOIN own
  LEFT JOIN pg_stats s
         ON s.schemaname = $2 AND s.tablename = $3 AND s.attname = a.attname
        AND s.inherited = ($4::bool OR NOT own.has_own)
 WHERE a.attrelid = $1::oid AND a.attnum > 0 AND NOT a.attisdropped
 ORDER BY a.attnum";

/// A column whose smallest and largest value must be found in its own type, with the values that
/// PostgreSQL keeps for it as text.
struct Bound {
    /// The position of the column in the profile.
    column: usize,
    /// The type of the column, as `format_type` writes it.
    type_name: String,
    /// The common values and the histogram, as text.
    values: Vec<String>,
}

/// One statement with a part for each bound, in one round trip. Each part is numbered by its place
/// in `bounds`. The type name comes from `format_type`, which quotes it when it needs quotes, and the
/// values are parameters.
fn bounds_sql(bounds: &[Bound]) -> String {
    bounds
        .iter()
        .enumerate()
        .map(|(part, bound)| {
            let type_name = &bound.type_name;
            let number = part + 1;
            format!(
                "SELECT {part} AS part,
                 (SELECT (v::{type_name})::text FROM unnest(${number}::text[]) AS u(v) ORDER BY v::{type_name} LIMIT 1) AS low,
                 (SELECT (v::{type_name})::text FROM unnest(${number}::text[]) AS u(v) ORDER BY v::{type_name} DESC LIMIT 1) AS high"
            )
        })
        .collect::<Vec<_>>()
        .join(" UNION ALL ")
}

/// The names of the columns that a valid unique index covers alone.
async fn unique_columns(connection: &mut Connection, oid: u32) -> Result<Vec<String>, PgError> {
    let rows = connection.query(UNIQUE_SQL, &[(&oid, Type::OID)]).await?;
    rows.iter().map(|row| row.get("name")).collect()
}

/// The number of distinct values from `pg_stats`. A count of zero means that PostgreSQL does not
/// know it. A negative count is a share of the rows, so it needs the number of rows.
fn estimate_distinct(n_distinct: f32, rows: Option<i64>) -> Option<Distinct> {
    if n_distinct > 0.0 {
        return Some(Distinct::Estimate(n_distinct.round() as i64));
    }
    if n_distinct < 0.0 {
        let rows = rows?;
        return Some(Distinct::Estimate(
            (f64::from(-n_distinct) * rows as f64).round() as i64,
        ));
    }
    None
}

/// The common values of a column from `pg_stats`, when they are all of its values.
///
/// They are all of them when there are at most [`LISTED_VALUES`], they cover every row that is not
/// NULL, and the estimate of distinct values is the same number. The shares are stored as real
/// numbers, so the cover is compared within their precision.
fn listed_values(
    values: &[String],
    shares: &[f32],
    null_share: f64,
    distinct: Option<Distinct>,
) -> Vec<(String, f64)> {
    if values.is_empty() || values.len() > LISTED_VALUES {
        return Vec::new();
    }
    let listed: Vec<(String, f64)> = values
        .iter()
        .zip(shares)
        .map(|(value, share)| (value.clone(), f64::from(*share)))
        .collect();
    let covered: f64 = listed.iter().map(|(_, share)| share).sum();
    let precision = (listed.len() + 1) as f64 * f64::from(f32::EPSILON);
    let all_rows = (covered - (1.0 - null_share)).abs() <= precision;
    let same_number = matches!(
        distinct,
        Some(Distinct::Estimate(count)) if i64::try_from(listed.len()) == Ok(count)
    );
    if all_rows && same_number {
        listed
    } else {
        Vec::new()
    }
}

/// A share of rows, from 0 to 1.
fn share(part: i64, whole: i64) -> f64 {
    part as f64 / whole as f64
}

/// The only row of a statement that always returns one.
fn first(rows: &[Row]) -> Result<&Row, PgError> {
    rows.first().ok_or(PgError::NoRow)
}
