//! Unusual days: a day with far fewer or far more rows than the same weekday in the weeks around it.
//!
//! The day column is the first column, in this order of names, that is a `timestamptz`,
//! `timestamp` or `date`. The table needs statistics and at least 1,000 estimated rows. Days are
//! counted in UTC, and a day without rows counts 0. Each day is compared with the median of the
//! same weekday in the 8 weeks around it (28 days on each side), and at least 4 of those days must
//! lie inside the range of the data. A day is unusual when its count is below half or above twice
//! the median, and the difference is more than 4 times the square root of the median, which counts as
//! at least 1. So a few rows on a weekday that usually has none are not unusual. The first day and
//! the last day are not judged, because they can be partial. A day at one end that is more than 28
//! days away from every other day with rows, such as 0001-01-01, does not count for the range.

use std::collections::HashMap;

use chrono::{NaiveDate, TimeDelta};

use super::{Column, Detail, Finding, Kind, Outcome, Table, read, relation};
use crate::admin::data_checks::{Check, UnusualDay};
use crate::admin::error::AdminError;
use crate::query::literal::quote_ident;
use crate::query::steps::Steps;

/// The names of the day column, in the order they are looked for.
const DAY_NAMES: [&str; 10] = [
    "created_at",
    "created",
    "createdAt",
    "inserted_at",
    "ordered_at",
    "placed_at",
    "occurred_at",
    "date",
    "day",
    "timestamp",
];
/// The fewest estimated rows of a table that is looked at.
const MIN_ROWS: f64 = 1_000.0;
/// The weeks on each side of a day that it is compared with.
const WEEKS: i32 = 4;
/// The fewest days of the same weekday in the weeks around a day that are needed to judge it.
const MIN_NEIGHBOURS: usize = 4;

/// A day and its rows.
#[derive(Debug)]
struct Day {
    /// The days since [`Day::ZERO`]. Two days with the same weekday differ by a multiple of 7.
    number: i32,
    /// The number of rows.
    rows: i64,
}

impl Day {
    /// The day with the number 0, as [`counts_sql`] counts them.
    const ZERO: NaiveDate = NaiveDate::from_ymd_opt(2000, 1, 1).expect("a day of the calendar");

    /// The date of the day. PostgreSQL has dates up to the year 5874897, and `None` is a day after
    /// the year 262142, the last one that [`NaiveDate`] has.
    fn date(&self) -> Option<NaiveDate> {
        Self::ZERO.checked_add_signed(TimeDelta::days(self.number.into()))
    }
}

/// Runs the check on one table.
pub(super) async fn run(steps: &mut Steps<'_>, table: &Table) -> Result<Outcome, AdminError> {
    let Some(column) = day_column(table) else {
        return Ok(Outcome::NotApplicable);
    };
    if !table.has_statistics() {
        return Ok(Outcome::NoStatistics);
    }
    if table.reltuples < MIN_ROWS {
        return Ok(Outcome::NotApplicable);
    }
    let relation = relation(table);
    let sql = counts_sql(&relation, column);
    let rows = match read(steps, &sql, &[]).await? {
        Ok(rows) => rows,
        Err(reason) => return Ok(Outcome::Skipped(reason)),
    };
    let mut counted = Vec::with_capacity(rows.len());
    for row in &rows {
        counted.push(Day {
            number: row.get("number")?,
            rows: row.get("n")?,
        });
    }
    let days = unusual_days(&counted);
    let findings = if days.is_empty() {
        Vec::new()
    } else {
        vec![Finding {
            check: Check::UnusualDays,
            schema: table.schema.clone(),
            table: table.name.clone(),
            column: column.name.clone(),
            key: table.primary_key.clone(),
            detail: Detail::UnusualDays { days },
        }]
    };
    Ok(Outcome::Ran {
        findings,
        left_out: Vec::new(),
    })
}

/// The day column of the table: the first of [`DAY_NAMES`] that is a date or a timestamp.
fn day_column(table: &Table) -> Option<&Column> {
    DAY_NAMES.iter().find_map(|name| {
        table.columns.iter().find(|column| {
            column.name == *name
                && matches!(
                    column.kind,
                    Kind::Date | Kind::Timestamp | Kind::TimestampTz
                )
        })
    })
}

