//! API tokens: the list, the create and revoke routes and the checks on their input.

use super::*;

#[tokio::test]
async fn tokens_list_matches_the_known_bytes() {
    let dir = TestDir::new("tokens-list");
    seed_admin_with_tokens(&dir).await;
    let state = state(&dir).await;

    let (status, _, _) = send(&state, Method::GET, "/api/tokens", &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let cookie = login(&state, "admin", PASSWORD).await;
    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/tokens",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text_body(&body), TOKENS_BEFORE);
    assert!(!text_body(&body).contains("hash"));
}

#[tokio::test]
async fn tokens_create_reveals_once_and_revoke_removes() {
    let dir = TestDir::new("tokens-create");
    write_connections(&dir, &connections_fixture());
    seed_admin(&dir).await;
    let state = state(&dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;

    let body = json!({
        "name": "  Agent  ",
        "scope": "admin",
        "connections": ["Saved"],
        "expiresInDays": 30
    })
    .to_string();
    let (status, _, response) = send(
        &state,
        Method::POST,
        "/api/tokens",
        &[("cookie", &cookie), ("content-type", "application/json")],
        Some(&body),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&response));
    let created = json_body(&response);
    let token = created["token"].as_str().expect("token");
    assert!(token.starts_with("powview_"), "{token}");
    assert_eq!(token.len(), "powview_".len() + 32);
    assert_eq!(created["info"]["name"], "Agent");
    assert_eq!(created["info"]["scope"], "admin");
    assert_eq!(created["info"]["connections"], json!(["saved01"]));
    assert_eq!(created["info"]["prefix"], &token[..12]);
    assert!(created["info"].get("hash").is_none());

    let auth_text = std::fs::read_to_string(dir.auth_path()).expect("auth file");
    assert!(
        !auth_text.contains(token),
        "the token value must not be stored"
    );
    assert!(auth_text.contains("hash"));

    let id = created["info"]["id"].as_str().expect("id").to_owned();

    // 'all' and an omitted expiry are the defaults (90 days).
    let all = json!({ "name": "All", "connections": "all" }).to_string();
    let (status, _, response) = send(
        &state,
        Method::POST,
        "/api/tokens",
        &[("cookie", &cookie), ("content-type", "application/json")],
        Some(&all),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&response));
    let all_info = json_body(&response)["info"].clone();
    assert_eq!(all_info["connections"], "all");
    assert_eq!(all_info["scope"], "read");
    let created_at =
        chrono::DateTime::parse_from_rfc3339(all_info["createdAt"].as_str().expect("createdAt"))
            .expect("createdAt is a time");
    let expires_at =
        chrono::DateTime::parse_from_rfc3339(all_info["expiresAt"].as_str().expect("expiresAt"))
            .expect("expiresAt is a time");
    assert_eq!(expires_at - created_at, chrono::TimeDelta::days(90));

    let (_, _, body) = send(
        &state,
        Method::GET,
        "/api/tokens",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert!(
        json_body(&body)
            .as_array()
            .expect("list")
            .iter()
            .any(|token| token["id"] == id.as_str())
    );

    let (status, _, body) = send(
        &state,
        Method::DELETE,
        &format!("/api/tokens/{id}"),
        &[("cookie", &cookie), ("content-type", "application/json")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text_body(&body), r#"{"ok":true}"#);

    let (status, _, body) = send(
        &state,
        Method::DELETE,
        "/api/tokens/missing1",
        &[("cookie", &cookie), ("content-type", "application/json")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json_body(&body)["error"]["message"], "Token not found.");
}

#[tokio::test]
async fn token_validation_and_connection_matching() {
    let dir = TestDir::new("tokens-errors");
    let mut fixture = connections_fixture();
    // A second connection with the same name makes the name ambiguous.
    let mut duplicate = fixture["connections"][0].clone();
    duplicate["id"] = json!("dup00001");
    fixture["connections"]
        .as_array_mut()
        .expect("array")
        .push(duplicate);
    write_connections(&dir, &fixture);
    seed_admin(&dir).await;
    let state = state(&dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;

    for (body, expected) in [
        (json!({ "name": "   " }).to_string(), "`name` is required."),
        (
            json!({ "name": "A", "connections": [] }).to_string(),
            "`connections` must be \"all\" or a list with at least one connection.",
        ),
        (
            json!({ "name": "A", "connections": ["x", ""] }).to_string(),
            "Failed to deserialize the JSON body into the target type: connections[1]: a reference must not be empty. at line 1 column 34",
        ),
        (
            json!({ "name": "A", "expiresInDays": 4000 }).to_string(),
            "`expiresInDays` must be from 1 to 3650.",
        ),
    ] {
        let (status, _, response) = send(
            &state,
            Method::POST,
            "/api/tokens",
            &[("cookie", &cookie), ("content-type", "application/json")],
            Some(&body),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(json_body(&response)["error"]["message"], expected);
    }

    let ambiguous = json!({ "name": "A", "connections": ["Saved"] }).to_string();
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/tokens",
        &[("cookie", &cookie), ("content-type", "application/json")],
        Some(&ambiguous),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(json_body(&body)["error"]["code"], "ambiguous_connection");

    let unknown = json!({ "name": "A", "connections": ["nope"] }).to_string();
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/tokens",
        &[("cookie", &cookie), ("content-type", "application/json")],
        Some(&unknown),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        json_body(&body)["error"]["message"],
        "No connection matches \"nope\"."
    );
}

#[tokio::test]
async fn token_routes_match_only_their_paths_and_methods() {
    let dir = TestDir::new("tokens-methods");
    seed_admin(&dir).await;
    let state = state(&dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;

    // A wrong method is a 405 with the JSON error body and the Allow header axum
    // sets from the method router (GET also lists HEAD); the session cookie does
    // not change that.
    for (method, path, allow) in [
        (Method::PUT, "/api/tokens", "GET,HEAD,POST"),
        (Method::DELETE, "/api/tokens", "GET,HEAD,POST"),
        (Method::GET, "/api/tokens/x1", "DELETE"),
        (Method::POST, "/api/tokens/x1", "DELETE"),
    ] {
        let (status, headers, body) =
            send(&state, method.clone(), path, &[("cookie", &cookie)], None).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{method} {path}");
        assert_eq!(
            header(&headers, header::ALLOW).as_deref(),
            Some(allow),
            "{method} {path}"
        );
        assert_eq!(
            header(&headers, header::CONTENT_TYPE).as_deref(),
            Some("application/json"),
            "{method} {path}"
        );
        assert_eq!(
            json_body(&body),
            json!({
                "error": {
                    "code": "method_not_allowed",
                    "message": "Use one of the methods listed in Allow for this endpoint."
                }
            }),
            "{method} {path}"
        );
    }

    // The trailing-slash duplicate and extra segments are not routes: the shared
    // JSON 404.
    for path in ["/api/tokens/", "/api/tokens/x1/extra"] {
        let (status, _, body) = send(&state, Method::GET, path, &[("cookie", &cookie)], None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(json_body(&body)["error"]["code"], "not_found", "{path}");
    }
}

#[tokio::test]
async fn token_create_refuses_malformed_and_incomplete_json() {
    let dir = TestDir::new("tokens-json");
    seed_admin(&dir).await;
    let state = state(&dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;
    let json_type = ("content-type", "application/json");

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/tokens",
        &[("cookie", &cookie), json_type],
        Some(r#"{"name":"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&body)["error"]["code"], "invalid_json");
    assert!(
        json_body(&body)["error"]["message"]
            .as_str()
            .expect("message")
            .starts_with("Failed to parse the request body as JSON"),
        "{}",
        text_body(&body)
    );

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/tokens",
        &[("cookie", &cookie), json_type],
        Some(""),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(&body)["error"]["code"],
        "invalid_request",
        "{}",
        text_body(&body)
    );

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/tokens",
        &[("cookie", &cookie), json_type],
        Some("{}"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&body)["error"]["code"], "invalid_request");
    assert!(
        json_body(&body)["error"]["message"]
            .as_str()
            .expect("message")
            .contains("missing field `name`"),
        "{}",
        text_body(&body)
    );

    // Bodies over the 1 MB JSON cap are refused, although the router's global
    // limit is larger for the import and restore routes.
    let oversized = json!({ "name": "a".repeat(1024 * 1024) }).to_string();
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/tokens",
        &[("cookie", &cookie), json_type],
        Some(&oversized),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(&body),
        json!({
            "error": {
                "code": "body_too_large",
                "message": "The request body is larger than 1 MB."
            }
        })
    );
}

#[tokio::test]
async fn token_create_reports_serde_messages_for_wrong_types() {
    let dir = TestDir::new("tokens-types");
    seed_admin(&dir).await;
    let state = state(&dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;

    for (body, expected) in [
        (
            r#"{"name":5}"#,
            "invalid type: integer `5`, expected a string",
        ),
        (r#"{"name":"A","scope":"root"}"#, "unknown variant `root`"),
        (
            r#"{"name":"A","connections":5}"#,
            "\"all\" or a list of connection ids or names",
        ),
        (
            r#"{"name":"A","connections":["x",5]}"#,
            "invalid type: integer `5`",
        ),
        (r#"{"name":"A","expiresInDays":1.5}"#, "expected u32"),
    ] {
        let (status, _, response) = send(
            &state,
            Method::POST,
            "/api/tokens",
            &[("cookie", &cookie), ("content-type", "application/json")],
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            json_body(&response)["error"]["code"],
            "invalid_request",
            "{body}"
        );
        let message = json_body(&response)["error"]["message"]
            .as_str()
            .expect("message")
            .to_owned();
        assert!(message.contains(expected), "{body}: {message}");
    }
}

#[tokio::test]
async fn token_create_limits_the_name_to_80_characters() {
    let dir = TestDir::new("tokens-name");
    seed_admin(&dir).await;
    let state = state(&dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;

    let create = |name: String| json!({ "name": name, "connections": "all" }).to_string();
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/tokens",
        &[("cookie", &cookie), ("content-type", "application/json")],
        Some(&create("A".repeat(80))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&body));

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/tokens",
        &[("cookie", &cookie), ("content-type", "application/json")],
        Some(&create("A".repeat(81))),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(&body)["error"]["message"],
        "`name` must be at most 80 characters."
    );

    // 81 emoji are 81 characters, one more than the limit: the service refuses
    // them with a 400 and its own message, not a 500.
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/tokens",
        &[("cookie", &cookie), ("content-type", "application/json")],
        Some(&create("😀".repeat(81))),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{}", text_body(&body));
    assert_eq!(json_body(&body)["error"]["code"], "invalid_request");
    assert_eq!(
        json_body(&body)["error"]["message"],
        "`name` must be at most 80 characters."
    );
}

/// The number of tokens `GET /api/tokens` lists for a signed-in browser.
async fn token_count(state: &ApiState, cookie: &str) -> usize {
    let (status, _, body) = send(
        state,
        Method::GET,
        "/api/tokens",
        &[("cookie", cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    json_body(&body).as_array().expect("list").len()
}

#[tokio::test]
async fn token_post_keeps_the_cross_site_and_content_type_checks() {
    let dir = TestDir::new("tokens-guard");
    seed_admin(&dir).await;
    let state = state(&dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;
    let body = json!({ "name": "Guarded", "connections": "all" }).to_string();

    let before = token_count(&state, &cookie).await;

    // A foreign Origin is refused before the body is read, and nothing is created.
    let (status, _, response) = send(
        &state,
        Method::POST,
        "/api/tokens",
        &[
            ("cookie", &cookie),
            ("content-type", "application/json"),
            ("origin", "https://evil.test"),
        ],
        Some(&body),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{}", text_body(&response));
    assert_eq!(json_body(&response)["error"]["code"], "cross_origin");
    assert_eq!(token_count(&state, &cookie).await, before);

    // The same-origin Origin (the Host the tests send) is allowed.
    let (status, _, response) = send(
        &state,
        Method::POST,
        "/api/tokens",
        &[
            ("cookie", &cookie),
            ("content-type", "application/json"),
            ("origin", "http://127.0.0.1:3333"),
        ],
        Some(&body),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&response));
    assert_eq!(token_count(&state, &cookie).await, before + 1);

    // A cookie-bearing mutation must be JSON, which a cross-site form cannot send.
    let (status, _, response) = send(
        &state,
        Method::POST,
        "/api/tokens",
        &[("cookie", &cookie), ("content-type", "text/plain")],
        Some(&body),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&response)["error"]["code"], "content_type");
    assert_eq!(token_count(&state, &cookie).await, before + 1);

    // The cross-site check comes before the method check.
    let (status, _, response) = send(
        &state,
        Method::PUT,
        "/api/tokens",
        &[("cookie", &cookie), ("origin", "https://evil.test")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json_body(&response)["error"]["code"], "cross_origin");

    // Without a foreign origin the wrong method is a 405.
    let (status, _, _) = send(
        &state,
        Method::PUT,
        "/api/tokens",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
}
