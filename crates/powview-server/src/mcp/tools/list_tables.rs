//! `list_tables`: the tables and views of a database, by schema.

use powview_core::admin::introspect::{
    RelationInfo, RelationKind, SchemaInfo, list_relations, selected_schemas,
};
use powview_core::query::literal::display_ident;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::mcp::McpServer;
use crate::mcp::args::{ConnectionArg, DatabaseArg, MaxChars, SchemaArg};
use crate::mcp::call::{Answer, Caller, answer};
use crate::mcp::text::{Budget, Text, counted, escape, kind_word, short_comment};
use crate::mcp::tools::by_schema::BySchema;

/// The arguments of `list_tables`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListTablesArgs {
    connection: ConnectionArg,
    database: Option<DatabaseArg>,
    schema: Option<SchemaArg>,
    max_chars: Option<MaxChars>,
}

#[tool_router(router = list_tables_router, vis = "pub(super)")]
impl McpServer {
    /// List the tables and views of a database by schema, with estimated row counts and comments.
    #[tool(annotations(title = "List tables", read_only_hint = true, open_world_hint = false))]
    async fn list_tables(
        &self,
        caller: Caller,
        Parameters(args): Parameters<ListTablesArgs>,
    ) -> Answer {
        let budget = MaxChars::budget(args.max_chars);
        answer(budget, async {
            let schema = args.schema.as_deref();
            let database = args.database.as_ref();
            let (schemas, relations) = self
                .read(&caller, &args.connection, database, async |connection| {
                    Ok((
                        selected_schemas(connection, schema).await?,
                        list_relations(connection, schema).await?,
                    ))
                })
                .await?;
            Ok(tables_text(budget, schema, &schemas, &relations))
        })
        .await
    }
}

/// The schemas with their relations. When it does not fit with the row counts and comments, only
/// the names are listed.
fn tables_text(
    budget: Budget,
    schema: Option<&str>,
    schemas: &[SchemaInfo],
    relations: &[RelationInfo],
) -> Text {
    let list = |line: &dyn Fn(&RelationInfo) -> String| {
        BySchema::new(schemas, " (empty)", |schema| {
            let own = relations.iter().filter(|found| found.schema == schema);
            own.map(line).collect()
        })
    };
    // A narrower call helps only when the call has not named a schema yet.
    let narrower: &[&str] = match schema {
        None => &["name a schema"],
        Some(_) => &[],
    };
    let (one, many) = ("table or view", "tables and views");
    let complete = list(&relation_line);
    let all = counted(relations.len(), one, many);
    if budget.holds(&complete.lines, &all) {
        return budget.lines(&complete.lines, |_| all.clone());
    }
    let names = list(&|relation| escape(&display_ident(&relation.name)).into_owned());
    budget.lines(&names.lines, |shown| {
        let shown = names.items_in(shown);
        if shown == relations.len() {
            let ways = [narrower, &["use describe_object"]].concat();
            format!(
                "{all}, names only: {} for rows and comments",
                budget.more(&ways)
            )
        } else {
            let ways = [narrower, &["use search_objects"]].concat();
            let listed = budget.listed(shown, relations.len(), (one, many), &ways);
            format!("{listed}; names only")
        }
    })
}

/// The line of a relation: its name, its kind when it is not a table, its rows and its comment.
fn relation_line(relation: &RelationInfo) -> String {
    let partition = match &relation.partition_of {
        Some(parent) => format!(" partition of {}", escape(&display_ident(parent))),
        None if relation.is_partition => " partition".to_owned(),
        None => String::new(),
    };
    let rows = match (relation.kind, relation.estimated_rows) {
        (RelationKind::View, _) | (_, None) => String::new(),
        (_, Some(rows)) => format!(" ~{}", counted(rows, "row", "rows")),
    };
    format!(
        "{}{}{partition}{rows}{}",
        escape(&display_ident(&relation.name)),
        kind_word(relation.kind),
        short_comment(relation.comment.as_deref()),
    )
}
