//! `compare_baseline`: what changed in the query statistics since a point in time.

use std::fmt::Write as _;

use powview_core::admin::query_stats::{statement_stats, table_stats};
use powview_core::query::literal::display_name;
use powview_core::saved::baselines::{
    Baseline, BaselineError, Change, Comparison, Reset, TableChange, compare,
};
use powview_core::time::Timestamp;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::http::error::ApiError;
use crate::mcp::McpServer;
use crate::mcp::args::{ConnectionArg, DatabaseArg, MaxChars};
use crate::mcp::call::{Answer, Caller, answer};
use crate::mcp::text::{Budget, Text, counted, decimal, escape, number, size, statement};
use crate::routes::v1::access::readable_connection;

/// The most lines of each part of a comparison. The rest is counted.
const LINES_PER_PART: usize = 10;

/// What to do with a baseline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Action {
    /// Remember the statistics of now under a name. A baseline with the same name is replaced.
    Save,
    /// Show what changed since the baseline was saved.
    Compare,
}

/// The arguments of `compare_baseline`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CompareBaselineArgs {
    connection: ConnectionArg,
    database: Option<DatabaseArg>,
    action: Action,
    /// The name of the baseline, such as `before the new index`.
    name: String,
    max_chars: Option<MaxChars>,
}

#[tool_router(router = compare_baseline_router, vis = "pub(super)")]
impl McpServer {
    /// Save the query statistics of now as a baseline, and later show what changed since: which queries became slower, faster or new, and which tables grew. Saving writes only to pow/view's own data folder.
    #[tool(annotations(
        title = "Compare with a baseline",
        read_only_hint = false,
        destructive_hint = false,
        idempotent_hint = true,
        open_world_hint = false
    ))]
    async fn compare_baseline(
        &self,
        caller: Caller,
        Parameters(args): Parameters<CompareBaselineArgs>,
    ) -> Answer {
        let budget = MaxChars::budget(args.max_chars);
        answer(budget, async {
            let connection_id = readable_connection(&self.state, &caller.0, &args.connection)
                .await?
                .id;
            let (statements, tables) = self
                .read(
                    &caller,
                    &args.connection,
                    args.database.as_ref(),
                    async |connection| {
                        Ok((
                            statement_stats(connection).await?,
                            table_stats(connection).await?,
                        ))
                    },
                )
                .await?;
            let baselines = self.state.baselines();
            match args.action {
                Action::Save => {
                    let baseline = Baseline::capture(
                        &args.name,
                        &connection_id,
                        Timestamp::now(),
                        &statements,
                        &tables,
                    );
                    baselines.save(baseline).await.map_err(baseline_error)?;
                    Ok(budget.text(&format!(
                        "saved baseline \"{}\": {}, {}",
                        args.name,
                        counted(statements.statements.len(), "statement", "statements"),
                        counted(tables.len(), "table", "tables"),
                    )))
                }
                Action::Compare => {
                    let found = baselines
                        .load(&connection_id, &statements.database, &args.name)
                        .await
                        .map_err(baseline_error)?;
                    let Some(baseline) = found else {
                        let saved = baselines
                            .list(&connection_id, &statements.database)
                            .await
                            .map_err(baseline_error)?;
                        return Err(ApiError::bad_request(missing_text(&args.name, &saved)));
                    };
                    let comparison = compare(&baseline, &statements, &tables);
                    Ok(comparison_text(budget, &baseline, &comparison))
                }
            }
        })
        .await
    }
}

/// The answer of a baseline error: a file that cannot be used is a server failure, and the rest
/// are messages for the caller.
fn baseline_error(error: BaselineError) -> ApiError {
    match error {
        BaselineError::File(_) => ApiError::internal(error),
        other => ApiError::bad_request(other.to_string()),
    }
}

/// The message when a compare names no baseline of this connection and database.
fn missing_text(name: &str, saved: &[(String, Timestamp)]) -> String {
    if saved.is_empty() {
        return format!(
            "There is no baseline \"{name}\" for this connection and database, and none is saved. Save one first with action save."
        );
    }
    let names = saved
        .iter()
        .map(|(saved, _)| format!("\"{saved}\""))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "There is no baseline \"{name}\" for this connection and database. Saved ones: {names}. Compare with one of these names, or save under a new name first."
    )
}

