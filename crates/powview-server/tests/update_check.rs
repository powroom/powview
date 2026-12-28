//! The update check's cache: callers that arrive together share one request to the release URL, a
//! caller that goes away neither cancels the check nor loses its answer, a success and a failure
//! are each kept for the next callers.

mod support;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::http::{Method, StatusCode};
use axum::routing::get;
use powview_core::VERSION;
use serde_json::{Value, json};
use support::*;
use tokio::task::JoinHandle;

/// A GitHub release answer for `tag`.
fn release(tag: &str) -> Value {
    json!({
        "tag_name": tag,
        "html_url": format!("https://github.com/powroom/powview/releases/tag/{tag}"),
        "published_at": "2026-11-20T10:00:00Z",
        "body": "A newer release.",
        "draft": false,
        "prerelease": false
    })
}

/// A server on a free port of 127.0.0.1. It stops when the value drops, even when a test fails.
struct Serving {
    address: SocketAddr,
    task: JoinHandle<()>,
}

impl Drop for Serving {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Serves `app` on a free port of 127.0.0.1.
async fn serve_router(app: Router) -> Serving {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a local port is free");
    let address = listener.local_addr().expect("the listener has an address");
    let task = tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("the release server runs until it is stopped");
    });
    Serving { address, task }
}

/// A release server at `/release` that counts its requests and answers after `delay`.
async fn release_server(calls: Arc<AtomicUsize>, delay: Duration) -> Serving {
    serve_router(Router::new().route(
        "/release",
        get(move || {
            let calls = Arc::clone(&calls);
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(delay).await;
                Json(release("v99.0.0"))
            }
        }),
    ))
    .await
}

#[tokio::test]
async fn callers_that_arrive_together_share_one_request() {
    let dir = TestDir::new("update-shared");
    seed_admin(&dir).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let server = release_server(Arc::clone(&calls), Duration::from_millis(200)).await;
    let state = state_with(&dir, |config| {
        config.update_url = format!("http://{}/release", server.address);
    })
    .await;
    let cookie = login(&state, "admin", PASSWORD).await;

    let ask = || async {
        send(
            &state,
            Method::GET,
            "/api/update-info",
            &[("cookie", cookie.as_str())],
            None,
        )
        .await
    };
    let (first, second) = tokio::join!(ask(), ask());
    for (status, _, body) in [first, second] {
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json_body(&body)["latest"]["version"], "99.0.0");
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "one request for both callers"
    );
}

#[tokio::test]
async fn a_caller_that_goes_away_neither_cancels_the_check_nor_loses_its_answer() {
    let dir = TestDir::new("update-abandoned");
    seed_admin(&dir).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let server = release_server(Arc::clone(&calls), Duration::from_millis(300)).await;
    let state = state_with(&dir, |config| {
        config.update_url = format!("http://{}/release", server.address);
    })
    .await;
    let cookie = login(&state, "admin", PASSWORD).await;
    let ask = || async {
        send(
            &state,
            Method::GET,
            "/api/update-info",
            &[("cookie", cookie.as_str())],
            None,
        )
        .await
    };

    // The first caller leaves while the check is still running.
    let left = tokio::time::timeout(Duration::from_millis(50), ask()).await;
    assert!(left.is_err(), "the first caller should still be waiting");

    // The next caller gets the answer of the check that was already running,
    // without a second request.
    let (status, _, body) = ask().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["latest"]["version"], "99.0.0");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the abandoned check still counts once"
    );
}

#[tokio::test]
async fn a_success_is_answered_from_the_cache_the_second_time() {
    let dir = TestDir::new("update-cached");
    seed_admin(&dir).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let server = release_server(Arc::clone(&calls), Duration::ZERO).await;
    let state = state_with(&dir, |config| {
        config.update_url = format!("http://{}/release", server.address);
    })
    .await;
    let cookie = login(&state, "admin", PASSWORD).await;

    // Each call returns only after the one before it has its answer, so the second call can
    // only be answered from the cache.
    for _ in 0..2 {
        let (status, _, body) = send(
            &state,
            Method::GET,
            "/api/update-info",
            &[("cookie", cookie.as_str())],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json_body(&body)["latest"]["version"], "99.0.0");
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the second call is answered from the cache"
    );
}

#[tokio::test]
async fn update_failure_is_cached_and_reports_no_release() {
    let dir = TestDir::new("update-failure");
    seed_admin(&dir).await;

    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let server = serve_router(Router::new().route(
        "/release",
        get(move || {
            let counter = Arc::clone(&counter);
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                (StatusCode::SERVICE_UNAVAILABLE, "busy")
            }
        }),
    ))
    .await;
    let state = state_with(&dir, |config| {
        config.update_url = format!("http://{}/release", server.address);
    })
    .await;
    let cookie = login(&state, "admin", PASSWORD).await;

    for _ in 0..2 {
        let (status, _, body) = send(
            &state,
            Method::GET,
            "/api/update-info",
            &[("cookie", cookie.as_str())],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let info = json_body(&body);
        assert_eq!(info["current"], VERSION);
        assert_eq!(info["latest"], Value::Null);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1, "the failure is cached");
}
