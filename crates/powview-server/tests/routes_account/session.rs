//! The session, the account and its sign-in rules, and the OpenAPI document's paths.

use super::*;

#[tokio::test]
async fn the_local_key_is_a_credential_on_browser_routes() {
    let dir = TestDir::new("local-key");
    let admin = seed_admin(&dir).await;
    let state = state(&dir).await;

    // The local key stays a user credential on every browser route (the CLI's
    // rule, `Principal::User` for a non-MCP request).
    for path in ["/api/tokens", "/api/connections", "/api/audit?limit=1"] {
        let (status, _, body) = send(
            &state,
            Method::GET,
            path,
            &[("x-powview-local-key", admin.local_key.as_str())],
            None,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{path}: {status} {}",
            text_body(&body)
        );
    }
}

#[tokio::test]
async fn session_state_and_first_admin_setup() {
    let dir = TestDir::new("setup");
    let state = state(&dir).await;

    let (status, headers, body) = send(&state, Method::GET, "/api/session", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text_body(&body), STATE_BEFORE_SETUP);
    assert_eq!(
        header(&headers, header::CONTENT_TYPE).as_deref(),
        Some("application/json")
    );

    // A short password is refused by the service, not the schema.
    let short = json!({ "username": "admin", "password": "short" }).to_string();
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/session/setup",
        &[("content-type", "application/json")],
        Some(&short),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(&body),
        json!({
            "error": {
                "code": "invalid_input",
                "message": "Password must be at least 8 characters."
            }
        })
    );

    let valid = json!({ "username": "  admin  ", "password": PASSWORD }).to_string();
    let (status, headers, body) = send(
        &state,
        Method::POST,
        "/api/session/setup",
        &[("content-type", "application/json")],
        Some(&valid),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&body));
    assert_eq!(text_body(&body), r#"{"ok":true}"#);
    let cookie = session_cookie(&headers);
    let set_cookie = header(&headers, header::SET_COOKIE).expect("cookie");
    assert!(
        set_cookie.ends_with("; HttpOnly; SameSite=Lax; Path=/; Max-Age=2592000"),
        "{set_cookie}"
    );
    assert!(cookie.starts_with("powview_session="));
    assert_eq!(cookie.matches('.').count(), 3, "{cookie}");

    let (_, _, body) = send(
        &state,
        Method::GET,
        "/api/session",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(
        text_body(&body),
        r#"{"authEnabled":true,"setupRequired":false,"authenticated":true,"username":"admin"}"#
    );

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/session/setup",
        &[("content-type", "application/json")],
        Some(&valid),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(&body)["error"]["message"],
        "An admin account already exists. Sign in instead."
    );
}

