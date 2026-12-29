//! Odd numbers: values far outside the usual range of their column, and rare negative numbers.
//!
//! The columns are numbers that are not part of a key, not referenced by a foreign key, and not
//! named `…_id`. The usual range comes from the histogram bounds of the statistics, on a
//! logarithmic scale. A value is far out when it is beyond both of these limits:
//!
//! - 3 times the distance between the quartiles, counted from the quartile. Alone, this limit also
//!   takes ordinary values: amounts that are spread evenly from 0, or that have a long tail.
//! - The place where the tail of the column ends, see [`tail_length`]. Alone, this one takes the
//!   rare large orders of a column that is nearly always small.
//!
//! Only values above 0 can be far out at the bottom. A column where more than 1% of the values are
//! far out does not fit the rule, and is left out, and so is a column with fewer than 100 different
//! values besides its common ones. Negative numbers are reported on their own when they are below
//! 0.1% of the values.

use postgres_types::{ToSql, Type};

use super::{Column, Detail, Finding, Kind, Outcome, Table, by_column, key_sql};
use super::{read, relation, samples};
use crate::admin::data_checks::Check;
use crate::admin::error::AdminError;
use crate::query::literal::{quote_ident, quote_literal};
use crate::query::steps::Steps;

/// How many ordinary values a column is expected to have beyond the end of its tail: one in twenty
/// columns has one.
const EXPECTED_BEYOND: f64 = 0.05;

/// Runs the far-outside check on one table.
pub(super) async fn far(steps: &mut Steps<'_>, table: &Table) -> Result<Outcome, AdminError> {
    let columns = plain_numbers(table);
    if columns.is_empty() {
        return Ok(Outcome::NotApplicable);
    }
    if !table.has_statistics() {
        return Ok(Outcome::NoStatistics);
    }
    let ranges: Vec<(&Column, f64, f64)> = columns
        .into_iter()
        .filter_map(|column| {
            let (low, high) = usual_range(column.bounds.as_deref()?, table.reltuples)?;
            Some((column, low, high))
        })
        .collect();
    if ranges.is_empty() {
        return Ok(Outcome::NotApplicable);
    }
    let limits: Vec<f64> = ranges
        .iter()
        .flat_map(|(_, low, high)| [*low, *high])
        .collect();
    let params: Vec<(&(dyn ToSql + Sync), Type)> = limits
        .iter()
        .map(|limit| (limit as &(dyn ToSql + Sync), Type::FLOAT8))
        .collect();
    let relation = relation(table);
    let key = key_sql(table);
    let sql = ranges
        .iter()
        .enumerate()
        .map(|(index, (column, _, _))| {
            far_branch(&relation, &key, column, 2 * index + 1, 2 * index + 2)
        })
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    let rows = match read(steps, &sql, &params).await? {
        Ok(rows) => rows,
        Err(reason) => return Ok(Outcome::Skipped(reason)),
    };
    let grouped = by_column(&rows)?;
    let mut findings = Vec::new();
    for (column, low, high) in ranges {
        let Some(rows) = grouped.get(&column.name) else {
            continue;
        };
        findings.push(Finding {
            check: Check::OddValues,
            schema: table.schema.clone(),
            table: table.name.clone(),
            column: column.name.clone(),
            key: table.primary_key.clone(),
            detail: Detail::FarOutside {
                values: rows[0].get("total")?,
                above: rows[0].get("above")?,
                low,
                high,
                samples: samples(rows)?,
            },
        });
    }
    Ok(Outcome::Ran {
        findings,
        left_out: Vec::new(),
    })
}

/// Runs the negative-amounts check on one table.
pub(super) async fn negative(steps: &mut Steps<'_>, table: &Table) -> Result<Outcome, AdminError> {
    let columns = plain_numbers(table);
    if columns.is_empty() {
        return Ok(Outcome::NotApplicable);
    }
    let relation = relation(table);
    let key = key_sql(table);
    let sql = columns
        .iter()
        .map(|column| negative_branch(&relation, &key, &column.name))
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    let rows = match read(steps, &sql, &[]).await? {
        Ok(rows) => rows,
        Err(reason) => return Ok(Outcome::Skipped(reason)),
    };
    let grouped = by_column(&rows)?;
    let mut findings = Vec::new();
    for column in columns {
        let Some(rows) = grouped.get(&column.name) else {
            continue;
        };
        findings.push(Finding {
            check: Check::NegativeAmounts,
            schema: table.schema.clone(),
            table: table.name.clone(),
            column: column.name.clone(),
            key: table.primary_key.clone(),
            detail: Detail::Negative {
                values: rows[0].get("total")?,
                filled: rows[0].get("filled")?,
                samples: samples(rows)?,
            },
        });
    }
    Ok(Outcome::Ran {
        findings,
        left_out: Vec::new(),
    })
}

