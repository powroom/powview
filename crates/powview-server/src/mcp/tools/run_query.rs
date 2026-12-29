//! `run_query`: runs SQL of the agent, or a saved query.

use powview_core::auth::audit::AuditSource;
use powview_core::query::agent::{AgentQueryResult, MAX_ROWS};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::http::error::ApiError;
use crate::mcp::McpServer;
use crate::mcp::args::{ConnectionArg, DatabaseArg, MaxChars, MaxRows};
use crate::mcp::call::{Answer, Caller, answer};
use crate::mcp::text::{Budget, Shown, Text, counted, either, number};
use crate::routes::v1::access::{QueryInput, run_query};

/// The arguments of `run_query`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RunQueryArgs {
    connection: ConnectionArg,
    database: Option<DatabaseArg>,
    /// The SQL to run: one read-only statement, or with write any number of statements, which run in one transaction.
    sql: Option<String>,
    /// Instead of sql: the name of a saved query, see list_saved_queries.
    saved_query: Option<String>,
    max_rows: Option<MaxRows>,
    /// Set true to change data or the structure and keep the changes. test_change tries them first without keeping them.
    write: Option<bool>,
    max_chars: Option<MaxChars>,
}

#[tool_router(router = run_query_router, vis = "pub(super)")]
impl McpServer {
    /// Run SQL and return its rows. Read-only unless write is true and your access is write.
    #[tool(annotations(
        title = "Run a query",
        read_only_hint = false,
        destructive_hint = true,
        idempotent_hint = false,
        open_world_hint = false
    ))]
    async fn run_query(
        &self,
        caller: Caller,
        Parameters(args): Parameters<RunQueryArgs>,
    ) -> Answer {
        let budget = MaxChars::budget(args.max_chars);
        answer(budget, async {
            let database = args.database.map(|name| name.to_string());
            let (sql, database) = match (args.sql, args.saved_query) {
                (Some(sql), None) => (sql, database),
                (None, Some(name)) => {
                    let query = self.saved_query(&caller, &args.connection, &name).await?;
                    // The query runs where it was written for, unless the call names a database.
                    (query.sql, database.or(query.database))
                }
                _ => {
                    return Err(ApiError::bad_request(
                        "Give either `sql` or `saved_query`, not both.",
                    ));
                }
            };
            let input = QueryInput {
                connection: args.connection.to_string(),
                sql,
                database,
                max_rows: args.max_rows.map(|MaxRows(rows)| rows),
                write: args.write.unwrap_or(false),
                explain: None,
            };
            let result = run_query(&self.state, &caller.0, AuditSource::Mcp, &input).await?;
            Ok(result_text(budget, &result))
        })
        .await
    }
}

/// The rows of a query, or what a statement without rows did.
fn result_text(budget: Budget, result: &AgentQueryResult) -> Text {
    let time = format!("({} ms)", number(result.duration_ms));
    if result.columns.is_empty() && result.rows.is_empty() {
        let command = result.command.as_deref().unwrap_or("done");
        let rows = match result.row_count {
            None => String::new(),
            Some(rows) => format!(": {}", counted(rows, "row", "rows")),
        };
        return budget.text(&format!("{command}{rows} {time}"));
    }
    let rows = result.rows.cells();
    budget.table(
        result.rows.keys().iter().map(String::as_str),
        rows,
        |shown| {
            format!(
                "{} {time}",
                rows_status(budget, shown, rows.len(), result.truncated)
            )
        },
    )
}

/// How many rows are shown, and how to see the others.
fn rows_status(budget: Budget, shown: &Shown, read: usize, more: bool) -> String {
    let cut = shown.cut_note();
    if shown.rows < read {
        format!(
            "first {} of {}{} rows: {}{cut}",
            number(shown.rows),
            number(read),
            if more { "+" } else { "" },
            budget.more(&["name fewer columns", "filter", "aggregate"]),
        )
    } else if more {
        let ways: &[&str] = if read < MAX_ROWS {
            &["filter", "aggregate", "raise max_rows"]
        } else {
            &["filter", "aggregate"]
        };
        format!(
            "first {} rows, more exist: {}{cut}",
            number(read),
            either(ways)
        )
    } else {
        format!("{}{cut}", counted(read, "row", "rows"))
    }
}
