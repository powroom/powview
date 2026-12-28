//! MCP over HTTP (Streamable HTTP, stateless, JSON responses only).
//!
//! `POST /mcp` takes one JSON-RPC message, or a batch in protocol version
//! 2025-03-26, and answers with JSON-RPC replies; notifications get 202. Tool
//! failures are tool results with `isError`; only protocol problems become
//! JSON-RPC errors. The MCP tests compare the six tool input schemas and their
//! argument rules with `tests/fixtures/mcp-tools.json`.
//!
//! The credentials are read by [`RpcPrincipal`] before the body. The body is
//! read as bytes and parsed as JSON, so bytes that are not UTF-8 and a
//! byte-order mark are parse errors (-32700).

use std::future::Future;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{FromRequest, FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use futures_util::future::BoxFuture;
use powview_core::auth::audit::AuditSource;
use powview_core::auth::principal::{Access, Principal, Surface};
use powview_core::connections::types::{AiAccess, ConnectionConfig};
use powview_core::json_fields::optional_non_null;
use powview_core::postgres::PooledConnection;
use powview_core::query::agent::{DEFAULT_ROWS, ExplainMode, MAX_ROWS};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;
use serde_json::{Map, Value};

use crate::http::error::ApiError;
use crate::http::extract::ObjectOnly;
use crate::http::principal::authenticate_parts;
use crate::http::state::ApiState;
use crate::http::values::{Identifier, Reference};
use crate::routes::v1::access::{QueryInput, accessible_connections, open_pool, run_query};

const PROTOCOL_VERSION_HEADER: HeaderName = HeaderName::from_static("mcp-protocol-version");

const INSTRUCTIONS: &str = "pow/view gives you access to PostgreSQL connections. Call list_connections first, then list_schemas, list_tables and describe_table to learn the schema, and run_query for SQL. Queries are read-only unless the token and the connection allow writes and you pass write: true. Connections are named by id or exact name. Results are capped by max_rows.";

/// The MCP protocol versions this server speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProtocolVersion {
    /// 2024-11-05.
    Nov2024,
    /// 2025-03-26. A request without the protocol version header is assumed to use it.
    Mar2025,
    /// 2025-06-18, the latest version.
    Jun2025,
}

impl ProtocolVersion {
    /// The version of a request without `MCP-Protocol-Version`.
    const ASSUMED: Self = Self::Mar2025;
    /// The version that `initialize` answers when the client asks for one this server does not speak.
    const LATEST: Self = Self::Jun2025;

    /// The version named by its date, or `None` when this server does not speak it.
    fn parse(text: &str) -> Option<Self> {
        match text {
            "2024-11-05" => Some(Self::Nov2024),
            "2025-03-26" => Some(Self::Mar2025),
            "2025-06-18" => Some(Self::Jun2025),
            _ => None,
        }
    }

    /// The version's date.
    fn as_str(self) -> &'static str {
        match self {
            Self::Nov2024 => "2024-11-05",
            Self::Mar2025 => "2025-03-26",
            Self::Jun2025 => "2025-06-18",
        }
    }

    /// JSON-RPC batching was added in 2025-03-26 and removed again in 2025-06-18,
    /// which requires a request body with one message.
    fn allows_batches(self) -> bool {
        match self {
            Self::Nov2024 | Self::Jun2025 => false,
            Self::Mar2025 => true,
        }
    }
}

/// `POST /mcp`: one JSON-RPC message or a batch. The credentials were checked
/// by [`RpcPrincipal`] before the body was read.
pub(crate) async fn handle(
    State(state): State<ApiState>,
    RpcPrincipal(principal): RpcPrincipal,
    headers: HeaderMap,
    RpcBody(body): RpcBody,
) -> Response {
    let version = match protocol_version(&headers) {
        Ok(version) => version,
        Err(error) => return rpc_json(&Reply::error(Id::Null, error), StatusCode::BAD_REQUEST),
    };
    if is_batch(&body) {
        return handle_batch(&state, &principal, version, &body).await;
    }
    let message: Box<RawValue> = match serde_json::from_slice(&body) {
        Ok(message) => message,
        Err(_) => return parse_error(),
    };
    match handle_message(&state, &principal, &message).await {
        Some(reply) => rpc_json(&reply, StatusCode::OK),
        None => accepted(),
    }
}

