//! `run_saved_checks`: runs the saved queries that must return no rows.

use std::time::Duration;

use powview_core::auth::audit::AuditSource;
use powview_core::query::agent::AgentQueryResult;
use powview_core::saved::queries::SavedQuery;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::time::Instant;

use crate::http::error::ApiError;
use crate::mcp::McpServer;
use crate::mcp::args::{ConnectionArg, MaxChars};
use crate::mcp::call::{Answer, Caller, answer};
use crate::mcp::text::{Budget, Text, counted, escape, number, row_line};
use crate::routes::v1::access::{QueryInput, run_query};

/// Rows that a check may return. A check with more is cut, and the report says `200+`.
const CHECK_ROWS: usize = 200;

/// Rows of a check that the report shows. The count of the check is always shown.
const SHOWN_ROWS: usize = 3;

/// No check starts after this time. Clients of the MCP server wait 60 seconds by default. A check
/// runs for at most 15 seconds, so the last one ends before 45 seconds.
const NO_NEW_CHECK_AFTER: Duration = Duration::from_secs(30);

/// The arguments of `run_saved_checks`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RunSavedChecksArgs {
    connection: ConnectionArg,
    /// The name or id of one check. Default: all of them.
    name: Option<String>,
    max_chars: Option<MaxChars>,
}

/// What one check did.
enum Outcome {
    /// The check returned rows.
    Found {
        name: String,
        result: AgentQueryResult,
    },
    /// The check returned no rows.
    Passed(String),
    /// The check could not run. The message says why.
    Failed { name: String, message: String },
    /// The check did not start, because no time was left.
    Skipped(String),
}

#[tool_router(router = run_saved_checks_router, vis = "pub(super)")]
impl McpServer {
    /// Run the checks that people saved in pow/view: queries that should return no rows. Shows the checks that did return some.
    #[tool(annotations(
        title = "Run saved checks",
        read_only_hint = true,
        open_world_hint = false
    ))]
    async fn run_saved_checks(
        &self,
        caller: Caller,
        Parameters(args): Parameters<RunSavedChecksArgs>,
    ) -> Answer {
        let budget = MaxChars::budget(args.max_chars);
        answer(budget, async {
            let checks = match args.name.as_deref() {
                Some(name) => {
                    let query = self.saved_query(&caller, &args.connection, name).await?;
                    if !query.check {
                        return Err(ApiError::bad_request(format!(
                            "\"{}\" is not marked as a check.",
                            escape(&query.name)
                        )));
                    }
                    vec![query]
                }
                None => {
                    let checks: Vec<SavedQuery> = self
                        .saved_queries(&caller, &args.connection)
                        .await?
                        .into_iter()
                        .filter(|query| query.check)
                        .collect();
                    if checks.is_empty() {
                        return Ok(budget.text(
                            "no checks are saved for this connection. In pow/view, save a query that should return no rows and mark it as a check.",
                        ));
                    }
                    checks
                }
            };
            let outcomes = self.run_checks(&caller, &args.connection, checks).await;
            Ok(report(budget, &outcomes))
        })
        .await
    }
}

impl McpServer {
    /// Runs the checks one after the other, each with read access in the database it was saved
    /// for, or in the database of the connection. Once [`NO_NEW_CHECK_AFTER`] has passed, the
    /// rest are skipped.
    async fn run_checks(
        &self,
        caller: &Caller,
        connection: &ConnectionArg,
        checks: Vec<SavedQuery>,
    ) -> Vec<Outcome> {
        let started = Instant::now();
        let mut outcomes = Vec::with_capacity(checks.len());
        for query in checks {
            if started.elapsed() >= NO_NEW_CHECK_AFTER {
                outcomes.push(Outcome::Skipped(query.name));
                continue;
            }
            let input = QueryInput {
                connection: connection.to_string(),
                sql: query.sql,
                database: query.database,
                max_rows: Some(CHECK_ROWS),
                write: false,
                explain: None,
            };
            let name = query.name;
            outcomes.push(
                match run_query(&self.state, &caller.0, AuditSource::Mcp, &input).await {
                    Ok(result) if result.rows.is_empty() => Outcome::Passed(name),
                    Ok(result) => Outcome::Found { name, result },
                    Err(error) => Outcome::Failed {
                        name,
                        message: error.public_message(),
                    },
                },
            );
        }
        outcomes
    }
}

/// The report: the checks that found rows with their first rows, then the failed, the passed and
/// the skipped checks. When every check passed, one line says so.
fn report(budget: Budget, outcomes: &[Outcome]) -> Text {
    let total = counted(outcomes.len(), "check", "checks");
    let passed = names(outcomes, |outcome| match outcome {
        Outcome::Passed(name) => Some(name.as_str()),
        _ => None,
    });
    if passed.len() == outcomes.len() {
        return budget.text(&format!("all {total} passed: {}", list(&passed)));
    }

    let mut lines = Vec::new();
    let (mut found, mut failed) = (0, 0);
    for outcome in outcomes {
        match outcome {
            Outcome::Found { name, result } => {
                found += 1;
                let rows = result.rows.cells();
                let count = if result.truncated {
                    format!("{}+ rows", number(rows.len()))
                } else {
                    counted(rows.len(), "row", "rows")
                };
                lines.push(format!("{}: {count}", escape(name)));
                let columns: Vec<String> = result
                    .rows
                    .keys()
                    .iter()
                    .map(|column| escape(column).into_owned())
                    .collect();
                lines.push(columns.join("\t"));
                lines.extend(rows.iter().take(SHOWN_ROWS).map(|row| row_line(row)));
                if rows.len() > SHOWN_ROWS {
                    lines.push("…".to_owned());
                }
            }
            Outcome::Failed { name, message } => {
                failed += 1;
                lines.push(format!("failed: {}: {}", escape(name), escape(message)));
            }
            Outcome::Passed(_) | Outcome::Skipped(_) => {}
        }
    }
    if !passed.is_empty() {
        lines.push(format!("passed: {}", list(&passed)));
    }
    let skipped = names(outcomes, |outcome| match outcome {
        Outcome::Skipped(name) => Some(name.as_str()),
        _ => None,
    });
    if !skipped.is_empty() {
        lines.push(format!("skipped, no time left: {}", list(&skipped)));
    }
    let failed = match failed {
        0 => String::new(),
        _ => format!(", {failed} failed"),
    };
    budget.lines(&lines, |shown| {
        let note = budget.lines_note(shown, lines.len());
        format!("{found} of {total} found something{failed}{note}")
    })
}

/// The names of the outcomes that `pick` takes, as they are stored.
fn names(outcomes: &[Outcome], pick: impl Fn(&Outcome) -> Option<&str>) -> Vec<&str> {
    outcomes.iter().filter_map(pick).collect()
}

/// Names in one line, separated by commas. Each name is escaped.
fn list(names: &[&str]) -> String {
    names
        .iter()
        .map(|name| escape(name).into_owned())
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_check_that_passed_is_listed_by_name() {
        let outcomes = [
            Outcome::Passed("first".to_owned()),
            Outcome::Passed("second".to_owned()),
        ];
        assert_eq!(
            report(Budget::default(), &outcomes).into_inner(),
            "all 2 checks passed: first, second"
        );
    }
}
