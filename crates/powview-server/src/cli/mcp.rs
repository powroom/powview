//! `powview mcp`: the stdio JSON-RPC bridge to `/mcp`.
//!
//! Each line on stdin is one JSON-RPC message. It is sent to the server as it
//! came, and the server's answer is printed as one line. Ids are kept as their
//! original text, so a number too large for `f64` reaches the agent unchanged.
//!
//! Requests run at the same time, up to [`MAX_RUNNING`]. `initialize` is the
//! exception: nothing else is read until its answer has come, because that
//! answer names the protocol version. A `notifications/cancelled` drops the
//! HTTP request of the request it names. The closed connection makes the
//! server stop its work, and nothing is printed for the cancelled request.

use std::io;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, StreamExt as _};
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderName, HeaderValue};
use reqwest::{Body, Method, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::cli::args::McpArgs;
use crate::cli::context::{AuthMode, Context, stdin_error};
use crate::cli::error::Error;
use crate::cli::http::{self, Endpoint, error_message};
use crate::cli::output::Output;

/// The most requests that run at the same time. Reading waits while this many run.
const MAX_RUNNING: usize = 32;

/// The method of the notification that cancels a request.
const CANCELLED: &str = "notifications/cancelled";

/// The `_meta` key that carries the protocol version of a request from 2026-07-28 on.
const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";

/// The header that names the agent scope for this bridge.
const SCOPE_HEADER: HeaderName = HeaderName::from_static("x-powview-agent-scope");

/// The header that carries the protocol version of a request.
const PROTOCOL_HEADER: HeaderName = HeaderName::from_static("mcp-protocol-version");

/// The SEP-2243 header that names the method of a request.
const METHOD_HEADER: HeaderName = HeaderName::from_static("mcp-method");

/// The SEP-2243 header that names the object of a request, such as a tool.
const NAME_HEADER: HeaderName = HeaderName::from_static("mcp-name");

/// What a header value starts with when the rest is base64.
const ENCODED_START: &str = "=?base64?";

/// What a header value ends with when it is base64.
const ENCODED_END: &str = "?=";

/// The fields of an incoming message that the bridge reads. Everything else is
/// forwarded untouched.
#[derive(Debug, Deserialize)]
struct Incoming<'a> {
    /// The id, as the agent wrote it. `None` for notifications.
    #[serde(borrow)]
    id: Option<&'a RawValue>,
    /// The method name.
    method: Option<String>,
    /// The params, read only for the fields of [`Params`].
    #[serde(borrow)]
    params: Option<&'a RawValue>,
}

/// The fields of `params` that the bridge reads.
#[derive(Debug, Deserialize)]
struct Params<'a> {
    /// The tool or prompt name of `tools/call` and `prompts/get`.
    name: Option<Value>,
    /// The URI of the `resources/*` methods that name a resource.
    uri: Option<Value>,
    /// The task id of the `tasks/*` methods that name a task.
    #[serde(rename = "taskId")]
    task_id: Option<Value>,
    /// The id that a `notifications/cancelled` names.
    #[serde(rename = "requestId", borrow)]
    request_id: Option<&'a RawValue>,
    /// The request metadata of a 2026-07-28 request.
    #[serde(rename = "_meta")]
    meta: Option<Value>,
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

/// A request id, compared as the bridge reads it. `1` and `"1"` are different.
/// Other ids are compared by their JSON text, so two numbers that `f64` would
/// make equal stay different.
#[derive(Debug, Clone, PartialEq)]
enum IdKey {
    /// A string id, decoded.
    Text(String),
    /// Any other id, as its JSON text.
    Other(String),
}

impl IdKey {
    /// The key of the id `raw`.
    fn of(raw: &RawValue) -> Self {
        match serde_json::from_str::<String>(raw.get()) {
            Ok(text) => Self::Text(text),
            Err(_) => Self::Other(raw.get().to_owned()),
        }
    }
}

/// One message from stdin, with the fields the bridge reads from it.
#[derive(Debug)]
struct Message {
    /// The message as it came. It is sent as the body.
    text: String,
    /// The `id` as the agent wrote it. `None` for a notification.
    id: Option<Box<RawValue>>,
    /// The `method`.
    method: Option<String>,
    /// The protocol version in `params._meta`, when the message has one. Such a
    /// message carries the SEP-2243 headers.
    meta_version: Option<String>,
    /// The value that `Mcp-Name` carries for the method, when it names one.
    name: Option<String>,
    /// The id that a `notifications/cancelled` names.
    cancelled: Option<IdKey>,
}