/// A batch of messages: each one gets its reply, and a batch of only
/// notifications gets 202.
async fn handle_batch(
    state: &ApiState,
    principal: &Principal,
    version: ProtocolVersion,
    body: &[u8],
) -> Response {
    if !version.allows_batches() {
        return rpc_json(
            &Reply::error(
                Id::Null,
                RpcError::invalid_request(format!(
                    "Invalid Request: batches are not allowed in protocol version {}.",
                    version.as_str()
                )),
            ),
            StatusCode::BAD_REQUEST,
        );
    }
    let messages: Vec<Box<RawValue>> = match serde_json::from_slice(body) {
        Ok(messages) => messages,
        Err(_) => return parse_error(),
    };
    if messages.is_empty() {
        return rpc_json(
            &Reply::error(
                Id::Null,
                RpcError::invalid_request("Invalid Request: empty batch."),
            ),
            StatusCode::BAD_REQUEST,
        );
    }
    let mut replies = Vec::new();
    for message in &messages {
        if let Some(reply) = handle_message(state, principal, message).await {
            replies.push(reply);
        }
    }
    if replies.is_empty() {
        return accepted();
    }
    rpc_json(&replies, StatusCode::OK)
}

/// The protocol version of this request, from its `MCP-Protocol-Version` header.
/// Without the header the version is [`ProtocolVersion::ASSUMED`]. A header
/// that is repeated, or names a version this server does not speak, is refused.
fn protocol_version(headers: &HeaderMap) -> Result<ProtocolVersion, RpcError> {
    let refused =
        || RpcError::invalid_request("Invalid Request: unsupported MCP-Protocol-Version.");
    let mut values = headers.get_all(PROTOCOL_VERSION_HEADER).iter();
    match (values.next(), values.next()) {
        (None, _) => Ok(ProtocolVersion::ASSUMED),
        (Some(value), None) => value
            .to_str()
            .ok()
            .and_then(ProtocolVersion::parse)
            .ok_or_else(refused),
        (Some(_), Some(_)) => Err(refused()),
    }
}

/// True when the body's first JSON value is an array, which starts a batch.
fn is_batch(body: &[u8]) -> bool {
    body.iter()
        .find(|byte| !matches!(byte, b' ' | b'\t' | b'\n' | b'\r'))
        .is_some_and(|byte| *byte == b'[')
}

/// The 400 answer of a body that is not JSON.
fn parse_error() -> Response {
    rpc_json(
        &Reply::error(
            Id::Null,
            RpcError::new(-32700, "Parse error: the body is not valid JSON."),
        ),
        StatusCode::BAD_REQUEST,
    )
}

/// The MCP credentials, read before the body. A missing principal is the 401
/// with the Bearer challenge.
#[derive(Debug)]
pub(crate) struct RpcPrincipal(Principal);

impl FromRequestParts<ApiState> for RpcPrincipal {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &ApiState) -> Result<Self, Response> {
        match authenticate_parts(&parts.headers, Surface::Mcp, state).await {
            None => {
                let mut response =
                    ApiError::unauthenticated("Send a pow/view API token or the local key.")
                        .into_response();
                response
                    .headers_mut()
                    .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
                Err(response)
            }
            Some(principal) => Ok(Self(principal)),
        }
    }
}

/// The request body bytes. The router's 1 MB cap applies, so an oversized body
/// is the usual 400 `body_too_large`.
#[derive(Debug)]
pub(crate) struct RpcBody(Bytes);

impl<S: Send + Sync> FromRequest<S> for RpcBody {
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, ApiError> {
        Ok(Self(Bytes::from_request(request, state).await?))
    }
}

/// A 202 with no body, for notifications.
fn accepted() -> Response {
    StatusCode::ACCEPTED.into_response()
}

/// A JSON-RPC payload with `status`.
fn rpc_json<T: Serialize>(payload: &T, status: StatusCode) -> Response {
    (status, Json(payload)).into_response()
}