/// The number columns that the checks look at.
fn plain_numbers(table: &Table) -> Vec<&Column> {
    table
        .columns
        .iter()
        .filter(|column| {
            column.kind.is_number()
                && !column.in_key
                && !column.referenced
                && !is_id_name(&column.name)
        })
        .collect()
}

/// Whether a column is named like a reference: `…_id` or `…Id`.
fn is_id_name(name: &str) -> bool {
    name.ends_with("_id") || name.ends_with("Id")
}

/// The usual range of a column with `rows` rows from its histogram bounds: the lowest and the
/// highest value that are not far out. A column that reaches 0 has no lower limit. None when the
/// column does not fit the rule: it needs 100 parts, a first quartile above 0, and a third quartile
/// above the first.
fn usual_range(bounds: &[f64], rows: f64) -> Option<(f64, f64)> {
    let parts = bounds.len().checked_sub(1).filter(|parts| *parts >= 100)?;
    let at = |percent: usize| bounds[parts * percent / 100];
    if !(at(25) > 0.0 && at(75) > at(25) && at(75).is_finite()) {
        return None;
    }
    let log = |percent: usize| at(percent).ln();
    let spread = log(75) - log(25);
    let low = if at(1) > 0.0 {
        let tail = tail_length([log(25), log(8), log(1)], rows);
        (log(25) - 3.0 * spread).min(log(1) - tail).exp()
    } else {
        0.0
    };
    let tail = tail_length([log(75), log(92), log(99)], rows);
    let high = (log(75) + 3.0 * spread).max(log(99) + tail).exp();
    Some((low, high))
}

/// How far a tail goes on beyond the outer 1% of the values. `bounds` are the logarithms of the
/// values that cut off 25%, 8% and 1% of the column on that side.
///
/// The distance of a value from the middle grows with a power of `ln(1 / share)`, where `share` is
/// the part of the column beyond the value. The power is the shape of the tail: 1 for amounts that
/// are spread evenly from 0, about 0.4 for prices with a normal distribution of their logarithms.
/// `ln(1 / share)` grows by the same factor from 25% to 8% and from 8% to 1%, so the two distances
/// between the bounds give the power. The tail ends where [`EXPECTED_BEYOND`] ordinary values are
/// expected, which depends on the number of rows.
fn tail_length(bounds: [f64; 3], rows: f64) -> f64 {
    let [quartile, middle, outer] = bounds;
    let first = (middle - quartile).abs();
    let second = (outer - middle).abs();
    let depth = |share: f64| (1.0 / share).ln();
    let step = (depth(0.01) / depth(0.25)).sqrt();
    // A power of 0 divides by zero below, and a tail that ends at once has a power below 0.
    let power = ((second / first).ln() / step.ln()).max(0.01);
    // Fewer than 100 rows have no value that is rarer than 1%.
    let end = depth(EXPECTED_BEYOND / rows.max(100.0)) / depth(0.01);
    second * (end.powf(power) - 1.0) / (1.0 - step.powf(-power))
}

/// The rows of one column with far-out values: the count, how many are above the range, the count
/// of the values, and three of the far-out values. The column is left out when more than 1% of
/// its values are far out. `low` and `high` are the parameters `$low` and `$high`.
fn far_branch(relation: &str, key: &str, column: &Column, low: usize, high: usize) -> String {
    let value = format!("t.{}", quote_ident(&column.name));
    // NaN compares greater than every number, so it is left out before the comparison. The limits
    // are floating point numbers. PostgreSQL would convert each `numeric` value to compare it with
    // them, which takes more than twice as long as converting the limits once.
    let (present, limit) = if column.kind == Kind::Numeric {
        (
            format!("{value} IS NOT NULL AND {value} <> 'NaN'"),
            "::numeric",
        )
    } else {
        (format!("{value} IS NOT NULL"), "")
    };
    let above = format!("{value} > ${high}{limit}");
    let far = format!("({above} OR ({value} > 0 AND {value} < ${low}{limit}))");
    format!(
        "(WITH counts AS (
            SELECT count(*) FILTER (WHERE {far}) AS total,
                   count(*) FILTER (WHERE {above}) AS above,
                   count(*) AS filled
              FROM {relation} t WHERE {present})
        SELECT {name} AS column_name, counts.total, counts.above, counts.filled, shown.value, shown.key
          FROM counts
          CROSS JOIN LATERAL (
            SELECT {value}::text AS value, {key} AS key
              FROM {relation} t WHERE {present} AND {far} LIMIT 3) shown
         WHERE counts.total > 0 AND counts.total * 100 <= counts.filled)",
        name = quote_literal(&column.name),
    )
}

