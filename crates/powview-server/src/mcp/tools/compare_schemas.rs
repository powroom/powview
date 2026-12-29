//! `compare_schemas`: the differences in structure between two databases.

use std::collections::BTreeMap;

use powview_core::admin::compare_schemas::{
    Difference, Key, Kind, Structure, differences, read_structure,
};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::http::error::ApiError;
use crate::mcp::McpServer;
use crate::mcp::args::{ConnectionArg, DatabaseArg, MaxChars, SchemaArg};
use crate::mcp::call::{Answer, Caller, answer};
use crate::mcp::text::{Budget, Text, counted, escape};
use crate::routes::v1::access::readable_connection;

/// The longest definition that is shown whole, on each side of an arrow.
const SHOWN_CHARS: usize = 120;
/// The line that tells the agent where to read a definition that is not shown whole.
const FULL_DEFINITION: &str = "describe_object shows a definition in full";

/// One side of a comparison.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Side {
    connection: ConnectionArg,
    database: Option<DatabaseArg>,
    schema: Option<SchemaArg>,
}

/// The arguments of `compare_schemas`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CompareSchemasArgs {
    left: Side,
    right: Side,
    max_chars: Option<MaxChars>,
}

#[tool_router(router = compare_schemas_router, vis = "pub(super)")]
impl McpServer {
    /// Compare the structure of two databases or schemas: tables, columns, constraints, indexes, views, functions and types. Shows only the differences.
    #[tool(annotations(
        title = "Compare schemas",
        read_only_hint = true,
        open_world_hint = false
    ))]
    async fn compare_schemas(
        &self,
        caller: Caller,
        Parameters(args): Parameters<CompareSchemasArgs>,
    ) -> Answer {
        let budget = MaxChars::budget(args.max_chars);
        answer(budget, async {
            let ((left_connection, left), (right_connection, right)) = tokio::try_join!(
                self.structure(&caller, &args.left, "left"),
                self.structure(&caller, &args.right, "right"),
            )?;
            if left_connection == right_connection
                && left.database == right.database
                && left.schema == right.schema
            {
                return Err(ApiError::bad_request(
                    "Both sides are the same database and schema, so there is nothing to compare. Name another connection, database or schema on one side.",
                ));
            }
            Ok(differences_text(budget, &left, &right))
        })
        .await
    }

    /// The structure of one side, with the id of its connection. A failure names the side.
    async fn structure(
        &self,
        caller: &Caller,
        side: &Side,
        name: &str,
    ) -> Result<(String, Structure), ApiError> {
        let schema = side.schema.as_deref();
        let outcome = async {
            let connection = readable_connection(&self.state, &caller.0, &side.connection).await?;
            let structure = self
                .read(
                    caller,
                    &side.connection,
                    side.database.as_ref(),
                    async |connection| read_structure(connection, schema).await,
                )
                .await?;
            Ok::<_, ApiError>((connection.id, structure))
        };
        outcome.await.map_err(|error| error.about(name))
    }
}

/// The differences, one line each, with the status line first.
fn differences_text(budget: Budget, left: &Structure, right: &Structure) -> Text {
    let found = differences(left, right);
    if found.is_empty() {
        let tables = left.count(Kind::Table);
        let views = left.count(Kind::View) + left.count(Kind::MaterializedView);
        let functions =
            left.count(Kind::Function) + left.count(Kind::Procedure) + left.count(Kind::Aggregate);
        return budget.text(&format!(
            "no differences: {}, {}, {} compared",
            counted(tables, "table", "tables"),
            counted(views, "view", "views"),
            counted(functions, "function", "functions"),
        ));
    }
    let mut lines: Vec<String> = found.iter().map(difference_line).collect();
    let total = found.len();
    if found.iter().any(is_summary) {
        lines.push(FULL_DEFINITION.to_owned());
    }
    let narrower: &[&str] = match left.schema {
        None => &["name a schema"],
        Some(_) => &[],
    };
    budget.lines(&lines, |shown| {
        let words = ("difference", "differences");
        let listed = budget.listed(shown.min(total), total, words, narrower);
        format!("{listed}; left to right (- only in left, + only in right, ~ changed)")
    })
}

/// Whether a changed definition is shown as a count of lines, not in full.
fn is_summary(difference: &Difference) -> bool {
    matches!(difference, Difference::Changed { left, right, .. } if !fits(left, right))
}

/// Whether two definitions are each one line of at most [`SHOWN_CHARS`] characters.
fn fits(left: &str, right: &str) -> bool {
    [left, right]
        .iter()
        .all(|text| !text.contains('\n') && text.chars().count() <= SHOWN_CHARS)
}

/// One line of the answer for a difference.
fn difference_line(difference: &Difference) -> String {
    match difference {
        Difference::OnlyLeft(key) => escape(&format!("- {}", subject(key))).into_owned(),
        Difference::OnlyRight(key) => escape(&format!("+ {}", subject(key))).into_owned(),
        Difference::Changed { key, left, right } => {
            let change = if fits(left, right) {
                format!("{left} -> {right}")
            } else {
                counted(changed_lines(left, right), "line differs", "lines differ")
            };
            escape(&format!("~ {}: {change}", subject(key))).into_owned()
        }
    }
}

/// The kind and the name of an object. A column is named by its table and its name. A constraint,
/// index, trigger or policy names its table.
fn subject(key: &Key) -> String {
    match &key.table {
        Some(table) if key.kind == Kind::Column => format!("column {table}.{}", key.name),
        Some(table) => format!("{} {} on {table}", key.kind.word(), key.name),
        None => format!("{} {}", key.kind.word(), key.name),
    }
}

/// How many lines differ between two definitions. A line that is only on one side counts once. The
/// larger of the two counts is the answer, so a changed line counts once, and so does an added or
/// removed one.
fn changed_lines(left: &str, right: &str) -> usize {
    let mut balance: BTreeMap<&str, i64> = BTreeMap::new();
    for line in left.lines() {
        *balance.entry(line).or_default() += 1;
    }
    for line in right.lines() {
        *balance.entry(line).or_default() -= 1;
    }
    let (mut only_left, mut only_right) = (0_usize, 0_usize);
    for count in balance.values() {
        let lines = usize::try_from(count.unsigned_abs()).unwrap_or(usize::MAX);
        if *count > 0 {
            only_left += lines;
        } else {
            only_right += lines;
        }
    }
    only_left.max(only_right)
}