/// A JSON-RPC request id, sent back as it came. A number keeps its own text, so
/// a number too large for `u64`, or with a fraction, comes back unchanged.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
enum Id {
    /// `null`.
    Null,
    /// A string.
    String(String),
    /// A number, as the client wrote it.
    Number(Box<RawValue>),
}

impl Id {
    /// Reads an id from its raw JSON. Objects, arrays and booleans are not ids.
    fn from_raw(raw: &RawValue) -> Option<Self> {
        let text = raw.get();
        match text.as_bytes().first()? {
            b'n' => Some(Self::Null),
            b'"' => serde_json::from_str::<String>(text).ok().map(Self::String),
            b'-' | b'0'..=b'9' => Some(Self::Number(raw.to_owned())),
            _ => None,
        }
    }
}

/// A JSON-RPC error object.
#[derive(Debug, Serialize)]
struct RpcError {
    code: i64,
    message: String,
}

impl RpcError {
    fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// A -32600 invalid request.
    fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(-32600, message)
    }
}

/// One answer: the method's result or an error, for the request's id.
#[derive(Debug, Serialize)]
#[serde(untagged)]
enum Reply {
    /// A successful answer. The result is already serialized.
    Result {
        jsonrpc: &'static str,
        id: Id,
        result: Box<RawValue>,
    },
    /// A protocol error.
    Error {
        jsonrpc: &'static str,
        id: Id,
        error: RpcError,
    },
}

impl Reply {
    fn result(id: Id, result: Box<RawValue>) -> Self {
        Self::Result {
            jsonrpc: "2.0",
            id,
            result,
        }
    }

    fn error(id: Id, error: RpcError) -> Self {
        Self::Error {
            jsonrpc: "2.0",
            id,
            error,
        }
    }
}

/// One JSON-RPC message with each field kept as raw JSON until it is checked. A
/// field of the wrong type is then an invalid request that still answers with
/// its id.
#[derive(Debug, Deserialize)]
struct Envelope {
    #[serde(default, deserialize_with = "present")]
    jsonrpc: Option<Box<RawValue>>,
    #[serde(default, deserialize_with = "present")]
    id: Option<Box<RawValue>>,
    #[serde(default, deserialize_with = "present")]
    method: Option<Box<RawValue>>,
    #[serde(default, deserialize_with = "present")]
    params: Option<Box<RawValue>>,
    #[serde(default, deserialize_with = "present")]
    result: Option<Box<RawValue>>,
    #[serde(default, deserialize_with = "present")]
    error: Option<Box<RawValue>>,
}

/// Keeps a field that is present, `null` included. Serde reads `null` as an
/// absent `Option`, which would turn a `null` id into a notification.
fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Box<RawValue>>, D::Error> {
    Box::<RawValue>::deserialize(deserializer).map(Some)
}

/// The text of a string field, or `None` when the field is absent or not a string.
fn string_field(raw: Option<&RawValue>) -> Option<String> {
    raw.and_then(|raw| serde_json::from_str(raw.get()).ok())
}

/// One JSON-RPC message. Returns `None` for notifications and for replies from
/// the client, which get no answer.
async fn handle_message(state: &ApiState, principal: &Principal, raw: &RawValue) -> Option<Reply> {
    let Ok(ObjectOnly(envelope)) = serde_json::from_str::<ObjectOnly<Envelope>>(raw.get()) else {
        return Some(Reply::error(
            Id::Null,
            RpcError::invalid_request("Invalid Request: expected a JSON-RPC object."),
        ));
    };
    let version_ok = string_field(envelope.jsonrpc.as_deref()).is_some_and(|text| text == "2.0");
    let method = string_field(envelope.method.as_deref());
    let method = match (version_ok, method) {
        (true, Some(method)) => method,
        _ => {
            // A reply from the client to a request of ours: nothing to do.
            let is_reply = version_ok
                && envelope.method.is_none()
                && (envelope.result.is_some() || envelope.error.is_some());
            if is_reply {
                return None;
            }
            let id = envelope.id.as_deref().and_then(Id::from_raw);
            return Some(Reply::error(
                id.unwrap_or(Id::Null),
                RpcError::invalid_request(
                    "Invalid Request: expected jsonrpc \"2.0\" and a method.",
                ),
            ));
        }
    };
    // Notifications have no id. Nothing needs an answer, so the endpoint replies 202.
    let raw_id = envelope.id.as_deref()?;
    let Some(id) = Id::from_raw(raw_id) else {
        return Some(Reply::error(
            Id::Null,
            RpcError::invalid_request("Invalid Request: id must be a string, number or null."),
        ));
    };
    match dispatch(state, principal, &method, envelope.params.as_deref()).await {
        Ok(result) => Some(Reply::result(id, result)),
        Err(error) => Some(Reply::error(id, error)),
    }
}

