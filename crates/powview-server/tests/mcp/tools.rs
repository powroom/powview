//! The tools: what each token lists and what each call answers, and the input rules of the
//! published schemas.

use super::*;

/// Each tool's published input schema, with `tools/call` params it accepts and refuses. The
/// params leave out the tool name; `{}` is a call without `arguments`. A `{"repeat", "times"}`
/// object stands for a string of that many characters.
const TOOLS: &str = include_str!("../fixtures/mcp-tools.json");

/// Replaces each `{"repeat": text, "times": n}` object of a fixture by the text repeated `n` times.
fn expand_repeats(value: Value) -> Value {
    match value {
        Value::Object(map) if map.len() == 2 && map.contains_key("repeat") => {
            let text = map["repeat"].as_str().expect("repeat is a string");
            let times = map["times"].as_u64().expect("times is a number");
            Value::from(text.repeat(usize::try_from(times).expect("times fits")))
        }
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| (key, expand_repeats(value)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(expand_repeats).collect()),
        other => other,
    }
}

#[tokio::test]
async fn tools() {
    let dir = TestDir::new("tools");
    let (state, world) = seed_world(&dir).await;

    // list_connections shows only connections the token can use, and never a secret.
    let (_, body) = call(
        &state,
        "list_connections",
        &serde_json::json!({}),
        &world.reader,
    )
    .await;
    let text = text_of(ok_result(&body));
    assert!(!text.contains(SECRET), "a stored secret is listed: {text}");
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
    assert!(text_of(&body["result"]).contains("AI access is off"));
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
    assert!(text_of(&body["result"]).contains("No connection matches"));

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
    assert!(text_of(&body["result"]).contains("read scope"));

    // explain refuses a non-read statement with read access (isError).
    let (_, body) = call(
        &state,
        "explain",
        &serde_json::json!({ "connection": rw_id, "sql": "delete from customers where false" }),
        &world.reader,
    )
    .await;
    assert_eq!(body["result"]["isError"], true);
    assert!(text_of(&body["result"]).contains("Only one read-only statement"));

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

    // The local key acts as a read-scope agent unless the scope header says write.
    let listing = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": "list_connections", "arguments": {} },
    })
    .to_string();
    let (status, _, body) = rpc(&state, &listing, None, Some("read"), Some(&world.key)).await;
    assert_eq!(status, StatusCode::OK);
    let listed: Value = serde_json::from_str(text_of(ok_result(&json_body(&body)))).expect("rows");
    assert!(
        listed
            .as_array()
            .expect("array")
            .iter()
            .any(|row| row["id"] == conn_id(&world.read_only) && row["access"] == "read")
    );

    // The local key with read scope is refused a write, and the refusal names the scope.
    let write = serde_json::json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {
            "name": "run_query",
            "arguments": {
                "connection": rw_id,
                "sql": "delete from customers where false",
                "write": true,
            },
        },
    })
    .to_string();
    let (status, _, body) = rpc(&state, &write, None, None, Some(&world.key)).await;
    assert_eq!(status, StatusCode::OK);
    let refused = json_body(&body);
    assert_eq!(refused["result"]["isError"], true);
    assert!(text_of(&refused["result"]).contains("read scope"));

    // A connection that allows writes but is read-only, to test the connection's own refusal.
    let locked = serde_json::json!({
        "name": "Locked",
        "color": "blue",
        "host": "127.0.0.1",
        "port": 1,
        "database": "shop",
        "user": "demo",
        "ssl": "disable",
        "readOnly": true,
        "aiAccess": "write",
    });

    // A write-scope key passes the scope check. The read-only connection then refuses the
    // write, so the refusal names the connection and not the scope.
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/connections",
        &[
            (LOCAL_KEY, &world.key),
            ("content-type", "application/json"),
        ],
        Some(&locked.to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&body));
    let locked_id = json_body(&body)["id"].as_str().expect("id").to_owned();
    let write_on_locked = serde_json::json!({
        "jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": {
            "name": "run_query",
            "arguments": {
                "connection": locked_id,
                "sql": "delete from customers where false",
                "write": true,
            },
        },
    })
    .to_string();
    let (status, _, body) = rpc(
        &state,
        &write_on_locked,
        None,
        Some("write"),
        Some(&world.key),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let refused = json_body(&body);
    assert_eq!(refused["result"]["isError"], true);
    let message = text_of(&refused["result"]);
    assert!(message.contains("read-only"), "{message}");
    assert!(!message.contains("read scope"), "{message}");

    // The write-scope token still cannot write to a read-only connection.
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
    assert!(text_of(&body["result"]).contains("read-only"));
}

#[tokio::test]
async fn tool_schemas_and_argument_rules_match_the_fixture() {
    let dir = TestDir::new("fixture");
    let (state, world) = seed_world(&dir).await;
    let fixture: Map<String, Value> = serde_json::from_value(expand_repeats(
        serde_json::from_str(TOOLS).expect("fixture parses"),
    ))
    .expect("fixture is an object");

    let (_, _, body) = rpc(
        &state,
        r#"{"jsonrpc":"2.0","id":50,"method":"tools/list"}"#,
        Some(&world.reader),
        None,
        None,
    )
    .await;
    let listed: Map<String, Value> = json_body(&body)["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .map(|tool| {
            let name = tool["name"].as_str().expect("name").to_owned();
            (name, tool["inputSchema"].clone())
        })
        .collect();
    let expected: Map<String, Value> = fixture
        .iter()
        .map(|(name, tool)| (name.clone(), tool["inputSchema"].clone()))
        .collect();
    assert_eq!(listed, expected);

    for (name, tool) in &fixture {
        for (kind, accepted) in [("accepted", true), ("refused", false)] {
            for case in tool[kind].as_array().expect("cases") {
                let mut params = case.as_object().expect("params").clone();
                params.insert("name".to_owned(), Value::from(name.as_str()));
                let body = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": params,
                });
                let (_, _, bytes) =
                    rpc(&state, body.to_string(), Some(&world.reader), None, None).await;
                let reply = json_body(&bytes);
                let error = &reply["error"];
                if accepted {
                    assert!(error.is_null(), "{name} {case}: {reply}");
                    assert!(reply["result"].is_object(), "{name} {case}: {reply}");
                } else {
                    // The code and the prefix are the contract. The words after
                    // them name the field and are free to change.
                    assert_eq!(error["code"], -32602, "{name} {case}: {reply}");
                    assert!(
                        error["message"]
                            .as_str()
                            .is_some_and(|message| message.starts_with("Invalid params: ")),
                        "{name} {case}: {reply}"
                    );
                }
            }
        }
    }
}
