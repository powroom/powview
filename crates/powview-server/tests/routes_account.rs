//! In-process router tests for the account,: the account, token, connection,
//! activity, audit, health and update routes.
//!
//! The byte fixtures (`CONNECTIONS_LIST_BEFORE`, ...) were produced by calling
//! the reference functions from Bun against a scratch data dir (see the report
//! for the commands); the shapes are compared byte for byte where the data is
//! deterministic. Live PostgreSQL tests run only with
//! `POWVIEW_TEST_DATABASE_URL` and create no database objects.

mod routes_support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::http::{Method, StatusCode, header};
use axum::routing::get;
use routes_support::*;
use serde_json::{Value, json};
use sqlx::Connection;

// ---------------------------------------------------------------------------
// Session and account
// ---------------------------------------------------------------------------

#[tokio::test]
async fn api_tokens_are_not_credentials_on_browser_routes() {
    let _guard = ENV_LOCK.lock().await;
    let env = EnvDir::new("token-not-a-credential");
    let admin = seed_admin(&env.dir).await;
    let state = state(&env.dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;

    // A real token, created through the route like the reference's dialog does.
    let body = json!({
        "name": "Agent",
        "scope": "admin",
        "connections": "all",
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
    let token = json_body(&response)["token"]
        .as_str()
        .expect("token")
        .to_string();
    let bearer = format!("Bearer {token}");

    // The reference's browser gate (`functionMiddleware` in `src/start.ts`)
    // checks the session cookie only: an API token is not a credential here,
    // whatever its scope, even on the token routes themselves. (`/api/session`
    // is the public auth-state route and stays open, like the reference.)
    for path in [
        "/api/tokens",
        "/api/connections",
        "/api/connections/connected",
        "/api/activity?connectionId=c&database=d",
        "/api/database-health?connectionId=c&database=d",
        "/api/audit?limit=1",
        "/api/update-info",
    ] {
        let (status, _, body) = send(
            &state,
            Method::GET,
            path,
            &[("authorization", bearer.as_str())],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        assert_eq!(
            json_body(&body)["error"]["code"],
            "unauthenticated",
            "{path}"
        );
    }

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
    let _guard = ENV_LOCK.lock().await;
    let env = EnvDir::new("setup");
    let state = state(&env.dir).await;

    let (status, headers, body) = send(&state, Method::GET, "/api/session", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text_body(&body), STATE_BEFORE_SETUP);
    assert_eq!(
        header(&headers, header::CONTENT_TYPE).as_deref(),
        Some("application/json;charset=utf-8")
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
    let _guard = ENV_LOCK.lock().await;
    let env = EnvDir::new("login");
    seed_admin(&env.dir).await;
    let state = state(&env.dir).await;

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
    let _guard = ENV_LOCK.lock().await;
    let env = EnvDir::new("rate");
    seed_admin(&env.dir).await;
    let state = state(&env.dir).await;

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
async fn session_guard_order_matches_the_reference() {
    let _guard = ENV_LOCK.lock().await;
    let env = EnvDir::new("guard");
    let state = state(&env.dir).await;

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

    // A known endpoint with the wrong method is a 405 before the origin check.
    let (status, headers, _) = send(
        &state,
        Method::PATCH,
        "/api/session",
        &[("origin", "https://evil.test")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(header(&headers, header::ALLOW).as_deref(), Some("GET"));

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
async fn auth_off_reports_signed_in_and_refuses_sign_in() {
    let _guard = ENV_LOCK.lock().await;
    let env = EnvDir::new("auth-off");
    let state = state_with(&env.dir, |config| config.auth_enabled = false).await;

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
    let _guard = ENV_LOCK.lock().await;
    let env = EnvDir::new("auth-required");
    let state = state(&env.dir).await;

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
                    "message": "Sign in, or send a valid API token or the local key."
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

#[tokio::test]
async fn openapi_lists_every_route_path() {
    let _guard = ENV_LOCK.lock().await;
    let env = EnvDir::new("openapi");
    let state = state(&env.dir).await;
    let (status, _, body) = send(&state, Method::GET, "/api/v1/openapi.json", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    let document = json_body(&body);
    for path in [
        "/api/session",
        "/api/session/login",
        "/api/session/setup",
        "/api/session/logout",
        "/api/session/password",
        "/api/tokens",
        "/api/tokens/{id}",
        "/api/connections",
        "/api/connections/{id}",
        "/api/connections/connected",
        "/api/connections/test",
        "/api/connections/{id}/disconnect",
        "/api/connections/{id}/touch",
        "/api/activity",
        "/api/activity/signal",
        "/api/database-health",
        "/api/audit",
        "/api/update-info",
    ] {
        assert!(document["paths"].get(path).is_some(), "missing path {path}");
    }
}

// ---------------------------------------------------------------------------
// Tokens
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tokens_list_matches_the_reference_bytes() {
    let _guard = ENV_LOCK.lock().await;
    let env = EnvDir::new("tokens-list");
    seed_admin_with_tokens(&env.dir).await;
    let state = state(&env.dir).await;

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
    let _guard = ENV_LOCK.lock().await;
    let env = EnvDir::new("tokens-create");
    write_connections(&env.dir, &connections_fixture());
    seed_admin(&env.dir).await;
    let state = state(&env.dir).await;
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

    let auth_text = std::fs::read_to_string(env.dir.auth_path()).expect("auth file");
    assert!(
        !auth_text.contains(token),
        "the token value must not be stored"
    );
    assert!(auth_text.contains("hash"));

    let id = created["info"]["id"].as_str().expect("id").to_owned();

    // 'all' and an omitted expiry are the reference defaults (90 days).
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
    assert!(
        all_info["expiresAt"]
            .as_str()
            .expect("expiresAt")
            .ends_with('Z')
    );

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
async fn token_validation_and_connection_matching_match_the_reference() {
    let _guard = ENV_LOCK.lock().await;
    let env = EnvDir::new("tokens-errors");
    let mut fixture = connections_fixture();
    // A second connection with the same name makes the name ambiguous.
    let mut duplicate = fixture["connections"][0].clone();
    duplicate["id"] = json!("dup00001");
    fixture["connections"]
        .as_array_mut()
        .expect("array")
        .push(duplicate);
    write_connections(&env.dir, &fixture);
    seed_admin(&env.dir).await;
    let state = state(&env.dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;

    for (body, expected) in [
        (
            json!({ "name": "   " }).to_string(),
            "name: Too small: expected string to have >=1 characters",
        ),
        (
            json!({ "name": "A", "scope": "root" }).to_string(),
            "scope: Invalid option: expected one of \"read\"|\"write\"|\"admin\"",
        ),
        (
            json!({ "name": "A", "connections": [] }).to_string(),
            "connections: Too small: expected array to have >=1 items",
        ),
        (
            json!({ "name": "A", "connections": ["x", 5] }).to_string(),
            "connections: Invalid input",
        ),
        (
            json!({ "name": "A", "expiresInDays": 1.5 }).to_string(),
            "expiresInDays: Invalid input",
        ),
        (
            json!({ "name": "A", "expiresInDays": 4000 }).to_string(),
            "expiresInDays: Too big: expected number to be <=3650",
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

// ---------------------------------------------------------------------------
// Connections
// ---------------------------------------------------------------------------

#[tokio::test]
async fn connections_list_and_get_match_the_reference_bytes() {
    let _guard = ENV_LOCK.lock().await;
    let env = EnvDir::new("connections-list");
    write_connections(&env.dir, &connections_fixture());
    seed_admin(&env.dir).await;
    let state = state(&env.dir).await;

    let (status, _, _) = send(&state, Method::GET, "/api/connections", &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let cookie = login(&state, "admin", PASSWORD).await;
    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/connections",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text_body(&body), CONNECTIONS_LIST_BEFORE);

    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/connections/saved01",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text_body(&body), CONNECTION_SAVED_BEFORE);

    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/connections/missing1",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        json_body(&body),
        json!({
            "error": {
                "code": "not_found",
                "message": "Connection not found. It may have been deleted."
            }
        })
    );
}

#[tokio::test]
async fn connections_create_update_delete_and_validation() {
    let _guard = ENV_LOCK.lock().await;
    let env = EnvDir::new("connections-crud");
    seed_admin(&env.dir).await;
    let state = state(&env.dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;
    let auth = [
        ("cookie", cookie.as_str()),
        ("content-type", "application/json"),
    ];

    let create = json!({
        "name": "  Scratch  ",
        "color": "blue",
        "host": " db.internal ",
        "port": 5432,
        "database": " app ",
        "user": " ann ",
        "password": "hunter2",
        "ssl": "disable",
        "readOnly": false,
        "aiAccess": "write"
    })
    .to_string();
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/connections",
        &auth,
        Some(&create),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&body));
    let created = json_body(&body);
    assert_eq!(created["name"], "Scratch");
    assert_eq!(created["host"], "db.internal");
    assert_eq!(created["database"], "app");
    assert_eq!(created["user"], "ann");
    assert_eq!(created["aiAccess"], "write");
    assert_eq!(created["production"], false);
    assert_eq!(created["managed"], false);
    assert_eq!(created["hasPassword"], true);
    assert!(created.get("password").is_none());
    let id = created["id"].as_str().expect("id").to_owned();
    let path = format!("/api/connections/{id}");

    // A missing update target is a 404; an empty name keeps the stored one.
    let update = json!({
        "name": "",
        "color": "emerald",
        "host": "db2.internal",
        "port": 5433,
        "database": "app2",
        "user": "ann2",
        "clearPassword": true,
        "ssl": "require",
        "readOnly": true
    })
    .to_string();
    let (status, _, body) = send(
        &state,
        Method::PUT,
        "/api/connections/missing1",
        &auth,
        Some(&update),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        json_body(&body)["error"]["message"],
        "Connection not found."
    );

    let (status, _, body) = send(&state, Method::PUT, &path, &auth, Some(&update)).await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&body));
    let updated = json_body(&body);
    assert_eq!(updated["name"], "Scratch");
    assert_eq!(updated["color"], "emerald");
    assert_eq!(updated["host"], "db2.internal");
    assert_eq!(updated["readOnly"], true);
    assert_eq!(updated["hasPassword"], false);
    assert_eq!(updated["aiAccess"], "write");
    assert_eq!(updated["production"], false);

    // Validation messages, first issue first.
    for (body, expected) in [
        (
            json!({ "name": "X" }).to_string(),
            "color: Invalid input: expected string, received undefined",
        ),
        (
            json!({ "name": "X", "color": "blue", "host": "  ", "port": 1, "database": "d", "user": "u", "ssl": "disable", "readOnly": false }).to_string(),
            "host: Host is required",
        ),
        (
            json!({ "name": "X", "color": "blue", "host": "h", "port": 0, "database": "d", "user": "u", "ssl": "disable", "readOnly": false }).to_string(),
            "port: Too small: expected number to be >=1",
        ),
        (
            json!({ "name": "X", "color": "blue", "host": "h", "port": 1, "database": "d", "user": "u", "ssl": "disable", "readOnly": false, "ssh": { "host": "b", "user": "u", "auth": "key", "privateKey": "nope" } }).to_string(),
            "ssh.privateKey: That does not look like a private key. Paste the whole key, including the BEGIN and END lines.",
        ),
    ] {
        let (status, _, response) = send(
            &state,
            Method::POST,
            "/api/connections",
            &auth,
            Some(&body),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(json_body(&response)["error"]["message"], expected);
    }

    let (status, _, body) = send(&state, Method::DELETE, &path, &auth, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text_body(&body), r#"{"ok":true}"#);
    let (status, _, _) = send(&state, Method::GET, &path, &[("cookie", &cookie)], None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Deleting a missing connection succeeds, like the reference.
    let (status, _, _) = send(&state, Method::DELETE, &path, &auth, None).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn connections_merge_ssh_secrets_like_the_reference() {
    let _guard = ENV_LOCK.lock().await;
    let env = EnvDir::new("ssh");
    seed_admin(&env.dir).await;
    let state = state(&env.dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;
    let auth = [
        ("cookie", cookie.as_str()),
        ("content-type", "application/json"),
    ];

    let mut body = json!({
        "name": "Behind bastion",
        "color": "blue",
        "host": "db.internal",
        "port": 5432,
        "database": "app",
        "user": "app",
        "ssl": "disable",
        "readOnly": false,
        "ssh": {
            "host": " bastion.example.com ",
            "port": 2222,
            "user": " deploy ",
            "auth": "password",
            "password": "ssh-pw-123456"
        }
    });
    let (status, _, response) = send(
        &state,
        Method::POST,
        "/api/connections",
        &auth,
        Some(&body.to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&response));
    let created = json_body(&response);
    let id = created["id"].as_str().expect("id").to_owned();
    assert_eq!(created["ssh"]["host"], "bastion.example.com");
    assert_eq!(created["ssh"]["auth"], "password");
    assert_eq!(created["ssh"]["hasPassword"], true);
    assert_eq!(created["ssh"]["hasKey"], false);
    let path = format!("/api/connections/{id}");

    // An empty password keeps the stored secret.
    body["ssh"]["password"] = json!("");
    let (status, _, response) =
        send(&state, Method::PUT, &path, &auth, Some(&body.to_string())).await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&response));
    assert_eq!(json_body(&response)["ssh"]["hasPassword"], true);

    // Omitting ssh keeps the tunnel; null removes it.
    body.as_object_mut().expect("object").remove("ssh");
    let (status, _, response) =
        send(&state, Method::PUT, &path, &auth, Some(&body.to_string())).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&response)["ssh"]["host"], "bastion.example.com");
    body["ssh"] = Value::Null;
    let (status, _, response) =
        send(&state, Method::PUT, &path, &auth, Some(&body.to_string())).await;
    assert_eq!(status, StatusCode::OK);
    assert!(json_body(&response).get("ssh").is_none());

    // Leaving the SSH password empty on a new connection is the reference's
    // merge error, returned as a value and shown to the user.
    let mut invalid = body.clone();
    invalid["name"] = json!("Missing secret");
    invalid["ssh"] = json!({
        "host": "bastion.example.com", "port": 22, "user": "deploy", "auth": "password"
    });
    let (status, _, response) = send(
        &state,
        Method::POST,
        "/api/connections",
        &auth,
        Some(&invalid.to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        json_body(&response)["error"]["message"],
        "Enter the SSH password."
    );
    let (_, _, list) = send(
        &state,
        Method::GET,
        "/api/connections",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert!(
        json_body(&list)
            .as_array()
            .expect("list")
            .iter()
            .all(|connection| connection["name"] != "Missing secret")
    );

    // The same merge error while testing is a request failure, not an
    // `{ ok: false }` answer: draftFor is outside the reference's try block.
    let mut tested = body.clone();
    tested.as_object_mut().expect("object").remove("ssh");
    let input = json!({
        "name": "Draft", "color": "blue", "host": "db.internal", "port": 5432,
        "database": "app", "user": "app", "ssl": "disable", "readOnly": false,
        "ssh": { "host": "bastion.example.com", "port": 22, "user": "deploy", "auth": "password" }
    });
    let body = json!({ "input": input }).to_string();
    let (status, _, response) = send(
        &state,
        Method::POST,
        "/api/connections/test",
        &auth,
        Some(&body),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        json_body(&response)["error"]["message"],
        "Enter the SSH password."
    );
}

#[tokio::test]
async fn managed_connections_are_read_only() {
    let _guard = ENV_LOCK.lock().await;
    let env = EnvDir::new("managed");
    std::fs::write(
        env.dir.path().join("powview.yaml"),
        "connections:\n  - id: prod\n    url: postgres://app@db.invalid/app\n    read_only: true\n",
    )
    .expect("yaml writes");
    seed_admin(&env.dir).await;
    let state = state(&env.dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;
    let auth = [
        ("cookie", cookie.as_str()),
        ("content-type", "application/json"),
    ];

    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/connections/prod",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["managed"], true);

    let update = json!({
        "name": "Prod",
        "color": "blue",
        "host": "db.invalid",
        "port": 5432,
        "database": "app",
        "user": "app",
        "ssl": "disable",
        "readOnly": true
    })
    .to_string();
    let (status, _, body) = send(
        &state,
        Method::PUT,
        "/api/connections/prod",
        &auth,
        Some(&update),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(json_body(&body)["error"]["code"], "managed");
    assert_eq!(
        json_body(&body)["error"]["message"],
        "Managed by powview.yaml. Change the file and restart pow/view."
    );

    let (status, _, body) =
        send(&state, Method::DELETE, "/api/connections/prod", &auth, None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(json_body(&body)["error"]["code"], "managed");
}

#[tokio::test]
async fn connected_disconnect_and_touch_follow_the_reference() {
    let _guard = ENV_LOCK.lock().await;
    let env = EnvDir::new("connected");
    write_connections(&env.dir, &connections_fixture());
    seed_admin(&env.dir).await;
    let state = state(&env.dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;
    let auth = [
        ("cookie", cookie.as_str()),
        ("content-type", "application/json"),
    ];

    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/connections/connected",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text_body(&body), "[]");

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/connections/saved01/touch",
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text_body(&body), r#"{"ok":true}"#);
    // Touching a missing connection is still ok, like the reference.
    let (status, _, _) = send(
        &state,
        Method::POST,
        "/api/connections/missing1/touch",
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/connections/missing1/disconnect",
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        json_body(&body)["error"]["message"],
        "Connection not found. It may have been deleted."
    );
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/connections/saved01/disconnect",
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&body));
    assert_eq!(text_body(&body), r#"{"ok":true}"#);
}

#[tokio::test]
async fn connection_routes_check_the_method_before_the_origin() {
    let _guard = ENV_LOCK.lock().await;
    let env = EnvDir::new("connections-guard");
    seed_admin(&env.dir).await;
    let state = state(&env.dir).await;

    let (status, headers, _) = send(
        &state,
        Method::PATCH,
        "/api/connections",
        &[("origin", "https://evil.test")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        header(&headers, header::ALLOW).as_deref(),
        Some("GET, POST")
    );

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/connections",
        &[
            ("origin", "https://evil.test"),
            ("content-type", "application/json"),
        ],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json_body(&body)["error"]["code"], "cross_origin");

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/connections/test",
        &[("content-type", "application/json")],
        Some("{}"),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(json_body(&body)["error"]["code"], "unauthenticated");

    // Unknown endpoints are a JSON 404 from the shared fallback, before the
    // origin check, exactly like the reference's unknown server function.
    for path in ["/api/connections/a/b/c", "/api/tokens/a/b"] {
        let (status, _, body) = send(
            &state,
            Method::POST,
            path,
            &[
                ("origin", "https://evil.test"),
                ("content-type", "application/json"),
            ],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(json_body(&body)["error"]["code"], "not_found");
    }
}

// ---------------------------------------------------------------------------
// Audit
// ---------------------------------------------------------------------------

#[tokio::test]
async fn audit_list_matches_the_reference_bytes() {
    let _guard = ENV_LOCK.lock().await;
    let env = EnvDir::new("audit");
    seed_admin(&env.dir).await;
    let entries = [
        json!({
            "at": "2024-01-01T00:00:00.000Z", "source": "api", "actor": "admin",
            "connectionId": "saved01", "connectionName": "Saved", "database": "shop",
            "access": "read", "sql": "select 1", "ok": true, "rowCount": 1, "durationMs": 2
        }),
        json!({
            "at": "2024-01-02T00:00:00.000Z", "source": "mcp", "actor": "agent",
            "tokenId": "tok00001", "connectionId": "saved01", "connectionName": "Saved",
            "database": "shop", "access": "write", "sql": "update x set y=1", "ok": false,
            "error": "boom", "rowCount": null, "durationMs": 3
        }),
    ];
    let text: String = entries
        .iter()
        .map(|entry| serde_json::to_string(entry).expect("json"))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(env.dir.path().join("audit.jsonl"), text).expect("audit writes");
    let state = state(&env.dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;

    let (status, _, _) = send(&state, Method::GET, "/api/audit?limit=10", &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/audit?limit=10",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text_body(&body), AUDIT_BEFORE);

    for (query, expected) in [
        ("limit=0", "limit: Too small: expected number to be >=1"),
        ("limit=1001", "limit: Too big: expected number to be <=1000"),
        (
            "limit=1.5",
            "limit: Invalid input: expected int, received number",
        ),
        (
            "",
            "limit: Invalid input: expected number, received undefined",
        ),
    ] {
        let (status, _, body) = send(
            &state,
            Method::GET,
            &format!("/api/audit?{query}"),
            &[("cookie", &cookie)],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
        assert_eq!(json_body(&body)["error"]["message"], expected);
    }
}

// ---------------------------------------------------------------------------
// Update
// ---------------------------------------------------------------------------

#[tokio::test]
async fn update_info_reports_a_newer_release_and_caches_it() {
    let _guard = ENV_LOCK.lock().await;
    let env = EnvDir::new("update");
    seed_admin(&env.dir).await;
    let state = state(&env.dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;

    let calls = std::sync::Arc::new(AtomicUsize::new(0));
    let release = json!({
        "tag_name": "v99.0.0",
        "html_url": "https://github.com/powroom/powview/releases/tag/v99.0.0",
        "published_at": "2026-11-20T10:00:00Z",
        "body": "A newer release.",
        "draft": false,
        "prerelease": false
    });
    let counter = std::sync::Arc::clone(&calls);
    let app = axum::Router::new().route(
        "/release",
        get(move || {
            let release = release.clone();
            let counter = std::sync::Arc::clone(&counter);
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                axum::Json(release)
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // Disabled: no request at all.
    // SAFETY: ENV_LOCK is held for the whole test.
    unsafe {
        std::env::set_var("POWVIEW_UPDATE_CHECK", "off");
        std::env::set_var("POWVIEW_UPDATE_URL", format!("http://{address}/release"));
    }
    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/update-info",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["latest"], Value::Null);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Enabled: one request, then the cache.
    // SAFETY: ENV_LOCK is held for the whole test.
    unsafe {
        std::env::remove_var("POWVIEW_UPDATE_CHECK");
    }
    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/update-info",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let info = json_body(&body);
    assert_eq!(info["current"], powview_core::VERSION);
    assert_eq!(info["install"], "source");
    assert_eq!(info["latest"]["version"], "99.0.0");
    assert_eq!(info["latest"]["notes"], "A newer release.");
    let (_, _, again) = send(
        &state,
        Method::GET,
        "/api/update-info",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(text_body(&again), text_body(&body));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    server.abort();
}

// ---------------------------------------------------------------------------
// Live PostgreSQL: connections/test, activity, signal, database health
// ---------------------------------------------------------------------------

#[tokio::test]
async fn live_connection_test_activity_and_health() {
    let _guard = ENV_LOCK.lock().await;
    let Some(database_url) = test_database_url() else {
        return;
    };
    let target = pg_target(&database_url);
    let env = EnvDir::new("live");
    seed_admin(&env.dir).await;
    let state = state(&env.dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;
    let auth = [
        ("cookie", cookie.as_str()),
        ("content-type", "application/json"),
    ];

    // The connection dialog's test: fresh input, no saved id.
    let body = json!({ "input": live_connection_body(&target, "Live") }).to_string();
    let (status, _, response) = send(
        &state,
        Method::POST,
        "/api/connections/test",
        &auth,
        Some(&body),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&response));
    let result = json_body(&response);
    assert_eq!(result["ok"], true, "{result}");
    assert!(result["latencyMs"].is_number());
    assert!(result["serverVersion"].is_string());
    assert!(result.get("hostKey").is_none());
    assert!(result.get("error").is_none());

    // A saved connection for the pool-based routes.
    let (status, _, response) = send(
        &state,
        Method::POST,
        "/api/connections",
        &auth,
        Some(&live_connection_body(&target, "Live saved").to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&response));
    let id = json_body(&response)["id"].as_str().expect("id").to_owned();

    // A backend that sleeps on the same database shows in the listing and can
    // be cancelled through the route.
    let mut connection = sqlx::PgConnection::connect(&database_url)
        .await
        .expect("connection");
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut connection)
        .await
        .expect("pid");
    let sleeping = tokio::spawn(async move {
        let result = sqlx::query("SELECT pg_sleep(60)")
            .execute(&mut connection)
            .await;
        drop(connection);
        result
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    let path = format!(
        "/api/activity?connectionId={id}&database={}&allDatabases=false",
        target.database
    );
    let (status, _, response) =
        send(&state, Method::GET, &path, &[("cookie", &cookie)], None).await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&response));
    let rows = json_body(&response);
    let row = rows
        .as_array()
        .expect("rows")
        .iter()
        .find(|row| row["pid"] == json!(pid))
        .cloned()
        .expect("the sleeping backend is listed");
    let (status, _, connected) = send(
        &state,
        Method::GET,
        "/api/connections/connected",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        json_body(&connected)
            .as_array()
            .expect("ids")
            .iter()
            .any(|value| value == id.as_str())
    );
    assert_eq!(row["datname"], json!(target.database));
    assert!(row["query"].as_str().expect("query").contains("pg_sleep"));
    assert!(row["durationMs"].is_number());

    let signal = json!({
        "connectionId": id,
        "database": target.database,
        "pid": pid,
        "action": "cancel"
    })
    .to_string();
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/activity/signal",
        &auth,
        Some(&signal),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{}", text_body(&body));
    let result = tokio::time::timeout(Duration::from_secs(10), sleeping)
        .await
        .expect("the query ends")
        .expect("task joins");
    assert!(result.is_err(), "the sleeping query was cancelled");

    // A read-only connection refuses to signal before it reaches PostgreSQL.
    let mut readonly = live_connection_body(&target, "Live read only");
    readonly["readOnly"] = json!(true);
    let (status, _, response) = send(
        &state,
        Method::POST,
        "/api/connections",
        &auth,
        Some(&readonly.to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&response));
    let readonly_id = json_body(&response)["id"].as_str().expect("id").to_owned();
    let signal = json!({
        "connectionId": readonly_id,
        "database": target.database,
        "pid": pid,
        "action": "terminate"
    })
    .to_string();
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/activity/signal",
        &auth,
        Some(&signal),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        json_body(&body)["error"]["message"],
        "This connection is read-only."
    );

    // Database health: the statements extension is not installed in this
    // scratch database, so the status is deterministic.
    let path = format!(
        "/api/database-health?connectionId={id}&database={}",
        target.database
    );
    let (status, _, response) =
        send(&state, Method::GET, &path, &[("cookie", &cookie)], None).await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&response));
    let health = json_body(&response);
    assert!(health["statsSince"].is_string() || health["statsSince"].is_null());
    let statement_status = health["statements"]["status"]
        .as_str()
        .expect("statement status");
    assert!(
        ["ok", "not-installed", "not-loaded", "error"].contains(&statement_status),
        "{statement_status}"
    );
    if statement_status == "not-installed" {
        assert_eq!(health["statements"]["rows"], json!([]));
    } else {
        assert!(health["statements"]["rows"].is_array());
    }
    assert!(health["unusedIndexes"].is_array());
    assert!(health["vacuum"].is_array());
    assert!(health["fullReads"].is_array());

    // Prove no session or object of this test is left behind.
    state.pools().close_pools(&id).await;
    state.pools().close_pools(&readonly_id).await;
    let (status, _, connected) = send(
        &state,
        Method::GET,
        "/api/connections/connected",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(connected, b"[]");
    let audit_pool = sqlx::PgPool::connect(&database_url).await.expect("pool");
    let leftovers: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity WHERE application_name = 'powview' AND datname = $1",
    )
    .bind(&target.database)
    .fetch_one(&audit_pool)
    .await
    .expect("count");
    assert_eq!(leftovers, 0, "no powview sessions left behind");
    let objects: i64 =
        sqlx::query_scalar("SELECT count(*) FROM pg_class WHERE position('p5c1_' in relname) = 1")
            .fetch_one(&audit_pool)
            .await
            .expect("objects");
    assert_eq!(objects, 0, "no p5c1_ objects left behind");
    let databases: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_database WHERE position('p5c1_' in datname) = 1",
    )
    .fetch_one(&audit_pool)
    .await
    .expect("databases");
    assert_eq!(databases, 0, "no p5c1_ databases left behind");
}
