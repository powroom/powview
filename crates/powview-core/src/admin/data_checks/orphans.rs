//! Rows that point to nothing.
//!
//! A column `x_id` (or `xId`) without a foreign key points to the table `x`, `xs`, `xes` or
//! `xies` of the same schema, in that order. That table needs a single-column primary key of the
//! same kind of value: integers together, uuid, or text. A column is reported only when fewer than
//! half of its values have no row in that table, because then the column is a reference that the
//! orphans break. The check uses `NOT EXISTS`.

use super::{Catalog, Column, Detail, Finding, Kind, Outcome, Table, Target, by_column, key_sql};
use super::{read, relation, samples};
use crate::admin::data_checks::Check;
use crate::admin::error::AdminError;
use crate::query::literal::{qualified_name, quote_ident, quote_literal};
use crate::query::steps::Steps;

/// Runs the check on one table.
pub(super) async fn run(
    steps: &mut Steps<'_>,
    catalog: &Catalog,
    table: &Table,
) -> Result<Outcome, AdminError> {
    let mut pairs: Vec<(&Column, &Target)> = Vec::new();
    for column in &table.columns {
        if column.has_foreign_key || !matches!(column.kind, Kind::Integer | Kind::Text | Kind::Uuid)
        {
            continue;
        }
        let Some(base) = reference_base(&column.name) else {
            continue;
        };
        if let Some(target) = target_of(catalog, &table.schema, base, column.kind) {
            pairs.push((column, target));
        }
    }
    if pairs.is_empty() {
        return Ok(Outcome::NotApplicable);
    }
    let relation = relation(table);
    let key = key_sql(table);
    let sql = pairs
        .iter()
        .map(|(column, target)| branch(&relation, &key, &column.name, target))
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    let rows = match read(steps, &sql, &[]).await? {
        Ok(rows) => rows,
        Err(reason) => return Ok(Outcome::Skipped(reason)),
    };
    let grouped = by_column(&rows)?;
    let mut findings = Vec::new();
    for (column, target) in pairs {
        let Some(rows) = grouped.get(&column.name) else {
            continue;
        };
        findings.push(Finding {
            check: Check::OrphanedRows,
            schema: table.schema.clone(),
            table: table.name.clone(),
            column: column.name.clone(),
            key: table.primary_key.clone(),
            detail: Detail::Orphans {
                rows: rows[0].get("total")?,
                target_schema: target.schema.clone(),
                target_name: target.name.clone(),
                samples: samples(rows)?,
            },
        });
    }
    Ok(Outcome::Ran {
        findings,
        left_out: Vec::new(),
    })
}

/// The name of the table that a column points to, without its ending: `role` for `role_id`,
/// `role` for `roleId`. None when there is nothing before the ending.
fn reference_base(name: &str) -> Option<&str> {
    let base = name
        .strip_suffix("_id")
        .or_else(|| name.strip_suffix("Id"))?;
    (!base.is_empty()).then_some(base)
}

/// The names that a reference to `base` can have, in the order they are tried.
fn candidate_names(base: &str) -> Vec<String> {
    let mut names = vec![base.to_owned(), format!("{base}s"), format!("{base}es")];
    if let Some(stem) = base.strip_suffix('y') {
        names.push(format!("{stem}ies"));
    }
    names
}

/// The table that a column of `kind` in `schema` points to, when the name of the column names one.
fn target_of<'a>(catalog: &'a Catalog, schema: &str, base: &str, kind: Kind) -> Option<&'a Target> {
    candidate_names(base).iter().find_map(|name| {
        catalog.targets.iter().find(|target| {
            target.schema == schema && target.name == *name && target.key_kind == kind
        })
    })
}

/// The rows of one column that point to nothing: their count, and the first three of them. The
/// column is only reported when fewer than half of its values are missing.
fn branch(relation: &str, key: &str, column: &str, target: &Target) -> String {
    let value = format!("t.{}", quote_ident(column));
    format!(
        "(WITH checked AS MATERIALIZED (
            SELECT {value}::text AS value, {key} AS key,
                   NOT EXISTS (SELECT 1 FROM {target_relation} r
                                WHERE r.{target_key} = {value}) AS orphan
              FROM {relation} t
             WHERE {value} IS NOT NULL),
          counts AS (
            SELECT count(*) FILTER (WHERE orphan) AS total, count(*) AS filled FROM checked)
        SELECT {name} AS column_name, counts.total, counts.filled, shown.value, shown.key
          FROM counts
          CROSS JOIN LATERAL (SELECT value, key FROM checked WHERE orphan LIMIT 3) shown
         WHERE counts.total > 0 AND counts.total * 2 < counts.filled)",
        target_relation = qualified_name(&target.schema, &target.name),
        target_key = quote_ident(&target.key),
        name = quote_literal(column),
    )
}
