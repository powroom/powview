//! `compare_data`: the rows of a table that differ between two databases.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use powview_core::auth::audit::AuditSource;
use powview_core::query::compare_data::{self as compare, Keys, TableComparison};
use powview_core::query::execute::elapsed_milliseconds;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::http::error::ApiError;
use crate::mcp::McpServer;
use crate::mcp::args::{ConnectionArg, DatabaseArg, MaxChars, TableArg};
use crate::mcp::call::{Answer, Caller, answer};
use crate::mcp::text::{Budget, Text, column_refs, counted, escape, names_list, number};
use crate::routes::v1::access::{Ran, SqlCall, SqlTarget, run_audited};

/// One side of a comparison.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Side {
    connection: ConnectionArg,
    database: Option<DatabaseArg>,
}

/// The arguments of `compare_data`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CompareDataArgs {
    /// The table to compare. It has the same name on both sides.
    table: TableArg,
    left: Side,
    right: Side,
    /// Compare only these rows: a condition as after WHERE, such as `created_at >= '2026-01-01'`.
    #[serde(rename = "where")]
    condition: Option<String>,
    max_chars: Option<MaxChars>,
}

#[tool_router(router = compare_data_router, vis = "pub(super)")]
impl McpServer {
    /// Compare the rows of one table between two connections or databases: how many differ or are missing on one side, with sample keys.
    #[tool(annotations(title = "Compare data", read_only_hint = true, open_world_hint = false))]
    async fn compare_data(
        &self,
        caller: Caller,
        Parameters(args): Parameters<CompareDataArgs>,
    ) -> Answer {
        let budget = MaxChars::budget(args.max_chars);
        answer(budget, async {
            if args
                .condition
                .as_deref()
                .is_some_and(|condition| condition.trim().is_empty())
            {
                return Err(ApiError::bad_request(
                    "`where` is empty. Leave it out to compare every row.",
                ));
            }
            let comparison = self.compare(&caller, &args).await?;
            Ok(comparison_text(budget, &comparison))
        })
        .await
    }
}

impl McpServer {
    /// Compares the table on both sides. The left side is one audited call, and the right side is
    /// a call nested in it, so each side has its own audit entry. The comparison runs inside the
    /// right side's call, where both connections are open.
    async fn compare(
        &self,
        caller: &Caller,
        args: &CompareDataArgs,
    ) -> Result<TableComparison, ApiError> {
        let table = String::from(&*args.table);
        let condition = args.condition.clone();
        let words = match &condition {
            Some(condition) => format!("compare_data {table} WHERE {condition}"),
            None => format!("compare_data {table}"),
        };
        let left_call = SqlCall {
            connection: String::from(&*args.left.connection),
            database: args.left.database.as_deref().map(String::from),
            write: false,
            sql: words.clone(),
        };
        let right_call = SqlCall {
            connection: String::from(&*args.right.connection),
            database: args.right.database.as_deref().map(String::from),
            write: false,
            sql: words,
        };
        // An error before a side's work starts is about its connection. An error from the work
        // already names its side, so it is not named twice.
        let left_started = Arc::new(AtomicBool::new(false));
        let left_flag = Arc::clone(&left_started);
        let state = self.state.clone();
        let principal = caller.0.clone();
        let outcome = run_audited(
            &self.state,
            &caller.0,
            AuditSource::Mcp,
            left_call,
            move |left| async move {
                left_flag.store(true, Ordering::SeqCst);
                let right_started = Arc::new(AtomicBool::new(false));
                let right_flag = Arc::clone(&right_started);
                let started = Instant::now();
                let nested = run_audited(
                    &state,
                    &principal,
                    AuditSource::Mcp,
                    right_call,
                    move |right| async move {
                        right_flag.store(true, Ordering::SeqCst);
                        let started = Instant::now();
                        let value =
                            compare_targets(&left, &right, &table, condition.as_deref()).await?;
                        Ok(Ran {
                            row_count: None,
                            duration_ms: elapsed_milliseconds(started),
                            value,
                        })
                    },
                )
                .await;
                match nested {
                    Ok(value) => Ok(Ran {
                        row_count: None,
                        duration_ms: elapsed_milliseconds(started),
                        value,
                    }),
                    Err(error) if right_started.load(Ordering::SeqCst) => Err(error),
                    Err(error) => Err(error.about("right")),
                }
            },
        )
        .await;
        outcome.map_err(|error| {
            if left_started.load(Ordering::SeqCst) {
                error
            } else {
                error.about("left")
            }
        })
    }
}