#[tokio::test]
async fn session_login_logout_and_password_change() {
    let dir = TestDir::new("login");
    seed_admin(&dir).await;
    let state = state(&dir).await;

    let wrong = json!({ "username": "admin", "password": "wrong password" }).to_string();
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/session/login",
        &[("content-type", "application/json")],
        Some(&wrong),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        json_body(&body)["error"]["message"],
        "Wrong username or password."
    );

    let cookie = login(&state, "  admin  ", PASSWORD).await;
    let (_, _, body) = send(
        &state,
        Method::GET,
        "/api/session",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(
        text_body(&body),
        r#"{"authEnabled":true,"setupRequired":false,"authenticated":true,"username":"admin"}"#
    );

    // Logout clears the cookie.
    let (status, headers, body) = send(
        &state,
        Method::POST,
        "/api/session/logout",
        &[("cookie", &cookie), ("content-type", "application/json")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text_body(&body), r#"{"ok":true}"#);
    assert!(
        header(&headers, header::SET_COOKIE)
            .expect("cookie")
            .starts_with("powview_session=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0")
    );

    // A wrong current password changes nothing.
    let wrong_current = json!({ "current": "nope", "next": "another long password" }).to_string();
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/session/password",
        &[("cookie", &cookie), ("content-type", "application/json")],
        Some(&wrong_current),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(&body)["error"]["message"],
        "Current password is wrong."
    );
    let (_, _, body) = send(
        &state,
        Method::GET,
        "/api/session",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(json_body(&body)["authenticated"], true);

    let change = json!({ "current": PASSWORD, "next": "another long password" }).to_string();
    let (status, headers, body) = send(
        &state,
        Method::POST,
        "/api/session/password",
        &[("cookie", &cookie), ("content-type", "application/json")],
        Some(&change),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&body));
    let next_cookie = session_cookie(&headers);
    assert_ne!(next_cookie, cookie);
    // The old session version is now invalid; the replacement works.
    let (_, _, body) = send(
        &state,
        Method::GET,
        "/api/session",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(json_body(&body)["authenticated"], false);
    let (_, _, body) = send(
        &state,
        Method::GET,
        "/api/session",
        &[("cookie", &next_cookie)],
        None,
    )
    .await;
    assert_eq!(json_body(&body)["authenticated"], true);

    // The new password is the one that signs in now.
    login(&state, "admin", "another long password").await;
}

#[tokio::test]
async fn session_rate_limit_is_a_429_with_retry_after() {
    let dir = TestDir::new("rate");
    seed_admin(&dir).await;
    let state = state(&dir).await;

    for _ in 0..10 {
        let wrong = json!({ "username": "admin", "password": "wrong password" }).to_string();
        let (status, _, _) = send(
            &state,
            Method::POST,
            "/api/session/login",
            &[("content-type", "application/json")],
            Some(&wrong),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    let right = json!({ "username": "admin", "password": PASSWORD }).to_string();
    let (status, headers, body) = send(
        &state,
        Method::POST,
        "/api/session/login",
        &[("content-type", "application/json")],
        Some(&right),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        json_body(&body)["error"]["message"],
        "Too many failed sign-in attempts. Try again later."
    );
    assert!(header(&headers, header::RETRY_AFTER).is_some());
}

#[tokio::test]
async fn session_guard_order() {
    let dir = TestDir::new("guard");
    let state = state(&dir).await;

    // An unknown endpoint is a 404 before the origin check.
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/session/nope",
        &[
            ("origin", "https://evil.test"),
            ("content-type", "application/json"),
        ],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json_body(&body)["error"]["code"], "not_found");

    // A known endpoint with a foreign origin is refused before the method check.
    let (status, _, body) = send(
        &state,
        Method::PATCH,
        "/api/session",
        &[("origin", "https://evil.test")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json_body(&body)["error"]["code"], "cross_origin");

    // Without a foreign origin the wrong method is a 405.
    let (status, headers, _) = send(&state, Method::PATCH, "/api/session", &[], None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(header(&headers, header::ALLOW).as_deref(), Some("GET,HEAD"));

    // Then the same-origin check, then the session content-type rule.
    let body = json!({ "username": "a", "password": "b" }).to_string();
    let (status, _, _) = send(
        &state,
        Method::POST,
        "/api/session/login",
        &[
            ("origin", "https://evil.test"),
            ("content-type", "application/json"),
        ],
        Some(&body),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/session/login",
        &[
            ("cookie", "powview_session=whatever"),
            ("content-type", "text/plain"),
        ],
        Some(&body),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&body)["error"]["code"], "content_type");
}

#[tokio::test]
async fn session_routes_match_only_their_paths_and_methods() {
    let dir = TestDir::new("session-methods");
    seed_admin(&dir).await;
    let state = state(&dir).await;

    // A wrong method is a 405 with the JSON error body and the Allow header axum
    // sets from the method router (GET also lists HEAD).
    for (method, path, allow) in [
        (Method::PUT, "/api/session", "GET,HEAD"),
        (Method::GET, "/api/session/login", "POST"),
        (Method::GET, "/api/session/setup", "POST"),
        (Method::DELETE, "/api/session/logout", "POST"),
        (Method::GET, "/api/session/password", "POST"),
    ] {
        let (status, headers, body) = send(&state, method.clone(), path, &[], None).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{method} {path}");
        assert_eq!(
            header(&headers, header::ALLOW).as_deref(),
            Some(allow),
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

    // The trailing-slash duplicate, extra segments and unknown names are not
    // routes: the shared JSON 404.
    for path in [
        "/api/session/",
        "/api/session/login/",
        "/api/session/login/extra",
        "/api/session/nope",
    ] {
        let (status, _, body) = send(&state, Method::GET, path, &[], None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(json_body(&body)["error"]["code"], "not_found", "{path}");
    }
}

#[tokio::test]
async fn session_bodies_refuse_malformed_and_incomplete_json() {
    let dir = TestDir::new("session-json");
    seed_admin(&dir).await;
    let state = state(&dir).await;
    let json_type = ("content-type", "application/json");

    for path in ["/api/session/login", "/api/session/setup"] {
        let (status, _, body) = send(
            &state,
            Method::POST,
            path,
            &[json_type],
            Some(r#"{"username":"#),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(json_body(&body)["error"]["code"], "invalid_json", "{path}");
        assert!(
            json_body(&body)["error"]["message"]
                .as_str()
                .expect("message")
                .starts_with("Failed to parse the request body as JSON"),
            "{path}: {}",
            text_body(&body)
        );
    }

    // A missing field and a wrong type are 400 invalid_request with serde's text. An empty body is
    // an empty object, so its first field is missing.
    for (path, body_text, expected) in [
        ("/api/session/setup", "", "missing field `username`"),
        (
            "/api/session/login",
            r#"{"username":"admin"}"#,
            "missing field `password`",
        ),
        (
            "/api/session/setup",
            r#"{"username":5,"password":"x"}"#,
            "invalid type: integer `5`, expected a string",
        ),
    ] {
        let (status, _, body) =
            send(&state, Method::POST, path, &[json_type], Some(body_text)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(
            json_body(&body)["error"]["code"],
            "invalid_request",
            "{path}"
        );
        let message = json_body(&body)["error"]["message"]
            .as_str()
            .expect("message")
            .to_owned();
        assert!(message.contains(expected), "{path}: {message}");
    }

    // The principal check runs before the body: a password change without a
    // session is a 401 even when its body is malformed.
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/session/password",
        &[json_type],
        Some(r#"{"current":"#),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(json_body(&body)["error"]["code"], "unauthenticated");

    let cookie = login(&state, "admin", PASSWORD).await;
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/session/password",
        &[("cookie", &cookie), json_type],
        Some(r#"{"current":"x"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&body)["error"]["code"], "invalid_request");
    assert!(
        json_body(&body)["error"]["message"]
            .as_str()
            .expect("message")
            .contains("missing field `next`"),
        "{}",
        text_body(&body)
    );
}

#[tokio::test]
async fn auth_off_reports_signed_in_and_refuses_sign_in() {
    let dir = TestDir::new("auth-off");
    let state = state_with(&dir, |config| config.auth_enabled = false).await;

    let (status, _, body) = send(&state, Method::GET, "/api/session", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        text_body(&body),
        r#"{"authEnabled":false,"setupRequired":false,"authenticated":true,"username":null}"#
    );

    let body = json!({ "username": "admin", "password": PASSWORD }).to_string();
    let (status, _, response) = send(
        &state,
        Method::POST,
        "/api/session/login",
        &[("content-type", "application/json")],
        Some(&body),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(&response)["error"]["message"],
        "Sign-in is turned off (POWVIEW_AUTH=off)."
    );

    let (status, _, response) = send(
        &state,
        Method::POST,
        "/api/session/setup",
        &[("content-type", "application/json")],
        Some(&body),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(&response)["error"]["message"],
        "Sign-in is turned off (POWVIEW_AUTH=off)."
    );
}

#[tokio::test]
async fn every_private_route_requires_a_principal() {
    let dir = TestDir::new("auth-required");
    let state = state(&dir).await;

    for path in [
        "/api/tokens",
        "/api/connections",
        "/api/connections/connected",
        "/api/connections/saved01",
        "/api/activity?connectionId=c&database=d&allDatabases=false",
        "/api/database-health?connectionId=c&database=d",
        "/api/audit?limit=1",
        "/api/update-info",
    ] {
        let (status, _, body) = send(&state, Method::GET, path, &[], None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        assert_eq!(
            json_body(&body),
            json!({
                "error": {
                    "code": "unauthenticated",
                    "message": "Sign in, or send the local key."
                }
            }),
            "{path}"
        );
    }
    for path in [
        "/api/session/logout",
        "/api/session/password",
        "/api/tokens",
        "/api/connections",
        "/api/connections/test",
        "/api/activity/signal",
    ] {
        let (status, _, _) = send(
            &state,
            Method::POST,
            path,
            &[("content-type", "application/json")],
            Some("{}"),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
    }
}

/// The path templates of the OpenAPI document, exactly. A route added to the document must be
/// added here as well, so the list cannot drift.
const DOCUMENT_PATHS: &[&str] = &[
    "/api/activity",
    "/api/activity/signal",
    "/api/apply",
    "/api/audit",
    "/api/auth/reset-password",
    "/api/auth/state",
    "/api/cancel",
    "/api/connections",
    "/api/connections/connected",
    "/api/connections/test",
    "/api/connections/{id}",
    "/api/connections/{id}/disconnect",
    "/api/connections/{id}/touch",
    "/api/count",
    "/api/database-create-options",
    "/api/database-health",
    "/api/databases",
    "/api/databases/{name}",
    "/api/databases/{name}/overview",
    "/api/explain",
    "/api/explorer/completion-schema",
    "/api/explorer/diagram",
    "/api/explorer/lookup-references",
    "/api/explorer/object-definition",
    "/api/explorer/reference-labels",
    "/api/explorer/relation-ddl",
    "/api/explorer/relation-details",
    "/api/explorer/relations",
    "/api/explorer/schema-objects",
    "/api/explorer/schemas",
    "/api/grid",
    "/api/import/csv",
    "/api/query",
    "/api/role-names",
    "/api/roles",
    "/api/roles/{name}",
    "/api/roles/{name}/privileges",
    "/api/saved/queries",
    "/api/saved/queries/{id}",
    "/api/saved/views",
    "/api/saved/views/for-database",
    "/api/saved/views/{id}",
    "/api/server-info",
    "/api/session",
    "/api/session/login",
    "/api/session/logout",
    "/api/session/password",
    "/api/session/setup",
    "/api/tokens",
    "/api/tokens/{id}",
    "/api/update-info",
    "/api/v1/audit",
    "/api/v1/connections",
    "/api/v1/connections/{id}",
    "/api/v1/connections/{id}/schemas",
    "/api/v1/connections/{id}/tables",
    "/api/v1/connections/{id}/tables/{schema}/{table}",
    "/api/v1/connections/{id}/test",
    "/api/v1/query",
    "/api/v1/tokens",
    "/api/v1/tokens/{id}",
    "/healthz",
];

/// The OpenAPI document lists exactly the path templates of [`DOCUMENT_PATHS`].
#[tokio::test]
async fn openapi_document_lists_exactly_the_known_paths() {
    let dir = TestDir::new("openapi");
    let state = state(&dir).await;
    let (status, _, body) = send(&state, Method::GET, "/api/v1/openapi.json", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    let document = json_body(&body);
    let mut listed: Vec<&str> = document["paths"]
        .as_object()
        .expect("paths is an object")
        .keys()
        .map(String::as_str)
        .collect();
    listed.sort_unstable();
    assert_eq!(listed, DOCUMENT_PATHS);
}
