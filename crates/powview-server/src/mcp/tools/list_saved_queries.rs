//! `list_saved_queries`: the queries that people saved in pow/view.

use std::collections::HashMap;

use powview_core::saved::queries::SavedQuery;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::mcp::McpServer;
use crate::mcp::args::{ConnectionArg, MaxChars};
use crate::mcp::call::{Answer, Caller, answer};
use crate::mcp::text::{Budget, Text, escape, statement};

/// The arguments of `list_saved_queries`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListSavedQueriesArgs {
    connection: ConnectionArg,
    /// The name or id of one saved query, to read all of its SQL.
    name: Option<String>,
    max_chars: Option<MaxChars>,
}

#[tool_router(router = list_saved_queries_router, vis = "pub(super)")]
impl McpServer {
    /// List the SQL queries that people saved in pow/view for this connection. run_query runs one with saved_query.
    #[tool(annotations(
        title = "List saved queries",
        read_only_hint = true,
        open_world_hint = false
    ))]
    async fn list_saved_queries(
        &self,
        caller: Caller,
        Parameters(args): Parameters<ListSavedQueriesArgs>,
    ) -> Answer {
        let budget = MaxChars::budget(args.max_chars);
        answer(budget, async {
            match args.name.as_deref() {
                None => {
                    let queries = self.saved_queries(&caller, &args.connection).await?;
                    Ok(list_text(budget, &queries))
                }
                Some(name) => {
                    let query = self.saved_query(&caller, &args.connection, name).await?;
                    Ok(query_text(budget, &query))
                }
            }
        })
        .await
    }
}

/// The saved queries, one line each: the name, the start of the SQL, the database and whether it is
/// a check. An id is added when two queries have the same name.
fn list_text(budget: Budget, queries: &[SavedQuery]) -> Text {
    if queries.is_empty() {
        return budget.text("no saved queries for this connection");
    }
    let mut names: HashMap<&str, usize> = HashMap::new();
    for query in queries {
        *names.entry(query.name.as_str()).or_default() += 1;
    }
    let lines: Vec<String> = queries
        .iter()
        .map(|query| {
            let id = if names[query.name.as_str()] > 1 {
                format!(" (id {})", escape(&query.id))
            } else {
                String::new()
            };
            let notes = match (&query.database, query.check) {
                (Some(database), true) => format!(" (database {}, check)", escape(database)),
                (Some(database), false) => format!(" (database {})", escape(database)),
                (None, true) => " (check)".to_owned(),
                (None, false) => String::new(),
            };
            format!(
                "{}{id}: {}{notes}",
                escape(&query.name),
                statement(&query.sql)
            )
        })
        .collect();
    budget.lines(&lines, |shown| {
        budget.listed(shown, lines.len(), ("saved query", "saved queries"), &[])
    })
}

/// One saved query in full: its name, where it belongs and whether it is a check in the status line,
/// then its SQL as it is. When it does not fit, the status says how many of its lines are shown.
fn query_text(budget: Budget, query: &SavedQuery) -> Text {
    let place = match (&query.database, &query.connection_id) {
        (Some(database), _) => format!(", for database {}", escape(database)),
        (None, Some(_)) => ", for this connection".to_owned(),
        (None, None) => ", for every connection".to_owned(),
    };
    let check = if query.check { ", a check" } else { "" };
    let head = format!("{}{place}{check}", escape(&query.name));
    let lines: Vec<String> = query.sql.lines().map(str::to_owned).collect();
    budget.lines(&lines, |shown| {
        format!("{head}{}", budget.lines_note(shown, lines.len()))
    })
}