impl Message {
    /// Reads the fields of one message. `None` when the text is not JSON.
    fn parse(text: String) -> Option<Self> {
        serde_json::from_str::<&RawValue>(&text).ok()?;
        let (id, method, meta_version, name, cancelled) = {
            let incoming = serde_json::from_str::<Incoming>(&text).ok();
            let id = incoming
                .as_ref()
                .and_then(|message| message.id)
                .map(RawValue::to_owned);
            let method = incoming.as_ref().and_then(|message| message.method.clone());
            let params = incoming
                .as_ref()
                .and_then(|message| message.params)
                .and_then(|raw| serde_json::from_str::<Params>(raw.get()).ok());
            let meta_version = params
                .as_ref()
                .and_then(|params| params.meta.as_ref())
                .and_then(|meta| meta.get(META_VERSION))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let name = method
                .as_deref()
                .zip(params.as_ref())
                .and_then(|(method, params)| mcp_name(method, params));
            let cancelled = if method.as_deref() == Some(CANCELLED) {
                params
                    .as_ref()
                    .and_then(|params| params.request_id)
                    .map(IdKey::of)
            } else {
                None
            };
            (id, method, meta_version, name, cancelled)
        };
        Some(Self {
            text,
            id,
            method,
            meta_version,
            name,
            cancelled,
        })
    }
}

/// The value that `Mcp-Name` carries for `method`: the name, URI or task id that
/// the method names. The methods that the server checks in the SEP-2243 rules
/// are the ones listed here. A method that names nothing gives `None`.
fn mcp_name(method: &str, params: &Params<'_>) -> Option<String> {
    let value = match method {
        "tools/call" | "prompts/get" => params.name.as_ref(),
        "resources/read" | "resources/subscribe" | "resources/unsubscribe" => params.uri.as_ref(),
        "tasks/get" | "tasks/update" | "tasks/cancel" => params.task_id.as_ref(),
        _ => None,
    };
    value.and_then(Value::as_str).map(str::to_owned)
}

/// Whether SEP-2243 sends `value` as `=?base64?<base64>?=`: it has a space or a
/// tab at an end, a control or non-ASCII character, or already that form.
fn needs_encoding(value: &str) -> bool {
    value.starts_with([' ', '\t'])
        || value.ends_with([' ', '\t'])
        || value.chars().any(|ch| !(' '..='~').contains(&ch))
        || (value.starts_with(ENCODED_START) && value.ends_with(ENCODED_END))
}

