//! The JSON-RPC protocol: `initialize`, `tools/list`, `ping`, notifications and the ids.

use super::*;

#[tokio::test]
async fn protocol() {
    let dir = TestDir::new("protocol");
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
async fn initialize_names_this_server_and_needs_a_protocol_version() {
    let dir = TestDir::new("initialize");
    let (state, world) = seed_world(&dir).await;
    let token = Some(world.reader.as_str());

    let (_, _, body) = rpc(
        &state,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#,
        token,
        None,
        None,
    )
    .await;
    let reply = json_body(&body);
    assert_eq!(reply["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(
        reply["result"]["serverInfo"]["version"],
        powview_core::VERSION
    );

    // A missing or non-string protocolVersion is an invalid request, not the latest version.
    for params in [r#"{}"#, r#"{"protocolVersion":2025}"#, "null"] {
        let body = format!(r#"{{"jsonrpc":"2.0","id":2,"method":"initialize","params":{params}}}"#);
        let (_, _, body) = rpc(&state, &body, token, None, None).await;
        let reply = json_body(&body);
        assert_eq!(reply["error"]["code"], -32602, "{params}");
        assert_eq!(reply["id"], 2, "{params}");
    }
    let (_, _, body) = rpc(
        &state,
        r#"{"jsonrpc":"2.0","id":3,"method":"initialize"}"#,
        token,
        None,
        None,
    )
    .await;
    assert_eq!(json_body(&body)["error"]["code"], -32602);
}

#[tokio::test]
async fn arrays_are_not_messages_or_params() {
    let dir = TestDir::new("arrays");
    let (state, world) = seed_world(&dir).await;
    let token = world.reader.as_str();

    // An array inside a batch is an invalid request with a null id; its
    // neighbour still gets its answer.
    let batch = br#"[["2.0",1,"ping"],{"jsonrpc":"2.0","id":2,"method":"ping"}]"#;
    let (status, _, bytes) = post_bytes(&state, batch, token, &[]).await;
    assert_eq!(status, StatusCode::OK);
    let replies = json_body(&bytes);
    assert_eq!(replies.as_array().expect("array").len(), 2);
    assert_eq!(replies[0]["id"], Value::Null);
    assert_eq!(replies[0]["error"]["code"], -32600);
    assert_eq!(replies[1]["id"], 2);
    assert_eq!(replies[1]["result"], json!({}));

    // Array params are not named params: each method refuses them with the id of its request.
    for (id, body) in [
        (
            5,
            r#"{"jsonrpc":"2.0","id":5,"method":"initialize","params":["2025-03-26"]}"#,
        ),
        (
            6,
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":["list_connections"]}"#,
        ),
    ] {
        let (status, _, bytes) = rpc(&state, body, Some(token), None, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let reply = json_body(&bytes);
        assert_eq!(reply["error"]["code"], -32602, "{body}");
        assert_eq!(reply["id"], id, "{body}");
    }
}

#[tokio::test]
async fn json_rpc_ids_come_back_as_they_were_sent() {
    let dir = TestDir::new("ids");
    let (state, world) = seed_world(&dir).await;
    let token = world.reader.as_str();

    // Each id is echoed as its own text: a large number, a fraction and a
    // negative zero keep every digit.
    for id in [
        r#""abc""#,
        r#""""#,
        "7",
        "-0",
        "1.50",
        "1e2",
        "123456789012345678901234567890",
        "18446744073709551616",
        "null",
    ] {
        let body = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"ping"}}"#);
        let (status, _, bytes) = rpc(&state, &body, Some(token), None, None).await;
        assert_eq!(status, StatusCode::OK, "{id}");
        let text = String::from_utf8(bytes).expect("utf-8");
        assert_eq!(
            text,
            format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{}}}}"#),
            "{id}"
        );
    }

    // An object, an array or a boolean is not an id: the reply has no id.
    for id in [r#"{"a":1}"#, "[1]", "true"] {
        let body = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"ping"}}"#);
        let (status, _, bytes) = rpc(&state, &body, Some(token), None, None).await;
        assert_eq!(status, StatusCode::OK, "{id}");
        let reply = json_body(&bytes);
        assert_eq!(reply["id"], Value::Null, "{id}");
        assert_eq!(reply["error"]["code"], -32600, "{id}");
    }

    // A message without an id is a notification, and it gets no reply.
    let (status, _, body) = rpc(
        &state,
        r#"{"jsonrpc":"2.0","method":"ping"}"#,
        Some(token),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(body.is_empty());
}
