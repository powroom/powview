//! `search_objects`: finds objects by a part of their name.

use powview_core::admin::search::{ObjectKind, SearchMatch, search_objects, words};
use powview_core::query::literal::display_ident;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::mcp::McpServer;
use crate::mcp::args::{ConnectionArg, DatabaseArg, MaxChars};
use crate::mcp::call::{Answer, Caller, answer};
use crate::mcp::text::{Budget, Text, counted, either, escape};

/// The most objects that one search reads. A search that finds more says so.
const LIMIT: i64 = 200;

/// A kind of object to look for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Kind {
    /// Tables, foreign tables and partitioned tables.
    Table,
    /// Views and materialized views.
    View,
    /// Columns of tables and views.
    Column,
    /// Indexes.
    Index,
    /// Functions and procedures.
    Function,
    /// Enums, domains, composite and range types.
    Type,
    /// Sequences.
    Sequence,
    /// Triggers.
    Trigger,
}

impl Kind {
    /// The kind of the search.
    fn object_kind(self) -> ObjectKind {
        match self {
            Self::Table => ObjectKind::Table,
            Self::View => ObjectKind::View,
            Self::Column => ObjectKind::Column,
            Self::Index => ObjectKind::Index,
            Self::Function => ObjectKind::Function,
            Self::Type => ObjectKind::Type,
            Self::Sequence => ObjectKind::Sequence,
            Self::Trigger => ObjectKind::Trigger,
        }
    }
}

/// The arguments of `search_objects`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SearchObjectsArgs {
    connection: ConnectionArg,
    database: Option<DatabaseArg>,
    /// Part of the name. Every word must occur in the full name: `order status` finds orders.status.
    query: String,
    /// Only these kinds of objects. Default: every kind.
    kinds: Option<Vec<Kind>>,
    max_chars: Option<MaxChars>,
}

#[tool_router(router = search_objects_router, vis = "pub(super)")]
impl McpServer {
    /// Find tables, views, columns, functions, types and other objects by a part of their name, in every schema.
    #[tool(annotations(
        title = "Search objects",
        read_only_hint = true,
        open_world_hint = false
    ))]
    async fn search_objects(
        &self,
        caller: Caller,
        Parameters(args): Parameters<SearchObjectsArgs>,
    ) -> Answer {
        let budget = MaxChars::budget(args.max_chars);
        answer(budget, async {
            let query = words(&args.query);
            let kinds: Vec<ObjectKind> = match &args.kinds {
                None => ObjectKind::ALL.to_vec(),
                Some(kinds) => kinds.iter().map(|kind| kind.object_kind()).collect(),
            };
            let (found, total) = self
                .read(
                    &caller,
                    &args.connection,
                    args.database.as_ref(),
                    async |connection| search_objects(connection, &query, &kinds, LIMIT).await,
                )
                .await?;
            Ok(found_text(budget, &args.query, &found, total))
        })
        .await
    }
}

/// The objects that were found, one line each, under a status line.
fn found_text(budget: Budget, query: &str, found: &[SearchMatch], total: i64) -> Text {
    let query = escape(query);
    if found.is_empty() {
        return budget.text(&format!(
            "no matches for \"{query}\"; try a shorter part of the name"
        ));
    }
    let lines: Vec<String> = found.iter().map(line).collect();
    budget.lines(&lines, |shown| {
        let all = format!("{} for \"{query}\"", counted(total, "match", "matches"));
        // A larger answer shows the objects that were read, and only a narrower search the others.
        let narrower = ["use more words", "name kinds"];
        if shown < lines.len() {
            format!("first {shown} of {all}: {}", budget.more(&narrower))
        } else if total > LIMIT {
            format!("first {shown} of {all}: {}", either(&narrower))
        } else {
            all
        }
    })
}

/// The line of an object: its kind, its full name and its detail.
fn line(object: &SearchMatch) -> String {
    let mut line = format!("{} {}", object.kind.code(), escape(&full_name(object)));
    if let Some(detail) = &object.detail {
        line.push(' ');
        line.push_str(&escape(detail));
    }
    line
}

/// The schema, the table and the name, each quoted only when it needs quotes.
fn full_name(object: &SearchMatch) -> String {
    let schema = display_ident(&object.schema);
    let name = display_ident(&object.name);
    match &object.table {
        Some(table) => format!("{schema}.{}.{name}", display_ident(table)),
        None => format!("{schema}.{name}"),
    }
}