/// The header value for `value`, encoded as SEP-2243 says when it cannot be a
/// header value as it is.
fn header_value(value: &str) -> HeaderValue {
    let text = if needs_encoding(value) {
        format!("{ENCODED_START}{}{ENCODED_END}", STANDARD.encode(value))
    } else {
        value.to_owned()
    };
    HeaderValue::from_str(&text).expect("the text has visible ASCII characters and spaces only")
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

/// What one message leaves to print.
#[derive(Debug)]
enum Outcome {
    /// Nothing: a notification that the server accepted, or a request that was
    /// cancelled.
    Silent,
    /// The server's answer, and the negotiated version for an `initialize`.
    Answer {
        /// The answer text.
        line: String,
        /// The negotiated version, from an `initialize` answer.
        version: Option<String>,
    },
    /// A failure. It goes to stderr, and to stdout as a JSON-RPC error when the
    /// message has an id.
    Failed {
        /// The id of the message, when it has one.
        id: Option<Box<RawValue>>,
        /// The message for the agent and the log.
        message: String,
    },
}

/// A message that has finished, with the number it was started under.
#[derive(Debug)]
struct Finished {
    /// The number of the message.
    seq: u64,
    /// What it leaves to print.
    outcome: Outcome,
}

/// A running request that a `notifications/cancelled` can stop.
struct Active {
    /// The number of the message.
    seq: u64,
    /// The id of the request.
    id: IdKey,
    /// Cancels the request when it is set.
    token: CancellationToken,
}

/// `powview mcp [--write]`.
///
/// # Errors
/// [`Error`] when stdin cannot be read or stdout cannot take a line. The bridge
/// then ends, and the requests that still run are dropped.
pub(crate) async fn run(context: &Context, output: &Output, args: &McpArgs) -> Result<u8, Error> {
    let scope = if args.write { "write" } else { "read" };
    let mut lines = read_lines();
    let mut running: FuturesUnordered<BoxFuture<'_, Finished>> = FuturesUnordered::new();
    let mut active: Vec<Active> = Vec::new();
    let mut next_seq = 0_u64;
    let mut protocol_version: Option<String> = None;
    let mut awaiting_init: Option<u64> = None;
    let mut input_open = true;

    loop {
        if !input_open && running.is_empty() {
            return Ok(0);
        }
        let reading = input_open && awaiting_init.is_none() && running.len() < MAX_RUNNING;
        tokio::select! {
            biased;
            Some(finished) = running.next(), if !running.is_empty() => {
                active.retain(|entry| entry.seq != finished.seq);
                if awaiting_init == Some(finished.seq) {
                    awaiting_init = None;
                }
                match finished.outcome {
                    Outcome::Silent => {}
                    Outcome::Answer { line, version } => {
                        output.line(&line)?;
                        if version.is_some() {
                            protocol_version = version;
                        }
                    }
                    Outcome::Failed { id, message } => {
                        output.error_line(&message);
                        if id.is_some() {
                            write_reply(output, id.as_deref(), -32000, &message)?;
                        }
                    }
                }
            }
            received = lines.recv(), if reading => match received {
                Some(Ok(mut bytes)) => {
                    if bytes.last() == Some(&b'\r') {
                        bytes.pop();
                    }
                    if bytes.iter().all(u8::is_ascii_whitespace) {
                        continue;
                    }
                    let Ok(text) = String::from_utf8(bytes) else {
                        output.error_line("The MCP message is not UTF-8 text.");
                        write_reply(output, None, -32700, "Parse error")?;
                        continue;
                    };
                    let Some(message) = Message::parse(text) else {
                        write_reply(output, None, -32700, "Parse error")?;
                        continue;
                    };
                    if message.method.as_deref() == Some(CANCELLED) {
                        if let Some(id) = &message.cancelled {
                            cancel(&mut active, id);
                        }
                        continue;
                    }
                    let seq = next_seq;
                    next_seq += 1;
                    let token = CancellationToken::new();
                    if let Some(id) = &message.id {
                        active.push(Active {
                            seq,
                            id: IdKey::of(id),
                            token: token.clone(),
                        });
                    }
                    if message.method.as_deref() == Some("initialize") {
                        awaiting_init = Some(seq);
                    }
                    running.push(Box::pin(run_one(
                        context,
                        scope,
                        protocol_version.clone(),
                        seq,
                        message,
                        token,
                    )));
                }
                Some(Err(error)) => return Err(stdin_error(error)),
                None => input_open = false,
            },
        }
    }
}

/// Reads stdin in a task of its own, one line at a time, without the line break.
/// The loop can then print answers while it waits for input. The task ends at
/// the end of stdin, after a read error, or when the loop stops listening.
fn read_lines() -> mpsc::Receiver<io::Result<Vec<u8>>> {
    let (sender, receiver) = mpsc::channel(1);
    tokio::spawn(async move {
        let mut segments = BufReader::new(tokio::io::stdin()).split(b'\n');
        loop {
            let item = match segments.next_segment().await {
                Ok(Some(line)) => Ok(line),
                Ok(None) => break,
                Err(error) => Err(error),
            };
            let failed = item.is_err();
            // A closed channel means the loop has ended, so there is no one to report to.
            if sender.send(item).await.is_err() || failed {
                break;
            }
        }
    });
    receiver
}

/// Stops the newest running request with this id. An id that is not running is
/// ignored.
fn cancel(active: &mut Vec<Active>, id: &IdKey) {
    if let Some(index) = active.iter().rposition(|entry| &entry.id == id) {
        active.remove(index).token.cancel();
    }
}

/// Runs one message to its end. A cancelled message ends early: its HTTP request
/// is dropped, which closes the connection.
async fn run_one(
    context: &Context,
    scope: &'static str,
    negotiated: Option<String>,
    seq: u64,
    message: Message,
    token: CancellationToken,
) -> Finished {
    let outcome = tokio::select! {
        biased;
        () = token.cancelled() => Outcome::Silent,
        result = forward(context, &message, scope, negotiated.as_deref()) => match result {
            Ok(Forwarded::Accepted) => Outcome::Silent,
            Ok(Forwarded::Answer { line, version }) => Outcome::Answer { line, version },
            Err(error) => Outcome::Failed { id: message.id.clone(), message: error.to_string() },
        },
    };
    Finished { seq, outcome }
}

/// Sends one message to `/mcp`. A message with a `_meta` protocol version carries
/// the SEP-2243 headers. Any other message uses the version that `initialize`
/// agreed on.
///
/// # Errors
/// [`Error`] when the server cannot be reached, refuses the request, or sends an
/// answer that is not one line of JSON.
async fn forward(
    context: &Context,
    message: &Message,
    scope: &'static str,
    negotiated: Option<&str>,
) -> Result<Forwarded, Error> {
    let mut headers = context.auth_headers(AuthMode::Default)?;
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("application/json, text/event-stream"),
    );
    headers.insert(SCOPE_HEADER, HeaderValue::from_static(scope));
    if let Some(version) = message.meta_version.as_deref().or(negotiated) {
        headers.insert(PROTOCOL_HEADER, header_value(version));
    }
    if message.meta_version.is_some() {
        if let Some(method) = &message.method {
            headers.insert(METHOD_HEADER, header_value(method));
        }
        if let Some(name) = &message.name {
            headers.insert(NAME_HEADER, header_value(name));
        }
    }
    let reply = http::exchange(
        context,
        Method::POST,
        &Endpoint::path(&["mcp"]),
        headers,
        Some(Body::from(message.text.clone())),
    )
    .await?;
    answer(context, &reply, message.method.as_deref())
}

