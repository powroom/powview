//! Misspelled values: a rare value that is nearly the same as a common one.
//!
//! Only text columns with 2 to 50 distinct values, from the statistics, are looked at. The counts
//! come from one `GROUP BY` per column, and a column with more than 1,000 distinct values is left
//! out. A value is rare when it is below 0.1% of the values, and common when it is 1% or more. Two
//! values are nearly the same when they are equal after the white space is collapsed and the case
//! is lowered, or when their edit distance is at most a quarter of the longer one. Values with other
//! digits, such as `v1.2` and `v1.3`, are different values and no misspellings.

use super::{Column, Detail, Finding, Kind, Misspelling, Outcome, Table, by_column};
use super::{read, relation};
use crate::admin::data_checks::Check;
use crate::admin::error::AdminError;
use crate::query::literal::{quote_ident, quote_literal};
use crate::query::steps::Steps;

/// The most distinct values that a column can have and still be counted.
const MOST_VALUES: usize = 1_000;
/// The fewest and the most distinct values of a column that is looked at.
const DISTINCT_RANGE: std::ops::RangeInclusive<f64> = 2.0..=50.0;
/// How many misspellings a finding shows.
const SHOWN: usize = 3;

/// Runs the check on one table.
pub(super) async fn run(steps: &mut Steps<'_>, table: &Table) -> Result<Outcome, AdminError> {
    let texts: Vec<&Column> = table
        .columns
        .iter()
        .filter(|column| column.kind == Kind::Text)
        .collect();
    if texts.is_empty() {
        return Ok(Outcome::NotApplicable);
    }
    if !table.has_statistics() {
        return Ok(Outcome::NoStatistics);
    }
    let columns: Vec<&Column> = texts
        .into_iter()
        .filter(|column| {
            column
                .n_distinct
                .is_some_and(|n| DISTINCT_RANGE.contains(&distinct_count(n, table.reltuples)))
        })
        .collect();
    if columns.is_empty() {
        return Ok(Outcome::NotApplicable);
    }
    let relation = relation(table);
    let sql = columns
        .iter()
        .map(|column| counts_branch(&relation, &column.name))
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    let rows = match read(steps, &sql, &[]).await? {
        Ok(rows) => rows,
        Err(reason) => return Ok(Outcome::Skipped(reason)),
    };
    let grouped = by_column(&rows)?;
    let mut findings = Vec::new();
    let mut left_out = Vec::new();
    for column in columns {
        let Some(rows) = grouped.get(&column.name) else {
            continue;
        };
        if rows.len() > MOST_VALUES {
            left_out.push(column.name.clone());
            continue;
        }
        let mut values = Vec::with_capacity(rows.len());
        for row in rows {
            values.push((row.get::<String>("value")?, row.get::<i64>("rows")?));
        }
        let found = misspellings(&values);
        if found.is_empty() {
            continue;
        }
        findings.push(Finding {
            check: Check::MisspelledValues,
            schema: table.schema.clone(),
            table: table.name.clone(),
            column: column.name.clone(),
            key: None,
            detail: Detail::Misspelled {
                values: found.len(),
                samples: found.into_iter().take(SHOWN).collect(),
            },
        });
    }
    Ok(Outcome::Ran { findings, left_out })
}

/// The distinct values of a column from the statistics. A negative `n_distinct` is a share of the
/// rows, so it is multiplied by the estimated number of rows.
fn distinct_count(n_distinct: f64, reltuples: f64) -> f64 {
    if n_distinct >= 0.0 {
        n_distinct
    } else {
        -n_distinct * reltuples.max(0.0)
    }
}

/// The counts of the values of one column, at most 1,001 of them, for the rows of `relation`.
fn counts_branch(relation: &str, column: &str) -> String {
    let value = format!("t.{}", quote_ident(column));
    format!(
        "(SELECT {name} AS column_name, {value}::text AS value, count(*) AS rows
            FROM {relation} t
           WHERE {value} IS NOT NULL
           GROUP BY {value}::text
           LIMIT {limit})",
        name = quote_literal(column),
        limit = MOST_VALUES + 1,
    )
}

