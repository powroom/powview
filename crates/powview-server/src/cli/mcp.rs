//! `powview mcp`: the stdio JSON-RPC bridge to `/mcp`.

use serde_json::{Map, Value};
use tokio::io::AsyncBufReadExt as _;

use crate::cli::args::Parsed;
use crate::cli::context::{AuthMode, Context, SIGN_IN_HINT};
use crate::cli::error::Error;
use crate::cli::http::{self, api_error_message, error_message};
use crate::cli::output::Output;

/// `powview mcp [--write]`.
pub(crate) async fn run(context: &Context, output: &Output, parsed: &Parsed) -> Result<u8, Error> {
    parsed.positionals(&[])?;
    let scope = if parsed.boolean("write") {
        "write"
    } else {
        "read"
    };
    let mut stdin = tokio::io::BufReader::new(tokio::io::stdin());
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = stdin
            .read_until(b'\n', &mut line)
            .await
            .map_err(Error::Io)?;
        if read == 0 {
            break;
        }
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        let text = String::from_utf8_lossy(&line);
        if text.trim().is_empty() {
            continue;
        }
        relay(context, output, &text, scope).await;
    }
    Ok(0)
}

async fn relay(context: &Context, output: &Output, line: &str, scope: &str) {
    let message: Value = match serde_json::from_str(line) {
        Ok(message) => message,
        Err(_) => {
            write_line(output, &error_reply(Value::Null, -32700, "Parse error"));
            return;
        }
    };
    let id = match &message {
        Value::Object(map) => map.get("id").cloned(),
        _ => None,
    };

    let mut headers = match context.auth_headers(AuthMode::Default).await {
        Ok(headers) => headers,
        Err(error) => {
            output.error_line(&error.to_string());
            reply_error(output, id.as_ref(), &error.to_string());
            return;
        }
    };
    headers.push(("X-PowView-Agent-Scope".to_owned(), scope.to_owned()));
    let response = match http::raw_request(context, "POST", "/mcp", &headers, Some(line)).await {
        Ok(response) => response,
        Err(error) => {
            output.error_line(&error.to_string());
            let text = format!("Cannot reach pow/view at {}.", context.server_url);
            reply_error(output, id.as_ref(), &text);
            return;
        }
    };

    if response.status == 202 {
        return;
    }
    if (200..=299).contains(&response.status) {
        match serde_json::from_str::<Value>(&response.text) {
            Ok(value) => write_line(output, &value),
            Err(_) => {
                output.error_line("pow/view sent a response that is not JSON.");
                reply_error(output, id.as_ref(), "Invalid response from pow/view.");
            }
        }
        return;
    }

    if response.status == 401 {
        output.error_line(&SIGN_IN_HINT.join("\n"));
    } else {
        output.error_line(&format!(
            "pow/view rejected an MCP request: {}",
            error_message(response.status, &response.text)
        ));
    }
    let text =
        api_error_message(&response.text).unwrap_or_else(|| format!("HTTP {}", response.status));
    reply_error(output, id.as_ref(), &text);
}

fn reply_error(output: &Output, id: Option<&Value>, message: &str) {
    if let Some(id) = id {
        write_line(output, &error_reply(id.clone(), -32000, message));
    }
}

fn error_reply(id: Value, code: i64, message: &str) -> Value {
    let mut error = Map::new();
    error.insert("code".to_owned(), Value::Number(code.into()));
    error.insert("message".to_owned(), Value::String(message.to_owned()));
    let mut reply = Map::new();
    reply.insert("jsonrpc".to_owned(), Value::String("2.0".to_owned()));
    reply.insert("id".to_owned(), id);
    reply.insert("error".to_owned(), Value::Object(error));
    Value::Object(reply)
}

fn write_line(output: &Output, value: &Value) {
    output.line(&serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_error_reply_is_compact_and_ordered() {
        let value = error_reply(Value::Null, -32700, "Parse error");
        assert_eq!(
            serde_json::to_string(&value).unwrap(),
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}"#
        );
    }

    #[test]
    fn notification_ids_are_absent() {
        let notification: Value =
            serde_json::from_str(r#"{"jsonrpc":"2.0","method":"x"}"#).unwrap();
        let Value::Object(map) = notification else {
            panic!("object");
        };
        assert!(map.get("id").is_none());
        let batch: Value = serde_json::from_str(r#"[{"id":1}]"#).unwrap();
        let id = match &batch {
            Value::Object(map) => map.get("id"),
            _ => None,
        };
        assert!(id.is_none());
    }
}