/// Runs one method and returns its result, serialized.
async fn dispatch(
    state: &ApiState,
    principal: &Principal,
    method: &str,
    params: Option<&RawValue>,
) -> Result<Box<RawValue>, RpcError> {
    match method {
        "initialize" => {
            let params: InitializeParams = parse_params(params)?;
            let version =
                ProtocolVersion::parse(&params.protocol_version).unwrap_or(ProtocolVersion::LATEST);
            answer(&InitializeResult {
                protocol_version: version.as_str(),
                capabilities: Capabilities {
                    tools: ToolsCapability {
                        list_changed: false,
                    },
                },
                server_info: ServerInfo {
                    name: "powview",
                    version: powview_core::VERSION,
                },
                instructions: INSTRUCTIONS,
            })
        }
        "ping" => answer(&EmptyResult {}),
        "tools/list" => answer(&ToolList {
            tools: TOOLS
                .iter()
                .map(|tool| ToolDescriptor {
                    name: tool.name,
                    description: tool.description,
                    input_schema: (tool.input_schema)(),
                })
                .collect(),
        }),
        "tools/call" => {
            let call: CallParams = parse_params(params)?;
            call_tool(state, principal, call).await
        }
        _ => Err(RpcError::new(-32601, format!("Method not found: {method}"))),
    }
}

/// Reads the params of a method. Missing params count as an empty object, so a
/// missing field is named in the error.
fn parse_params<T: DeserializeOwned>(params: Option<&RawValue>) -> Result<T, RpcError> {
    serde_json::from_str::<ObjectOnly<T>>(params.map_or("{}", RawValue::get))
        .map(|ObjectOnly(value)| value)
        .map_err(|error| RpcError::new(-32602, format!("Invalid params: {error}")))
}

/// Serializes a method's answer once, straight to JSON text. A failure is an
/// internal error, and the cause is logged.
fn answer<T: Serialize>(value: &T) -> Result<Box<RawValue>, RpcError> {
    serde_json::value::to_raw_value(value).map_err(|error| {
        tracing::error!("[powview] could not serialize an MCP answer: {error}");
        RpcError::new(
            -32603,
            "Internal error: the answer could not be serialized.",
        )
    })
}

/// The params of `initialize`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InitializeParams {
    protocol_version: String,
}

/// The result of `initialize`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct InitializeResult<'a> {
    protocol_version: &'a str,
    capabilities: Capabilities,
    server_info: ServerInfo<'a>,
    instructions: &'a str,
}

#[derive(Debug, Serialize)]
struct Capabilities {
    tools: ToolsCapability,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ToolsCapability {
    list_changed: bool,
}

#[derive(Debug, Serialize)]
struct ServerInfo<'a> {
    name: &'a str,
    version: &'a str,
}

/// The result of `ping`: an empty object.
#[derive(Debug, Serialize)]
struct EmptyResult {}

/// The result of `tools/list`.
#[derive(Debug, Serialize)]
struct ToolList<'a> {
    tools: Vec<ToolDescriptor<'a>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ToolDescriptor<'a> {
    name: &'a str,
    description: &'a str,
    input_schema: Value,
}

/// The params of `tools/call`. `arguments` may be absent.
#[derive(Debug, Deserialize)]
struct CallParams {
    name: String,
    #[serde(default)]
    arguments: Value,
}

