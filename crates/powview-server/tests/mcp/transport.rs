//! The transport of `/mcp`: the credentials, the HTTP method, the bodies that are not JSON-RPC,
//! batches and the protocol version header.

use super::*;

#[tokio::test]
async fn transport_and_auth() {
    let dir = TestDir::new("transport");
    let (reader_state, world) = seed_world(&dir).await;
    let state = &reader_state;

    // GET and DELETE are 405 with an Allow header.
    for method in [Method::GET, Method::DELETE] {
        let (status, headers, _) = send(state, method.clone(), "/mcp", &[], None).await;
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

    // A browser session of a signed-in user does not authenticate MCP.
    let cookie = login(state, "admin", PASSWORD).await;
    let (status, _, body) = post(
        state,
        r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
        &[("cookie", &cookie)],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{}", text_body(&body));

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
async fn bodies_that_are_not_utf8_json_or_start_with_a_byte_order_mark_are_parse_errors() {
    let dir = TestDir::new("bytes");
    let (state, world) = seed_world(&dir).await;
    let token = world.reader.as_str();
    let valid = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;

    let mut not_utf8_in_string =
        br#"{"jsonrpc":"2.0","id":1,"method":"ping","params":{"x":""#.to_vec();
    not_utf8_in_string.extend_from_slice(b"\xff\xfe");
    not_utf8_in_string.extend_from_slice(br#""}}"#);
    let mut not_utf8_outside = valid.as_bytes().to_vec();
    not_utf8_outside.push(0xff);
    let bom_then_object = format!("\u{feff}{valid}");
    let bom_then_batch = format!("\u{feff}[{valid}]");

    for body in [
        not_utf8_in_string,
        not_utf8_outside,
        bom_then_object.into_bytes(),
        bom_then_batch.into_bytes(),
    ] {
        let (status, _, bytes) = post_bytes(&state, &body, token, &[]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        let parsed = json_body(&bytes);
        assert_eq!(parsed["error"]["code"], -32700, "{body:?}");
        assert_eq!(parsed["id"], Value::Null, "{body:?}");
    }

    // Leading JSON white space before the message is fine.
    let (status, _, _) = post_bytes(&state, format!(" \r\n\t{valid}").as_bytes(), token, &[]).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn batches_depend_on_the_protocol_version() {
    let dir = TestDir::new("batches");
    let (state, world) = seed_world(&dir).await;
    let token = world.reader.as_str();
    let batch =
        br#"[{"jsonrpc":"2.0","id":1,"method":"ping"},{"jsonrpc":"2.0","id":2,"method":"ping"}]"#;
    let header = |version: &'static str| [("mcp-protocol-version", version)];

    // Without the header the version is 2025-03-26, which allows batches.
    let (status, _, bytes) = post_bytes(&state, batch, token, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&bytes).as_array().expect("array").len(), 2);

    // 2025-03-26 allows batches; the replies come back in order.
    let (status, _, bytes) = post_bytes(&state, batch, token, &header("2025-03-26")).await;
    assert_eq!(status, StatusCode::OK);
    let replies = json_body(&bytes);
    assert_eq!(replies[0]["id"], 1);
    assert_eq!(replies[1]["id"], 2);

    // 2025-06-18 and 2024-11-05 have no batches: the body must be one message.
    for version in ["2025-06-18", "2024-11-05"] {
        let (status, _, bytes) = post_bytes(&state, batch, token, &header(version)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{version}");
        let refused = json_body(&bytes);
        assert_eq!(refused["error"]["code"], -32600, "{version}");
        assert_eq!(refused["id"], Value::Null, "{version}");
    }

    // An empty batch is an invalid request, and a batch of notifications is 202.
    let (status, _, _) = post_bytes(&state, b"[]", token, &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, body) = post_bytes(
        &state,
        br#"[{"jsonrpc":"2.0","method":"notifications/initialized"}]"#,
        token,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(body.is_empty());

    // One message is accepted in every version.
    for version in ["2024-11-05", "2025-03-26", "2025-06-18"] {
        let (status, _, bytes) = post_bytes(
            &state,
            br#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#,
            token,
            &header(version),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{version}");
        assert_eq!(json_body(&bytes)["id"], 3, "{version}");
    }
}

#[tokio::test]
async fn the_protocol_version_header_must_name_a_supported_version() {
    let dir = TestDir::new("header");
    let (state, world) = seed_world(&dir).await;
    let token = world.reader.as_str();
    let ping = br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;

    for version in ["2024-11-05", "2025-03-26", "2025-06-18"] {
        let (status, _, _) =
            post_bytes(&state, ping, token, &[("mcp-protocol-version", version)]).await;
        assert_eq!(status, StatusCode::OK, "{version}");
    }

    for refused in [
        vec!["1999-01-01"],
        vec![""],
        vec!["2025-06-18", "2025-06-18"],
    ] {
        let headers: Vec<(&str, &str)> = refused
            .iter()
            .map(|version| ("mcp-protocol-version", *version))
            .collect();
        let (status, _, bytes) = post_bytes(&state, ping, token, &headers).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{refused:?}");
        assert_eq!(json_body(&bytes)["error"]["code"], -32600, "{refused:?}");
    }

    // The credentials are checked first.
    let (status, _, _) = post(&state, ping, &[("mcp-protocol-version", "1999-01-01")]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}