/// The rows per day in UTC, in the order of the days: the `number` of the day and `n`.
///
/// Only the days with rows and the days that are compared with them are returned, between the first
/// and the last day of the data. One date far away from the others would otherwise return every day
/// of thousands of years.
fn counts_sql(relation: &str, column: &Column) -> String {
    let value = format!("t.{}", quote_ident(&column.name));
    let day = match column.kind {
        Kind::TimestampTz => format!("({value} AT TIME ZONE 'UTC')::date"),
        _ => format!("{value}::date"),
    };
    format!(
        "WITH per_day AS (
            SELECT number, count(*) AS n
              FROM (SELECT {day} - DATE '{zero}' AS number FROM {relation} t
                     WHERE {value} IS NOT NULL AND {value} > '-infinity' AND {value} < 'infinity') x
             GROUP BY number),
         days AS (
            SELECT DISTINCT p.number + 7 * week AS number
              FROM per_day p CROSS JOIN generate_series(-{WEEKS}, {WEEKS}) week
             WHERE p.number + 7 * week BETWEEN (SELECT min(number) FROM per_day)
                                           AND (SELECT max(number) FROM per_day))
        SELECT days.number, COALESCE(per_day.n, 0)::int8 AS n
          FROM days LEFT JOIN per_day ON per_day.number = days.number
         ORDER BY days.number",
        zero = Day::ZERO,
    )
}

/// The days that are unusual, from the days of [`counts_sql`] in their order.
fn unusual_days(days: &[Day]) -> Vec<UnusualDay> {
    let Some((first, last)) = range(days) else {
        return Vec::new();
    };
    let rows_of: HashMap<i32, i64> = days.iter().map(|day| (day.number, day.rows)).collect();
    let mut unusual = Vec::new();
    for day in days {
        if day.number <= first || day.number >= last {
            continue;
        }
        let neighbours: Vec<f64> = (-WEEKS..=WEEKS)
            .filter(|week| *week != 0)
            .map(|week| day.number + 7 * week)
            .filter(|number| (first..=last).contains(number))
            // A day that was not returned has no rows.
            .map(|number| rows_of.get(&number).copied().unwrap_or(0) as f64)
            .collect();
        if neighbours.len() < MIN_NEIGHBOURS {
            continue;
        }
        let usual = median(neighbours);
        let count = day.rows as f64;
        let far = count < 0.5 * usual || count > 2.0 * usual;
        if far
            && (count - usual).abs() > 4.0 * usual.max(1.0).sqrt()
            && let Some(date) = day.date()
        {
            unusual.push(UnusualDay {
                day: date,
                rows: day.rows,
                usual,
            });
        }
    }
    unusual
}

/// The first and the last day of the data, without the days at the ends that are far away from every
/// other day with rows.
fn range(days: &[Day]) -> Option<(i32, i32)> {
    let with_rows: Vec<i32> = days
        .iter()
        .filter(|day| day.rows > 0)
        .map(|day| day.number)
        .collect();
    let mut near = with_rows
        .windows(2)
        .filter(|pair| pair[0] + 7 * WEEKS >= pair[1])
        .map(|pair| (pair[0], pair[1]));
    let (first, second) = near.next()?;
    let last = near.next_back().map_or(second, |(_, last)| last);
    Some((first, last))
}

