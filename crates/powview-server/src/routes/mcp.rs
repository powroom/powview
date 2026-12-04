//! MCP over HTTP (Streamable HTTP, stateless, JSON responses only).
//!
//! Port of `src/server/http/mcp.server.ts` and its route: JSON-RPC tool calls
//! for agents holding an API token (or the local key). Tool failures are tool
//! results with `isError`; only protocol problems become JSON-RPC errors. The
//! six tool input schemas are recorded verbatim from the reference fixture
//! (`src/lib/__fixtures__/schema-compat.json`); the MCP tests compare them on
//! every run.

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::Response;
use axum::routing::any;
use serde_json::{Map, Value};

use powview_core::audit::AuditSource;
use powview_core::token::Principal;

use crate::http::error::{ApiError, json_response};
use crate::http::state::ApiState;
use crate::http::util::read_text;
use crate::routes::zod;

const SERVER_VERSION: &str = "0.1.0";
const SUPPORTED_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
const LATEST_VERSION: &str = "2025-06-18";

const INSTRUCTIONS: &str = "pow/view gives you access to PostgreSQL connections. Call list_connections first, then list_schemas, list_tables and describe_table to learn the schema, and run_query for SQL. Queries are read-only unless the token and the connection allow writes and you pass write: true. Connections are named by id or exact name. Results are capped by max_rows.";

/// One request.
pub(crate) async fn handle(
    State(state): State<ApiState>,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Response {
    match handle_inner(&state, &method, &headers, body).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn handle_inner(
    state: &ApiState,
    method: &Method,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    if *method != Method::POST {
        let mut response = ApiError::new(
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
            "MCP over HTTP accepts POST only.",
        )
        .into_response();
        response
            .headers_mut()
            .insert(header::ALLOW, "POST".parse().expect("static"));
        return Ok(response);
    }
    // An auth-store failure is a JSON-RPC internal error, like the reference's
    // outer catch; only a missing principal is the 401.
    let principal = match crate::http::principal::authenticate_parts(headers, true, state).await {
        Err(_) => {
            return Ok(rpc_json(
                &rpc_error(&Value::Null, -32603, "Internal error."),
                StatusCode::INTERNAL_SERVER_ERROR,
            ));
        }
        Ok(None) => {
            let mut response =
                ApiError::unauthenticated("Send a pow/view API token or the local key.")
                    .into_response();
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                "Bearer".parse().expect("static value"),
            );
            return Ok(response);
        }
        Ok(Some(principal)) => principal,
    };

    let text = read_text(headers, body).await?;
    let parsed: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(_) => {
            return Ok(rpc_json(
                &rpc_error(
                    &Value::Null,
                    -32700,
                    "Parse error: the body is not valid JSON.",
                ),
                StatusCode::BAD_REQUEST,
            ));
        }
    };
    match &parsed {
        Value::Array(messages) => {
            if messages.is_empty() {
                return Ok(rpc_json(
                    &rpc_error(&Value::Null, -32600, "Invalid Request: empty batch."),
                    StatusCode::BAD_REQUEST,
                ));
            }
            let mut replies = Vec::new();
            for message in messages {
                if let Some(reply) = handle_message(state, &principal, message).await {
                    replies.push(reply);
                }
            }
            if replies.is_empty() {
                return Ok(accepted());
            }
            Ok(rpc_json(&Value::Array(replies), StatusCode::OK))
        }
        message => match handle_message(state, &principal, message).await {
            Some(reply) => Ok(rpc_json(&reply, StatusCode::OK)),
            None => Ok(accepted()),
        },
    }
}

/// A 202 with no body, for notifications.
fn accepted() -> Response {
    Response::builder()
        .status(StatusCode::ACCEPTED)
        .body(Body::empty())
        .expect("static response builds")
}

/// A JSON-RPC payload, like the reference's `rpcJson`.
fn rpc_json(payload: &Value, status: StatusCode) -> Response {
    json_response(payload, status).expect("JSON serializes")
}

/// A JSON-RPC error object. Callers pass null for a missing id.
fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message },
    })
}

/// Whether this is a JSON object (not null, not an array).
fn is_object(value: &Value) -> bool {
    value.is_object()
}