/// The result of `tools/call`: text content, and `isError` when the run failed.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ToolCallResult {
    content: Vec<TextContent>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    is_error: bool,
}

#[derive(Debug, Serialize)]
struct TextContent {
    #[serde(rename = "type")]
    kind: &'static str,
    text: String,
}

impl ToolCallResult {
    fn text(text: String, is_error: bool) -> Self {
        Self {
            content: vec![TextContent { kind: "text", text }],
            is_error,
        }
    }
}

/// `tools/call`: finds the tool, runs it with its raw arguments and maps the
/// outcome to a JSON-RPC result, a tool error result, or a JSON-RPC error for
/// bad arguments.
async fn call_tool(
    state: &ApiState,
    principal: &Principal,
    call: CallParams,
) -> Result<Box<RawValue>, RpcError> {
    let Some(tool) = TOOLS.iter().find(|tool| tool.name == call.name) else {
        return Err(RpcError::new(
            -32602,
            format!("Invalid params: unknown tool \"{}\".", call.name),
        ));
    };
    match (tool.run)(state, principal, call.arguments).await {
        Ok(text) => answer(&ToolCallResult::text(text, false)),
        Err(ToolError::Params(message)) => {
            Err(RpcError::new(-32602, format!("Invalid params: {message}")))
        }
        // Access problems, read-only violations and SQL errors are results
        // the agent can read.
        Err(ToolError::Failed(message)) => answer(&ToolCallResult::text(message, true)),
        Err(ToolError::Internal(detail)) => {
            tracing::error!("[powview] MCP tool {} failed: {detail}", tool.name);
            Err(RpcError::new(
                -32603,
                "Internal error: the tool could not produce its answer.",
            ))
        }
    }
}

/// Why a tool call did not return data. Bad arguments are a JSON-RPC error;
/// a run that fails is a tool result the agent can read.
enum ToolError {
    /// The arguments do not match the tool's shape or its value rules.
    Params(String),
    /// The run was refused or failed: access, read-only and SQL problems.
    Failed(String),
    /// The server could not produce the answer. The detail is logged, not sent.
    Internal(String),
}

/// A tool runner: the raw arguments in, the answer as JSON text out.
type ToolRun =
    for<'a> fn(&'a ApiState, &'a Principal, Value) -> BoxFuture<'a, Result<String, ToolError>>;

/// One tool: its schema and its runner.
struct Tool {
    name: &'static str,
    description: &'static str,
    input_schema: fn() -> Value,
    run: ToolRun,
}

/// Reads the arguments of a tool call. `null` (or no `arguments`) is an empty
/// object; any other shape the tool's struct does not take is a parameter error.
fn parse_args<T: DeserializeOwned>(raw: Value) -> Result<T, ToolError> {
    let raw = if raw.is_null() {
        Value::Object(Map::new())
    } else {
        raw
    };
    serde_json::from_value::<ObjectOnly<T>>(raw)
        .map(|ObjectOnly(args)| args)
        .map_err(|error| ToolError::Params(error.to_string()))
}

/// The answer of a tool as JSON text, serialized once.
fn to_text<T: Serialize>(value: &T) -> Result<String, ToolError> {
    serde_json::to_string(value).map_err(|error| ToolError::Internal(error.to_string()))
}

/// The arguments of `list_connections`: none; any object is accepted.
#[derive(Debug, Deserialize)]
struct ListConnectionsArgs {}