/// The comparison: a header with the time and the totals, the reset when there was one, then the
/// statements that changed, the tables that changed and what did not.
fn comparison_text(budget: Budget, baseline: &Baseline, comparison: &Comparison) -> Text {
    let age = age_text(comparison.taken_at);
    let status = format!(
        "since baseline \"{}\" from {} ({age} ago): {}, {} s",
        baseline.name,
        comparison
            .taken_at
            .as_datetime()
            .format("%Y-%m-%d %H:%M UTC"),
        counted(comparison.calls, "call", "calls"),
        decimal(comparison.total_ms / 1000.0),
    );
    let head = match comparison.reset {
        Reset::No => Vec::new(),
        Reset::On(since) => vec![format!(
            "the statistics were reset on {}, so only the time after that counts",
            since.as_datetime().format("%Y-%m-%d %H:%M UTC")
        )],
        Reset::Statements(count) => vec![format!(
            "PostgreSQL dropped {} after the baseline and counts from zero again",
            counted(count, "statement", "statements")
        )],
    };
    let mut lines = Vec::new();
    part(&mut lines, "slower:", &comparison.slower, change_line);
    part(&mut lines, "faster:", &comparison.faster, change_line);
    part(&mut lines, "new:", &comparison.new, new_line);
    part(&mut lines, "tables:", &comparison.tables, table_line);
    lines.push(format!(
        "no change: {}, {}",
        counted(comparison.unchanged, "statement", "statements"),
        counted(comparison.unchanged_tables, "table", "tables")
    ));
    budget.block(&head, &lines, |shown| {
        format!("{status}{}", budget.lines_note(shown, lines.len()))
    })
}

/// A part of the comparison: its title and up to [`LINES_PER_PART`] lines, when it is not empty.
fn part<T>(lines: &mut Vec<String>, title: &str, changes: &[T], line: fn(&T) -> String) {
    if changes.is_empty() {
        return;
    }
    lines.push(title.to_owned());
    let shown = changes.len().min(LINES_PER_PART);
    lines.extend(changes[..shown].iter().map(line));
    if changes.len() > shown {
        lines.push(format!("and {} more", number(changes.len() - shown)));
    }
}

/// A statement that became slower or faster: its id, the mean before and now, and its SQL.
fn change_line(change: &Change) -> String {
    let before = change.before_ms.map_or_else(String::new, decimal);
    format!(
        "{} mean {} -> {} ms, {}: {}",
        change.query_id,
        before,
        decimal(change.mean_ms),
        counted(change.calls, "call", "calls"),
        statement(&change.sql)
    )
}

/// A statement that the baseline does not have: its id, its mean and its SQL.
fn new_line(change: &Change) -> String {
    format!(
        "{} mean {} ms, {}: {}",
        change.query_id,
        decimal(change.mean_ms),
        counted(change.calls, "call", "calls"),
        statement(&change.sql)
    )
}

/// A table that changed: its size before and now, the change of its rows and its full reads.
fn table_line(table: &TableChange) -> String {
    let name = escape(&display_name(&table.schema, &table.name)).into_owned();
    let mut line = match (table.before_bytes, table.now_bytes) {
        (Some(before), Some(now)) => format!("{name} {} -> {}", size(before), size(now)),
        (None, Some(now)) => format!("{name} new, {}", size(now)),
        (Some(before), None) => format!("{name} dropped, was {}", size(before)),
        (None, None) => name,
    };
    if let Some(rows) = table.rows_change {
        let sign = if rows > 0 { "+" } else { "" };
        let _ = write!(line, ", {sign}{}", counted(rows, "row", "rows"));
    }
    if table.full_reads > 0 {
        let _ = write!(
            line,
            ", {}",
            counted(table.full_reads, "full read", "full reads")
        );
    }
    line
}

/// How long ago a baseline was saved, in days, or less than a day.
fn age_text(taken_at: Timestamp) -> String {
    let days = (Timestamp::now().as_datetime() - taken_at.as_datetime()).num_days();
    if days < 1 {
        "less than a day".to_owned()
    } else {
        counted(days, "day", "days")
    }
}