/// Reads the server's reply to one message. A success is the answer. A failure
/// is the answer too when its body is a JSON-RPC error, which is how the server
/// refuses a wrong request. Any other failure is an error of the bridge.
///
/// # Errors
/// [`Error`] for a failure that is not a JSON-RPC error, a body that is not one
/// line of JSON, and a body that is not UTF-8 when it should be text.
fn answer(
    context: &Context,
    reply: &http::Reply,
    method: Option<&str>,
) -> Result<Forwarded, Error> {
    let status = reply.status;
    if status == StatusCode::ACCEPTED {
        return Ok(Forwarded::Accepted);
    }
    let text = std::str::from_utf8(&reply.body).ok().map(str::trim);
    if !status.is_success() {
        if let Some(text) = text.filter(|text| is_jsonrpc_error(text)) {
            return relay_line(text, method);
        }
        if status == StatusCode::UNAUTHORIZED {
            return Err(Error::message(
                context.unauthorized_message(AuthMode::Default),
            ));
        }
        return Err(Error::message(format!(
            "pow/view rejected an MCP request: {}",
            error_message(status.as_u16(), &reply.body)
        )));
    }
    let text = text.ok_or_else(|| Error::message("pow/view sent a response that is not UTF-8."))?;
    relay_line(text, method)
}

/// Checks that `text` is one line of JSON and reads the protocol version when
/// the message is `initialize`. The line is relayed as it came.
///
/// # Errors
/// [`Error`] when the text has several lines, is not JSON, or an `initialize`
/// answer has no `protocolVersion`.
fn relay_line(text: &str, method: Option<&str>) -> Result<Forwarded, Error> {
    if text.contains('\n') {
        return Err(Error::message(
            "pow/view sent an answer over several lines, which the stdio transport cannot carry.",
        ));
    }
    serde_json::from_str::<&RawValue>(text).map_err(|_| Error::NotJson)?;
    let version = if method == Some("initialize") {
        let value = serde_json::from_str::<Value>(text).map_err(|_| Error::NotJson)?;
        negotiated_version(&value)?
    } else {
        None
    };
    Ok(Forwarded::Answer {
        line: text.to_owned(),
        version,
    })
}

/// Whether `text` is a JSON-RPC error reply: an object with `"jsonrpc": "2.0"`
/// and an `error`.
fn is_jsonrpc_error(text: &str) -> bool {
    serde_json::from_str::<Value>(text).is_ok_and(|value| {
        value.get("jsonrpc").and_then(Value::as_str) == Some("2.0") && value.get("error").is_some()
    })
}