#[derive(Debug, Deserialize)]
struct ListSchemasArgs {
    connection: String,
    #[serde(default, deserialize_with = "optional_non_null")]
    database: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ListTablesArgs {
    connection: String,
    #[serde(default, deserialize_with = "optional_non_null")]
    schema: Option<String>,
    #[serde(default, deserialize_with = "optional_non_null")]
    database: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DescribeTableArgs {
    connection: String,
    table: String,
    #[serde(default, deserialize_with = "optional_non_null")]
    schema: Option<String>,
    #[serde(default, deserialize_with = "optional_non_null")]
    database: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RunQueryArgs {
    connection: String,
    sql: String,
    #[serde(default, deserialize_with = "optional_non_null")]
    database: Option<String>,
    #[serde(default, deserialize_with = "optional_non_null")]
    max_rows: Option<i64>,
    #[serde(default, deserialize_with = "optional_non_null")]
    write: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct ExplainArgs {
    connection: String,
    sql: String,
    #[serde(default, deserialize_with = "optional_non_null")]
    database: Option<String>,
    #[serde(default, deserialize_with = "optional_non_null")]
    analyze: Option<bool>,
}

/// A connection argument, an id or an exact name: used as sent; it must not be empty.
fn reference_arg(field: &str, value: &str) -> Result<String, ToolError> {
    Reference::parse(field, value)
        .map(Reference::into_inner)
        .map_err(invalid)
}

/// A database, schema or table argument: used as sent; it must not be empty.
fn identifier_arg(field: &str, value: &str) -> Result<String, ToolError> {
    Identifier::parse(field, value)
        .map(Identifier::into_inner)
        .map_err(invalid)
}

/// An optional database or schema argument: absent is `None`; a present value must not be empty.
fn optional_identifier_arg(
    field: &str,
    value: Option<String>,
) -> Result<Option<String>, ToolError> {
    value.map(|text| identifier_arg(field, &text)).transpose()
}

/// The SQL text, sent as written (not trimmed); it must not be empty.
fn sql_arg(sql: String) -> Result<String, ToolError> {
    if sql.is_empty() {
        return Err(ToolError::Params("`sql` must not be empty.".to_owned()));
    }
    Ok(sql)
}

/// The row cap, when given, from 1 to [`MAX_ROWS`]. MCP refuses a larger value: the tool schema
/// advertises this maximum, and clients of MCP depend on that answer. (`/api/v1` clamps instead.)
fn max_rows_arg(rows: Option<i64>) -> Result<Option<usize>, ToolError> {
    rows.map(|rows| {
        usize::try_from(rows)
            .ok()
            .filter(|rows| (1..=MAX_ROWS).contains(rows))
            .ok_or_else(|| ToolError::Params(format!("`max_rows` must be from 1 to {MAX_ROWS}.")))
    })
    .transpose()
}

/// A value-rule failure as a parameter error. Its message names the field.
fn invalid(error: ApiError) -> ToolError {
    ToolError::Params(error.to_string())
}

/// The answer to a failed step of a tool. A 500 is the server's own failure: it is logged, with its
/// secrets redacted by [`ApiError::public_message`], and the agent gets the general text. Any other
/// failure is the message the agent can read.
fn tool_failure(error: ApiError) -> ToolError {
    let message = error.public_message();
    if error.status() == StatusCode::INTERNAL_SERVER_ERROR {
        ToolError::Internal(message)
    } else {
        ToolError::Failed(message)
    }
}

/// Runs `future`; a failure becomes the tool's answer through [`tool_failure`].
async fn as_tool<T, E: Into<ApiError>>(
    future: impl Future<Output = Result<T, E>>,
) -> Result<T, ToolError> {
    future.await.map_err(|error| tool_failure(error.into()))
}

/// Opens a connection of the pool of one database that the principal can use. Every failure
/// becomes the tool's answer through [`tool_failure`].
async fn tool_session(
    state: &ApiState,
    principal: &Principal,
    connection: &str,
    database: Option<&str>,
) -> Result<PooledConnection, ToolError> {
    let pooled = open_pool(state, principal, connection, database, ApiError::from)
        .await
        .map_err(tool_failure)?;
    as_tool(pooled.pool().get()).await
}

fn list_connections_schema() -> Value {
    serde_json::json!({ "type": "object", "properties": {} })
}

fn list_schemas_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "connection": { "type": "string", "minLength": 1, "description": "Connection id, or its exact name." },
            "database": { "description": "Database on the connection. Defaults to the connection database.", "type": "string", "minLength": 1 },
        },
        "required": ["connection"],
    })
}

