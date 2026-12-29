//! What each token may see and do with the tools.

use super::*;

#[tokio::test]
async fn each_token_sees_and_does_only_what_it_may() {
    let dir = TestDir::new("access");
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
    // The newest comes first, but both can be created in the same millisecond.
    let mut lines: Vec<&str> = text.lines().collect();
    lines[1..].sort_unstable();
    assert_eq!(
        lines,
        [
            "2 connections",
            "Read only: read, database shop on 127.0.0.1:1 as demo",
            "Writable: read, database shop on 127.0.0.1:1 as demo",
        ]
    );

    // A token with no access sees an empty list.
    let (_, body) = call(
        &state,
        "list_connections",
        &serde_json::json!({}),
        &world.off_only,
    )
    .await;
    assert_eq!(text_of(ok_result(&body)), "0 connections");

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
        "describe_object",
        &serde_json::json!({ "connection": rw_id, "name": "customers" }),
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

    // The local key acts as a read-scope agent unless the scope header says write.
    let listing = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": "list_connections", "arguments": {} },
    })
    .to_string();
    let (status, _, body) = rpc(&state, &listing, None, Some("read"), Some(&world.key)).await;
    assert_eq!(status, StatusCode::OK);
    let listed = json_body(&body);
    assert!(text_of(ok_result(&listed)).contains("Read only: read, "));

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
