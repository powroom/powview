//! Phase 5E: MCP over HTTP.
//!
//! Ports the `mcp.test.ts` coverage: transport and auth, the JSON-RPC
//! protocol, tool behavior and the audit trail, plus a replay of every
//! recorded `mcpCalls` fixture case against the same fixture file the
//! reference test uses. Live database tests need
//! `POWVIEW_TEST_DATABASE_URL`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use powview_core::auth;
use powview_core::auth_file::{self, AuthFile, TokenConnections, TokenScope};
use powview_core::token::{self, CreateTokenOptions, TokenExpiry};
use powview_server::{ApiState, ServerConfig, build_router};
use serde_json::{Map, Value};
use tower::ServiceExt;

const PASSWORD: &str = "correct horse battery";
const LOCAL_KEY: &str = "x-powview-local-key";

/// The reference fixture, shared with the TypeScript suite.
const FIXTURE: &str = include_str!("../../../src/lib/__fixtures__/schema-compat.json");

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);
static ENV_LOCK: Mutex<()> = Mutex::new(());

struct TestDir(PathBuf);

impl TestDir {
    fn new(name: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let path =
            std::env::temp_dir().join(format!("powview-mcp-{id}-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("temp dir creates");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct EnvLock {
    _guard: MutexGuard<'static, ()>,
    restore: Vec<(&'static str, Option<String>)>,
}

impl EnvLock {
    fn for_dir(dir: &TestDir) -> Self {
        let guard = ENV_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let path = dir.path().to_string_lossy().into_owned();
        let restore = vec![("POWVIEW_DATA_DIR", std::env::var("POWVIEW_DATA_DIR").ok())];
        // SAFETY: tests in this binary serialize environment writes with
        // `ENV_LOCK`, and no other thread reads these variables here.
        unsafe { std::env::set_var("POWVIEW_DATA_DIR", path) };
        Self {
            _guard: guard,
            restore,
        }
    }
}

impl Drop for EnvLock {
    fn drop(&mut self) {
        for (key, value) in self.restore.drain(..).rev() {
            // SAFETY: see `EnvLock::for_dir`; the guard is still held.
            unsafe {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

async fn state_for(dir: &TestDir) -> ApiState {
    ApiState::new(ServerConfig::for_tests(dir.path().to_owned()))
        .await
        .expect("state builds")
}

async fn auth_file_with_admin() -> AuthFile {
    tokio::task::spawn_blocking(|| {
        let mut file = AuthFile::fresh().expect("fresh auth file");
        auth::setup_admin(&mut file, "admin", PASSWORD).expect("admin is created");
        file
    })
    .await
    .expect("task joins")
}

fn save_auth(dir: &TestDir, file: &AuthFile) {
    auth_file::save(&dir.path().join("auth.json"), file).expect("auth file saves");
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock runs")
        .as_millis() as i64
}

async fn send_raw(state: &ApiState, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = build_router(state.clone())
        .oneshot(request)
        .await
        .expect("router is infallible");
    let status = response.status();
    let headers = response.headers().clone();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body reads")
        .to_bytes()
        .to_vec();
    (status, headers, body)
}

fn json_body(body: &[u8]) -> Value {
    serde_json::from_slice(body).expect("body is JSON")
}

async fn rpc(
    state: &ApiState,
    body: &str,
    token: Option<&str>,
    scope: Option<&str>,
    local_key: Option<&str>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri("/mcp")
        .header("host", "127.0.0.1:3333")
        .header("content-type", "application/json");
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    if let Some(key) = local_key {
        builder = builder.header(LOCAL_KEY, key);
    }
    if let Some(scope) = scope {
        builder = builder.header("x-powview-agent-scope", scope);
    }
    send_raw(
        state,
        builder
            .body(Body::from(body.to_owned()))
            .expect("request builds"),
    )
    .await
}

async fn call(state: &ApiState, name: &str, arguments: &Value, token: &str) -> (StatusCode, Value) {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": name, "arguments": arguments },
    });
    let (status, _, bytes) = rpc(state, &body.to_string(), Some(token), None, None).await;
    (status, json_body(&bytes))
}

/// Adds three tokens (read, write, off-only) to the existing admin file.
async fn seed_tokens(dir: &TestDir, off_id: &str) -> (AuthFile, String, String, String) {
    let mut file = auth_file::load(&dir.path().join("auth.json")).expect("load");
    let mut make = |name: &str, scope: TokenScope, connections: TokenConnections| {
        token::create_token(
            &mut file,
            CreateTokenOptions {
                name: name.to_owned(),
                scope,
                connections,
                expires_in_days: TokenExpiry::Default,
            },
            now_ms(),
        )
        .expect("token creates")
        .token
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

/// Seeds three connections (writable, read-only, off) through the API.
async fn seed_connections(state: &ApiState, key: &str) -> (Value, Value, Value) {
    let base = |name: &str, read_only: bool, ai_access: &str| {
        format!(
            r#"{{"name":"{name}","color":"blue","host":"127.0.0.1","port":1,"database":"shop","user":"demo","ssl":"disable","readOnly":{read_only},"aiAccess":"{ai_access}"}}"#
        )
    };
    let mut out = Vec::new();
    for (name, read_only, ai_access) in [
        ("Writable", false, "write"),
        ("Read only", true, "read"),
        ("Off", false, "off"),
    ] {
        let (status, _, body) = send_raw(
            state,
            Request::builder()
                .method(Method::POST)
                .uri("/api/connections")
                .header("host", "127.0.0.1:3333")
                .header("content-type", "application/json")
                .header(LOCAL_KEY, key)
                .body(Body::from(base(name, read_only, ai_access)))
                .expect("request builds"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{name}");
        out.push(json_body(&body));
    }
    (out[0].clone(), out[1].clone(), out[2].clone())
}

/// A fresh state with the admin file saved (no tokens yet).
async fn plain_state(dir: &TestDir) -> (ApiState, String) {
    let file = auth_file_with_admin().await;
    let key = file.local_key.clone();
    save_auth(dir, &file);
    (state_for(dir).await, key)
}

/// A seeded MCP world: three connections and three tokens.
struct World {
    writable: Value,
    read_only: Value,
    off: Value,
    reader: String,
    writer: String,
    off_only: String,
    key: String,
}

async fn seed_world(dir: &TestDir) -> (ApiState, World) {
    let (state, key) = plain_state(dir).await;
    let (writable, read_only, off) = seed_connections(&state, &key).await;
    let off_id = off["id"].as_str().expect("id").to_owned();
    let (_, reader, writer, off_only) = seed_tokens(dir, &off_id).await;
    // The auth store loads at startup, so rebuild the state on the file with
    // the tokens.
    let state = state_for(dir).await;
    (
        state,
        World {
            writable,
            read_only,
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

#[tokio::test]
async fn transport_and_auth() {
    let dir = TestDir::new("transport");
    let _env = EnvLock::for_dir(&dir);
    let (reader_state, world) = seed_world(&dir).await;
    let state = &reader_state;

    // GET and DELETE are 405 with an Allow header.
    for method in [Method::GET, Method::DELETE] {
        let (status, headers, _) = send_raw(
            state,
            Request::builder()
                .method(method.clone())
                .uri("/mcp")
                .header("host", "127.0.0.1:3333")
                .body(Body::empty())
                .expect("request builds"),
        )
        .await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{method}");
        assert_eq!(
            headers
                .get(header::ALLOW)
                .and_then(|value| value.to_str().ok()),
            Some("POST"),
            "{method}"
        );
    }

    // No credentials is 401 with a Bearer challenge.
    let (status, headers, body) = rpc(
        state,
        r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
        None,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        headers
            .get(header::WWW_AUTHENTICATE)
            .and_then(|value| value.to_str().ok()),
        Some("Bearer")
    );
    let unauthed = json_body(&body);
    assert_eq!(unauthed["error"]["code"], "unauthenticated");

    // A browser session cookie does not authenticate MCP.
    let session = "deadbeef".to_owned();
    let (status, _, _) = send_raw(
        state,
        Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header("host", "127.0.0.1:3333")
            .header("content-type", "application/json")
            .header("cookie", format!("powview_session={session}"))
            .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
            .expect("request builds"),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // An invalid token is 401.
    let (status, _, _) = rpc(
        state,
        r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
        Some("powview_nope"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // A parse error is JSON-RPC -32700 with HTTP 400.
    let (status, _, body) = rpc(state, "{not json", Some(&world.reader), None, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let parsed = json_body(&body);
    assert_eq!(parsed["error"]["code"], -32700);
    assert_eq!(parsed["id"], Value::Null);

    // A message without jsonrpc 2.0 is -32600 and keeps its id.
    let (status, _, body) = rpc(
        state,
        r#"{"id":7,"method":"ping"}"#,
        Some(&world.reader),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let kept = json_body(&body);
    assert_eq!(kept["id"], 7);
    assert_eq!(kept["error"]["code"], -32600);
}

#[tokio::test]
async fn protocol() {
    let dir = TestDir::new("protocol");
    let _env = EnvLock::for_dir(&dir);
    let (state, world) = seed_world(&dir).await;
    let token = Some(world.reader.as_str());

    // initialize echoes a supported protocol version.
    let (status, _, body) = rpc(
        &state,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#,
        token,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = json_body(&body);
    assert_eq!(body["id"], 1);
    assert_eq!(body["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(
        body["result"]["capabilities"],
        serde_json::json!({ "tools": { "listChanged": false } })
    );
    assert_eq!(body["result"]["serverInfo"]["name"], "powview");
    assert!(body["result"]["instructions"].is_string());

    // An unknown version answers the latest one.
    let (_, _, body) = rpc(
        &state,
        r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#,
        token,
        None,
        None,
    )
    .await;
    assert_eq!(json_body(&body)["result"]["protocolVersion"], "2025-06-18");

    // tools/list names the six tools with object input schemas.
    let (_, _, body) = rpc(
        &state,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#,
        token,
        None,
        None,
    )
    .await;
    let tools = json_body(&body)["result"]["tools"].clone();
    let mut names: Vec<&str> = tools
        .as_array()
        .expect("tools")
        .iter()
        .map(|tool| tool["name"].as_str().expect("name"))
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "describe_table",
            "explain",
            "list_connections",
            "list_schemas",
            "list_tables",
            "run_query"
        ]
    );
    for tool in tools.as_array().expect("tools") {
        assert_eq!(tool["inputSchema"]["type"], "object");
    }
    let run_query = tools
        .as_array()
        .expect("tools")
        .iter()
        .find(|tool| tool["name"] == "run_query")
        .expect("run_query");
    assert!(
        run_query["description"]
            .as_str()
            .expect("description")
            .contains("Read-only by default")
    );

    // ping answers an empty result.
    let (_, _, body) = rpc(
        &state,
        r#"{"jsonrpc":"2.0","id":4,"method":"ping"}"#,
        token,
        None,
        None,
    )
    .await;
    assert_eq!(
        json_body(&body),
        serde_json::json!({ "jsonrpc": "2.0", "id": 4, "result": {} })
    );

    // A notification (no id) is answered with 202 and no body.
    let (status, _, body) = rpc(
        &state,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        token,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(body.is_empty());

    // An unknown method is -32601.
    let (_, _, body) = rpc(
        &state,
        r#"{"jsonrpc":"2.0","id":5,"method":"resources/list"}"#,
        token,
        None,
        None,
    )
    .await;
    let unknown = json_body(&body);
    assert_eq!(unknown["id"], 5);
    assert_eq!(unknown["error"]["code"], -32601);

    // A batch answers the requests and skips the notifications.
    let (_, _, body) = rpc(
        &state,
        r#"[{"jsonrpc":"2.0","id":1,"method":"ping"},{"jsonrpc":"2.0","method":"notifications/initialized"}]"#,
        token,
        None,
        None,
    )
    .await;
    let replies = json_body(&body);
    assert_eq!(replies.as_array().expect("array").len(), 1);
    assert_eq!(replies[0]["id"], 1);
    let (status, _, _) = rpc(
        &state,
        r#"[{"jsonrpc":"2.0","method":"notifications/initialized"}]"#,
        token,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
}

#[tokio::test]
async fn tools() {
    let dir = TestDir::new("tools");
    let _env = EnvLock::for_dir(&dir);
    let (state, world) = seed_world(&dir).await;

    // list_connections shows only connections the token can use, without secrets.
    let (_, body) = call(
        &state,
        "list_connections",
        &serde_json::json!({}),
        &world.reader,
    )
    .await;
    assert!(body.get("isError").is_none());
    let text = body["result"]["content"][0]["text"].as_str().expect("text");
    assert!(!text.contains("password"));
    let rows: Value = serde_json::from_str(text).expect("rows parse");
    let ids: Vec<&str> = rows
        .as_array()
        .expect("array")
        .iter()
        .map(|row| row["id"].as_str().expect("id"))
        .collect();
    assert!(ids.contains(&conn_id(&world.writable)));
    assert!(ids.contains(&conn_id(&world.read_only)));
    assert!(!ids.contains(&conn_id(&world.off)));

    // A token with no access sees an empty list.
    let (_, body) = call(
        &state,
        "list_connections",
        &serde_json::json!({}),
        &world.off_only,
    )
    .await;
    assert_eq!(
        body["result"]["content"][0]["text"],
        serde_json::json!("[]")
    );

    // A tool on a connection without access is an isError result.
    let off_id = conn_id(&world.off).to_owned();
    let (_, body) = call(
        &state,
        "run_query",
        &serde_json::json!({ "connection": off_id, "sql": "select 1" }),
        &world.off_only,
    )
    .await;
    assert_eq!(body["result"]["isError"], true);
    assert!(
        body["result"]["content"][0]["text"]
            .as_str()
            .expect("text")
            .contains("AI access is off")
    );
    assert!(body.get("error").is_none());

    // A connection the token cannot see does not exist for it.
    let rw_id = conn_id(&world.writable).to_owned();
    let (_, body) = call(
        &state,
        "describe_table",
        &serde_json::json!({ "connection": rw_id, "table": "customers" }),
        &world.off_only,
    )
    .await;
    assert_eq!(body["result"]["isError"], true);
    assert!(
        body["result"]["content"][0]["text"]
            .as_str()
            .expect("text")
            .contains("No connection matches")
    );

    // A read-scope token gets an isError result for write: true.
    let (_, body) = call(
        &state,
        "run_query",
        &serde_json::json!({
            "connection": rw_id,
            "sql": "delete from customers where false",
            "write": true,
        }),
        &world.reader,
    )
    .await;
    assert_eq!(body["result"]["isError"], true);
    assert!(
        body["result"]["content"][0]["text"]
            .as_str()
            .expect("text")
            .contains("read scope")
    );

    // explain refuses a non-read statement with read access (isError).
    let (_, body) = call(
        &state,
        "explain",
        &serde_json::json!({ "connection": rw_id, "sql": "delete from customers where false" }),
        &world.reader,
    )
    .await;
    assert_eq!(body["result"]["isError"], true);
    assert!(
        body["result"]["content"][0]["text"]
            .as_str()
            .expect("text")
            .contains("Only one read-only statement")
    );

    // Invalid arguments are a JSON-RPC -32602 error.
    let (_, body) = call(
        &state,
        "run_query",
        &serde_json::json!({ "connection": rw_id }),
        &world.reader,
    )
    .await;
    assert_eq!(body["error"]["code"], -32602);

    // An unknown tool is a JSON-RPC -32602 error.
    let (_, body) = call(
        &state,
        "drop_everything",
        &serde_json::json!({}),
        &world.reader,
    )
    .await;
    assert_eq!(body["error"]["code"], -32602);

    // The local key acts as a read-scope agent unless told otherwise.
    let (status, _, body) = rpc(
        &state,
        &serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "list_connections", "arguments": {} },
        })
        .to_string(),
        None,
        Some("read"),
        Some(&world.key),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let listed = json_body(&body)["result"]["content"][0]["text"].clone();
    let listed: Value = serde_json::from_str(listed.as_str().expect("text")).expect("rows");
    assert!(
        listed
            .as_array()
            .expect("array")
            .iter()
            .any(|row| row["id"] == conn_id(&world.read_only) && row["access"] == "read")
    );

    // The write-scope token still cannot write to a read-only connection.
    let (status, _, body) = send_raw(
        &state,
        Request::builder()
            .method(Method::POST)
            .uri("/api/connections")
            .header("host", "127.0.0.1:3333")
            .header("content-type", "application/json")
            .header(LOCAL_KEY, &world.key)
            .body(Body::from(
                r#"{"name":"Locked","color":"blue","host":"127.0.0.1","port":1,"database":"shop","user":"demo","ssl":"disable","readOnly":true,"aiAccess":"write"}"#,
            ))
            .expect("request builds"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let locked_id = json_body(&body)["id"].as_str().expect("id").to_owned();
    let (_, body) = call(
        &state,
        "run_query",
        &serde_json::json!({
            "connection": locked_id,
            "sql": "delete from customers where false",
            "write": true,
        }),
        &world.writer,
    )
    .await;
    assert_eq!(body["result"]["isError"], true);
    assert!(
        body["result"]["content"][0]["text"]
            .as_str()
            .expect("text")
            .contains("read-only")
    );
}

/// Undoes the fixture's encoding of undefined and non-finite numbers, like the
/// reference `revive` — over the JSON wire, non-finite numbers arrive as null.
/// Returns `None` for undefined (the key is dropped).
fn revive(value: &Value) -> Option<Value> {
    match value {
        Value::Array(items) => Some(Value::Array(
            items
                .iter()
                .map(|item| revive(item).unwrap_or(Value::Null))
                .collect(),
        )),
        Value::Object(map) => {
            if map.contains_key("$undefined") {
                return None;
            }
            if let Some(encoded) = map.get("$number").and_then(Value::as_str) {
                let number: f64 = encoded.parse().unwrap_or(f64::NAN);
                if number.is_finite() {
                    return Some(
                        serde_json::Number::from_f64(number)
                            .map(Value::Number)
                            .unwrap_or(Value::Null),
                    );
                }
                // JSON.stringify(NaN) is null on the wire.
                return Some(Value::Null);
            }
            let mut out = Map::new();
            for (key, item) in map {
                if let Some(revived) = revive(item) {
                    out.insert(key.clone(), revived);
                }
            }
            Some(Value::Object(out))
        }
        _ => Some(value.clone()),
    }
}

#[tokio::test]
async fn tool_schemas_and_calls_match_the_recorded_fixture() {
    let dir = TestDir::new("fixture");
    let _env = EnvLock::for_dir(&dir);
    let (state, world) = seed_world(&dir).await;
    let fixture: Value = serde_json::from_str(FIXTURE).expect("fixture parses");

    // tools/list gives the same input schemas.
    let (_, _, body) = rpc(
        &state,
        r#"{"jsonrpc":"2.0","id":50,"method":"tools/list"}"#,
        Some(&world.reader),
        None,
        None,
    )
    .await;
    let tools = json_body(&body)["result"]["tools"].clone();
    let mut names: Vec<&str> = tools
        .as_array()
        .expect("tools")
        .iter()
        .map(|tool| tool["name"].as_str().expect("name"))
        .collect();
    names.sort_unstable();
    let mut expected: Vec<&str> = fixture["mcpTools"]
        .as_object()
        .expect("mcpTools")
        .keys()
        .map(String::as_str)
        .collect();
    expected.sort_unstable();
    assert_eq!(names, expected);
    for tool in tools.as_array().expect("tools") {
        let name = tool["name"].as_str().expect("name");
        assert_eq!(
            &tool["inputSchema"], &fixture["mcpTools"][name]["inputSchema"],
            "{name}"
        );
    }

    // Every recorded tools/call argument set is accepted or refused as before.
    let calls = fixture["mcpCalls"].as_object().expect("mcpCalls");
    let mut id = 1000;
    for (name, cases) in calls {
        for case in cases.as_array().expect("cases") {
            id += 1;
            let arguments = revive(&case["input"]).unwrap_or(Value::Null);
            let body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": name, "arguments": arguments },
            });
            let (_, _, bytes) =
                rpc(&state, &body.to_string(), Some(&world.reader), None, None).await;
            let reply = json_body(&bytes);
            // A revived whole-arguments `undefined` drops the key, like the
            // reference's JSON round trip; re-send without it then.
            let reply = if case["input"]
                .as_object()
                .is_some_and(|object| object.contains_key("$undefined"))
                && reply.get("error").is_none()
            {
                let body = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "tools/call",
                    "params": { "name": name },
                });
                let (_, _, bytes) =
                    rpc(&state, &body.to_string(), Some(&world.reader), None, None).await;
                json_body(&bytes)
            } else {
                reply
            };
            let label = format!("{name} {}", case["input"]);
            if case["ok"].as_bool().expect("ok") {
                assert!(reply.get("error").is_none(), "{label}: {reply}");
            } else {
                assert_eq!(reply.get("error"), case.get("error"), "{label}");
            }
        }
    }
}

#[tokio::test]
async fn every_run_query_and_explain_is_audited_with_source_mcp() {
    let dir = TestDir::new("audit");
    let _env = EnvLock::for_dir(&dir);
    let (state, world) = seed_world(&dir).await;
    let rw_id = conn_id(&world.writable).to_owned();

    // Two refused writes and one refused explain, like the reference test.
    for sql in [
        "delete from customers where false",
        "delete from customers where false",
    ] {
        call(
            &state,
            "run_query",
            &serde_json::json!({ "connection": rw_id, "sql": sql, "write": true }),
            &world.reader,
        )
        .await;
    }
    call(
        &state,
        "explain",
        &serde_json::json!({ "connection": rw_id, "sql": "delete from customers where false" }),
        &world.reader,
    )
    .await;

    let entries = powview_core::audit::read_audit(50)
        .await
        .expect("audit reads");
    let mcp: Vec<_> = entries
        .iter()
        .filter(|entry| matches!(entry.source, powview_core::audit::AuditSource::Mcp))
        .collect();
    assert!(mcp.len() >= 3, "{}", mcp.len());
    assert!(mcp.iter().all(|entry| !entry.ok));
    let refused = mcp
        .iter()
        .find(|entry| {
            entry.actor == "reader"
                && entry.sql == "delete from customers where false"
                && entry.connection_id == rw_id
                && entry
                    .error
                    .as_deref()
                    .unwrap_or_default()
                    .contains("read scope")
        })
        .expect("refused write is audited");
    assert!(refused.token_id.is_some());
    assert!(mcp.iter().any(|entry| {
        entry
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("read-only")
    }));
}

fn test_url() -> Option<String> {
    std::env::var("POWVIEW_TEST_DATABASE_URL").ok()
}

#[tokio::test]
async fn tools_run_against_live_postgres() {
    let Some(url) = test_url() else {
        return;
    };
    let dir = TestDir::new("live");
    let _env = EnvLock::for_dir(&dir);
    let (state, key) = plain_state(&dir).await;
    let parsed = powview_core::store::parse_connection_url(&url).expect("test URL parses");
    // A real connection and a write token.
    let (status, _, body) = send_raw(
        &state,
        Request::builder()
            .method(Method::POST)
            .uri("/api/connections")
            .header("host", "127.0.0.1:3333")
            .header("content-type", "application/json")
            .header(LOCAL_KEY, &key)
            .body(Body::from(format!(
                r#"{{"name":"live","color":"blue","host":"{}","port":{},"database":"{}","user":"{}","password":"{}","ssl":"disable","readOnly":false,"aiAccess":"write"}}"#,
                parsed.host, parsed.port, parsed.database, parsed.user, parsed.password,
            )))
            .expect("request builds"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let connection_id = json_body(&body)["id"].as_str().expect("id").to_owned();
    // Tokens join the existing file: reload, extend, save, rebuild.
    let mut file = auth_file::load(&dir.path().join("auth.json")).expect("load");
    let writer = token::create_token(
        &mut file,
        CreateTokenOptions {
            name: "writer".to_owned(),
            scope: TokenScope::Write,
            connections: TokenConnections::All,
            expires_in_days: TokenExpiry::Default,
        },
        now_ms(),
    )
    .expect("token creates")
    .token;
    save_auth(&dir, &file);
    let state = state_for(&dir).await;

    // Schemas, tables and describe work.
    let (_, body) = call(
        &state,
        "list_schemas",
        &serde_json::json!({ "connection": connection_id }),
        &writer,
    )
    .await;
    assert!(body.get("isError").is_none(), "{body}");
    let (_, body) = call(
        &state,
        "describe_table",
        &serde_json::json!({ "connection": connection_id, "table": "pg_stat_activity", "schema": "pg_catalog" }),
        &writer,
    )
    .await;
    assert!(body.get("isError").is_none(), "{body}");

    // A read runs; a write runs with write: true.
    let tag = format!("mcp_{}", std::process::id());
    let (_, body) = call(
        &state,
        "run_query",
        &serde_json::json!({ "connection": connection_id, "sql": "select 1 as one" }),
        &writer,
    )
    .await;
    assert!(body.get("isError").is_none(), "{body}");
    assert!(
        body["result"]["content"][0]["text"]
            .as_str()
            .expect("text")
            .contains("\"one\"")
    );
    let (_, body) = call(
        &state,
        "run_query",
        &serde_json::json!({
            "connection": connection_id,
            "sql": format!("create table public.{tag} (id int primary key)"),
            "write": true,
        }),
        &writer,
    )
    .await;
    assert!(body.get("isError").is_none(), "{body}");
    let (_, body) = call(
        &state,
        "run_query",
        &serde_json::json!({
            "connection": connection_id,
            "sql": format!("drop table public.{tag}"),
            "write": true,
        }),
        &writer,
    )
    .await;
    assert!(body.get("isError").is_none(), "{body}");

    // Explain plans without running.
    let (_, body) = call(
        &state,
        "explain",
        &serde_json::json!({ "connection": connection_id, "sql": "select 1" }),
        &writer,
    )
    .await;
    assert!(body.get("isError").is_none(), "{body}");
    assert!(
        body["result"]["content"][0]["text"]
            .as_str()
            .expect("text")
            .contains("QUERY PLAN")
    );
}
