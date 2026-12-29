//! `schema_relations`: the foreign keys of a database.

use powview_core::admin::foreign_keys::{ForeignKeyInfo, list_foreign_keys};
use powview_core::admin::introspect::{SchemaInfo, selected_schemas};
use powview_core::query::literal::display_ident;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::mcp::McpServer;
use crate::mcp::args::{ConnectionArg, DatabaseArg, MaxChars, SchemaArg};
use crate::mcp::call::{Answer, Caller, answer};
use crate::mcp::text::{Budget, Text, column_refs, escape, not_validated, on_delete, table_ref};
use crate::mcp::tools::by_schema::BySchema;

/// The arguments of `schema_relations`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SchemaRelationsArgs {
    connection: ConnectionArg,
    database: Option<DatabaseArg>,
    schema: Option<SchemaArg>,
    max_chars: Option<MaxChars>,
}

#[tool_router(router = schema_relations_router, vis = "pub(super)")]
impl McpServer {
    /// List every foreign key of a schema, or of all schemas, and what a delete does. Use it to see how tables join.
    #[tool(annotations(
        title = "List relations",
        read_only_hint = true,
        open_world_hint = false
    ))]
    async fn schema_relations(
        &self,
        caller: Caller,
        Parameters(args): Parameters<SchemaRelationsArgs>,
    ) -> Answer {
        let budget = MaxChars::budget(args.max_chars);
        answer(budget, async {
            let schema = args.schema.as_deref();
            let database = args.database.as_ref();
            let (schemas, keys) = self
                .read(&caller, &args.connection, database, async |connection| {
                    Ok((
                        selected_schemas(connection, schema).await?,
                        list_foreign_keys(connection, schema).await?,
                    ))
                })
                .await?;
            Ok(relations_text(budget, schema, &schemas, &keys))
        })
        .await
    }
}

/// The foreign keys with a line for each schema before them. A schema without foreign keys says so.
/// When the keys do not fit, the last ones are left out and the status says how many are shown.
fn relations_text(
    budget: Budget,
    schema: Option<&str>,
    schemas: &[SchemaInfo],
    keys: &[ForeignKeyInfo],
) -> Text {
    if keys.is_empty() {
        let place = match schema {
            Some(name) => escape(&display_ident(name)).into_owned(),
            None => "the user schemas".to_owned(),
        };
        return budget.text(&format!("no foreign keys in {place}"));
    }
    let list = BySchema::new(schemas, " (no foreign keys)", |schema| {
        let own = keys.iter().filter(|key| key.from_schema == schema);
        own.map(key_line).collect()
    });
    let narrower: &[&str] = match schema {
        None => &["name a schema"],
        Some(_) => &[],
    };
    budget.lines(&list.lines, |shown| {
        let words = ("foreign key", "foreign keys");
        budget.listed(list.items_in(shown), keys.len(), words, narrower)
    })
}

/// One foreign key: its columns, the referenced table and columns, and what a delete does. The
/// referenced table has its schema only when it is in another schema than the referring table.
fn key_line(key: &ForeignKeyInfo) -> String {
    let referring = format!(
        "{}.{}",
        escape(&display_ident(&key.from_table)),
        column_refs(&key.from_columns)
    );
    let referenced = format!(
        "{}.{}",
        table_ref(&key.to_schema, &key.to_table, &key.from_schema),
        column_refs(&key.to_columns)
    );
    format!(
        "{referring} -> {referenced}{}{}",
        on_delete(key.on_delete),
        not_validated(key.validated),
    )
}
