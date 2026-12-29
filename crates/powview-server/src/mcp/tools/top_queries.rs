//! `top_queries`: the statements that cost the most time.

use std::borrow::Cow;
use std::fmt::Write as _;

use powview_core::admin::query_stats::{Order, Statement, TopStatements, top_statements};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_router};
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::Deserialize;

use crate::mcp::McpServer;
use crate::mcp::args::{ConnectionArg, DatabaseArg, MaxChars, number_argument};
use crate::mcp::call::{Answer, Caller, answer};
use crate::mcp::text::{Budget, Text, counted, decimal, number, percent, statement};

/// The statements that are shown when the call names no limit.
const DEFAULT_LIMIT: usize = 10;
/// The most statements that a call can ask for.
const MAX_LIMIT: usize = 100;

/// Which statements come first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Sort {
    /// The most time in total.
    TotalTime,
    /// The slowest on average.
    MeanTime,
    /// The most calls.
    Calls,
    /// Usually fast, but sometimes much slower.
    SometimesSlow,
    /// Called very often for a row or less each time, as an application does that asks for each item of a list on its own (N+1).
    ManySmallCalls,
}

impl From<Sort> for Order {
    fn from(sort: Sort) -> Self {
        match sort {
            Sort::TotalTime => Self::TotalTime,
            Sort::MeanTime => Self::MeanTime,
            Sort::Calls => Self::Calls,
            Sort::SometimesSlow => Self::SometimesSlow,
            Sort::ManySmallCalls => Self::ManySmallCalls,
        }
    }
}

/// The most statements to show, from 1 to [`MAX_LIMIT`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(try_from = "i64")]
struct Limit(usize);

impl TryFrom<i64> for Limit {
    type Error = String;

    fn try_from(value: i64) -> Result<Self, String> {
        number_argument("limit", value, 1, MAX_LIMIT).map(Self)
    }
}

impl JsonSchema for Limit {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        "Limit".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "integer",
            "minimum": 1,
            "maximum": MAX_LIMIT,
            "description": format!("The most statements to show. Default: {DEFAULT_LIMIT}."),
        })
    }
}

/// The arguments of `top_queries`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct TopQueriesArgs {
    connection: ConnectionArg,
    database: Option<DatabaseArg>,
    /// Default: total_time.
    sort: Option<Sort>,
    limit: Option<Limit>,
    max_chars: Option<MaxChars>,
}

#[tool_router(router = top_queries_router, vis = "pub(super)")]
impl McpServer {
    /// Show the statements that cost the most time since the statistics began, from pg_stat_statements. Each has a query_id for explain.
    #[tool(annotations(
        title = "Show top queries",
        read_only_hint = true,
        open_world_hint = false
    ))]
    async fn top_queries(
        &self,
        caller: Caller,
        Parameters(args): Parameters<TopQueriesArgs>,
    ) -> Answer {
        let budget = MaxChars::budget(args.max_chars);
        let sort = args.sort.unwrap_or(Sort::TotalTime);
        let limit = args.limit.map_or(DEFAULT_LIMIT, |Limit(limit)| limit);
        answer(budget, async {
            let top = self
                .read(
                    &caller,
                    &args.connection,
                    args.database.as_ref(),
                    async |connection| top_statements(connection, sort.into(), limit).await,
                )
                .await?;
            Ok(top_text(budget, sort, &top))
        })
        .await
    }
}

/// The statements of an order: a status line, the header and one line for each statement, then the
/// statements that are sometimes slow or called very often, when a shown statement is one.
fn top_text(budget: Budget, sort: Sort, top: &TopStatements) -> Text {
    let mut lines: Vec<String> = top
        .rows
        .iter()
        .map(|row| row_line(row, top.total_ms))
        .collect();
    let sometimes = ids(top, Statement::is_sometimes_slow);
    if !sometimes.is_empty() {
        lines.push(format!(
            "sometimes much slower than usual: {}",
            sometimes.join(", ")
        ));
    }
    let many = ids(top, Statement::is_many_small_calls);
    if !many.is_empty() {
        lines.push(format!(
            "called very often for a row or less each time (N+1?): {}",
            many.join(", ")
        ));
    }
    let head = if top.rows.is_empty() {
        Vec::new()
    } else {
        vec!["query_id\ttotal_ms\tshare\tcalls\tmean_ms\tmax_ms\trows\tstatement".to_owned()]
    };
    budget.block(&head, &lines, |shown| {
        let note = budget.lines_note(shown, lines.len());
        status_line(sort, top, shown.min(top.rows.len()), &note)
    })
}

/// The status line for the first `shown` statements. `note` says that lines are left out.
fn status_line(sort: Sort, top: &TopStatements, shown: usize, note: &str) -> String {
    let mut line = if top.statements == 0 {
        "no statement has been counted".to_owned()
    } else {
        match sort {
            Sort::SometimesSlow | Sort::ManySmallCalls if top.matching == 0 => {
                format!("no statement is {}", selection(sort))
            }
            Sort::SometimesSlow | Sort::ManySmallCalls => format!(
                "top {} of {} statements that are {}",
                number(shown),
                number(top.matching),
                selection(sort)
            ),
            _ => format!(
                "top {} of {} statements {}",
                number(shown),
                number(top.matching),
                selection(sort)
            ),
        }
    };
    if let Some(since) = top.since {
        let _ = write!(line, ", since {}", since.as_datetime().format("%Y-%m-%d"));
    }
    if top.hidden > 0 {
        let _ = write!(
            line,
            "; {} of other roles not shown",
            counted(top.hidden, "entry", "entries")
        );
    }
    if !note.is_empty() {
        line.push_str(note);
    } else if top.matching > top.rows.len() {
        line.push_str("; raise limit to see more");
    }
    if shown > 0 {
        line.push_str("; explain with a query_id shows one in full");
    }
    line
}

/// What an order selects, in words for the status line.
fn selection(sort: Sort) -> &'static str {
    match sort {
        Sort::TotalTime => "by total time",
        Sort::MeanTime => "by mean time",
        Sort::Calls => "by calls",
        Sort::SometimesSlow => "sometimes much slower than usual",
        Sort::ManySmallCalls => "called very often for a row or less each time (N+1?)",
    }
}

/// The query ids of the shown statements that a predicate holds for.
fn ids(top: &TopStatements, holds: impl Fn(&Statement) -> bool) -> Vec<String> {
    top.rows
        .iter()
        .filter(|row| holds(row))
        .map(|row| row.query_id.to_string())
        .collect()
}

/// One statement as a line of the list: its id, times, calls, rows and the start of its SQL.
fn row_line(row: &Statement, all_ms: f64) -> String {
    let share = if all_ms > 0.0 {
        row.total_ms / all_ms
    } else {
        0.0
    };
    [
        row.query_id.to_string(),
        decimal(row.total_ms),
        percent(share),
        number(row.calls),
        decimal(row.mean_ms),
        decimal(row.max_ms),
        number(row.rows),
        statement(&row.sql),
    ]
    .join("\t")
}
