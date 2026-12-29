//! `check_data`: looks for wrong data.

use powview_core::admin::data_checks::{
    Check, DataReport, Detail, Finding, Misspelling, Reason, Sample, Scope, Skip, UnusualDay,
    check_data,
};
use powview_core::query::literal::{display_ident, display_name};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::mcp::McpServer;
use crate::mcp::args::{ConnectionArg, DatabaseArg, MaxChars, SchemaArg, TableArg};
use crate::mcp::call::{Answer, Caller, answer};
use crate::mcp::text::{Budget, Text, counted, decimal, escape, number, percent, short};

/// The longest value or key that a finding shows, in characters.
const SHOWN_CHARS: usize = 80;
/// The most days that a finding lists one by one. More days are named by their first three.
const DAYS_LISTED: usize = 10;

/// The arguments of `check_data`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CheckDataArgs {
    connection: ConnectionArg,
    database: Option<DatabaseArg>,
    schema: Option<SchemaArg>,
    table: Option<TableArg>,
    max_chars: Option<MaxChars>,
}

#[tool_router(router = check_data_router, vis = "pub(super)")]
impl McpServer {
    /// Look for wrong data in the rows: duplicates that differ in case or spaces, rows that point to nothing, odd amounts, misspelled values, and days with an unusual number of rows. Shows only problems.
    #[tool(annotations(
        title = "Check the data",
        read_only_hint = true,
        open_world_hint = false
    ))]
    async fn check_data(
        &self,
        caller: Caller,
        Parameters(args): Parameters<CheckDataArgs>,
    ) -> Answer {
        let budget = MaxChars::budget(args.max_chars);
        answer(budget, async {
            let scope = match (args.table.as_deref(), args.schema.as_deref()) {
                (Some(name), schema) => Scope::Table { schema, name },
                (None, Some(schema)) => Scope::Schema(schema),
                (None, None) => Scope::Database,
            };
            let report = self
                .read_steps(
                    &caller,
                    &args.connection,
                    args.database.as_ref(),
                    async |steps| check_data(steps, scope).await,
                )
                .await?;
            Ok(render(&report, budget))
        })
        .await
    }
}

/// The text of a report: the problems, the checks that found nothing, and the parts that were not
/// checked. The first line counts the problems.
fn render(report: &DataReport, budget: Budget) -> Text {
    let mut lines: Vec<String> = report.findings.iter().flat_map(problem_lines).collect();
    let problems = lines.len();
    let tables = counted(report.tables, "table", "tables");
    let head = if problems == 0 {
        format!("no problems in {tables}")
    } else {
        format!("{} in {tables}", counted(problems, "problem", "problems"))
    };
    if !report.clean.is_empty() {
        let names: Vec<&str> = report.clean.iter().map(|check| check.name()).collect();
        lines.push(format!("no problems: {}", names.join(", ")));
    }
    lines.extend(report.skipped.iter().map(skipped_line));
    budget.lines(&lines, |shown| {
        format!("{head}{}", budget.lines_note(shown, lines.len()))
    })
}

