//! `list_databases`: the databases of a server.

use powview_core::admin::introspect::{DatabaseInfo, list_databases};
use powview_core::query::literal::display_ident;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::mcp::McpServer;
use crate::mcp::args::{ConnectionArg, MaxChars};
use crate::mcp::call::{Answer, Caller, answer};
use crate::mcp::text::{escape, short_comment, size};

/// The arguments of `list_databases`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListDatabasesArgs {
    connection: ConnectionArg,
    max_chars: Option<MaxChars>,
}

#[tool_router(router = list_databases_router, vis = "pub(super)")]
impl McpServer {
    /// List the databases on the server of a connection, with their sizes.
    #[tool(annotations(
        title = "List databases",
        read_only_hint = true,
        open_world_hint = false
    ))]
    async fn list_databases(
        &self,
        caller: Caller,
        Parameters(args): Parameters<ListDatabasesArgs>,
    ) -> Answer {
        let budget = MaxChars::budget(args.max_chars);
        answer(budget, async {
            let databases = self
                .read(&caller, &args.connection, None, async |connection| {
                    list_databases(connection, false).await
                })
                .await?;
            let lines: Vec<String> = databases.iter().map(line).collect();
            Ok(budget.lines(&lines, |shown| {
                budget.listed(shown, lines.len(), ("database", "databases"), &[])
            }))
        })
        .await
    }
}

/// The line of a database: its name, its size, whether it is the one of the connection, and its
/// comment.
fn line(database: &DatabaseInfo) -> String {
    let mut line = escape(&display_ident(&database.name)).into_owned();
    match database.size {
        Some(bytes) => {
            line.push(' ');
            line.push_str(&size(bytes));
        }
        None => line.push_str(" (no access)"),
    }
    if database.is_current {
        line.push_str(" (this connection)");
    }
    line.push_str(&short_comment(database.comment.as_deref()));
    line
}
