//! `profile_table`: what the columns of a table contain.

use powview_core::admin::lookup::require_relation;
use powview_core::admin::profile::{
    ColumnProfile, Distinct, TableProfile, profile_exact, profile_from_statistics,
};
use powview_core::query::literal::{display_ident, display_name};
use powview_core::query::steps::Skipped;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::mcp::McpServer;
use crate::mcp::args::{ConnectionArg, DatabaseArg, MaxChars, TableArg};
use crate::mcp::call::{Answer, Caller, answer};
use crate::mcp::text::{Budget, Text, counted, escape, kind_word, number, percent, short};

/// The most characters of a value that a line shows.
const SHOWN_CHARS: usize = 60;

/// The arguments of `profile_table`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ProfileTableArgs {
    connection: ConnectionArg,
    database: Option<DatabaseArg>,
    table: TableArg,
    /// Set true to read and count every row instead of using PostgreSQL's statistics. Slow on a large table.
    exact: Option<bool>,
    max_chars: Option<MaxChars>,
}

#[tool_router(router = profile_table_router, vis = "pub(super)")]
impl McpServer {
    /// Summarize the contents of a table, one line per column: share of NULL, number of distinct values, range, and all values of a column that has only a few.
    #[tool(annotations(
        title = "Profile a table",
        read_only_hint = true,
        open_world_hint = false
    ))]
    async fn profile_table(
        &self,
        caller: Caller,
        Parameters(args): Parameters<ProfileTableArgs>,
    ) -> Answer {
        let budget = MaxChars::budget(args.max_chars);
        answer(budget, async {
            let table: &str = &args.table;
            let database = args.database.as_ref();
            let profile = if args.exact.unwrap_or(false) {
                self.read_steps(&caller, &args.connection, database, async |steps| {
                    let relation = require_relation(steps.connection(), table).await?;
                    profile_exact(steps, &relation).await
                })
                .await?
            } else {
                self.read(&caller, &args.connection, database, async |connection| {
                    let relation = require_relation(connection, table).await?;
                    profile_from_statistics(connection, &relation).await
                })
                .await?
            };
            Ok(profile_text(budget, &profile))
        })
        .await
    }
}

/// The status line, then one line for each column. A table without columns has the status only.
fn profile_text(budget: Budget, profile: &TableProfile) -> Text {
    let name = escape(&display_name(&profile.schema, &profile.table)).into_owned();
    let subject = format!("{name}{}", kind_word(profile.kind));
    let status = match (profile.exact, profile.rows, profile.analyzed) {
        (true, Some(rows), _) => format!(
            "{subject} {}, every row counted",
            counted(rows, "row", "rows")
        ),
        (true, None, _) => format!("{subject} rows not counted"),
        (false, Some(rows), true) => format!(
            "{subject} ~{}, from the statistics of PostgreSQL (exact: true counts every row)",
            counted(rows, "row", "rows")
        ),
        (false, _, _) => format!(
            "{subject} has no statistics yet; ANALYZE {name} creates them, or exact: true counts the rows"
        ),
    };
    let lines: Vec<String> = profile
        .columns
        .iter()
        .map(|column| column_line(column, profile.rows))
        .collect();
    let total = lines.len();
    budget.lines(&lines, |shown| {
        if shown < total {
            let words = ("column", "columns");
            format!("{status}; {}", budget.listed(shown, total, words, &[]))
        } else {
            status.clone()
        }
    })
}

/// The line of a column: its name, then its parts separated by `; `.
fn column_line(column: &ColumnProfile, rows: Option<i64>) -> String {
    let name = escape(&display_ident(&column.name)).into_owned();
    let text = match column.not_read {
        Some(Skipped::TimeLimit) => "not counted (time limit)".to_owned(),
        Some(Skipped::NotAllowed) => "permission denied".to_owned(),
        None => column_parts(column, rows),
    };
    format!("{name}: {text}")
}

/// The parts that say what a column contains, in this order: NULLs, uniqueness or the count of
/// values, the values or the range.
fn column_parts(column: &ColumnProfile, rows: Option<i64>) -> String {
    if rows == Some(0) {
        return "no rows".to_owned();
    }
    if column.null_share.is_some_and(|share| share >= 1.0) {
        return "always null".to_owned();
    }
    let mut parts = Vec::new();
    if let Some(share) = column.null_share.filter(|share| *share > 0.0) {
        parts.push(format!("{} null", percent(share)));
    }
    if let [(value, _)] = column.common.as_slice() {
        parts.push(format!("always {}", shown(value)));
    } else {
        if column.unique {
            parts.push("unique".to_owned());
        } else if column.common.is_empty()
            && let Some(distinct) = column.distinct
        {
            parts.push(distinct_text(distinct));
        }
        if !column.common.is_empty() {
            let values: Vec<String> = column
                .common
                .iter()
                .map(|(value, share)| format!("{} {}", shown(value), percent(*share)))
                .collect();
            parts.push(format!(
                "{}: {}",
                counted(column.common.len(), "value", "values"),
                values.join(", ")
            ));
        } else if let (Some(low), Some(high)) = (&column.low, &column.high)
            && !(long_text(&column.type_name) && (is_long(low) || is_long(high)))
        {
            parts.push(format!("{} to {}", shown(low), shown(high)));
        }
    }
    if parts.is_empty() {
        return if column.null_share.is_none() {
            "no statistics".to_owned()
        } else {
            "no summary".to_owned()
        };
    }
    parts.join("; ")
}

/// The number of distinct values, from an estimate or a count.
fn distinct_text(distinct: Distinct) -> String {
    match distinct {
        Distinct::Estimate(count) => format!("~{} distinct", number(count)),
        Distinct::Count(count) => format!("{} distinct", number(count)),
    }
}

/// A value of the database in a line, cut at [`SHOWN_CHARS`] characters.
fn shown(value: &str) -> String {
    short(value, SHOWN_CHARS)
}

/// Whether a value is longer than a line shows.
fn is_long(value: &str) -> bool {
    value.chars().count() > SHOWN_CHARS
}

/// Whether a type holds text of any length, whose range says little when a bound is long.
fn long_text(type_name: &str) -> bool {
    let base = type_name
        .split_once('(')
        .map_or(type_name, |(base, _)| base);
    matches!(base, "text" | "character varying" | "jsonb" | "bytea")
}
