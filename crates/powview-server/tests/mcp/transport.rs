//! The transport of `/mcp`: the credentials, the HTTP method, the headers and the bodies that are
//! not one JSON-RPC message.

use super::*;

/// A request that every version before 2026-07-28 answers.
const PING: &str = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
/// What a client accepts.
const ACCEPT: (&str, &str) = ("accept", "application/json, text/event-stream");

#[tokio::test]
async fn only_post_with_a_token_or_the_local_key_is_answered() {
    let dir = TestDir::new("transport");
    let (state, world) = seed_world(&dir).await;

    // The server keeps no session, so there is no stream to open and no session to end.
    for method in [Method::GET, Method::DELETE] {
        let (status, headers, _) = send(&state, method.clone(), "/mcp", &[], None).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{method}");
        assert_eq!(
            headers
                .get(header::ALLOW)
                .and_then(|value| value.to_str().ok()),
            Some("POST"),
            "{method}"
        );
    }

    let (status, headers, body) = rpc(&state, PING, None, None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        headers
            .get(header::WWW_AUTHENTICATE)
            .and_then(|value| value.to_str().ok()),
        Some("Bearer")
    );
    assert_eq!(json_body(&body)["error"]["code"], "unauthenticated");
    let (status, _, _) = rpc(&state, PING, Some("powview_nope"), None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // The session of a signed-in user is not a credential here.
    let cookie = login(&state, "admin", PASSWORD).await;
    let (status, _, body) = post(&state, PING, &[ACCEPT, ("cookie", &cookie)]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{}", text_body(&body));

    // The credentials are checked before the message.
    let (status, _, _) = post(&state, "{not json", &[ACCEPT]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    for (token, key) in [
        (Some(world.reader.as_str()), None),
        (None, Some(world.key.as_str())),
    ] {
        let (status, _, _) = rpc(&state, PING, token, None, key).await;
        assert_eq!(status, StatusCode::OK);
    }
}

#[tokio::test]
async fn a_request_from_another_site_is_refused() {
    let dir = TestDir::new("origin");
    let (state, world) = seed_world(&dir).await;
    for origin in ["https://evil.example", "null"] {
        let headers = [ACCEPT, ("origin", origin)];
        let (status, _, bytes) = post_bytes(&state, PING.as_bytes(), &world.reader, &headers).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{origin}");
        assert_eq!(
            json_body(&bytes)["error"]["code"],
            "cross_origin",
            "{origin}"
        );
    }
}

#[tokio::test]
async fn a_body_that_is_not_one_message_is_refused() {
    let dir = TestDir::new("bodies");
    let (state, world) = seed_world(&dir).await;
    let token = world.reader.as_str();

    let mut not_utf8 = PING.as_bytes().to_vec();
    not_utf8.push(0xff);
    let byte_order_mark = format!("\u{feff}{PING}");
    let batch = format!("[{PING}]");
    let array_params =
        r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":["list_connections"]}"#;
    for (body, code, id) in [
        (b"{not json".as_slice(), -32700, None),
        (&not_utf8, -32700, None),
        (byte_order_mark.as_bytes(), -32700, None),
        // Only 2025-03-26 had batches, and the newest versions have none.
        (batch.as_bytes(), -32600, None),
        (b"[]", -32600, None),
        (br#"{"id":7,"method":"ping"}"#, -32600, Some(7)),
        (array_params.as_bytes(), -32600, Some(6)),
        // The server asks the client nothing, so there is no answer to accept.
        (br#"{"jsonrpc":"2.0","id":1,"result":{}}"#, -32600, None),
    ] {
        let (status, _, bytes) = post_bytes(&state, body, token, &[ACCEPT]).await;
        let shown = String::from_utf8_lossy(body);
        assert_eq!(status, StatusCode::BAD_REQUEST, "{shown}");
        let answer = json_body(&bytes);
        assert_eq!(answer["error"]["code"], code, "{shown}: {answer}");
        assert_eq!(answer.get("id").and_then(Value::as_i64), id, "{shown}");
    }

    let spaced = format!(" \r\n\t{PING}");
    let (status, _, _) = post_bytes(&state, spaced.as_bytes(), token, &[ACCEPT]).await;
    assert_eq!(status, StatusCode::OK);

    let large = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping",
        "params": { "text": "x".repeat(1024 * 1024) } });
    let (status, _, _) = post_bytes(&state, large.to_string().as_bytes(), token, &[ACCEPT]).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn the_headers_must_name_json_and_a_known_version() {
    let dir = TestDir::new("headers");
    let (state, world) = seed_world(&dir).await;
    let bearer = format!("Bearer {}", world.reader);
    let authorization = ("authorization", bearer.as_str());
    let json = ("content-type", "application/json");
    let version = |version| ("mcp-protocol-version", version);
    for (headers, expected) in [
        (vec![json, ACCEPT], StatusCode::OK),
        (vec![json, ACCEPT, version("2025-06-18")], StatusCode::OK),
        (
            vec![json, ACCEPT, version("1999-01-01")],
            StatusCode::BAD_REQUEST,
        ),
        (vec![json, ACCEPT, version("")], StatusCode::BAD_REQUEST),
        (vec![json], StatusCode::NOT_ACCEPTABLE),
        (
            vec![json, ("accept", "application/json")],
            StatusCode::NOT_ACCEPTABLE,
        ),
        (
            vec![("content-type", "text/plain"), ACCEPT],
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ),
    ] {
        let mut all = vec![authorization];
        all.extend(&headers);
        let (status, _, bytes) = send(&state, Method::POST, "/mcp", &all, Some(PING)).await;
        assert_eq!(status, expected, "{headers:?}: {}", text_body(&bytes));
    }
}

#[tokio::test]
async fn the_headers_of_a_2026_07_28_request_must_match_its_body() {
    let dir = TestDir::new("standard-headers");
    let (state, world) = seed_world(&dir).await;
    let body = |version: &str| {
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
            "name": "list_connections",
            "arguments": {},
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": version,
                "io.modelcontextprotocol/clientCapabilities": {},
            },
        }})
        .to_string()
    };
    let version = ("mcp-protocol-version", VERSION);
    let method = ("mcp-method", "tools/call");
    let name = ("mcp-name", "list_connections");
    let encoded = ("mcp-name", "=?base64?bGlzdF9jb25uZWN0aW9ucw==?=");
    for headers in [[version, method, name], [version, method, encoded]] {
        let mut all = vec![ACCEPT];
        all.extend(headers);
        let (status, _, bytes) =
            post_bytes(&state, body(VERSION).as_bytes(), &world.reader, &all).await;
        assert_eq!(status, StatusCode::OK, "{headers:?}");
        let answer = json_body(&bytes);
        assert!(text_of(ok_result(&answer)).starts_with("2 connections\n"));
    }
    for headers in [
        vec![version, name],
        vec![version, method],
        vec![version, ("mcp-method", "tools/list"), name],
        vec![version, method, ("mcp-name", "run_query")],
        vec![("mcp-protocol-version", "2025-11-25"), method, name],
    ] {
        let mut all = vec![ACCEPT];
        all.extend(&headers);
        let (status, _, bytes) =
            post_bytes(&state, body(VERSION).as_bytes(), &world.reader, &all).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{headers:?}");
        assert_eq!(json_body(&bytes)["error"]["code"], -32020, "{headers:?}");
    }

    // A version that does not exist yet is refused with the ones that do.
    let all = [ACCEPT, ("mcp-protocol-version", "2027-01-01"), method, name];
    let (status, _, bytes) =
        post_bytes(&state, body("2027-01-01").as_bytes(), &world.reader, &all).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let answer = json_body(&bytes);
    assert_eq!(answer["error"]["code"], -32022, "{answer}");
    assert!(
        answer["error"]["data"]["supported"]
            .as_array()
            .is_some_and(|versions| versions.contains(&json!(VERSION))),
        "{answer}"
    );
}