/// Compares the table through two open targets. Each connection is given back at the end.
async fn compare_targets(
    left: &SqlTarget,
    right: &SqlTarget,
    table: &str,
    condition: Option<&str>,
) -> Result<TableComparison, ApiError> {
    if left.connection.id == right.connection.id
        && left.pooled.pool().options().database == right.pooled.pool().options().database
    {
        return Err(ApiError::bad_request(
            "compare_data compares a table with itself. Name another connection or database for the right side.",
        ));
    }
    let mut left_connection = left
        .pooled
        .pool()
        .get()
        .await
        .map_err(|error| ApiError::from(error).about("left"))?;
    let mut right_connection = right
        .pooled
        .pool()
        .get()
        .await
        .map_err(|error| ApiError::from(error).about("right"))?;
    let result = compare::compare_tables(
        &mut left_connection,
        &mut right_connection,
        table,
        condition,
    )
    .await
    .map_err(comparison_error);
    left_connection.release();
    right_connection.release();
    result
}

/// The failure of a comparison as an answer: a side's failure names the side.
fn comparison_error(error: compare::CompareError) -> ApiError {
    match error {
        compare::CompareError::Side(side, error) => ApiError::from(*error).about(side.name()),
        compare::CompareError::Refused(message) => ApiError::bad_request(message),
    }
}

/// The differences of a comparison, or that the rows are the same.
fn comparison_text(budget: Budget, comparison: &TableComparison) -> Text {
    let table = escape(&comparison.table);
    let at_least = comparison.differ.at_least;
    let differs = comparison.differ.count > 0
        || comparison.only_left.count > 0
        || comparison.only_right.count > 0;
    let mut lines = Vec::new();
    let status = if differs || at_least {
        let mut parts = Vec::new();
        if comparison.differ.count > 0 {
            parts.push(differing_rows(comparison.differ.count));
        }
        if comparison.only_left.count > 0 {
            parts.push(format!(
                "{} only in left",
                number(comparison.only_left.count)
            ));
        }
        if comparison.only_right.count > 0 {
            parts.push(format!(
                "{} only in right",
                number(comparison.only_right.count)
            ));
        }
        if parts.is_empty() {
            parts.push("0 rows differ".to_owned());
        }
        let prefix = if at_least { "at least " } else { "" };
        let note = if at_least {
            "; not all differing rows were read: compare a part with where"
        } else {
            ""
        };
        lines.extend(sample_lines(comparison));
        format!(
            "{table}: {prefix}{}, of {} and {} rows{note}",
            parts.join(", "),
            number(comparison.left_rows),
            number(comparison.right_rows),
        )
    } else {
        format!(
            "{table}: the same {} on both sides ({} compared)",
            counted(comparison.left_rows, "row", "rows"),
            counted(comparison.compared_columns.len(), "column", "columns"),
        )
    };
    lines.extend(column_lines(comparison));
    budget.lines(&lines, |shown| {
        format!("{status}{}", budget.lines_note(shown, lines.len()))
    })
}

/// The count of rows that differ, as a phrase.
fn differing_rows(count: u64) -> String {
    if count == 1 {
        "1 row differs".to_owned()
    } else {
        format!("{} rows differ", number(count))
    }
}

/// One line for each kind of difference that has rows, with its first keys.
fn sample_lines(comparison: &TableComparison) -> Vec<String> {
    let kinds = [
        ("differ", &comparison.differ),
        ("only in left", &comparison.only_left),
        ("only in right", &comparison.only_right),
    ];
    kinds
        .into_iter()
        .filter(|(_, keys)| keys.count > 0)
        .map(|(label, keys)| sample_line(label, keys, &comparison.key))
        .collect()
}

/// The line of one kind of difference: its label, the names of the key, and the first keys.
fn sample_line(label: &str, keys: &Keys, key: &[String]) -> String {
    let listed = if keys.count > keys.samples.len() as u64 {
        format!(" (first {})", keys.samples.len())
    } else {
        String::new()
    };
    let values: Vec<String> = keys
        .samples
        .iter()
        .map(|sample| key_value(sample))
        .collect();
    format!(
        "{label}{listed}: {} {}",
        column_refs(key),
        values.join(", ")
    )
}

/// The values of one key: `17`, or `(17, 1)` for a key of several columns.
fn key_value(values: &[String]) -> String {
    let values: Vec<String> = values
        .iter()
        .map(|value| escape(value).into_owned())
        .collect();
    match values.as_slice() {
        [value] => value.clone(),
        _ => format!("({})", values.join(", ")),
    }
}

/// The lines of the columns that only one side has, which are not compared.
fn column_lines(comparison: &TableComparison) -> Vec<String> {
    let mut lines = Vec::new();
    if !comparison.only_left_columns.is_empty() {
        lines.push(format!(
            "not compared, only in left: {}",
            names_list(&comparison.only_left_columns)
        ));
    }
    if !comparison.only_right_columns.is_empty() {
        lines.push(format!(
            "not compared, only in right: {}",
            names_list(&comparison.only_right_columns)
        ));
    }
    lines
}