fn list_tables_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "connection": { "type": "string", "minLength": 1, "description": "Connection id, or its exact name." },
            "schema": { "description": "Schema name. Defaults to all user schemas (tables) or public (describe).", "type": "string", "minLength": 1 },
            "database": { "description": "Database on the connection. Defaults to the connection database.", "type": "string", "minLength": 1 },
        },
        "required": ["connection"],
    })
}

fn describe_table_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "connection": { "type": "string", "minLength": 1, "description": "Connection id, or its exact name." },
            "table": { "type": "string", "minLength": 1, "description": "Table name." },
            "schema": { "description": "Schema name. Defaults to all user schemas (tables) or public (describe).", "type": "string", "minLength": 1 },
            "database": { "description": "Database on the connection. Defaults to the connection database.", "type": "string", "minLength": 1 },
        },
        "required": ["connection", "table"],
    })
}

fn run_query_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "connection": { "type": "string", "minLength": 1, "description": "Connection id, or its exact name." },
            "sql": { "type": "string", "minLength": 1, "description": "One SQL statement." },
            "database": { "description": "Database on the connection. Defaults to the connection database.", "type": "string", "minLength": 1 },
            "max_rows": { "description": format!("Row limit, default {DEFAULT_ROWS}, maximum {MAX_ROWS}."), "type": "integer", "minimum": 1, "maximum": MAX_ROWS },
            "write": { "description": "Set true to run a write. Needs write access on the connection.", "type": "boolean" },
        },
        "required": ["connection", "sql"],
    })
}

fn explain_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "connection": { "type": "string", "minLength": 1, "description": "Connection id, or its exact name." },
            "sql": { "type": "string", "minLength": 1, "description": "One read-only SQL statement." },
            "database": { "description": "Database on the connection. Defaults to the connection database.", "type": "string", "minLength": 1 },
            "analyze": { "description": "Run the statement and report actual timings.", "type": "boolean" },
        },
        "required": ["connection", "sql"],
    })
}

/// A connection as MCP clients see it: no secrets, plus this principal's access.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CompactConnection<'a> {
    id: &'a str,
    name: &'a str,
    host: &'a str,
    port: u16,
    database: &'a str,
    user: &'a str,
    read_only: bool,
    ai_access: AiAccess,
    managed: bool,
    access: Access,
}

impl<'a> CompactConnection<'a> {
    fn new(connection: &'a ConnectionConfig, access: Access) -> Self {
        Self {
            id: &connection.id,
            name: &connection.name,
            host: &connection.host,
            port: connection.port,
            database: &connection.database,
            user: &connection.user,
            read_only: connection.read_only,
            ai_access: connection.ai_access,
            managed: connection.managed,
            access,
        }
    }
}