/// One JSON-RPC message. Returns `None` for notifications and client
/// responses, which get no reply.
async fn handle_message(state: &ApiState, principal: &Principal, message: &Value) -> Option<Value> {
    if !is_object(message) {
        return Some(rpc_error(
            &Value::Null,
            -32600,
            "Invalid Request: expected a JSON-RPC object.",
        ));
    }
    let object = message.as_object().expect("checked");
    let id = object.get("id").unwrap_or(&Value::Null);
    let method = object.get("method").and_then(Value::as_str);
    if object.get("jsonrpc") != Some(&Value::String("2.0".to_owned())) || method.is_none() {
        // A reply from the client to something we never sent: nothing to do.
        if !object.contains_key("method")
            && (object.contains_key("result") || object.contains_key("error"))
        {
            return None;
        }
        return Some(rpc_error(
            id,
            -32600,
            "Invalid Request: expected jsonrpc \"2.0\" and a method.",
        ));
    }
    // Notifications have no id. Nothing needs a reply, so the endpoint answers 202.
    if !object.contains_key("id") {
        return None;
    }
    if !(id.is_null() || id.is_string() || id.is_number()) {
        return Some(rpc_error(
            &Value::Null,
            -32600,
            "Invalid Request: id must be a string, number or null.",
        ));
    }
    let method = method.expect("checked");
    match dispatch(state, principal, method, object.get("params")).await {
        Ok(result) => Some(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        })),
        Err(error) => Some(rpc_error(id, error.code, &error.message)),
    }
}

/// A JSON-RPC method failure. Anything else is an internal error.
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
}

