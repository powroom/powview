//! `powview tables`, `powview describe` and `powview query`.

use serde_json::{Map, Value};

use crate::cli::args::{Parsed, parse_positive_int};
use crate::cli::context::{AuthMode, Context};
use crate::cli::error::Error;
use crate::cli::http::{self, conn_path, encode_uri_component};
use crate::cli::output::{
    Output, clean_line, js_json_number, js_number, js_value, render_table, yes_no,
};

/// `tableRef`: at most one dot separates schema and name; `public` otherwise.
fn table_ref(argument: &str, schema_flag: Option<&str>) -> (String, String) {
    if let Some(schema) = schema_flag {
        return (schema.to_owned(), argument.to_owned());
    }
    match argument.split_once('.') {
        Some((schema, name)) => (schema.to_owned(), name.to_owned()),
        None => ("public".to_owned(), argument.to_owned()),
    }
}

/// `powview tables <conn> [--schema S] [--json]`.
pub(crate) async fn tables(
    context: &Context,
    output: &Output,
    parsed: &Parsed,
) -> Result<u8, Error> {
    let values = parsed.positionals(&["conn"])?;
    let reference = &values[0];
    let query = match parsed.string("schema") {
        Some(schema) => format!("?schema={}", encode_uri_component(schema)),
        None => String::new(),
    };
    let tables = http::api(
        context,
        "GET",
        &format!("{}/tables{query}", conn_path(reference)),
        AuthMode::Default,
        None,
    )
    .await?;
    if parsed.boolean("json") {
        output.json(&tables);
        return Ok(0);
    }
    let Some(tables) = tables.as_array() else {
        return Err(Error::NotJson);
    };
    if tables.is_empty() {
        output.line("No tables found.");
        return Ok(0);
    }
    let headers = ["SCHEMA", "NAME", "KIND", "ROWS", "COMMENT"]
        .map(ToOwned::to_owned)
        .to_vec();
    let rows: Vec<Vec<String>> = tables
        .iter()
        .map(|table| {
            let estimated = table
                .get("estimatedRows")
                .filter(|value| !value.is_null())
                .and_then(Value::as_f64)
                .map(js_number)
                .unwrap_or_default();
            vec![
                text(table, "schema"),
                text(table, "name"),
                text(table, "kind"),
                estimated,
                optional_text(table, "comment"),
            ]
        })
        .collect();
    output.line(&render_table(&headers, &rows));
    Ok(0)
}

/// `powview describe <conn> <table> [--schema S] [--json]`.
pub(crate) async fn describe(
    context: &Context,
    output: &Output,
    parsed: &Parsed,
) -> Result<u8, Error> {
    let values = parsed.positionals(&["conn", "table"])?;
    let (schema, name) = table_ref(&values[1], parsed.string("schema"));
    let path = format!(
        "{}/tables/{}/{}",
        conn_path(&values[0]),
        encode_uri_component(&schema),
        encode_uri_component(&name)
    );
    let description = http::api(context, "GET", &path, AuthMode::Default, None).await?;
    if parsed.boolean("json") {
        output.json(&description);
        return Ok(0);
    }
    output.line(&format!(
        "{}.{}",
        text(&description, "schema"),
        text(&description, "name")
    ));
    output.line("");
    let headers = ["NAME", "TYPE", "NULL", "DEFAULT", "KEY", "REFERENCES"]
        .map(ToOwned::to_owned)
        .to_vec();
    let empty = Vec::new();
    let columns = description
        .get("columns")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let rows: Vec<Vec<String>> = columns
        .iter()
        .map(|column| {
            let references = column
                .get("references")
                .filter(|value| !value.is_null())
                .map(|reference| {
                    format!(
                        "{}.{}({})",
                        text(reference, "schema"),
                        text(reference, "table"),
                        text(reference, "column")
                    )
                })
                .unwrap_or_default();
            vec![
                text(column, "name"),
                text(column, "type"),
                yes_no(
                    column
                        .get("nullable")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                )
                .to_owned(),
                optional_text(column, "default"),
                if column
                    .get("primaryKey")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    "PK".to_owned()
                } else {
                    String::new()
                },
                references,
            ]
        })
        .collect();
    output.line(&render_table(&headers, &rows));
    let indexes = description
        .get("indexes")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    if !indexes.is_empty() {
        output.line("");
        output.line("INDEXES");
        for index in indexes {
            output.line(&format!("  {}", clean_line(&text(index, "name"))));
            output.line(&format!("    {}", clean_line(&text(index, "definition"))));
        }
    }
    Ok(0)
}