/// The `protocolVersion` of an `initialize` answer. An error answer has no
/// result and gives `None`.
///
/// # Errors
/// [`Error::Answer`] when the result has no string `protocolVersion`.
fn negotiated_version(answer: &Value) -> Result<Option<String>, Error> {
    let Some(result) = answer.get("result") else {
        return Ok(None);
    };
    result
        .get("protocolVersion")
        .and_then(Value::as_str)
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

    fn raw(text: &str) -> Box<RawValue> {
        RawValue::from_string(text.to_owned()).expect("a test id is JSON")
    }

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

    #[test]
    fn a_plain_header_value_is_sent_as_it_is() {
        for value in [
            "list_tables",
            "2026-07-28",
            "a b",
            "=?base64?",
            "~!#$%&'*+-.^_`|~",
            "",
        ] {
            assert_eq!(header_value(value), value);
        }
    }

    #[test]
    fn a_value_that_cannot_be_a_header_value_is_sent_as_base64() {
        for (value, sent) in [
            ("café", "=?base64?Y2Fmw6k=?="),
            ("line\nbreak", "=?base64?bGluZQpicmVhaw==?="),
            (" leading", "=?base64?IGxlYWRpbmc=?="),
            ("tab\t", "=?base64?dGFiCQ==?="),
            ("x\u{7f}", "=?base64?eH8=?="),
            ("=?base64?aGk=?=", "=?base64?PT9iYXNlNjQ/YUdrPT89?="),
        ] {
            assert_eq!(header_value(value), sent, "{value:?}");
        }
    }

    #[test]
    fn an_id_is_equal_only_to_the_same_json_value() {
        let number = IdKey::of(&raw("1"));
        assert_eq!(number, IdKey::of(&raw("1")));
        assert_ne!(number, IdKey::of(&raw("\"1\"")));
        assert_ne!(number, IdKey::of(&raw("1.0")));
        assert_ne!(
            IdKey::of(&raw("12345678901234567890")),
            IdKey::of(&raw("12345678901234567891"))
        );
        assert_eq!(IdKey::of(&raw("\"a\"")), IdKey::Text("a".to_owned()));
    }

    #[test]
    fn a_jsonrpc_error_body_is_an_answer_and_other_bodies_are_not() {
        assert!(is_jsonrpc_error(
            r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32602,"message":"bad"}}"#
        ));
        assert!(!is_jsonrpc_error(r#"{"error":{"message":"no version"}}"#));
        assert!(!is_jsonrpc_error(r#"{"jsonrpc":"2.0","result":{}}"#));
        assert!(!is_jsonrpc_error(r#"{"jsonrpc":"1.0","error":{}}"#));
        assert!(!is_jsonrpc_error("<html>"));
        assert!(!is_jsonrpc_error("[]"));
    }

    #[test]
    fn a_message_yields_the_version_name_and_cancelled_id_it_carries() {
        let call = Message::parse(
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"list_tables","arguments":{},"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}}"#
                .to_owned(),
        )
        .unwrap();
        assert_eq!(call.meta_version.as_deref(), Some("2026-07-28"));
        assert_eq!(call.name.as_deref(), Some("list_tables"));
        assert_eq!(call.method.as_deref(), Some("tools/call"));
        assert_eq!(call.id.as_deref().map(RawValue::get), Some("4"));

        let read = Message::parse(
            r#"{"jsonrpc":"2.0","id":5,"method":"resources/read","params":{"uri":"file:///x"}}"#
                .to_owned(),
        )
        .unwrap();
        assert_eq!(read.meta_version, None);
        assert_eq!(read.name.as_deref(), Some("file:///x"));

        let other = Message::parse(
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/list","params":{"name":"ignored"}}"#
                .to_owned(),
        )
        .unwrap();
        assert_eq!(other.name, None);

        let cancel = Message::parse(
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"7"}}"#
                .to_owned(),
        )
        .unwrap();
        assert_eq!(cancel.cancelled, Some(IdKey::Text("7".to_owned())));
        assert!(cancel.id.is_none());

        assert!(Message::parse("not json".to_owned()).is_none());
    }

    #[test]
    fn a_non_string_name_gives_no_header() {
        let message = Message::parse(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":5,"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}}"#
                .to_owned(),
        )
        .unwrap();
        assert_eq!(message.name, None);
        assert_eq!(message.meta_version.as_deref(), Some("2026-07-28"));
    }
}
