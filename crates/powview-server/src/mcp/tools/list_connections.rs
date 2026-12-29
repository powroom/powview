//! `list_connections`: the connections that the caller can use.

use std::collections::HashMap;

use powview_core::auth::principal::Access;
use powview_core::connections::types::ConnectionConfig;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::mcp::McpServer;
use crate::mcp::args::MaxChars;
use crate::mcp::call::{Answer, Caller, answer};
use crate::mcp::text::escape;
use crate::routes::v1::access::accessible_connections;

/// The arguments of `list_connections`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListConnectionsArgs {
    max_chars: Option<MaxChars>,
}

#[tool_router(router = list_connections_router, vis = "pub(super)")]
impl McpServer {
    /// List the PostgreSQL connections you can use, with your access: read or write.
    #[tool(annotations(
        title = "List connections",
        read_only_hint = true,
        open_world_hint = false
    ))]
    async fn list_connections(
        &self,
        caller: Caller,
        Parameters(args): Parameters<ListConnectionsArgs>,
    ) -> Answer {
        let budget = MaxChars::budget(args.max_chars);
        answer(budget, async {
            let connections = accessible_connections(&self.state, &caller.0).await?;
            let mut names: HashMap<&str, usize> = HashMap::new();
            for (connection, _) in &connections {
                *names.entry(&connection.name).or_default() += 1;
            }
            let lines: Vec<String> = connections
                .iter()
                .map(|(connection, access)| {
                    line(connection, *access, names[connection.name.as_str()] > 1)
                })
                .collect();
            Ok(budget.lines(&lines, |shown| {
                budget.listed(shown, lines.len(), ("connection", "connections"), &[])
            }))
        })
        .await
    }
}

/// The line of a connection. Its id is only needed when another one has the same name.
fn line(connection: &ConnectionConfig, access: Access, same_name: bool) -> String {
    let id = if same_name {
        format!(" (id {})", connection.id)
    } else {
        String::new()
    };
    let production = if connection.production {
        ", production"
    } else {
        ""
    };
    let access = match access {
        Access::Write => "write",
        Access::Read | Access::None => "read",
    };
    format!(
        "{}{id}: {access}{production}, database {} on {}:{} as {}",
        escape(&connection.name),
        escape(&connection.database),
        escape(&connection.host),
        connection.port,
        escape(&connection.user),
    )
}