/// The lines of one finding. A day with an unusual count gets a line of its own, unless there are
/// more than [`DAYS_LISTED`] days, which are named by their first three.
fn problem_lines(finding: &Finding) -> Vec<String> {
    let place = format!(
        "{}.{}",
        escape(&display_name(&finding.schema, &finding.table)),
        escape(&display_ident(&finding.column))
    );
    let key = finding
        .key
        .as_deref()
        .map(|key| escape(&display_ident(key)).into_owned());
    let label = key.as_deref();
    match &finding.detail {
        Detail::Duplicates { groups, samples } => {
            let shown: Vec<String> = samples.iter().map(|sample| tagged(sample, label)).collect();
            vec![format!(
                "{place}: {} when case and spaces are ignored: {}",
                counted(*groups, "value repeats", "values repeat"),
                list(shown, beyond(*groups, samples.len()))
            )]
        }
        Detail::Orphans {
            rows,
            target_schema,
            target_name,
            samples,
        } => {
            let keys: Vec<String> = samples
                .iter()
                .filter_map(|sample| sample.key.as_deref().map(shown))
                .collect();
            // Without a key, the values name the rows.
            let (name, items): (String, Vec<String>) = match label {
                Some(key) => (key.to_owned(), keys),
                None => (
                    escape(&display_ident(&finding.column)).into_owned(),
                    samples
                        .iter()
                        .filter_map(|sample| sample.value.as_deref().map(shown))
                        .collect(),
                ),
            };
            let target = escape(&display_name(target_schema, target_name)).into_owned();
            vec![format!(
                "{place}: {} to a row of {target} that does not exist ({name} {}{})",
                counted(*rows, "row points", "rows point"),
                items.join(", "),
                if beyond(*rows, samples.len()) {
                    ", …"
                } else {
                    ""
                }
            )]
        }
        Detail::Negative {
            values,
            filled,
            samples,
        } => {
            let share = share(*values, *filled);
            let shown: Vec<String> = samples.iter().map(|sample| tagged(sample, label)).collect();
            vec![format!(
                "{place}: {} ({share} of {} values): {}",
                counted(*values, "negative value", "negative values"),
                number(*filled),
                list(shown, beyond(*values, samples.len()))
            )]
        }
        Detail::FarOutside {
            values,
            above,
            low,
            high,
            samples,
        } => {
            let range = if *above == 0 {
                format!("down to {}", decimal(*low))
            } else if *above == *values {
                format!("up to {}", decimal(*high))
            } else {
                format!("from {} to {}", decimal(*low), decimal(*high))
            };
            let shown: Vec<String> = samples.iter().map(|sample| tagged(sample, label)).collect();
            vec![format!(
                "{place}: {} far outside the usual range {range}: {}",
                counted(*values, "value", "values"),
                list(shown, beyond(*values, samples.len()))
            )]
        }
        Detail::Misspelled { values, samples } => {
            let shown: Vec<String> = samples.iter().map(misspelling).collect();
            vec![format!(
                "{place}: {} nearly the same as a common value: {}",
                counted(*values, "rare value is", "rare values are"),
                list(shown, *values > samples.len())
            )]
        }
        Detail::UnusualDays { days } => {
            if days.len() <= DAYS_LISTED {
                days.iter()
                    .map(|day| format!("{place}: {} (UTC)", day_text(day)))
                    .collect()
            } else {
                let first: Vec<String> = days.iter().take(3).map(day_text).collect();
                vec![format!(
                    "{place}: {} unusual days (UTC), first 3: {}",
                    number(days.len()),
                    first.join("; ")
                )]
            }
        }
    }
}

/// A line that says which parts were not checked, and why.
fn skipped_line(skip: &Skip) -> String {
    let checks: Vec<&str> = skip
        .checks
        .iter()
        .map(|check: &Check| check.name())
        .collect();
    let table = escape(&display_name(&skip.schema, &skip.table)).into_owned();
    let reason = match skip.reason {
        Reason::Steps(reason) => reason.to_string(),
        Reason::NoStatistics => "no statistics, run ANALYZE".to_owned(),
        Reason::TooManyValues => "too many distinct values to count".to_owned(),
    };
    match &skip.column {
        Some(column) => format!(
            "skipped: {} in {table}.{} ({reason})",
            checks.join(", "),
            escape(&display_ident(column))
        ),
        None => format!("skipped: {} in {table} ({reason})", checks.join(", ")),
    }
}

/// A sample with its key: `value (id 17)`, or the value alone without a key.
fn tagged(sample: &Sample, label: Option<&str>) -> String {
    let value = sample.value.as_deref().map(shown);
    match (&sample.key, label) {
        (Some(key), Some(label)) => match value {
            Some(value) => format!("{value} ({label} {})", shown(key)),
            None => format!("({label} {})", shown(key)),
        },
        _ => value.unwrap_or_default(),
    }
}

/// The samples of a finding, joined. A line that has more rows than samples ends with `…`.
fn list(shown: Vec<String>, more: bool) -> String {
    let mut text = shown.join("; ");
    if more {
        text.push_str("; …");
    }
    text
}

/// Whether a count is more than the number of samples that are shown.
#[expect(
    clippy::cast_possible_wrap,
    reason = "a finding shows at most three samples"
)]
fn beyond(total: i64, shown: usize) -> bool {
    total > shown as i64
}

/// The share of `part` in `whole`, as a percentage.
#[expect(clippy::cast_precision_loss, reason = "a share of counts of rows")]
fn share(part: i64, whole: i64) -> String {
    percent(part as f64 / whole as f64)
}

/// A rare value and the common value that it looks like.
fn misspelling(found: &Misspelling) -> String {
    format!(
        "{} ({}) looks like {} ({})",
        shown(&found.value),
        counted(found.rows, "row", "rows"),
        shown(&found.usual),
        counted(found.usual_rows, "row", "rows")
    )
}

/// A day and its count, as the line of a finding says it.
fn day_text(day: &UnusualDay) -> String {
    format!(
        "{} has {}, usual is {} a day",
        day.day,
        counted(day.rows, "row", "rows"),
        usual(day.usual)
    )
}

/// The usual count of a day. A whole number is written without a decimal point.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a median of counts of rows"
)]
fn usual(median: f64) -> String {
    if median.fract() == 0.0 {
        number(median as i64)
    } else {
        decimal(median)
    }
}

/// A value from the database in a line, cut at [`SHOWN_CHARS`] characters.
fn shown(value: &str) -> String {
    short(value, SHOWN_CHARS)
}