/// The median of some numbers: the middle one, or the mean of the two middle ones.
fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    if values.len() % 2 == 1 {
        values[middle]
    } else {
        (values[middle - 1] + values[middle]) / 2.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Consecutive days with the given counts, from [`Day::ZERO`] on.
    fn series(counts: &[i64]) -> Vec<Day> {
        (0..)
            .zip(counts)
            .map(|(number, rows)| Day {
                number,
                rows: *rows,
            })
            .collect()
    }

    #[test]
    fn the_median_is_the_middle_value_or_the_mean_of_the_two_middle_ones() {
        assert_eq!(median(vec![3.0, 1.0, 2.0]), 2.0);
        assert_eq!(median(vec![4.0, 1.0, 3.0, 2.0]), 2.5);
        assert_eq!(median(vec![7.0]), 7.0);
    }

    #[test]
    fn a_day_with_no_rows_in_a_busy_week_is_unusual() {
        // A weekly pattern of 100 rows, with 0 on the 30th day.
        let mut counts: Vec<i64> = (0..60)
            .map(|day| if day % 7 >= 5 { 30 } else { 100 })
            .collect();
        counts[30] = 0;
        let days = unusual_days(&series(&counts));
        assert_eq!(
            days,
            [UnusualDay {
                day: NaiveDate::from_ymd_opt(2000, 1, 31).expect("a date"),
                rows: 0,
                usual: 100.0,
            }]
        );
    }

    #[test]
    fn the_first_and_the_last_day_are_not_judged() {
        let mut counts: Vec<i64> = vec![100; 60];
        counts[0] = 0;
        counts[59] = 0;
        assert!(unusual_days(&series(&counts)).is_empty());
    }

    #[test]
    fn a_small_difference_is_not_unusual_even_when_it_is_a_large_ratio() {
        // The usual count is 2. Zero days are far below half of it, but the difference is 2,
        // which is not more than 4 times the square root of 2.
        let counts: Vec<i64> = (0..60)
            .map(|day| if day % 7 == 6 { 0 } else { 2 })
            .collect();
        assert!(unusual_days(&series(&counts)).is_empty());
    }

    #[test]
    fn a_few_rows_on_a_weekday_that_has_none_are_not_unusual() {
        let mut counts: Vec<i64> = (0..60)
            .map(|day| if day % 7 >= 5 { 0 } else { 100 })
            .collect();
        counts[26] = 4;
        assert!(unusual_days(&series(&counts)).is_empty());
        counts[26] = 5;
        assert_eq!(unusual_days(&series(&counts)).len(), 1);
    }

    #[test]
    fn a_day_needs_four_neighbours_of_its_weekday() {
        // The first days of the data have fewer than four weeks around them to compare with.
        let mut counts = vec![100_i64; 12];
        counts[5] = 0;
        assert!(unusual_days(&series(&counts)).is_empty());
    }

    #[test]
    fn a_launch_in_the_middle_of_the_data_does_not_flag_its_days() {
        // 2.5 times as many rows from day 60 on, with 60 days on each side of it. The weeks around
        // a day then hold as many days from each level, and the median lies between the two.
        let counts: Vec<i64> = (0..120)
            .map(|day| if day < 60 { 100 } else { 250 })
            .collect();
        assert!(unusual_days(&series(&counts)).is_empty());
    }

    #[test]
    fn days_without_rows_need_not_be_returned() {
        // The weekdays 5 and 6 have no rows, and one of them has 40.
        let mut counts: Vec<i64> = (0..60)
            .map(|day| if day % 7 >= 5 { 0 } else { 100 })
            .collect();
        counts[26] = 40;
        let mut days = series(&counts);
        days.retain(|day| day.rows > 0);
        let unusual = unusual_days(&days);
        assert_eq!(unusual.len(), 1, "{unusual:?}");
        assert_eq!((unusual[0].rows, unusual[0].usual), (40, 0.0));
    }

    #[test]
    fn a_date_far_away_does_not_count_for_the_range() {
        // The first day of the year 1.
        let mut days = vec![Day {
            number: -730_119,
            rows: 500,
        }];
        // The days before the first one are compared with it, so they are returned with 0 rows.
        days.extend((-28..0).map(|number| Day { number, rows: 0 }));
        days.extend(series(&[100; 60]));
        // The last day of the year 9999.
        days.push(Day {
            number: 2_921_939,
            rows: 3,
        });
        let ends = [&days[0], &days[days.len() - 1]].map(|day| day.date().expect("a date"));
        assert_eq!(
            ends.map(|day| day.to_string()),
            ["0001-01-01", "9999-12-31"]
        );
        assert!(unusual_days(&days).is_empty());
        // The first and the last day of the others are the ends of the range.
        assert_eq!(range(&days), Some((0, 59)));
    }

    #[test]
    fn one_day_has_no_range() {
        assert_eq!(range(&series(&[100])), None);
        assert!(unusual_days(&series(&[])).is_empty());
    }
}