/// The rows of one column with rare negative values: the count, the count of the values, and three
/// of the negative values. The column is left out when 0.1% or more of its values are negative.
fn negative_branch(relation: &str, key: &str, column: &str) -> String {
    let value = format!("t.{}", quote_ident(column));
    format!(
        "(WITH counts AS (
            SELECT count(*) FILTER (WHERE {value} < 0) AS total, count(*) AS filled
              FROM {relation} t WHERE {value} IS NOT NULL)
        SELECT {name} AS column_name, counts.total, counts.filled, shown.value, shown.key
          FROM counts
          CROSS JOIN LATERAL (
            SELECT {value}::text AS value, {key} AS key FROM {relation} t WHERE {value} < 0 LIMIT 3) shown
         WHERE counts.total > 0 AND counts.total < 0.001 * counts.filled)",
        name = quote_literal(column),
    )
}

#[cfg(test)]
mod tests {
    use super::usual_range;

    /// The 101 histogram bounds of a column with the quantile function `value`.
    fn histogram(value: impl Fn(f64) -> f64) -> Vec<f64> {
        (0..=100)
            .map(|part| value(f64::from(part) / 100.0))
            .collect()
    }

    /// 8% is close to the middle of the tail, not exactly on it, so the results are a little off.
    fn assert_near(value: f64, expected: f64) {
        assert!(
            (value / expected - 1.0).abs() < 0.05,
            "{value} is not near {expected}"
        );
    }

    #[test]
    fn a_short_tail_ends_at_three_times_the_distance_between_the_quartiles() {
        // From 100 to 200: the quartiles are 125 and 175.
        let bounds = histogram(|part| 100.0 + 100.0 * part);
        let (low, high) = usual_range(&bounds, 20_000.0).expect("the rule fits");
        assert_near(low, 125.0 / 1.4_f64.powi(3));
        assert_near(high, 175.0 * 1.4_f64.powi(3));
    }

    #[test]
    fn a_long_tail_ends_where_no_ordinary_value_is_expected() {
        for rows in [1_000.0, 20_000.0, 3_000_000.0] {
            // Spread evenly from 0: the share of the values below a value is the value.
            let (low, _) = usual_range(&histogram(|part| part), rows).expect("the rule fits");
            assert_near(low * rows, 0.05);
            // Pareto: the share of the values above a value is 1 / value.
            let bounds = histogram(|part| 1.0 / (1.0 - part.min(0.999)));
            let (_, high) = usual_range(&bounds, rows).expect("the rule fits");
            assert_near(rows / high, 0.05);
        }
    }

    #[test]
    fn a_column_that_reaches_zero_has_no_lower_limit() {
        for lowest in [0.0, -5.0] {
            for share in [0.02, 0.1] {
                let bounds = histogram(|part| if part < share { lowest } else { 1.0 + part });
                let (low, high) = usual_range(&bounds, 20_000.0).expect("the rule fits");
                assert_eq!(low, 0.0);
                assert!(high > 2.0 && high.is_finite(), "{high}");
            }
        }
    }

    #[test]
    fn a_column_that_does_not_fit_the_rule_is_left_out() {
        assert_eq!(usual_range(&[], 20_000.0), None);
        // Too few different values.
        assert_eq!(usual_range(&[1.0, 2.0, 3.0, 4.0, 5.0], 20_000.0), None);
        // The logarithm of 0 or less does not exist.
        assert_eq!(usual_range(&histogram(|part| part - 0.5), 20_000.0), None);
        // No distance between the quartiles.
        assert_eq!(usual_range(&histogram(|_| 5.0), 20_000.0), None);
        for end in [f64::NAN, f64::INFINITY] {
            let bounds = histogram(|part| if part > 0.7 { end } else { 1.0 + part });
            assert_eq!(usual_range(&bounds, 20_000.0), None);
        }
    }

    #[test]
    fn only_numbers_that_are_not_keys_or_references_are_checked() {
        assert!(super::is_id_name("customer_id"));
        assert!(super::is_id_name("customerId"));
        assert!(!super::is_id_name("total"));
    }
}
