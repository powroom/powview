//! `powview tables`, `powview describe` and `powview query`.

use std::collections::HashMap;

use reqwest::Method;
use serde::Deserialize;

use powview_core::query::agent::{AgentColumn, AgentTable, AgentTableDescription};

use crate::cli::args::{DescribeArgs, QueryArgs, TableName, TablesArgs};
use crate::cli::context::{AuthMode, Context};
use crate::cli::error::Error;
use crate::cli::http::{self, Endpoint};
use crate::cli::output::{
    Output, pretty_raw, render_table, replace_control_chars, wire_name, yes_no,
};
use crate::routes::v1::body::QueryBody;

/// The answer of `POST /api/v1/query`, as the CLI reads it.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueryAnswer {
    /// The result columns, in order.
    columns: Vec<AgentColumn>,
    /// One object per row, keyed by column name. Every cell is text or null.
    rows: Vec<HashMap<String, Option<String>>>,
    /// Rows changed or returned, when the database reports it.
    row_count: Option<u64>,
    /// The command tag the database reports, such as `UPDATE`.
    command: Option<String>,
    /// Whether the answer stopped at the row limit.
    truncated: bool,
    /// How long the query took on the server.
    duration_ms: u64,
}

/// `powview tables <conn> [--schema S] [--json]`.
pub(crate) async fn tables(
    context: &Context,
    output: &Output,
    args: &TablesArgs,
) -> Result<u8, Error> {
    let mut endpoint = Endpoint::path(&["api", "v1", "connections", args.conn.as_str(), "tables"]);
    if let Some(schema) = &args.schema {
        endpoint = endpoint.query("schema", schema.as_str());
    }
    let answer =
        http::api::<Vec<AgentTable>>(context, Method::GET, &endpoint, AuthMode::Default).await?;
    if args.json {
        output.line(&pretty_raw(&answer.raw)?)?;
        return Ok(0);
    }
    let tables = answer.value;
    if tables.is_empty() {
        output.line("No tables found.")?;
        return Ok(0);
    }
    let headers = ["SCHEMA", "NAME", "KIND", "ROWS", "COMMENT"]
        .map(ToOwned::to_owned)
        .to_vec();
    let rows = tables
        .iter()
        .map(|table| {
            Ok(vec![
                table.schema.clone(),
                table.name.clone(),
                wire_name(&table.kind)?,
                table
                    .estimated_rows
                    .map(|rows| rows.to_string())
                    .unwrap_or_default(),
                table.comment.clone().unwrap_or_default(),
            ])
        })
        .collect::<Result<Vec<_>, Error>>()?;
    output.line(&render_table(&headers, &rows))?;
    Ok(0)
}

/// `powview describe <conn> <table> [--schema S] [--json]`.
pub(crate) async fn describe(
    context: &Context,
    output: &Output,
    args: &DescribeArgs,
) -> Result<u8, Error> {
    let table = TableName::from_argument(&args.table, args.schema.as_deref());
    let endpoint = Endpoint::path(&[
        "api",
        "v1",
        "connections",
        args.conn.as_str(),
        "tables",
        table.schema.as_str(),
        table.name.as_str(),
    ]);
    let answer =
        http::api::<AgentTableDescription>(context, Method::GET, &endpoint, AuthMode::Default)
            .await?;
    if args.json {
        output.line(&pretty_raw(&answer.raw)?)?;
        return Ok(0);
    }
    let description = answer.value;
    output.line(&format!("{}.{}", description.schema, description.name))?;
    output.line("")?;
    let headers = ["NAME", "TYPE", "NULL", "DEFAULT", "KEY", "REFERENCES"]
        .map(ToOwned::to_owned)
        .to_vec();
    let rows: Vec<Vec<String>> = description
        .columns
        .iter()
        .map(|column| {
            vec![
                column.name.clone(),
                column.type_name.clone(),
                yes_no(column.nullable).to_owned(),
                column.default_value.clone().unwrap_or_default(),
                if column.primary_key {
                    "PK".to_owned()
                } else {
                    String::new()
                },
                column
                    .references
                    .as_ref()
                    .map(|reference| {
                        format!(
                            "{}.{}({})",
                            reference.schema, reference.table, reference.column
                        )
                    })
                    .unwrap_or_default(),
            ]
        })
        .collect();
    output.line(&render_table(&headers, &rows))?;
    if !description.indexes.is_empty() {
        output.line("")?;
        output.line("INDEXES")?;
        for index in &description.indexes {
            output.line(&format!("  {}", replace_control_chars(&index.name)))?;
            output.line(&format!("    {}", replace_control_chars(&index.definition)))?;
        }
    }
    Ok(0)
}

/// `powview query <conn> "<sql>" [--write] [--json] [--max-rows N]`.
pub(crate) async fn query(
    context: &Context,
    output: &Output,
    args: &QueryArgs,
) -> Result<u8, Error> {
    let max_rows = args
        .max_rows
        .map(i64::try_from)
        .transpose()
        .map_err(|_| Error::message("--max-rows is too large."))?;
    let body = QueryBody {
        connection: args.conn.clone(),
        sql: args.sql.clone(),
        database: None,
        max_rows,
        write: args.write.then_some(true),
    };
    let answer = http::api_send::<QueryAnswer, _>(
        context,
        Method::POST,
        &Endpoint::path(&["api", "v1", "query"]),
        AuthMode::Default,
        &body,
    )
    .await?;
    if args.json {
        output.line(&pretty_raw(&answer.raw)?)?;
        return Ok(0);
    }
    print_query_result(output, &answer.value)?;
    Ok(0)
}

/// Prints a query answer as a table, or as a one-line status when it has no
/// columns.
///
/// # Errors
/// [`Error::Answer`] when a row lacks a column.
fn print_query_result(output: &Output, result: &QueryAnswer) -> Result<(), Error> {
    let ms = format!("{} ms", result.duration_ms);
    if result.columns.is_empty() {
        let mut parts = vec![result.command.clone().unwrap_or_else(|| "Done".to_owned())];
        if let Some(count) = result.row_count {
            parts.push(format!("{count} rows affected"));
        }
        parts.push(ms);
        output.line(&parts.join(" · "))?;
        return Ok(());
    }

    let headers: Vec<String> = result
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    let table = result
        .rows
        .iter()
        .map(|row| {
            result
                .columns
                .iter()
                .map(|column| match row.get(&column.name) {
                    Some(Some(text)) => Ok(text.clone()),
                    Some(None) => Ok("NULL".to_owned()),
                    None => Err(Error::Answer(format!(
                        "a row has no value for column {}",
                        column.name
                    ))),
                })
                .collect::<Result<Vec<_>, Error>>()
        })
        .collect::<Result<Vec<_>, Error>>()?;
    output.line(&render_table(&headers, &table))?;
    if result.truncated {
        output.line(&format!("first {} rows shown · {ms}", result.rows.len()))?;
        return Ok(());
    }
    let count = result.row_count.unwrap_or(result.rows.len() as u64);
    let word = if count == 1 { "row" } else { "rows" };
    output.line(&format!("{count} {word} · {ms}"))?;
    Ok(())
}
