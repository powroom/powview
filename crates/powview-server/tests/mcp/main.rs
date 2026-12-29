//! MCP over HTTP.
//!
//! The modules cover the transport and its credentials, the JSON-RPC protocol, the access rules and
//! the audit trail, and each tool against a live PostgreSQL. The tests without a database build the
//! same world, see [`seed_world`]. The others need `POWVIEW_TEST_DATABASE_URL`, and each of them has
//! a database of its own, see [`live::Live`].

#[path = "../support/mod.rs"]
mod support;

mod access;
mod audit;
mod baseline;
mod compare_data;
mod compare_schemas;
mod data_checks;
mod describe;
mod disconnect;
mod explain;
mod explore;
mod health;
mod live;
mod profile;
mod protocol;
mod queries;
mod run_query;
mod saved_checks;
mod test_change;
mod transport;

use axum::http::{Method, StatusCode, header};
use powview_core::auth::file::{self, AuthFile, TokenConnections, TokenScope};
use powview_server::ApiState;
use serde_json::{Value, json};
use support::requests::{Reply, send_bytes};
use support::{
    PASSWORD, TestDir, auth_file_with_admin, create_token, json_body, login, save_auth, send,
    state, text_body,
};

/// The header that carries the local key.
const LOCAL_KEY: &str = "x-powview-local-key";
/// The password that every seeded connection stores. No listing may show it.
const SECRET: &str = "hunter2-test";

/// Posts `body` to `/mcp` as JSON, with the given extra headers.
async fn post(state: &ApiState, body: impl AsRef<[u8]>, headers: &[(&str, &str)]) -> Reply {
    let mut all = vec![("content-type", "application/json")];
    all.extend_from_slice(headers);
    send_bytes(
        state,
        Method::POST,
        "/mcp",
        &all,
        Some(body.as_ref().to_vec()),
    )
    .await
}

/// Posts a message to `/mcp`. Each credential is sent only when it is given.
async fn rpc(
    state: &ApiState,
    body: impl AsRef<[u8]>,
    token: Option<&str>,
    scope: Option<&str>,
    local_key: Option<&str>,
) -> Reply {
    let bearer = token.map(|token| format!("Bearer {token}"));
    let mut headers = Vec::new();
    if let Some(bearer) = bearer.as_deref() {
        headers.push(("authorization", bearer));
    }
    if let Some(key) = local_key {
        headers.push((LOCAL_KEY, key));
    }
    if let Some(scope) = scope {
        headers.push(("x-powview-agent-scope", scope));
    }
    headers.push(("accept", "application/json, text/event-stream"));
    post(state, body, &headers).await
}

/// Posts raw bytes to `/mcp` with the token as a bearer credential and the given headers.
async fn post_bytes(state: &ApiState, body: &[u8], token: &str, headers: &[(&str, &str)]) -> Reply {
    let bearer = format!("Bearer {token}");
    let mut all = vec![("authorization", bearer.as_str())];
    all.extend_from_slice(headers);
    post(state, body, &all).await
}

/// The version of the protocol that [`call`] speaks.
const VERSION: &str = "2026-07-28";

/// Posts a request of protocol [`VERSION`] with the token, with the headers and the `_meta` that
/// this version needs.
async fn request(state: &ApiState, method: &str, mut params: Value, token: &str) -> Reply {
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": VERSION,
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": { "name": "test", "version": "1" },
    });
    let name = params["name"].as_str().map(str::to_owned);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    let mut headers = vec![
        ("accept", "application/json, text/event-stream"),
        ("mcp-protocol-version", VERSION),
        ("mcp-method", method),
    ];
    if let Some(name) = name.as_deref() {
        headers.push(("mcp-name", name));
    }
    post_bytes(state, body.to_string().as_bytes(), token, &headers).await
}

/// Calls one tool with the token and returns the status and the whole JSON-RPC answer.
async fn call(state: &ApiState, name: &str, arguments: &Value, token: &str) -> (StatusCode, Value) {
    let params = json!({ "name": name, "arguments": arguments });
    let (status, _, bytes) = request(state, "tools/call", params, token).await;
    (status, json_body(&bytes))
}

/// The `result` of a tool call that must work. It must be an object whose `isError` is absent
/// or false. The message shows the whole answer.
fn ok_result(body: &Value) -> &Value {
    let result = &body["result"];
    assert!(
        result.is_object() && result["isError"].as_bool() != Some(true),
        "the tool call failed: {body}"
    );
    result
}

/// The text of the first content item of a tool result.
fn text_of(result: &Value) -> &str {
    result["content"][0]["text"].as_str().expect("text")
}

/// Adds three tokens (read, write, off-only) to the existing admin file.
fn seed_tokens(dir: &TestDir, off_id: &str) -> (AuthFile, String, String, String) {
    let mut file = file::load(&dir.path().join("auth.json")).expect("load");
    let mut make = |name: &str, scope: TokenScope, connections: TokenConnections| {
        create_token(&mut file, name, scope, connections).token
    };
    let reader = make("reader", TokenScope::Read, TokenConnections::All);
    let writer = make("writer", TokenScope::Write, TokenConnections::All);
    let off_only = make(
        "off-only",
        TokenScope::Read,
        TokenConnections::Ids(vec![off_id.to_owned()]),
    );
    save_auth(dir, &file);
    (file, reader, writer, off_only)
}

/// Seeds three connections (writable, read-only, off) through the API and returns the first and the
/// last one. Each stores [`SECRET`].
async fn seed_connections(state: &ApiState, key: &str) -> (Value, Value) {
    let mut out = Vec::new();
    for (name, read_only, ai_access) in [
        ("Writable", false, "write"),
        ("Read only", true, "read"),
        ("Off", false, "off"),
    ] {
        let body = json!({
            "name": name,
            "color": "blue",
            "host": "127.0.0.1",
            "port": 1,
            "database": "shop",
            "user": "demo",
            "password": SECRET,
            "ssl": "disable",
            "readOnly": read_only,
            "aiAccess": ai_access,
        });
        let (status, _, reply) = send(
            state,
            Method::POST,
            "/api/connections",
            &[(LOCAL_KEY, key), ("content-type", "application/json")],
            Some(&body.to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{name}: {}", text_body(&reply));
        out.push(json_body(&reply));
    }
    (out[0].clone(), out[2].clone())
}

/// A fresh state with the admin file saved (no tokens yet), and the local key.
async fn plain_state(dir: &TestDir) -> (ApiState, String) {
    let file = auth_file_with_admin().await;
    let key = file.local_key.clone();
    save_auth(dir, &file);
    (state(dir).await, key)
}

/// A seeded MCP world: three connections and three tokens.
struct World {
    writable: Value,
    off: Value,
    reader: String,
    writer: String,
    off_only: String,
    key: String,
}

async fn seed_world(dir: &TestDir) -> (ApiState, World) {
    let (state, key) = plain_state(dir).await;
    let (writable, off) = seed_connections(&state, &key).await;
    let off_id = off["id"].as_str().expect("id").to_owned();
    let (_, reader, writer, off_only) = seed_tokens(dir, &off_id);
    // The auth store loads at startup, so rebuild the state on the file with
    // the tokens.
    let state = support::state(dir).await;
    (
        state,
        World {
            writable,
            off,
            reader,
            writer,
            off_only,
            key,
        },
    )
}

fn conn_id(conn: &Value) -> &str {
    conn["id"].as_str().expect("id")
}
