//! The JSON-RPC protocol: `server/discover`, `initialize` of the older versions, the lists of tools
//! and prompts, notifications and the ids.

use super::*;

/// The versions of the protocol that start with `initialize`.
const LEGACY: [&str; 4] = ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];

/// The tools, in the order of the list.
const TOOLS: [&str; 19] = [
    "check_data",
    "compare_baseline",
    "compare_data",
    "compare_schemas",
    "database_health",
    "describe_object",
    "explain",
    "list_activity",
    "list_connections",
    "list_databases",
    "list_saved_queries",
    "list_tables",
    "profile_table",
    "run_query",
    "run_saved_checks",
    "schema_relations",
    "search_objects",
    "test_change",
    "top_queries",
];

/// Posts a message of an older version, which has no `_meta` and only the version header.
async fn legacy(state: &ApiState, version: &str, message: &Value, token: &str) -> Reply {
    let headers = [
        ("accept", "application/json, text/event-stream"),
        ("mcp-protocol-version", version),
    ];
    post_bytes(state, message.to_string().as_bytes(), token, &headers).await
}

/// The `result` of a request of [`VERSION`] that must work.
async fn result_of(state: &ApiState, method: &str, params: Value, token: &str) -> Value {
    let (status, _, bytes) = request(state, method, params, token).await;
    let body = json_body(&bytes);
    assert_eq!(status, StatusCode::OK, "{method}: {body}");
    assert_eq!(body["id"], 1, "{method}: {body}");
    assert!(body["result"].is_object(), "{method}: {body}");
    body["result"].clone()
}

#[tokio::test]
async fn discover_names_the_versions_and_what_the_server_offers() {
    let dir = TestDir::new("discover");
    let (state, world) = seed_world(&dir).await;
    let result = result_of(&state, "server/discover", json!({}), &world.reader).await;
    let mut versions = LEGACY.to_vec();
    versions.push(VERSION);
    assert_eq!(result["supportedVersions"], json!(versions));
    assert_eq!(
        result["capabilities"],
        json!({ "prompts": {}, "tools": {} })
    );
    assert!(
        result["instructions"]
            .as_str()
            .is_some_and(|text| text.contains("Call list_connections first")),
        "{result}"
    );
    assert_eq!(result["cacheScope"], "public");
    assert!(result["ttlMs"].is_u64(), "{result}");
}

#[tokio::test]
async fn an_older_client_starts_with_initialize_and_keeps_its_version() {
    let dir = TestDir::new("initialize");
    let (state, world) = seed_world(&dir).await;
    let initialize = |version: &str| {
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": version,
            "capabilities": {},
            "clientInfo": { "name": "test", "version": "1" },
        }})
        .to_string()
    };
    // A client that asks for a version without `initialize`, or for an unknown one, gets the newest
    // one that has it.
    for (asked, agreed) in LEGACY
        .map(|version| (version, version))
        .into_iter()
        .chain([(VERSION, "2025-11-25"), ("1999-01-01", "2025-11-25")])
    {
        let (status, _, bytes) =
            rpc(&state, initialize(asked), Some(&world.reader), None, None).await;
        let body = json_body(&bytes);
        assert_eq!(status, StatusCode::OK, "{asked}: {body}");
        let result = &body["result"];
        assert_eq!(result["protocolVersion"], agreed, "{asked}: {body}");
        assert_eq!(
            result["serverInfo"],
            json!({ "name": "powview", "title": "pow/view", "version": powview_core::VERSION })
        );
        assert_eq!(
            result["capabilities"],
            json!({ "prompts": {}, "tools": {} })
        );
        assert!(result["instructions"].is_string(), "{asked}: {body}");
    }
}

