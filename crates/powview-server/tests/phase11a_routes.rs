//! Phase 11A: the shared browser gate and the typed request DTOs.
//!
//! These tests pin the two observable contracts of the refactor: a valid API
//! token is still refused on every browser route group with the reference's 401
//! body, and every converted route still answers an invalid body or query with
//! the exact zod message. They run in process and need no PostgreSQL.

#[path = "phase5c1_common/mod.rs"]
mod common;

use axum::http::{Method, StatusCode};
use serde_json::json;

use common::*;

/// Creates a real admin token, then presents it to every route in the eleven
/// browser groups. `require_browser_user` must refuse all of them with the
/// reference's 401, whatever the endpoint or method.
#[tokio::test]
async fn every_browser_route_rejects_an_api_token() {
    let _guard = ENV_LOCK.lock().await;
    let env = EnvDir::new("phase11a-token-gate");
    let _admin = seed_admin(&env.dir).await;
    let state = state(&env.dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;

    let create = json!({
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
        Some(&create),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&response));
    let token = json_body(&response)["token"]
        .as_str()
        .expect("token")
        .to_owned();
    let bearer = format!("Bearer {token}");

    let routes = [
        // connections
        (Method::GET, "/api/connections"),
        (Method::POST, "/api/connections"),
        (Method::GET, "/api/connections/connected"),
        (Method::POST, "/api/connections/test"),
        (Method::GET, "/api/connections/x"),
        (Method::PUT, "/api/connections/x"),
        (Method::DELETE, "/api/connections/x"),
        (Method::POST, "/api/connections/x/disconnect"),
        (Method::POST, "/api/connections/x/touch"),
        // tokens
        (Method::GET, "/api/tokens"),
        (Method::POST, "/api/tokens"),
        (Method::DELETE, "/api/tokens/x"),
        // session
        (Method::POST, "/api/session/logout"),
        (Method::POST, "/api/session/password"),
        // activity and audit
        (Method::GET, "/api/activity?connectionId=c&database=d"),
        (Method::POST, "/api/activity/signal"),
        (Method::GET, "/api/audit?limit=1"),
        (
            Method::GET,
            "/api/database-health?connectionId=c&database=d",
        ),
        (Method::GET, "/api/update-info"),
        // databases
        (Method::GET, "/api/databases?connectionId=c"),
        (Method::GET, "/api/databases/all?connectionId=c"),
        (Method::GET, "/api/databases/create-options?connectionId=c"),
        (Method::GET, "/api/databases/server-info?connectionId=c"),
        (
            Method::GET,
            "/api/databases/d/overview?connectionId=c&database=d",
        ),
        (Method::POST, "/api/databases"),
        (Method::PUT, "/api/databases/d"),
        (Method::DELETE, "/api/databases/d"),
        // roles
        (Method::GET, "/api/roles?connectionId=c"),
        (Method::GET, "/api/roles/names?connectionId=c"),
        (Method::POST, "/api/roles"),
        (Method::PUT, "/api/roles/r"),
        (Method::DELETE, "/api/roles/r"),
        (
            Method::GET,
            "/api/roles/r/privileges?connectionId=c&database=d",
        ),
        (Method::POST, "/api/roles/r/privileges"),
        // explorer
        (
            Method::GET,
            "/api/explorer/server-info?connectionId=c&database=d",
        ),
        (
            Method::GET,
            "/api/explorer/schemas?connectionId=c&database=d",
        ),
        (
            Method::GET,
            "/api/explorer/schema-objects?connectionId=c&database=d",
        ),
        (
            Method::GET,
            "/api/explorer/relations?connectionId=c&database=d",
        ),
        (
            Method::GET,
            "/api/explorer/relation-details?connectionId=c&database=d",
        ),
        (
            Method::GET,
            "/api/explorer/relation-ddl?connectionId=c&database=d",
        ),
        (
            Method::GET,
            "/api/explorer/object-definition?connectionId=c&database=d",
        ),
        (
            Method::GET,
            "/api/explorer/completion-schema?connectionId=c&database=d",
        ),
        (
            Method::GET,
            "/api/explorer/database-overview?connectionId=c&database=d",
        ),
        (
            Method::GET,
            "/api/explorer/lookup-references?connectionId=c&database=d",
        ),
        (Method::POST, "/api/explorer/reference-labels"),
        (
            Method::GET,
            "/api/explorer/diagram?connectionId=c&database=d",
        ),
        // saved queries and views
        (Method::GET, "/api/saved/queries?connectionId=c"),
        (Method::POST, "/api/saved/queries"),
        (Method::PUT, "/api/saved/queries/q"),
        (Method::DELETE, "/api/saved/queries/q"),
        (
            Method::GET,
            "/api/saved/views?connectionId=c&database=d&schema=s&table=t",
        ),
        (
            Method::GET,
            "/api/saved/views/for-database?connectionId=c&database=d",
        ),
        (Method::POST, "/api/saved/views"),
        (Method::PUT, "/api/saved/views/v"),
        (Method::DELETE, "/api/saved/views/v"),
    ];

    for (method, path) in routes {
        let (status, _, body) = send(
            &state,
            method.clone(),
            path,
            &[
                ("authorization", bearer.as_str()),
                ("content-type", "application/json"),
            ],
            Some("{}"),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
        assert_eq!(
            json_body(&body)["error"]["code"],
            "unauthenticated",
            "{method} {path}"
        );
        assert_eq!(
            json_body(&body)["error"]["message"],
            "Sign in, or send a valid API token or the local key.",
            "{method} {path}"
        );
    }
}

/// The converted DTOs keep the reference validator's first issue, including its
/// path, for both JSON bodies and query strings.
#[tokio::test]
async fn typed_requests_keep_the_zod_messages() {
    let _guard = ENV_LOCK.lock().await;
    let env = EnvDir::new("phase11a-messages");
    let _admin = seed_admin(&env.dir).await;
    let state = state(&env.dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;

    let cases = [
        (
            Method::POST,
            "/api/connections",
            Some("{}"),
            "name: Invalid input: expected string, received undefined",
        ),
        (
            Method::POST,
            "/api/tokens",
            Some("{}"),
            "name: Invalid input: expected string, received undefined",
        ),
        (
            Method::POST,
            "/api/tokens",
            Some(r#"{"name":"A","expiresInDays":1.5}"#),
            "expiresInDays: Invalid input",
        ),
        (
            Method::POST,
            "/api/session/login",
            Some("{}"),
            "username: Invalid input: expected string, received undefined",
        ),
        (
            Method::POST,
            "/api/activity/signal",
            Some("{}"),
            "connectionId: Invalid input: expected string, received undefined",
        ),
        (
            Method::POST,
            "/api/saved/queries",
            Some("{}"),
            "name: Invalid input: expected string, received undefined",
        ),
        (
            Method::PUT,
            "/api/saved/queries/q",
            Some("{}"),
            "patch: Invalid input: expected object, received undefined",
        ),
        (
            Method::POST,
            "/api/saved/views",
            Some("{}"),
            "connectionId: Invalid input: expected string, received undefined",
        ),
        (
            Method::PUT,
            "/api/saved/views/v",
            Some("{}"),
            "patch: Invalid input: expected object, received undefined",
        ),
        (
            Method::POST,
            "/api/explorer/reference-labels",
            Some("{}"),
            "connectionId: Invalid input: expected string, received undefined",
        ),
        (
            Method::GET,
            "/api/audit?limit=abc",
            None,
            "limit: Invalid input: expected number, received string",
        ),
        (
            Method::GET,
            "/api/explorer/lookup-references?connectionId=c&database=d&schema=s&table=t&column=c&search=x&limit=0",
            None,
            "limit: Too small: expected number to be >=1",
        ),
        (
            Method::GET,
            "/api/explorer/object-definition?connectionId=c&database=d&kind=nope&oid=1",
            None,
            "kind: Invalid option: expected one of \"function\"|\"type\"",
        ),
        (
            Method::GET,
            "/api/saved/views?connectionId=c&database=d&schema=s",
            None,
            "table: Invalid input: expected string, received undefined",
        ),
    ];

    for (method, path, body, expected) in cases {
        let (status, _, response) = send(
            &state,
            method.clone(),
            path,
            &[("cookie", &cookie), ("content-type", "application/json")],
            body,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {path}");
        let response = json_body(&response);
        assert_eq!(
            response["error"]["code"], "invalid_request",
            "{method} {path}"
        );
        assert_eq!(
            response["error"]["message"], expected,
            "{method} {path}: {response}"
        );
    }
}
