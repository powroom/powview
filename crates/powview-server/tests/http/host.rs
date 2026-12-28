//! The Host allowlist: which Host headers the server answers, and which it refuses.

use super::*;

#[tokio::test]
async fn host_allowlist() {
    let dir = TestDir::new("host");
    let state = state(&dir).await;
    for host in ["localhost:3333", "127.0.0.1", "[::1]:9", "LOCALHOST:3333"] {
        let (status, _, _) = send(
            &state,
            Method::GET,
            "/api/auth/state",
            &[("host", host)],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "host {host}");
    }
    let (status, headers, body) = send(
        &state,
        Method::GET,
        "/api/auth/state",
        &[("host", "evil.test")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        header(&headers, header::CONTENT_TYPE).as_deref(),
        Some("text/plain; charset=utf-8")
    );
    assert_eq!(
        std::str::from_utf8(&body).expect("utf8"),
        "Forbidden: unknown host. Add it to POWVIEW_ALLOWED_HOSTS."
    );
    assert_eq!(
        header(&headers, header::CONTENT_LENGTH).as_deref(),
        Some("57")
    );

    // A request without a Host header is refused.
    let request = Request::builder()
        .uri("/api/auth/state")
        .body(Body::empty())
        .expect("request");
    let response = build_router(state.clone())
        .oneshot(request)
        .await
        .expect("infallible");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn configured_and_listener_hosts_are_accepted_but_not_0_0_0_0() {
    let dir = TestDir::new("hosts-config");
    let state = state_with(&dir, |config| {
        config.host = "powview.example.test".to_owned();
        config
            .allowed_hosts
            .insert("powview.example.test".to_owned());
    })
    .await;
    let (status, _, _) = send(
        &state,
        Method::GET,
        "/api/auth/state",
        &[("host", "powview.example.test:3333")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let dir = TestDir::new("hosts-any");
    let state = state_with(&dir, |config| {
        config.host = "0.0.0.0".to_owned();
    })
    .await;
    let (status, _, _) = send(
        &state,
        Method::GET,
        "/api/auth/state",
        &[("host", "0.0.0.0")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}