#[tokio::test]
async fn every_version_lists_and_calls_the_same_tools() {
    let dir = TestDir::new("versions");
    let (state, world) = seed_world(&dir).await;
    let token = &world.reader;
    let newest = result_of(&state, "tools/list", json!({}), token).await;
    assert_eq!(newest["cacheScope"], "public");
    assert!(newest["ttlMs"].is_u64(), "{newest}");
    for version in LEGACY {
        let list = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });
        let (status, _, bytes) = legacy(&state, version, &list, token).await;
        assert_eq!(status, StatusCode::OK, "{version}");
        // The fields for caching are new in 2026-07-28.
        assert_eq!(
            json_body(&bytes)["result"],
            json!({ "tools": newest["tools"] }),
            "{version}"
        );

        let call = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": "list_connections", "arguments": {} } });
        let (status, _, bytes) = legacy(&state, version, &call, token).await;
        assert_eq!(status, StatusCode::OK, "{version}");
        let body = json_body(&bytes);
        assert!(
            text_of(ok_result(&body)).starts_with("2 connections\n"),
            "{version}: {body}"
        );

        let ping = json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" });
        let (_, _, bytes) = legacy(&state, version, &ping, token).await;
        assert_eq!(
            json_body(&bytes),
            json!({ "jsonrpc": "2.0", "id": 3, "result": {} }),
            "{version}"
        );
    }
}

#[tokio::test]
async fn each_tool_describes_itself_and_its_arguments() {
    let dir = TestDir::new("tools");
    let (state, world) = seed_world(&dir).await;
    let result = result_of(&state, "tools/list", json!({}), &world.reader).await;
    let tools = result["tools"].as_array().expect("tools");
    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().expect("name"))
        .collect();
    assert_eq!(names, TOOLS);
    for tool in tools {
        let name = tool["name"].as_str().expect("name");
        for text in [&tool["description"], &tool["annotations"]["title"]] {
            assert!(text.as_str().is_some_and(|text| !text.is_empty()), "{tool}");
        }
        // The answer of every tool is text, so none has a schema for it.
        assert!(tool.get("outputSchema").is_none(), "{name}");
        let schema = &tool["inputSchema"];
        assert_eq!(schema["type"], "object", "{name}");
        assert_eq!(schema["additionalProperties"], false, "{name}");
        let arguments = schema["properties"].as_object().expect("properties");
        assert!(arguments.contains_key("max_chars"), "{name}");
        for (argument, schema) in arguments {
            assert!(
                schema["description"].is_string() || schema.get("$ref").is_some(),
                "{name}.{argument}: {schema}"
            );
        }
        // The tools that can change something, which a client may ask the user about.
        let changes = ["compare_baseline", "run_query", "test_change"].contains(&name);
        assert_eq!(tool["annotations"]["readOnlyHint"], !changes, "{name}");
    }
}

#[tokio::test]
async fn the_prompts_fill_in_their_arguments() {
    let dir = TestDir::new("prompts");
    let (state, world) = seed_world(&dir).await;
    let token = &world.reader;
    let result = result_of(&state, "prompts/list", json!({}), token).await;
    let prompts = result["prompts"].as_array().expect("prompts");
    let names: Vec<&str> = prompts
        .iter()
        .map(|prompt| prompt["name"].as_str().expect("name"))
        .collect();
    assert_eq!(
        names,
        ["audit_data", "find_slow_queries", "review_migration"]
    );

    for (name, arguments, parts) in [
        (
            "audit_data",
            json!({ "connection": "Shop", "schema": "sales" }),
            vec!["connection \"Shop\", schema \"sales\"."],
        ),
        (
            "audit_data",
            json!({ "connection": "Shop" }),
            vec!["connection \"Shop\"."],
        ),
        (
            "find_slow_queries",
            json!({ "connection": "Shop" }),
            vec!["connection \"Shop\""],
        ),
        (
            "review_migration",
            json!({ "connection": "Shop", "sql": "DROP TABLE a" }),
            vec!["connection \"Shop\"", "\n\nDROP TABLE a"],
        ),
    ] {
        let params = json!({ "name": name, "arguments": arguments });
        let result = result_of(&state, "prompts/get", params, token).await;
        let messages = result["messages"].as_array().expect("messages");
        assert_eq!(messages.len(), 1, "{result}");
        assert_eq!(messages[0]["role"], "user");
        let text = messages[0]["content"]["text"].as_str().expect("text");
        for part in parts {
            assert!(text.contains(part), "{name}: {text}");
        }
        // A prompt names only tools that exist.
        for word in text.split(|c: char| !(c.is_ascii_lowercase() || c == '_')) {
            if word.contains('_') && word != "query_id" && word != "try_index" {
                assert!(TOOLS.contains(&word), "{name} names {word}");
            }
        }
    }

    for params in [
        json!({ "name": "find_slow_queries", "arguments": {} }),
        json!({ "name": "no_such_prompt", "arguments": {} }),
    ] {
        let (_, _, bytes) = request(&state, "prompts/get", params.clone(), token).await;
        assert_eq!(json_body(&bytes)["error"]["code"], -32602, "{params}");
    }
}

