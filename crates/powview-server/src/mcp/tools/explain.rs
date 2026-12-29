//! `explain`: the plan of a statement, of a query_id from top_queries, and with an index that is
//! tried out.

use std::time::Instant;

use powview_core::admin::error::AdminError;
use powview_core::auth::audit::AuditSource;
use powview_core::postgres::Cell;
use powview_core::query::agent::{ExplainMode, MAX_ROWS, explained_sql};
use powview_core::query::execute::elapsed_milliseconds;
use powview_core::query::explain_text::{
    ExplainTarget, ExplainText, ExplainTextRequest, IndexTrial, Outcome, explain_text,
};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::http::error::ApiError;
use crate::mcp::McpServer;
use crate::mcp::args::{ConnectionArg, DatabaseArg, MaxChars};
use crate::mcp::call::{Answer, Caller, answer};
use crate::mcp::text::{Budget, Text, escape};
use crate::routes::v1::access::{QueryInput, Ran, SqlCall, query_failed, run_audited, run_query};

/// Why `analyze` is refused with a query_id.
const ANALYZE_QUERY_ID: &str = "analyze cannot run a query_id: its parameters have no values, so the statement cannot run. Pass the statement as sql to measure it.";
/// Why `analyze` is refused with try_index.
const ANALYZE_INDEX: &str = "analyze cannot measure an index that does not exist: a real run cannot use it. Leave analyze out to see the estimated plans with and without the index.";
/// Why exactly one of sql and query_id is needed.
const ONE_SUBJECT: &str = "Give exactly one of sql and query_id.";
/// The end of the status line of a plan without an index.
const ESTIMATE_NOTE: &str = "; an estimate, nothing was created";

/// The arguments of `explain`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ExplainArgs {
    connection: ConnectionArg,
    database: Option<DatabaseArg>,
    /// One read-only statement, without EXPLAIN.
    sql: Option<String>,
    /// Instead of sql: the query_id of a statement from top_queries. Shows its full text and its plan.
    query_id: Option<String>,
    /// Set true to run the statement and measure its real times and rows. Only with sql.
    analyze: Option<bool>,
    /// An index to try without creating it: CREATE INDEX ON orders (customer_id). Shows the plan with and without it. Needs the HypoPG extension.
    try_index: Option<String>,
    max_chars: Option<MaxChars>,
}

#[tool_router(router = explain_router, vis = "pub(super)")]
impl McpServer {
    /// Show the plan of a read-only statement, or of a query_id from top_queries: how PostgreSQL runs it and what that costs. It can also try an index that does not exist yet.
    #[tool(annotations(
        title = "Explain a query",
        read_only_hint = true,
        open_world_hint = false
    ))]
    async fn explain(&self, caller: Caller, Parameters(args): Parameters<ExplainArgs>) -> Answer {
        let budget = MaxChars::budget(args.max_chars);
        answer(budget, async {
            let analyze = args.analyze.unwrap_or(false);
            let connection = args.connection.to_string();
            let database = args.database.map(|name| name.to_string());
            match (args.sql, args.query_id, args.try_index) {
                (Some(sql), None, None) => {
                    let input = QueryInput {
                        connection,
                        sql,
                        database,
                        max_rows: Some(MAX_ROWS),
                        write: false,
                        explain: Some(if analyze {
                            ExplainMode::Analyze
                        } else {
                            ExplainMode::Plan
                        }),
                    };
                    let result =
                        run_query(&self.state, &caller.0, AuditSource::Mcp, &input).await?;
                    let plan: Vec<String> = result
                        .rows
                        .cells()
                        .iter()
                        .flatten()
                        .map(plan_line)
                        .collect();
                    let title = if analyze {
                        "plan with measured times and rows"
                    } else {
                        "estimated plan, the statement did not run"
                    };
                    Ok(plan_text(budget, title, None, &plan))
                }
                (Some(sql), None, Some(index)) => {
                    if analyze {
                        return Err(ApiError::bad_request(ANALYZE_INDEX));
                    }
                    let target = ExplainTarget::Sql(sql);
                    self.explained(&caller, connection, database, budget, target, Some(index))
                        .await
                }
                (None, Some(query_id), index) => {
                    if analyze {
                        return Err(ApiError::bad_request(ANALYZE_QUERY_ID));
                    }
                    let target = ExplainTarget::QueryId(query_id);
                    self.explained(&caller, connection, database, budget, target, index)
                        .await
                }
                _ => Err(ApiError::bad_request(ONE_SUBJECT)),
            }
        })
        .await
    }

    /// Explains a query_id or an SQL text with an index that is tried out, and audits it.
    async fn explained(
        &self,
        caller: &Caller,
        connection: String,
        database: Option<String>,
        budget: Budget,
        target: ExplainTarget,
        try_index: Option<String>,
    ) -> Result<Text, ApiError> {
        let call = SqlCall {
            connection,
            database,
            write: false,
            sql: audited_sql(&target, try_index.as_deref()),
        };
        let request = ExplainTextRequest {
            target,
            try_index: try_index.clone(),
        };
        let explained = run_audited(
            &self.state,
            &caller.0,
            AuditSource::Mcp,
            call,
            move |target| async move {
                let started = Instant::now();
                let value = explain_text(target.pooled.pool(), &request)
                    .await
                    .map_err(explain_failed)?;
                Ok(Ran {
                    row_count: None,
                    duration_ms: elapsed_milliseconds(started),
                    value,
                })
            },
        )
        .await?;
        Ok(explained_text(budget, &explained, try_index.is_some()))
    }
}