/// The rare values that look like a common value, from the counts of the values of one column.
/// The result is sorted by value.
fn misspellings(values: &[(String, i64)]) -> Vec<Misspelling> {
    let total: i64 = values.iter().map(|(_, rows)| rows).sum();
    // The most common values come first, so that the choice of a common value is the same each time.
    let mut common: Vec<(&(String, i64), String)> = values
        .iter()
        .filter(|(_, rows)| rows * 100 >= total)
        .map(|counted| (counted, normal_form(&counted.0)))
        .collect();
    common.sort_by(|((a, a_rows), _), ((b, b_rows), _)| b_rows.cmp(a_rows).then_with(|| a.cmp(b)));
    let mut found = Vec::new();
    for (value, rows) in values {
        if rows * 1000 >= total {
            continue;
        }
        let normal = normal_form(value);
        let usual = common.iter().find(|(_, other)| {
            let longer = normal.chars().count().max(other.chars().count());
            digits(&normal).eq(digits(other)) && levenshtein(&normal, other) * 4 <= longer
        });
        if let Some(((usual, usual_rows), _)) = usual {
            found.push(Misspelling {
                value: value.clone(),
                rows: *rows,
                usual: usual.clone(),
                usual_rows: *usual_rows,
            });
        }
    }
    found.sort_by(|a, b| a.value.cmp(&b.value));
    found
}

/// A value with its white space collapsed and its case lowered.
fn normal_form(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// The digits of a value, in their order.
fn digits(value: &str) -> impl Iterator<Item = char> {
    value.chars().filter(|character| character.is_numeric())
}

/// The number of single-character changes that turn `a` into `b`.
fn levenshtein(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    let mut current = vec![0; b.len() + 1];
    for (row, a_char) in a.chars().enumerate() {
        current[0] = row + 1;
        for (column, b_char) in b.iter().enumerate() {
            let substitution = previous[column] + usize::from(a_char != *b_char);
            current[column + 1] = substitution
                .min(previous[column + 1] + 1)
                .min(current[column] + 1);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_edit_distance_counts_single_changes() {
        assert_eq!(levenshtein("", ""), 0);
        assert_eq!(levenshtein("abc", ""), 3);
        assert_eq!(levenshtein("", "abc"), 3);
        assert_eq!(levenshtein("shiped", "shipped"), 1);
        assert_eq!(levenshtein("kitten", "sitting"), 3);
        assert_eq!(levenshtein("café", "cafe"), 1);
    }

    #[test]
    fn distinct_values_come_from_the_statistics_or_the_row_count() {
        assert_eq!(distinct_count(3.0, 100.0), 3.0);
        assert_eq!(distinct_count(-0.5, 100.0), 50.0);
        assert_eq!(distinct_count(-0.5, -1.0), 0.0);
    }

    #[test]
    fn rare_values_that_look_like_common_ones_are_found() {
        let mut values = vec![
            ("shipped".to_owned(), 7_000),
            ("returned".to_owned(), 2_000),
            ("awaiting pickup".to_owned(), 900),
            ("shiped".to_owned(), 2),
            // Equal after the white space is collapsed and the case is lowered.
            ("awaiting  pickup".to_owned(), 1),
            // Rare, and nothing common looks like it.
            ("lost".to_owned(), 3),
        ];
        values.sort();
        let found = misspellings(&values);
        let shown: Vec<(&str, &str)> = found
            .iter()
            .map(|found| (found.value.as_str(), found.usual.as_str()))
            .collect();
        assert_eq!(
            shown,
            [
                ("awaiting  pickup", "awaiting pickup"),
                ("shiped", "shipped"),
            ]
        );
        assert_eq!(found[1].rows, 2);
        assert_eq!(found[1].usual_rows, 7_000);
    }

    #[test]
    fn values_that_differ_in_their_digits_are_not_misspellings() {
        let values = vec![
            ("version 1.2".to_owned(), 9_000),
            ("version 1.3".to_owned(), 2),
            // The digits are the same, and the word is not.
            ("versoin 1.2".to_owned(), 1),
        ];
        let found = misspellings(&values);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].value, "versoin 1.2");
    }

    #[test]
    fn a_value_that_is_not_rare_is_not_a_misspelling() {
        // 0.1% of 10,000 rows is 10 rows: 10 is not below it.
        let values = vec![
            ("paid".to_owned(), 9_000),
            ("pain".to_owned(), 990),
            ("paie".to_owned(), 10),
        ];
        assert!(misspellings(&values).is_empty());
    }
}
