//! Cross-site checks of the route groups: the JSON API, the upload routes and
//! the job routes. Every mutating route of the OpenAPI document is walked.

mod support;

use axum::http::{Method, StatusCode};
use serde_json::Value;
use support::requests::error_code;
use support::{TestDir, json_body, send, state_with};

/// The mutating routes that the OpenAPI document does not have. A new route that is not in the
/// document belongs here.
const UNDOCUMENTED_MUTATIONS: [(Method, &str); 4] = [
    (Method::POST, "/api/import/restore"),
    (Method::POST, "/api/export/database"),
    (Method::POST, "/api/jobs/job1/cancel"),
    (Method::DELETE, "/api/jobs/job1"),
];

/// Answers a cross-site request with 403 `cross_origin`.
fn assert_cross_origin(status: StatusCode, body: &[u8], context: &str) {
    assert_eq!(status, StatusCode::FORBIDDEN, "{context}");
    assert_eq!(
        error_code(body).as_deref(),
        Some("cross_origin"),
        "{context}"
    );
}

/// `{}` is no valid connection: the check passes it, and the handler then refuses the body with
/// 400 `invalid_request`, because `name` is missing.
fn assert_passed_the_check(status: StatusCode, body: &[u8], context: &str) {
    assert_eq!(status, StatusCode::BAD_REQUEST, "{context}");
    assert_eq!(
        error_code(body).as_deref(),
        Some("invalid_request"),
        "{context}: {}",
        String::from_utf8_lossy(body)
    );
}

#[tokio::test]
async fn cross_site_requests_are_refused_on_each_route_group() {
    let dir = TestDir::new("cross-site-groups");
    let state = state_with(&dir, |config| config.auth_enabled = false).await;
    for (method, path) in [
        (Method::POST, "/api/connections"),
        (
            Method::POST,
            "/api/import/csv?connection=c1&database=shop&schema=public&table=t",
        ),
        (Method::POST, "/api/jobs/job1/cancel"),
    ] {
        for site in ["cross-site", "same-site"] {
            let (status, _, body) = send(
                &state,
                method.clone(),
                path,
                &[
                    ("sec-fetch-site", site),
                    ("content-type", "application/json"),
                ],
                Some("{}"),
            )
            .await;
            assert_cross_origin(status, &body, &format!("{site} {method} {path}"));
        }
    }
}

#[tokio::test]
async fn a_foreign_origin_is_refused_on_each_route_group() {
    let dir = TestDir::new("foreign-origin-groups");
    let state = state_with(&dir, |config| config.auth_enabled = false).await;
    for path in [
        "/api/connections",
        "/api/import/csv?connection=c1&database=shop&schema=public&table=t",
        "/api/import/restore?connection=c1&database=shop&format=sql&atomic=1&clean=0",
        "/api/jobs/job1/cancel",
    ] {
        let (status, _, body) = send(
            &state,
            Method::POST,
            path,
            &[
                ("origin", "https://evil.example"),
                ("content-type", "application/json"),
            ],
            Some("{}"),
        )
        .await;
        assert_cross_origin(status, &body, path);
    }
}

/// Every mutating route of the OpenAPI document, and the undocumented ones
/// above, answers a cross-site request with 403 before anything else.
#[tokio::test]
async fn every_mutating_route_refuses_cross_site_requests() {
    let dir = TestDir::new("cross-site-walk");
    let state = state_with(&dir, |config| config.auth_enabled = false).await;
    let (status, _, body) = send(&state, Method::GET, "/api/v1/openapi.json", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    let document: Value = json_body(&body);
    let paths = document["paths"].as_object().expect("paths is an object");

    let mut routes: Vec<(Method, String)> = Vec::new();
    for (template, item) in paths {
        for (name, method) in [
            ("post", Method::POST),
            ("put", Method::PUT),
            ("patch", Method::PATCH),
            ("delete", Method::DELETE),
        ] {
            if item.get(name).is_some() {
                routes.push((method, fill_parameters(template)));
            }
        }
    }
    assert!(routes.len() >= 20, "only {} routes found", routes.len());
    for (method, path) in UNDOCUMENTED_MUTATIONS {
        routes.push((method, path.to_owned()));
    }

    for (method, path) in &routes {
        let (status, _, body) = send(
            &state,
            method.clone(),
            path,
            &[("sec-fetch-site", "cross-site")],
            Some("{}"),
        )
        .await;
        assert_cross_origin(status, &body, &format!("{method} {path}"));
    }
}

/// An OpenAPI path with `x` for each `{name}`. The check runs before a handler reads the value.
fn fill_parameters(template: &str) -> String {
    let segments: Vec<&str> = template
        .split('/')
        .map(|segment| {
            if segment.starts_with('{') {
                "x"
            } else {
                segment
            }
        })
        .collect();
    segments.join("/")
}

/// Same-origin requests pass the check, and so does a request without any
/// browser metadata (the CLI and scripts).
#[tokio::test]
async fn same_origin_and_plain_clients_pass_the_check() {
    let dir = TestDir::new("same-origin-pass");
    let state = state_with(&dir, |config| config.auth_enabled = false).await;
    for headers in [
        vec![("sec-fetch-site", "same-origin")],
        vec![("sec-fetch-site", "none")],
        vec![],
    ] {
        let (status, _, body) = send(
            &state,
            Method::POST,
            "/api/connections",
            &headers,
            Some("{}"),
        )
        .await;
        assert_passed_the_check(status, &body, &format!("{headers:?}"));
    }
}

/// A development proxy changes `Host`. With `Sec-Fetch-Site: same-origin` the
/// request passes even though the `Origin` and `Host` differ.
#[tokio::test]
async fn a_proxy_that_changes_host_passes_with_same_origin_metadata() {
    let dir = TestDir::new("proxy-host");
    let state = state_with(&dir, |config| config.auth_enabled = false).await;

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/connections",
        &[
            ("host", "127.0.0.1:3333"),
            ("origin", "http://localhost:5173"),
            ("sec-fetch-site", "same-origin"),
        ],
        Some("{}"),
    )
    .await;
    assert_passed_the_check(status, &body, "same-origin with a changed host");

    // Without the metadata the same mismatch is refused.
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/connections",
        &[
            ("host", "127.0.0.1:3333"),
            ("origin", "http://localhost:5173"),
        ],
        Some("{}"),
    )
    .await;
    assert_cross_origin(status, &body, "origin without metadata");
}

/// `Origin` is compared byte by byte with the host. Browsers send the
/// authority lower-case and without a default port, so an exact match passes.
#[tokio::test]
async fn origin_is_compared_with_the_host_byte_by_byte() {
    let dir = TestDir::new("origin-bytes");
    let state = state_with(&dir, |config| config.auth_enabled = false).await;
    for (host, origin, refused) in [
        ("127.0.0.1:3333", "http://127.0.0.1:3333", false),
        ("localhost:3333", "http://localhost:3333", false),
        ("127.0.0.1:3333", "http://localhost:3333", true),
        // A browser never sends the default port in Origin; a client that does is refused.
        ("localhost", "http://localhost:80", true),
    ] {
        let (status, _, body) = send(
            &state,
            Method::POST,
            "/api/connections",
            &[("host", host), ("origin", origin)],
            Some("{}"),
        )
        .await;
        let context = format!("host {host} origin {origin}");
        if refused {
            assert_cross_origin(status, &body, &context);
        } else {
            assert_passed_the_check(status, &body, &context);
        }
    }
}
