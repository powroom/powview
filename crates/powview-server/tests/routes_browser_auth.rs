//! The shared browser gate and the typed request DTOs.
//!
//! These tests pin two observable contracts: every browser route refuses a valid API token
//! with a 403, and every typed route answers an invalid body or query with the exact field
//! message. They run in process and need no PostgreSQL.

mod support;

use axum::http::{Method, StatusCode};
use powview_server::ApiState;
use serde_json::{Value, json};

use support::*;

/// The operations of the OpenAPI document that need no session. Every other operation of the
/// document is a browser route, except the `/api/v1` routes, which take API tokens on purpose.
const PUBLIC_OPERATIONS: &[(&str, &str)] = &[
    ("get", "/healthz"),
    ("get", "/api/session"),
    ("post", "/api/session/login"),
    ("post", "/api/session/setup"),
    ("get", "/api/auth/state"),
    ("post", "/api/auth/reset-password"),
];

/// Browser routes that the OpenAPI document does not list. A new route that is not in the
/// document belongs here.
const UNDOCUMENTED_BROWSER_ROUTES: [(Method, &str); 9] = [
    (Method::GET, "/api/jobs"),
    (
        Method::GET,
        "/api/jobs/6f1e2d3c-4b5a-4968-8777-665544332211",
    ),
    (
        Method::DELETE,
        "/api/jobs/6f1e2d3c-4b5a-4968-8777-665544332211",
    ),
    (
        Method::POST,
        "/api/jobs/6f1e2d3c-4b5a-4968-8777-665544332211/cancel",
    ),
    (
        Method::GET,
        "/api/jobs/6f1e2d3c-4b5a-4968-8777-665544332211/download",
    ),
    (Method::POST, "/api/import/restore"),
    (Method::POST, "/api/export/database"),
    (Method::GET, "/api/export/database/status"),
    (Method::GET, "/api/export/table"),
];

/// The browser routes of the server, from the OpenAPI document and the list above. Every
/// documented operation counts, so a new route is checked without anyone adding it here. Each
/// `{name}` and each query parameter gets the value `x`.
async fn browser_routes(state: &ApiState) -> Vec<(Method, String)> {
    let (status, _, body) = send(state, Method::GET, "/api/v1/openapi.json", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&body));
    let document = json_body(&body);
    let paths = document["paths"].as_object().expect("paths is an object");

    for (name, path) in PUBLIC_OPERATIONS {
        assert!(
            paths.get(*path).and_then(|item| item.get(*name)).is_some(),
            "{name} {path} is in the public list but not in the document"
        );
    }

    let mut routes = Vec::new();
    for (template, item) in paths {
        for (name, method) in [
            ("get", Method::GET),
            ("post", Method::POST),
            ("put", Method::PUT),
            ("patch", Method::PATCH),
            ("delete", Method::DELETE),
        ] {
            let Some(operation) = item.get(name) else {
                continue;
            };
            let public = PUBLIC_OPERATIONS.contains(&(name, template.as_str()));
            if public || template.starts_with("/api/v1/") {
                continue;
            }
            routes.push((method, fill_operation(template, operation)));
        }
    }
    for (method, path) in UNDOCUMENTED_BROWSER_ROUTES {
        routes.push((method, path.to_owned()));
    }
    routes
}

/// The path of an OpenAPI operation with `x` for each `{name}`, and `x` for each query
/// parameter. The checks run before a handler reads any value.
fn fill_operation(template: &str, operation: &Value) -> String {
    let path: Vec<&str> = template
        .split('/')
        .map(|segment| {
            if segment.starts_with('{') {
                "x"
            } else {
                segment
            }
        })
        .collect();
    let mut path = path.join("/");
    let query: Vec<String> = operation["parameters"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|parameter| parameter["in"] == "query")
        .map(|parameter| format!("{}=x", parameter["name"].as_str().expect("name")))
        .collect();
    if !query.is_empty() {
        path.push('?');
        path.push_str(&query.join("&"));
    }
    path
}

/// Creates a real admin token, then presents it to every browser route. Each of them answers 403
/// `forbidden`, whatever the endpoint or method: an API token may only use `/api/v1` and `/mcp`,
/// which apply its scope and its connection list.
#[tokio::test]
async fn every_browser_route_rejects_an_api_token() {
    let dir = TestDir::new("browser-auth-token-gate");
    let _admin = seed_admin(&dir).await;
    let state = state(&dir).await;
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

    let routes = browser_routes(&state).await;
    assert!(routes.len() > 50, "only {} routes found", routes.len());
    for (method, path) in routes {
        let (status, _, body) = send(
            &state,
            method.clone(),
            &path,
            &[
                ("authorization", bearer.as_str()),
                ("content-type", "application/json"),
            ],
            Some("{}"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
        assert_eq!(
            json_body(&body)["error"]["code"],
            "forbidden",
            "{method} {path}"
        );
    }
}

/// The typed request DTOs keep the first issue, including its path, for both JSON
/// bodies and query strings.
#[tokio::test]
async fn typed_requests_keep_the_field_messages() {
    let dir = TestDir::new("browser-auth-messages");
    let _admin = seed_admin(&dir).await;
    let state = state(&dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;

    let cases = [
        (
            Method::POST,
            "/api/session/login",
            Some("{}"),
            "Failed to deserialize the JSON body into the target type: missing field `username` at line 1 column 2",
        ),
        (
            Method::POST,
            "/api/activity/signal",
            Some("{}"),
            "Failed to deserialize the JSON body into the target type: missing field `connectionId` at line 1 column 2",
        ),
        (
            Method::POST,
            "/api/saved/queries",
            Some("{}"),
            "Failed to deserialize the JSON body into the target type: missing field `name` at line 1 column 2",
        ),
        (
            Method::PUT,
            "/api/saved/queries/q",
            Some("{}"),
            "Failed to deserialize the JSON body into the target type: missing field `patch` at line 1 column 2",
        ),
        (
            Method::POST,
            "/api/saved/views",
            Some("{}"),
            "Failed to deserialize the JSON body into the target type: missing field `connectionId` at line 1 column 2",
        ),
        (
            Method::PUT,
            "/api/saved/views/v",
            Some("{}"),
            "Failed to deserialize the JSON body into the target type: missing field `patch` at line 1 column 2",
        ),
        (
            Method::POST,
            "/api/explorer/reference-labels",
            Some("{}"),
            "Failed to deserialize the JSON body into the target type: missing field `connectionId` at line 1 column 2",
        ),
        (
            Method::GET,
            "/api/audit?limit=abc",
            None,
            "Failed to deserialize query string: limit: invalid digit found in string",
        ),
        (
            Method::GET,
            "/api/explorer/lookup-references?connectionId=c&database=d&schema=s&table=t&column=c&search=x&limit=0",
            None,
            "`limit` must be from 1 to 100.",
        ),
        (
            Method::GET,
            "/api/explorer/object-definition?connectionId=c&database=d&kind=nope&oid=1",
            None,
            "Failed to deserialize query string: kind: unknown variant `nope`, expected `function` or `type`",
        ),
        (
            Method::GET,
            "/api/saved/views?connectionId=c&database=d&schema=s",
            None,
            "Failed to deserialize query string: missing field `table`",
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
