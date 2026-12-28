//! `powview mcp`: the stdio JSON-RPC bridge to `/mcp`.
//!
//! Each line on stdin is one JSON-RPC message. It is sent to the server as it
//! came, and the server's answer is printed as one line. Ids are kept as their
//! original text, so a number too large for `f64` reaches the agent unchanged.

use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderName, HeaderValue};
use reqwest::{Body, Method, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use tokio::io::AsyncBufReadExt as _;

use crate::cli::args::McpArgs;
use crate::cli::context::{AuthMode, Context, stdin_error};
use crate::cli::error::Error;
use crate::cli::http::{self, Endpoint, error_message};
use crate::cli::output::Output;

/// The header that names the agent scope for this bridge.
const SCOPE_HEADER: HeaderName = HeaderName::from_static("x-powview-agent-scope");

/// The header that carries the protocol version after `initialize`.
const PROTOCOL_HEADER: HeaderName = HeaderName::from_static("mcp-protocol-version");

/// The fields of an incoming message the bridge reads. Everything else is
/// forwarded untouched.
#[derive(Debug, Deserialize)]
struct Incoming<'a> {
    /// The id, as the agent wrote it. `None` for notifications.
    #[serde(borrow)]
    id: Option<&'a RawValue>,
    /// The method name.
    method: Option<String>,
}

/// A JSON-RPC error reply the bridge writes itself.
#[derive(Debug, Serialize)]
struct ErrorReply<'a> {
    /// Always `2.0`.
    jsonrpc: &'static str,
    /// The request id, or `null` when it is unknown.
    id: Option<&'a RawValue>,
    /// The error object.
    error: ErrorBody<'a>,
}

/// The `error` object of an [`ErrorReply`].
#[derive(Debug, Serialize)]
struct ErrorBody<'a> {
    /// The JSON-RPC error code.
    code: i64,
    /// The human-readable message.
    message: &'a str,
}

/// What the server did with one forwarded message.
#[derive(Debug)]
enum Forwarded {
    /// The server accepted a notification and sent no answer.
    Accepted,
    /// The server's answer, as one line, and the protocol version it chose
    /// when the message was `initialize`.
    Answer {
        /// The answer text.
        line: String,
        /// The negotiated version, from an `initialize` answer.
        version: Option<String>,
    },
}

/// `powview mcp [--write]`.
pub(crate) async fn run(context: &Context, output: &Output, args: &McpArgs) -> Result<u8, Error> {
    let scope = if args.write { "write" } else { "read" };
    let mut stdin = tokio::io::BufReader::new(tokio::io::stdin());
    let mut line = Vec::new();
    let mut protocol_version: Option<String> = None;
    loop {
        line.clear();
        let read = stdin
            .read_until(b'\n', &mut line)
            .await
            .map_err(stdin_error)?;
        if read == 0 {
            break;
        }
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match std::str::from_utf8(&line) {
            Ok(text) => relay(context, output, text, scope, &mut protocol_version).await?,
            Err(_) => {
                output.error_line("The MCP message is not UTF-8 text.");
                write_reply(output, None, -32700, "Parse error")?;
            }
        }
    }
    Ok(0)
}

/// Forwards one message and prints its answer, or the error and an error reply
/// when the message has an id.
///
/// # Errors
/// [`Error`] when stdout cannot take a line. The bridge then ends.
async fn relay(
    context: &Context,
    output: &Output,
    text: &str,
    scope: &'static str,
    protocol_version: &mut Option<String>,
) -> Result<(), Error> {
    if serde_json::from_str::<&RawValue>(text).is_err() {
        return write_reply(output, None, -32700, "Parse error");
    }
    let incoming = serde_json::from_str::<Incoming>(text).ok();
    let id = incoming.as_ref().and_then(|message| message.id);
    let method = incoming.and_then(|message| message.method);

    match forward(
        context,
        text,
        method.as_deref(),
        scope,
        protocol_version.as_deref(),
    )
    .await
    {
        Ok(Forwarded::Accepted) => Ok(()),
        Ok(Forwarded::Answer { line, version }) => {
            if version.is_some() {
                *protocol_version = version;
            }
            output.line(&line)?;
            Ok(())
        }
        Err(error) => {
            let message = error.to_string();
            output.error_line(&message);
            match id {
                Some(id) => write_reply(output, Some(id), -32000, &message),
                None => Ok(()),
            }
        }
    }
}