/// The SQL that the audit log records for an explain: the `EXPLAIN` of the statement, and the index
/// that was tried. A query_id is not known before it runs, so it is recorded by its number.
fn audited_sql(target: &ExplainTarget, try_index: Option<&str>) -> String {
    let explain = match target {
        ExplainTarget::Sql(sql) => explained_sql(sql, ExplainMode::Plan),
        ExplainTarget::QueryId(id) => format!("EXPLAIN query_id {id}"),
    };
    match try_index {
        None => explain,
        Some(index) => format!("{explain}\n-- try_index, not created: {index}"),
    }
}

/// The answer of a failed explain. PostgreSQL's message is about the statement of the caller, so it
/// is shown as `query_failed` does.
fn explain_failed(error: AdminError) -> ApiError {
    match error {
        AdminError::Postgres(error) => query_failed(error),
        other => other.into(),
    }
}

/// A line of a plan.
fn plan_line(cell: &Cell) -> String {
    match cell {
        Cell::Text(line) => escape(line).into_owned(),
        Cell::Null | Cell::Bool(_) => String::new(),
    }
}

/// The text of an explain: a status line, the full text of the statement of a query_id, and as many
/// lines of its plan as fit. A long statement is cut to half of the answer when the plan needs room.
fn plan_text(budget: Budget, title: &str, statement: Option<&str>, plan: &[String]) -> Text {
    let mut head = statement.map_or_else(Vec::new, escaped_lines);
    if !budget.holds(&[&head, plan].concat(), title) {
        head = statement.map_or_else(Vec::new, |text| escaped_lines(&budget.part(text, 2)));
    }
    budget.block(&head, plan, |shown| {
        format!("{title}{}", budget.lines_note(shown, plan.len()))
    })
}

/// The lines of a text, each escaped.
fn escaped_lines(text: &str) -> Vec<String> {
    text.split('\n')
        .map(|line| escape(line).into_owned())
        .collect()
}

/// The answer to an explain with a query_id or an index.
fn explained_text(budget: Budget, explained: &ExplainText, try_index: bool) -> Text {
    let statement = explained.statement.as_deref();
    match &explained.outcome {
        Outcome::Plan(plan) => {
            let kind = if explained.generic {
                "generic plan"
            } else {
                "estimated plan"
            };
            let of = explained
                .query_id
                .map_or(String::new(), |id| format!(" of query_id {id}"));
            let values = if explained.generic {
                ", for any parameter values"
            } else {
                ""
            };
            let mut lines = vec!["plan:".to_owned()];
            lines.extend(plan.iter().map(|line| escape(line).into_owned()));
            plan_text(budget, &format!("{kind}{of}{values}"), statement, &lines)
        }
        Outcome::NoPlan(reason) => {
            let mut title = match explained.query_id {
                Some(id) => format!("query_id {id}; no plan: {}", escape(reason)),
                None => format!("no plan: {}", escape(reason)),
            };
            if try_index {
                title.push_str("; try_index was not tried");
            }
            // Without a plan, the statement gets the whole answer.
            let lines = statement.map_or_else(Vec::new, escaped_lines);
            plan_text(budget, &title, None, &lines)
        }
        Outcome::Index(trial) => {
            let mut lines = vec!["without the index:".to_owned()];
            lines.extend(trial.without.iter().map(|line| escape(line).into_owned()));
            lines.push("with the index:".to_owned());
            lines.extend(trial.with.iter().map(|line| escape(line).into_owned()));
            plan_text(budget, &index_status(trial), statement, &lines)
        }
    }
}

/// The status line of a tried index: the estimated cost with it, or that PostgreSQL does not use it.
fn index_status(trial: &IndexTrial) -> String {
    if !trial.used {
        return format!(
            "PostgreSQL would not use the index: the cost stays at {:.2}{ESTIMATE_NOTE}",
            trial.cost_without
        );
    }
    format!(
        "with the index the estimated cost is {:.2} instead of {:.2}{}{ESTIMATE_NOTE}",
        trial.cost_with,
        trial.cost_without,
        change(trial.cost_without, trial.cost_with)
    )
}

/// The change of a cost in whole percent, such as ` (98% less)`, or nothing when it is not known or
/// does not change.
fn change(before: f64, after: f64) -> String {
    if before <= 0.0 || before == after {
        return String::new();
    }
    let share = (after - before).abs() / before * 100.0;
    let direction = if after < before { "less" } else { "more" };
    format!(" ({share:.0}% {direction})")
}
