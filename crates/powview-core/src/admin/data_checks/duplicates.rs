//! Duplicates: text values that repeat when case and outer spaces are ignored.
//!
//! Only text columns with a unique index on that column alone are checked. Two values are the
//! same when `lower(btrim(value))` is the same. The statement finds the normal form of each value
//! that is not in normal form, then the rows that have that normal form as their value. A pair
//! always has a member that is not in normal form, so the first half finds every pair.
//!
//! The statement is fast when few values are not in normal form. The normal form of a column with
//! codes such as `ORD-1` is therefore `upper(btrim(value))`.

use super::{Column, Detail, Finding, Kind, Outcome, Sample, Table, by_column, key_sql};
use super::{read, relation};
use crate::admin::data_checks::Check;
use crate::admin::error::AdminError;
use crate::query::literal::{quote_ident, quote_literal};
use crate::query::steps::Steps;

/// Runs the check on one table.
pub(super) async fn run(steps: &mut Steps<'_>, table: &Table) -> Result<Outcome, AdminError> {
    let columns: Vec<&Column> = table
        .columns
        .iter()
        .filter(|column| column.kind == Kind::Text && column.unique_alone)
        .collect();
    if columns.is_empty() {
        return Ok(Outcome::NotApplicable);
    }
    let relation = relation(table);
    let key = key_sql(table);
    let sql = columns
        .iter()
        .map(|column| branch(&relation, &key, column))
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    let rows = match read(steps, &sql, &[]).await? {
        Ok(rows) => rows,
        Err(reason) => return Ok(Outcome::Skipped(reason)),
    };
    let mut findings = Vec::new();
    for (column, rows) in by_column(&rows)? {
        let groups = rows[0].get::<i64>("total")?;
        let samples = rows
            .iter()
            .map(|row| {
                Ok(Sample {
                    value: row.get("plain")?,
                    key: row.get("keys")?,
                })
            })
            .collect::<Result<Vec<_>, crate::postgres::PgError>>()?;
        findings.push(Finding {
            check: Check::Duplicates,
            schema: table.schema.clone(),
            table: table.name.clone(),
            column,
            key: table.primary_key.clone(),
            detail: Detail::Duplicates { groups, samples },
        });
    }
    Ok(Outcome::Ran {
        findings,
        left_out: Vec::new(),
    })
}

/// The rows of one column: one for each of the first three values that repeat, with the number of
/// values in the first row. `keys` joins the keys of the rows of a value.
fn branch(relation: &str, key: &str, column: &Column) -> String {
    let value = format!("t.{}", quote_ident(&column.name));
    let case = if column.upper_case { "upper" } else { "lower" };
    format!(
        "(WITH odd AS MATERIALIZED (
            SELECT {key} AS key, {case}(btrim({value})) AS plain
              FROM {relation} t
             WHERE {value} <> {case}(btrim({value}))),
          pairs AS (
            SELECT plain, key FROM odd
            UNION ALL
            SELECT {value}, {key} FROM {relation} t WHERE {value} IN (SELECT plain FROM odd)),
          groups AS MATERIALIZED (
            SELECT plain, string_agg(key, ', ' ORDER BY key) AS keys
              FROM pairs GROUP BY plain HAVING count(*) > 1)
        SELECT {name} AS column_name, counts.total, shown.plain, shown.keys
          FROM (SELECT count(*) AS total FROM groups) counts
          CROSS JOIN LATERAL (SELECT plain, keys FROM groups ORDER BY plain LIMIT 3) shown)",
        name = quote_literal(&column.name),
    )
}
