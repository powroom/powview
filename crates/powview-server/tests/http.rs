//! End-to-end checks of the Phase 0 router.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use tower::ServiceExt;

/// Runs one request against the router and returns the status and body bytes.
async fn request(path: &str) -> (StatusCode, Vec<u8>) {
    let response = powview_server::router()
        .oneshot(
            Request::builder()
                .uri(path)
                .body(Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("router is infallible");
    let status = response.status();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body reads")
        .to_bytes()
        .to_vec();
    (status, body)
}

#[tokio::test]
async fn healthz_reports_ok() {
    let (status, body) = request("/healthz").await;
    assert_eq!(status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_slice(&body).expect("health is JSON");
    assert_eq!(json, serde_json::json!({ "status": "ok" }));
}

#[tokio::test]
async fn openapi_document_is_served_with_empty_paths() {
    let (status, body) = request("/api/v1/openapi.json").await;
    assert_eq!(status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_slice(&body).expect("document is JSON");
    assert_eq!(json["openapi"], "3.1.0");
    assert_eq!(json["info"]["title"], "pow/view API");
    assert_eq!(json["info"]["version"], powview_core::VERSION);
    assert_eq!(json["paths"], serde_json::json!({}));
}

#[tokio::test]
async fn unknown_paths_are_not_found() {
    let (status, _) = request("/api/v1/does-not-exist").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn responses_are_json() {
    let response = powview_server::router()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("router is infallible");
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE),
        Some(&header::HeaderValue::from_static("application/json"))
    );
}