static TOOLS: &[Tool] = &[
    Tool {
        name: "list_connections",
        description: "List the PostgreSQL connections this token can use, with their access level (read or write).",
        input_schema: list_connections_schema,
        run: |state, principal, raw| {
            Box::pin(async move {
                let _: ListConnectionsArgs = parse_args(raw)?;
                let visible = as_tool(accessible_connections(state, principal)).await?;
                let out: Vec<CompactConnection<'_>> = visible
                    .iter()
                    .map(|(connection, access)| CompactConnection::new(connection, *access))
                    .collect();
                to_text(&out)
            })
        },
    },
    Tool {
        name: "list_schemas",
        description: "List the schemas of a connection, with whether each is a system schema.",
        input_schema: list_schemas_schema,
        run: |state, principal, raw| {
            Box::pin(async move {
                let args: ListSchemasArgs = parse_args(raw)?;
                let connection = reference_arg("connection", &args.connection)?;
                let database = optional_identifier_arg("database", args.database)?;
                let mut session =
                    tool_session(state, principal, &connection, database.as_deref()).await?;
                let schemas =
                    as_tool(powview_core::query::agent::agent_schemas(&mut session)).await?;
                to_text(&schemas)
            })
        },
    },
    Tool {
        name: "list_tables",
        description: "List tables, views and other relations on a connection, with estimated row counts and comments.",
        input_schema: list_tables_schema,
        run: |state, principal, raw| {
            Box::pin(async move {
                let args: ListTablesArgs = parse_args(raw)?;
                let connection = reference_arg("connection", &args.connection)?;
                let schema = optional_identifier_arg("schema", args.schema)?;
                let database = optional_identifier_arg("database", args.database)?;
                let mut session =
                    tool_session(state, principal, &connection, database.as_deref()).await?;
                let tables = as_tool(powview_core::query::agent::agent_tables(
                    &mut session,
                    schema.as_deref(),
                ))
                .await?;
                to_text(&tables)
            })
        },
    },
    Tool {
        name: "describe_table",
        description: "Describe one table: its columns (type, nullability, default, primary key, references), indexes and comment.",
        input_schema: describe_table_schema,
        run: |state, principal, raw| {
            Box::pin(async move {
                let args: DescribeTableArgs = parse_args(raw)?;
                let connection = reference_arg("connection", &args.connection)?;
                let table = identifier_arg("table", &args.table)?;
                let schema = optional_identifier_arg("schema", args.schema)?
                    .unwrap_or_else(|| "public".to_owned());
                let database = optional_identifier_arg("database", args.database)?;
                let mut session =
                    tool_session(state, principal, &connection, database.as_deref()).await?;
                let description = as_tool(powview_core::query::agent::agent_describe(
                    &mut session,
                    &schema,
                    &table,
                ))
                .await?;
                to_text(&description)
            })
        },
    },
    Tool {
        name: "run_query",
        description: "Run one SQL statement and return up to max_rows rows. Read-only by default: writes only when write is true, the token allows it and the connection allows AI writes. Results are text values; null stays null.",
        input_schema: run_query_schema,
        run: |state, principal, raw| {
            Box::pin(async move {
                let args: RunQueryArgs = parse_args(raw)?;
                let input = QueryInput {
                    connection: reference_arg("connection", &args.connection)?,
                    sql: sql_arg(args.sql)?,
                    database: optional_identifier_arg("database", args.database)?,
                    max_rows: max_rows_arg(args.max_rows)?,
                    write: args.write.unwrap_or(false),
                    explain: None,
                };
                let result = as_tool(run_query(state, principal, AuditSource::Mcp, &input)).await?;
                to_text(&result)
            })
        },
    },
    Tool {
        name: "explain",
        description: "Show the query plan for one read-only statement. With analyze true the statement also runs, inside a read-only transaction.",
        input_schema: explain_schema,
        run: |state, principal, raw| {
            Box::pin(async move {
                let args: ExplainArgs = parse_args(raw)?;
                let input = QueryInput {
                    connection: reference_arg("connection", &args.connection)?,
                    sql: sql_arg(args.sql)?,
                    database: optional_identifier_arg("database", args.database)?,
                    max_rows: None,
                    write: false,
                    explain: Some(if args.analyze.unwrap_or(false) {
                        ExplainMode::Analyze
                    } else {
                        ExplainMode::Plan
                    }),
                };
                let result = as_tool(run_query(state, principal, AuditSource::Mcp, &input)).await?;
                to_text(&result)
            })
        },
    },
];

/// The group's route: `POST /mcp`. Any other method is the JSON API's 405.
pub fn router() -> Router<ApiState> {
    Router::new().route("/mcp", post(handle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::error::ErrorCode;

    #[test]
    fn a_server_failure_is_logged_and_its_secrets_stay_out_of_the_answer() {
        let failure =
            ApiError::internal("connect postgres://app:hunter2secret@db.internal/shop failed");
        match tool_failure(failure) {
            ToolError::Internal(detail) => {
                assert!(!detail.contains("hunter2secret"), "{detail}");
                assert!(detail.contains("db.internal"), "{detail}");
            }
            _ => panic!("a 500 is the server's own failure"),
        }
    }

    #[test]
    fn other_failures_are_the_message_the_agent_reads() {
        let failure = ApiError::new(
            StatusCode::FORBIDDEN,
            ErrorCode::NoAccess,
            "This token cannot use \"shop\".",
        );
        match tool_failure(failure) {
            ToolError::Failed(message) => assert_eq!(message, "This token cannot use \"shop\"."),
            _ => panic!("a 403 is an answer the agent can read"),
        }
    }
}