async fn dispatch(
    state: &ApiState,
    principal: &Principal,
    method: &str,
    params: Option<&Value>,
) -> Result<Value, RpcError> {
    match method {
        "initialize" => {
            let requested = params
                .and_then(Value::as_object)
                .and_then(|object| object.get("protocolVersion"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let version = if SUPPORTED_VERSIONS.contains(&requested) {
                requested
            } else {
                LATEST_VERSION
            };
            Ok(serde_json::json!({
                "protocolVersion": version,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "powview", "version": SERVER_VERSION },
                "instructions": INSTRUCTIONS,
            }))
        }
        "ping" => Ok(serde_json::json!({})),
        "tools/list" => Ok(serde_json::json!({
            "tools": TOOLS
                .iter()
                .map(|tool| serde_json::json!({
                    "name": tool.name,
                    "description": tool.description,
                    "inputSchema": (tool.input_schema)(),
                }))
                .collect::<Vec<_>>(),
        })),
        "tools/call" => call_tool(state, principal, params).await,
        _ => Err(RpcError::new(-32601, format!("Method not found: {method}"))),
    }
}

async fn call_tool(
    state: &ApiState,
    principal: &Principal,
    params: Option<&Value>,
) -> Result<Value, RpcError> {
    let name = params
        .and_then(Value::as_object)
        .and_then(|object| object.get("name"))
        .and_then(Value::as_str);
    let Some(name) = name else {
        return Err(RpcError::new(-32602, "Invalid params: name is required."));
    };
    let Some(tool) = TOOLS.iter().find(|tool| tool.name == name) else {
        return Err(RpcError::new(
            -32602,
            format!("Invalid params: unknown tool \"{name}\"."),
        ));
    };
    let raw = params
        .and_then(Value::as_object)
        .and_then(|object| object.get("arguments"));
    let args = (tool.parse)(raw)?;
    match (tool.run)(state, principal, args).await {
        Ok(data) => Ok(serde_json::json!({
            "content": [{ "type": "text", "text": serde_json::to_string(&data).unwrap_or_default() }],
        })),
        // Access problems, read-only violations and SQL errors are results
        // the agent can read.
        Err(message) => Ok(serde_json::json!({
            "content": [{ "type": "text", "text": message }],
            "isError": true,
        })),
    }
}

/// One validated tool argument.
#[derive(Debug, Clone)]
enum Arg {
    /// A required trimmed string of at least one character.
    Text(String),
    /// An optional trimmed string of at least one character.
    OptText(Option<String>),
    /// An optional integer in range.
    OptInt(Option<i64>),
    /// An optional boolean.
    OptBool(Option<bool>),
}

/// Reads `raw` (`null` or missing becomes `{}`) and validates the fields in
/// schema order, first failure wins, exactly like the reference schemas.
fn parse_args(raw: Option<&Value>, fields: &[(&str, ArgKind)]) -> Result<Vec<Arg>, RpcError> {
    let object = match raw.unwrap_or(&Value::Null) {
        Value::Null => None,
        Value::Object(map) => Some(map),
        other => {
            return Err(RpcError::new(
                -32602,
                format!(
                    "Invalid params: Invalid input: expected object, received {}",
                    zod::received(other)
                ),
            ));
        }
    };
    let empty = Map::new();
    let map = object.unwrap_or(&empty);
    let mut out = Vec::with_capacity(fields.len());
    for &(key, kind) in fields {
        out.push(parse_field(map, key, &kind)?);
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy)]
enum ArgKind {
    /// Required trimmed string, at least one character.
    Text,
    /// Optional trimmed string, at least one character when present.
    OptText,
    /// Optional integer in range. `sql` uses raw length instead (see below).
    OptInt { min: i64, max: i64 },
    /// Optional boolean.
    OptBool,
    /// Required string of at least one character, NOT trimmed (`sql`).
    RawText,
}

/// Validates one field. `sql` keeps its whitespace (the schema has no trim),
/// everything else trims before the length check.
fn parse_field(map: &Map<String, Value>, key: &str, kind: &ArgKind) -> Result<Arg, RpcError> {
    let invalid = |message: String| RpcError::new(-32602, format!("Invalid params: {message}"));
    let Some(value) = map.get(key) else {
        if matches!(
            kind,
            ArgKind::OptText | ArgKind::OptInt { .. } | ArgKind::OptBool
        ) {
            return Ok(match kind {
                ArgKind::OptText => Arg::OptText(None),
                ArgKind::OptInt { .. } => Arg::OptInt(None),
                _ => Arg::OptBool(None),
            });
        }
        return Err(invalid(format!(
            "{key}: Invalid input: expected string, received undefined"
        )));
    };
    match kind {
        ArgKind::Text | ArgKind::OptText => {
            let Some(text) = value.as_str() else {
                return Err(invalid(format!(
                    "{key}: Invalid input: expected string, received {}",
                    zod::received(value)
                )));
            };
            let trimmed = powview_core::text::javascript_trim(text);
            if trimmed.chars().count() < 1 {
                return Err(invalid(format!(
                    "{key}: Too small: expected string to have >=1 characters"
                )));
            }
            let text = trimmed.to_owned();
            Ok(match kind {
                ArgKind::Text => Arg::Text(text),
                _ => Arg::OptText(Some(text)),
            })
        }
        ArgKind::RawText => {
            let Some(text) = value.as_str() else {
                return Err(invalid(format!(
                    "{key}: Invalid input: expected string, received {}",
                    zod::received(value)
                )));
            };
            if text.chars().count() < 1 {
                return Err(invalid(format!(
                    "{key}: Too small: expected string to have >=1 characters"
                )));
            }
            Ok(Arg::Text(text.to_owned()))
        }
        ArgKind::OptInt { min, max } => {
            // Integer first (with the safe range), then the bounds — the
            // schema's check order.
            let number = zod::integer(value, key).map_err(|issue| {
                RpcError::new(-32602, format!("Invalid params: {}", issue.message))
            })?;
            if number < *min {
                return Err(invalid(format!(
                    "{key}: Too small: expected number to be >={min}"
                )));
            }
            if number > *max {
                return Err(invalid(format!(
                    "{key}: Too big: expected number to be <={max}"
                )));
            }
            Ok(Arg::OptInt(Some(number)))
        }
        ArgKind::OptBool => {
            let Some(flag) = value.as_bool() else {
                return Err(invalid(format!(
                    "{key}: Invalid input: expected boolean, received {}",
                    zod::received(value)
                )));
            };
            Ok(Arg::OptBool(Some(flag)))
        }
    }
}

fn get_text(args: &[Arg], index: usize) -> String {
    match &args[index] {
        Arg::Text(text) => text.clone(),
        _ => unreachable!("tool schemas fix the argument shapes"),
    }
}

fn get_opt_text(args: &[Arg], index: usize) -> Option<String> {
    match &args[index] {
        Arg::OptText(text) => text.clone(),
        _ => unreachable!("tool schemas fix the argument shapes"),
    }
}

fn get_opt_int(args: &[Arg], index: usize) -> Option<i64> {
    match &args[index] {
        Arg::OptInt(number) => *number,
        _ => unreachable!("tool schemas fix the argument shapes"),
    }
}

fn get_opt_bool(args: &[Arg], index: usize) -> Option<bool> {
    match &args[index] {
        Arg::OptBool(flag) => *flag,
        _ => unreachable!("tool schemas fix the argument shapes"),
    }
}

/// A tool runner: validated arguments in, JSON value or agent message out.
type ToolRun = for<'a> fn(
    &'a ApiState,
    &'a Principal,
    Vec<Arg>,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<Value, String>> + Send + 'a>,
>;

/// One tool: its schema, argument parser and runner.
struct Tool {
    name: &'static str,
    description: &'static str,
    input_schema: fn() -> Value,
    parse: fn(Option<&Value>) -> Result<Vec<Arg>, RpcError>,
    run: ToolRun,
}

/// Runs `future` and reports any failure as the agent-readable message.
async fn as_text<T, E: std::fmt::Display>(
    future: impl Future<Output = Result<T, E>>,
) -> Result<T, String> {
    future.await.map_err(|error| error.to_string())
}

/// Resolves the connection ref, checks access and opens the pool, like the
/// reference's `findConnection` + `requireAccess` + agent pool lookup. Every
/// failure becomes the agent-readable message.
async fn tool_pool(
    state: &ApiState,
    principal: &Principal,
    connection: &str,
    database: Option<&str>,
) -> Result<powview_core::pool::Pooled, String> {
    let conn = as_text(crate::routes::v1::access::find_connection(
        state, principal, connection,
    ))
    .await?;
    crate::routes::v1::access::require_access(principal, &conn)
        .map_err(|error| error.to_string())?;
    as_text(state.pools().pool_for_connection(&conn, database)).await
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
            "max_rows": { "description": "Row limit, default 200, maximum 1000.", "type": "integer", "minimum": 1, "maximum": 1000 },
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

/// Connection view for MCP clients: no secrets, plus this principal's access.
fn compact_connection(
    conn: &powview_core::types::ConnectionConfig,
    access: powview_core::token::Access,
) -> Value {
    serde_json::json!({
        "id": conn.id,
        "name": conn.name,
        "host": conn.host,
        "port": conn.port,
        "database": conn.database,
        "user": conn.user,
        "readOnly": conn.read_only,
        "aiAccess": conn.ai_access,
        "managed": conn.managed == Some(true),
        "access": access,
    })
}

static TOOLS: &[Tool] = &[
    Tool {
        name: "list_connections",
        description: "List the PostgreSQL connections this token can use, with their access level (read or write).",
        input_schema: list_connections_schema,
        parse: |raw| parse_args(raw, &[]),
        run: |state, principal, _| {
            Box::pin(async move {
                let visible = as_text(crate::routes::v1::access::visible_connections(
                    state, principal,
                ))
                .await?;
                let mut out = Vec::new();
                for conn in &visible {
                    let access =
                        principal.effective_access(&conn.id, conn.read_only, conn.ai_access);
                    if access != powview_core::token::Access::None {
                        out.push(compact_connection(conn, access));
                    }
                }
                Ok(Value::Array(out))
            })
        },
    },
    Tool {
        name: "list_schemas",
        description: "List the schemas of a connection, with whether each is a system schema.",
        input_schema: list_schemas_schema,
        parse: |raw| {
            parse_args(
                raw,
                &[
                    ("connection", ArgKind::Text),
                    ("database", ArgKind::OptText),
                ],
            )
        },
        run: |state, principal, args| {
            Box::pin(async move {
                let connection = get_text(&args, 0);
                let database = get_opt_text(&args, 1);
                let pooled = tool_pool(state, principal, &connection, database.as_deref()).await?;
                let schemas = as_text(powview_core::agent::agent_schemas(pooled.pool())).await?;
                Ok(serde_json::to_value(schemas).unwrap_or(Value::Null))
            })
        },
    },
    Tool {
        name: "list_tables",
        description: "List tables, views and other relations on a connection, with estimated row counts and comments.",
        input_schema: list_tables_schema,
        parse: |raw| {
            parse_args(
                raw,
                &[
                    ("connection", ArgKind::Text),
                    ("schema", ArgKind::OptText),
                    ("database", ArgKind::OptText),
                ],
            )
        },
        run: |state, principal, args| {
            Box::pin(async move {
                let connection = get_text(&args, 0);
                let schema = get_opt_text(&args, 1);
                let database = get_opt_text(&args, 2);
                let pooled = tool_pool(state, principal, &connection, database.as_deref()).await?;
                let tables = as_text(powview_core::agent::agent_tables(
                    pooled.pool(),
                    schema.as_deref(),
                ))
                .await?;
                Ok(serde_json::to_value(tables).unwrap_or(Value::Null))
            })
        },
    },
    Tool {
        name: "describe_table",
        description: "Describe one table: its columns (type, nullability, default, primary key, references), indexes and comment.",
        input_schema: describe_table_schema,
        parse: |raw| {
            parse_args(
                raw,
                &[
                    ("connection", ArgKind::Text),
                    ("table", ArgKind::Text),
                    ("schema", ArgKind::OptText),
                    ("database", ArgKind::OptText),
                ],
            )
        },
        run: |state, principal, args| {
            Box::pin(async move {
                let connection = get_text(&args, 0);
                let table = get_text(&args, 1);
                let schema = get_opt_text(&args, 2).unwrap_or_else(|| "public".to_owned());
                let database = get_opt_text(&args, 3);
                let pooled = tool_pool(state, principal, &connection, database.as_deref()).await?;
                let description = as_text(powview_core::agent::agent_describe(
                    pooled.pool(),
                    &schema,
                    &table,
                ))
                .await?;
                Ok(serde_json::to_value(description).unwrap_or(Value::Null))
            })
        },
    },
    Tool {
        name: "run_query",
        description: "Run one SQL statement and return up to max_rows rows. Read-only by default: writes only when write is true, the token allows it and the connection allows AI writes. Results are text values; null stays null.",
        input_schema: run_query_schema,
        parse: |raw| {
            parse_args(
                raw,
                &[
                    ("connection", ArgKind::Text),
                    ("sql", ArgKind::RawText),
                    ("database", ArgKind::OptText),
                    ("max_rows", ArgKind::OptInt { min: 1, max: 1000 }),
                    ("write", ArgKind::OptBool),
                ],
            )
        },
        run: |state, principal, args| {
            Box::pin(async move {
                let input = crate::routes::v1::access::QueryInput {
                    connection: get_text(&args, 0),
                    sql: get_text(&args, 1),
                    database: get_opt_text(&args, 2),
                    max_rows: get_opt_int(&args, 3),
                    write: get_opt_bool(&args, 4).unwrap_or(false),
                    explain: None,
                };
                let result = crate::routes::v1::access::run_query(
                    state,
                    principal,
                    AuditSource::Mcp,
                    &input,
                )
                .await
                .map_err(|error| error.to_string())?;
                Ok(serde_json::to_value(result).unwrap_or(Value::Null))
            })
        },
    },
    Tool {
        name: "explain",
        description: "Show the query plan for one read-only statement. With analyze true the statement also runs, inside a read-only transaction.",
        input_schema: explain_schema,
        parse: |raw| {
            parse_args(
                raw,
                &[
                    ("connection", ArgKind::Text),
                    ("sql", ArgKind::RawText),
                    ("database", ArgKind::OptText),
                    ("analyze", ArgKind::OptBool),
                ],
            )
        },
        run: |state, principal, args| {
            Box::pin(async move {
                let input = crate::routes::v1::access::QueryInput {
                    connection: get_text(&args, 0),
                    sql: get_text(&args, 1),
                    database: get_opt_text(&args, 2),
                    max_rows: None,
                    write: false,
                    explain: Some(get_opt_bool(&args, 3).unwrap_or(false)),
                };
                let result = crate::routes::v1::access::run_query(
                    state,
                    principal,
                    AuditSource::Mcp,
                    &input,
                )
                .await
                .map_err(|error| error.to_string())?;
                Ok(serde_json::to_value(result).unwrap_or(Value::Null))
            })
        },
    },
];

/// The group's routes.
pub fn router() -> Router<ApiState> {
    Router::new().route("/mcp", any(handle))
}