/// `powview query <conn> "<sql>" [--write] [--json] [--max-rows N]`.
pub(crate) async fn query(
    context: &Context,
    output: &Output,
    parsed: &Parsed,
) -> Result<u8, Error> {
    let values = parsed.positionals(&["conn", "sql"])?;
    let mut body = Map::new();
    body.insert("connection".to_owned(), Value::String(values[0].clone()));
    body.insert("sql".to_owned(), Value::String(values[1].clone()));
    if parsed.boolean("write") {
        body.insert("write".to_owned(), Value::Bool(true));
    }
    if let Some(max_rows) = parsed.string("max-rows") {
        let max_rows = parse_positive_int(max_rows, "--max-rows")?;
        body.insert(
            "maxRows".to_owned(),
            Value::Number(js_json_number(max_rows).ok_or_else(|| {
                Error::message("--max-rows must be a whole number of at least 1.")
            })?),
        );
    }
    let result = http::api(
        context,
        "POST",
        "/api/v1/query",
        AuthMode::Default,
        Some(&Value::Object(body)),
    )
    .await?;
    if parsed.boolean("json") {
        output.json(&result);
        return Ok(0);
    }
    print_query_result(output, &result);
    Ok(0)
}

fn print_query_result(output: &Output, result: &Value) {
    let empty = Vec::new();
    let columns = result
        .get("columns")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let rows = result
        .get("rows")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let duration = result
        .get("durationMs")
        .and_then(Value::as_f64)
        .map(js_number)
        .unwrap_or_else(|| "undefined".to_owned());
    let ms = format!("{duration} ms");
    if columns.is_empty() {
        let mut parts = Vec::new();
        match result.get("command").filter(|value| !value.is_null()) {
            Some(Value::String(command)) => parts.push(command.clone()),
            Some(other) => parts.push(js_value(other)),
            None => parts.push("Done".to_owned()),
        }
        if let Some(count) = result
            .get("rowCount")
            .filter(|value| !value.is_null())
            .and_then(Value::as_f64)
        {
            parts.push(format!("{} rows affected", js_number(count)));
        }
        parts.push(ms);
        output.line(&parts.join(" · "));
        return;
    }

    let headers: Vec<String> = columns.iter().map(|column| text(column, "name")).collect();
    let table: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            columns
                .iter()
                .map(|column| {
                    let name = text(column, "name");
                    match row.get(&name) {
                        None | Some(Value::Null) => "NULL".to_owned(),
                        Some(value) => js_value(value),
                    }
                })
                .collect()
        })
        .collect();
    output.line(&render_table(&headers, &table));
    if result
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        output.line(&format!("first {} rows shown · {ms}", rows.len()));
        return;
    }
    let count = result
        .get("rowCount")
        .and_then(Value::as_f64)
        .map(js_number)
        .unwrap_or_else(|| rows.len().to_string());
    let word = if count == "1" { "row" } else { "rows" };
    output.line(&format!("{count} {word} · {ms}"));
}

fn text(value: &Value, key: &str) -> String {
    value
        .get(key)
        .map(js_value)
        .unwrap_or_else(|| "undefined".to_owned())
}

fn optional_text(value: &Value, key: &str) -> String {
    value
        .get(key)
        .filter(|value| !value.is_null())
        .map(js_value)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_ref_prefers_the_schema_flag() {
        assert_eq!(table_ref("a.b", None), ("a".to_owned(), "b".to_owned()));
        assert_eq!(table_ref("a.b.c", None), ("a".to_owned(), "b.c".to_owned()));
        assert_eq!(
            table_ref("plain", None),
            ("public".to_owned(), "plain".to_owned())
        );
        assert_eq!(
            table_ref("a.b", Some("s")),
            ("s".to_owned(), "a.b".to_owned())
        );
    }
}
