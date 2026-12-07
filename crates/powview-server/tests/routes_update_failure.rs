//! The update check's failure path. A separate test binary, because the check
//! cache is process-wide (like the reference's module-level checker): the
//! success test in `routes_account.rs` already fills it.

mod routes_support;

use std::sync::atomic::{AtomicUsize, Ordering};

use axum::http::{Method, StatusCode};
use axum::routing::get;
use routes_support::*;

#[tokio::test]
async fn update_failure_is_cached_and_reports_no_release() {
    let _guard = ENV_LOCK.lock().await;
    let env = EnvDir::new("update-failure");
    seed_admin(&env.dir).await;
    let state = state(&env.dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;

    let calls = std::sync::Arc::new(AtomicUsize::new(0));
    let counter = std::sync::Arc::clone(&calls);
    let app = axum::Router::new().route(
        "/release",
        get(move || {
            let counter = std::sync::Arc::clone(&counter);
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                (StatusCode::SERVICE_UNAVAILABLE, "busy")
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
    // SAFETY: ENV_LOCK is held for the whole test.
    unsafe {
        std::env::set_var("POWVIEW_UPDATE_URL", format!("http://{address}/release"));
    }

    for _ in 0..2 {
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
        assert_eq!(info["latest"], serde_json::Value::Null);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1, "the failure is cached");
    server.abort();
}