#[tokio::test]
async fn wrong_arguments_are_a_failed_call_and_an_unknown_tool_is_an_error() {
    let dir = TestDir::new("arguments");
    let (state, world) = seed_world(&dir).await;
    let token = &world.reader;
    for (name, arguments, message) in [
        (
            "list_connections",
            json!({ "limit": 1 }),
            "unknown field `limit`",
        ),
        ("list_tables", json!({}), "missing field `connection`"),
        (
            "list_connections",
            json!({ "max_chars": 1 }),
            "`max_chars` must be from 500 to 16000",
        ),
    ] {
        // The agent sees the text of a failed call, so it can correct itself.
        let (status, body) = call(&state, name, &arguments, token).await;
        assert_eq!(status, StatusCode::OK, "{name}");
        assert_eq!(body["result"]["isError"], true, "{name}: {body}");
        let text = text_of(&body["result"]);
        assert!(text.contains(message), "{name}: {text}");
    }
    let (status, body) = call(&state, "no_such_tool", &json!({}), token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["error"]["code"], -32602, "{body}");
}

#[tokio::test]
async fn an_unknown_method_is_a_not_found_since_2026_07_28() {
    let dir = TestDir::new("methods");
    let (state, world) = seed_world(&dir).await;
    // The server has no resources, and `ping` ended with 2025-11-25.
    for method in ["resources/list", "ping"] {
        let (status, _, bytes) = request(&state, method, json!({}), &world.reader).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method}");
        assert_eq!(json_body(&bytes)["error"]["code"], -32601, "{method}");
    }
    let message = json!({ "jsonrpc": "2.0", "id": 5, "method": "resources/list" });
    let (status, _, bytes) = legacy(&state, "2025-11-25", &message, &world.reader).await;
    assert_eq!(status, StatusCode::OK);
    let body = json_body(&bytes);
    assert_eq!(body["id"], 5);
    assert_eq!(body["error"]["code"], -32601);
}

#[tokio::test]
async fn an_id_comes_back_as_it_was_sent_and_a_message_without_one_gets_no_answer() {
    let dir = TestDir::new("ids");
    let (state, world) = seed_world(&dir).await;
    for id in [
        json!("abc"),
        json!(""),
        json!(7),
        json!(0),
        json!(-5),
        json!(i64::MAX),
    ] {
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": "ping" });
        let (status, _, bytes) = legacy(&state, "2025-11-25", &message, &world.reader).await;
        assert_eq!(status, StatusCode::OK, "{id}");
        assert_eq!(
            json_body(&bytes),
            json!({ "jsonrpc": "2.0", "id": id, "result": {} })
        );
    }
    // An id is a string or a whole number.
    for id in [
        json!(null),
        json!(true),
        json!(1.5),
        json!({ "a": 1 }),
        json!([1]),
    ] {
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": "ping" });
        let (status, _, bytes) = legacy(&state, "2025-11-25", &message, &world.reader).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{id}");
        let body = json_body(&bytes);
        assert_eq!(body["error"]["code"], -32600, "{id}");
        assert!(body.get("id").is_none(), "{id}: {body}");
    }
    let message = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
    let (status, _, bytes) = legacy(&state, "2025-11-25", &message, &world.reader).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(bytes.is_empty());
}