/// Sends one message to `/mcp`.
///
/// # Errors
/// [`Error`] when the server cannot be reached, refuses the request, or sends an
/// answer that is not one line of JSON.
async fn forward(
    context: &Context,
    text: &str,
    method: Option<&str>,
    scope: &'static str,
    protocol_version: Option<&str>,
) -> Result<Forwarded, Error> {
    let mut headers = context.auth_headers(AuthMode::Default)?;
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("application/json, text/event-stream"),
    );
    headers.insert(SCOPE_HEADER, HeaderValue::from_static(scope));
    if let Some(version) = protocol_version {
        let value = HeaderValue::from_str(version)
            .map_err(|_| Error::message("The protocol version is not a valid header value."))?;
        headers.insert(PROTOCOL_HEADER, value);
    }
    let reply = http::exchange(
        context,
        Method::POST,
        &Endpoint::path(&["mcp"]),
        headers,
        Some(Body::from(text.to_owned())),
    )
    .await?;
    let status = reply.status;
    if status == StatusCode::ACCEPTED {
        return Ok(Forwarded::Accepted);
    }
    if status == StatusCode::UNAUTHORIZED {
        return Err(Error::message(
            context.unauthorized_message(AuthMode::Default),
        ));
    }
    if !status.is_success() {
        return Err(Error::message(format!(
            "pow/view rejected an MCP request: {}",
            error_message(status.as_u16(), &reply.body)
        )));
    }
    let body = std::str::from_utf8(&reply.body)
        .map_err(|_| Error::message("pow/view sent a response that is not UTF-8."))?
        .trim();
    if body.contains('\n') {
        return Err(Error::message(
            "pow/view sent an answer over several lines, which the stdio transport cannot carry.",
        ));
    }
    // The answer is relayed as it came, so only its JSON syntax is checked here. The fields are read
    // only for `initialize`, which has the protocol version to remember.
    serde_json::from_str::<&RawValue>(body).map_err(|_| Error::NotJson)?;
    let version = if method == Some("initialize") {
        let value = serde_json::from_str::<serde_json::Value>(body).map_err(|_| Error::NotJson)?;
        negotiated_version(&value)?
    } else {
        None
    };
    Ok(Forwarded::Answer {
        line: body.to_owned(),
        version,
    })
}

/// The `protocolVersion` of an `initialize` answer. An error answer has no
/// result and gives `None`.
///
/// # Errors
/// [`Error::Answer`] when the result has no string `protocolVersion`.
fn negotiated_version(answer: &serde_json::Value) -> Result<Option<String>, Error> {
    let Some(result) = answer.get("result") else {
        return Ok(None);
    };
    result
        .get("protocolVersion")
        .and_then(serde_json::Value::as_str)
        .map(|version| Some(version.to_owned()))
        .ok_or_else(|| Error::Answer("the initialize result has no protocolVersion".to_owned()))
}

/// Writes one JSON-RPC error reply on stdout, as one line.
///
/// # Errors
/// [`Error`] when stdout cannot take the line.
fn write_reply(
    output: &Output,
    id: Option<&RawValue>,
    code: i64,
    message: &str,
) -> Result<(), Error> {
    let reply = ErrorReply {
        jsonrpc: "2.0",
        id,
        error: ErrorBody { code, message },
    };
    let line = serde_json::to_string(&reply).expect("an error reply always serializes");
    output.line(&line)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_error_reply_is_compact_and_ordered() {
        let reply = ErrorReply {
            jsonrpc: "2.0",
            id: None,
            error: ErrorBody {
                code: -32700,
                message: "Parse error",
            },
        };
        assert_eq!(
            serde_json::to_string(&reply).unwrap(),
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}"#
        );
    }

    #[test]
    fn ids_too_large_for_f64_are_echoed_unchanged() {
        let message = r#"{"jsonrpc":"2.0","id":12345678901234567890,"method":"ping"}"#;
        let incoming = serde_json::from_str::<Incoming>(message).unwrap();
        assert_eq!(incoming.id.map(RawValue::get), Some("12345678901234567890"));
        let reply = ErrorReply {
            jsonrpc: "2.0",
            id: incoming.id,
            error: ErrorBody {
                code: -32000,
                message: "x",
            },
        };
        assert_eq!(
            serde_json::to_string(&reply).unwrap(),
            r#"{"jsonrpc":"2.0","id":12345678901234567890,"error":{"code":-32000,"message":"x"}}"#
        );
    }

    #[test]
    fn a_notification_has_no_id() {
        let incoming =
            serde_json::from_str::<Incoming>(r#"{"jsonrpc":"2.0","method":"notifications/x"}"#)
                .unwrap();
        assert!(incoming.id.is_none());
        assert_eq!(incoming.method.as_deref(), Some("notifications/x"));
    }

    #[test]
    fn negotiated_version_comes_from_the_initialize_result() {
        let answer =
            serde_json::json!({"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18"}});
        assert_eq!(
            negotiated_version(&answer).unwrap().as_deref(),
            Some("2025-06-18")
        );
        let failed = serde_json::json!({"jsonrpc":"2.0","id":1,"error":{"code":-1,"message":"x"}});
        assert_eq!(negotiated_version(&failed).unwrap(), None);
        let missing = serde_json::json!({"jsonrpc":"2.0","id":1,"result":{}});
        assert!(negotiated_version(&missing).is_err());
    }
}
