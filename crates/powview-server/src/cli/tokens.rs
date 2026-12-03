//! `powview token ...` and `powview audit`.

use serde_json::{Map, Value};

use crate::cli::args::{Parsed, parse_positive_int};
use crate::cli::context::{AuthMode, Context};
use crate::cli::error::Error;
use crate::cli::http::{self, encode_uri_component};
use crate::cli::output::{
    Output, expiry_status, fields, js_number, js_value, render_table, short_time, yes_no,
};

/// `parseExpires`: never, 1y, or 1d to 3650d.
fn parse_expires(raw: &str) -> Result<Option<i64>, Error> {
    let value = raw.trim().to_lowercase();
    if value == "never" {
        return Ok(None);
    }
    if value == "1y" {
        return Ok(Some(365));
    }
    let days = value
        .strip_suffix('d')
        .filter(|days| !days.is_empty() && days.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|days| days.parse::<u64>().ok());
    match days {
        Some(days) if (1..=3650).contains(&days) => Ok(Some(days as i64)),
        _ => Err(Error::message(
            "--expires takes 30d, 90d, 1y, never, or a number of days from 1d to 3650d.",
        )),
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// `powview token create <name> ...`.
pub(crate) async fn create(
    context: &Context,
    output: &Output,
    parsed: &Parsed,
) -> Result<u8, Error> {
    let values = parsed.positionals(&["name"])?;
    let name = values[0].clone();
    let connections = match parsed.string("conn") {
        Some(value) => {
            let ids: Vec<String> = value
                .split(',')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(ToOwned::to_owned)
                .collect();
            if ids.is_empty() {
                return Err(Error::message(
                    "--conn needs at least one connection id or name.",
                ));
            }
            Some(ids)
        }
        None => None,
    };
    let expires = parsed.string("expires").map(parse_expires).transpose()?;

    let mut body = Map::new();
    body.insert("name".to_owned(), Value::String(name));
    if let Some(scope) = parsed.string("scope") {
        body.insert("scope".to_owned(), Value::String(scope.to_owned()));
    }
    if let Some(connections) = connections {
        body.insert(
            "connections".to_owned(),
            Value::Array(connections.into_iter().map(Value::String).collect()),
        );
    }
    if let Some(expires) = expires {
        body.insert(
            "expiresInDays".to_owned(),
            expires.map_or(Value::Null, |days| Value::Number(days.into())),
        );
    }
    let created = http::api(
        context,
        "POST",
        "/api/v1/tokens",
        AuthMode::Default,
        Some(&Value::Object(body)),
    )
    .await?;
    if parsed.boolean("json") {
        output.json(&created);
        return Ok(0);
    }
    output.line(&created.get("token").map(js_value).unwrap_or_default());
    output.line("");
    output.line("Save this token now. It is shown only once.");
    if let Some(info) = created.get("info") {
        print_token_info(output, info);
    }
    Ok(0)
}

fn print_token_info(output: &Output, info: &Value) {
    let connections = info.get("connections");
    let connections = match connections {
        Some(Value::String(value)) => value.clone(),
        Some(Value::Array(ids)) => ids.iter().map(js_value).collect::<Vec<_>>().join(","),
        _ => "undefined".to_owned(),
    };
    let expires = match info.get("expiresAt").filter(|value| !value.is_null()) {
        Some(value) => {
            let iso = js_value(value);
            format!(
                "{} ({})",
                short_time(&iso),
                expiry_status(Some(&iso), now_ms())
            )
        }
        None => "never".to_owned(),
    };
    output.text(&fields(&[
        ("ID".to_owned(), text(info, "id")),
        ("Name".to_owned(), text(info, "name")),
        ("Scope".to_owned(), text(info, "scope")),
        ("Connections".to_owned(), connections),
        ("Expires".to_owned(), expires),
    ]));
}

/// `powview token list [--json]`.
pub(crate) async fn list(context: &Context, output: &Output, parsed: &Parsed) -> Result<u8, Error> {
    parsed.positionals(&[])?;
    let tokens = http::api(context, "GET", "/api/v1/tokens", AuthMode::Default, None).await?;
    if parsed.boolean("json") {
        output.json(&tokens);
        return Ok(0);
    }
    let Some(tokens) = tokens.as_array() else {
        return Err(Error::NotJson);
    };
    if tokens.is_empty() {
        output.line("No API tokens yet. Create one with: powview token create <name>");
        return Ok(0);
    }
    let headers = [
        "ID",
        "NAME",
        "PREFIX",
        "SCOPE",
        "CONNECTIONS",
        "CREATED",
        "LAST USED",
        "EXPIRES",
    ]
    .map(ToOwned::to_owned)
    .to_vec();
    let rows: Vec<Vec<String>> = tokens
        .iter()
        .map(|token| {
            let connections = match token.get("connections") {
                Some(Value::String(value)) => value.clone(),
                Some(Value::Array(ids)) => ids.iter().map(js_value).collect::<Vec<_>>().join(","),
                _ => "undefined".to_owned(),
            };
            let expires_at = token.get("expiresAt").filter(|value| !value.is_null());
            vec![
                text(token, "id"),
                text(token, "name"),
                text(token, "prefix"),
                text(token, "scope"),
                connections,
                short_time(&text(token, "createdAt")),
                match token.get("lastUsedAt").filter(|value| !value.is_null()) {
                    Some(value) if value.as_str().is_some_and(|value| !value.is_empty()) => {
                        short_time(&js_value(value))
                    }
                    _ => "never".to_owned(),
                },
                expiry_status(expires_at.map(js_value).as_deref(), now_ms()),
            ]
        })
        .collect();
    output.line(&render_table(&headers, &rows));
    Ok(0)
}

/// `powview token revoke <id>`.
pub(crate) async fn revoke(
    context: &Context,
    output: &Output,
    parsed: &Parsed,
) -> Result<u8, Error> {
    let values = parsed.positionals(&["id"])?;
    let id = &values[0];
    let _ = http::api(
        context,
        "DELETE",
        &format!("/api/v1/tokens/{}", encode_uri_component(id)),
        AuthMode::Default,
        None,
    )
    .await?;
    output.line(&format!("Revoked token {id}."));
    Ok(0)
}

/// `powview audit [--limit N] [--json]`.
pub(crate) async fn audit(
    context: &Context,
    output: &Output,
    parsed: &Parsed,
) -> Result<u8, Error> {
    parsed.positionals(&[])?;
    let limit = match parsed.string("limit") {
        Some(value) => parse_positive_int(value, "--limit")?,
        None => 20.0,
    };
    let entries = http::api(
        context,
        "GET",
        &format!("/api/v1/audit?limit={}", js_number(limit)),
        AuthMode::Default,
        None,
    )
    .await?;
    if parsed.boolean("json") {
        output.json(&entries);
        return Ok(0);
    }
    let Some(entries) = entries.as_array() else {
        return Err(Error::NotJson);
    };
    if entries.is_empty() {
        output.line("No audit entries yet.");
        return Ok(0);
    }
    let headers = [
        "TIME",
        "SOURCE",
        "ACTOR",
        "CONNECTION",
        "ACCESS",
        "OK",
        "MS",
        "SQL",
    ]
    .map(ToOwned::to_owned)
    .to_vec();
    let rows: Vec<Vec<String>> = entries
        .iter()
        .map(|entry| {
            vec![
                short_time(&text(entry, "at")),
                text(entry, "source"),
                text(entry, "actor"),
                text(entry, "connectionName"),
                text(entry, "access"),
                yes_no(entry.get("ok").and_then(Value::as_bool).unwrap_or(false)).to_owned(),
                entry
                    .get("durationMs")
                    .and_then(Value::as_f64)
                    .map(js_number)
                    .unwrap_or_else(|| "undefined".to_owned()),
                text(entry, "sql")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" "),
            ]
        })
        .collect();
    output.line(&render_table(&headers, &rows));
    Ok(0)
}

fn text(value: &Value, key: &str) -> String {
    value
        .get(key)
        .map(js_value)
        .unwrap_or_else(|| "undefined".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expires_matches_the_reference_choices() {
        assert_eq!(parse_expires("never").unwrap(), None);
        assert_eq!(parse_expires("1y").unwrap(), Some(365));
        assert_eq!(parse_expires(" 1Y ").unwrap(), Some(365));
        assert_eq!(parse_expires("30d").unwrap(), Some(30));
        assert_eq!(parse_expires("3650d").unwrap(), Some(3650));
        for bad in ["0d", "3651d", "1w", "", "d", "-1d", "1.5d"] {
            let error = parse_expires(bad).unwrap_err().to_string();
            assert_eq!(
                error,
                "--expires takes 30d, 90d, 1y, never, or a number of days from 1d to 3650d."
            );
        }
    }
}
