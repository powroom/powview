//! The audit log and the update check: their bytes, the cache, and the paths of both routes.

use super::*;

#[tokio::test]
async fn audit_list_matches_the_known_bytes() {
    let dir = TestDir::new("audit");
    seed_admin(&dir).await;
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
    std::fs::write(dir.path().join("audit.jsonl"), text).expect("audit writes");
    let state = state(&dir).await;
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
        ("limit=0", "`limit` must be from 1 to 1000."),
        ("limit=1001", "`limit` must be from 1 to 1000."),
        (
            "limit=1.5",
            "Failed to deserialize query string: limit: invalid digit found in string",
        ),
        (
            "",
            "Failed to deserialize query string: missing field `limit`",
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

#[tokio::test]
async fn update_info_reports_a_newer_release_and_caches_it() {
    let dir = TestDir::new("update");
    seed_admin(&dir).await;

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
        axum::serve(listener, app)
            .await
            .expect("the release server runs until it is aborted");
    });

    let url = format!("http://{address}/release");
    // Disabled: no request at all.
    let state = state_with(&dir, |config| {
        config.update_check_enabled = false;
        config.update_url = url.clone();
    })
    .await;
    let cookie = login(&state, "admin", PASSWORD).await;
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
    let state = state_with(&dir, |config| config.update_url = url).await;
    let cookie = login(&state, "admin", PASSWORD).await;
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

#[tokio::test]
async fn audit_matches_its_path_and_method() {
    let dir = TestDir::new("audit-methods");
    seed_admin(&dir).await;
    let state = state(&dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;

    let (status, headers, body) = send(
        &state,
        Method::POST,
        "/api/audit?limit=10",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(header(&headers, header::ALLOW).as_deref(), Some("GET,HEAD"));
    assert_eq!(json_body(&body)["error"]["code"], "method_not_allowed");

    for path in ["/api/audit/", "/api/audit/extra"] {
        let (status, _, body) = send(&state, Method::GET, path, &[("cookie", &cookie)], None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(json_body(&body)["error"]["code"], "not_found", "{path}");
    }
}

#[tokio::test]
async fn update_info_matches_its_path_and_method() {
    let dir = TestDir::new("update-methods");
    seed_admin(&dir).await;
    let state = state(&dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;

    let (status, headers, body) = send(
        &state,
        Method::POST,
        "/api/update-info",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(header(&headers, header::ALLOW).as_deref(), Some("GET,HEAD"));
    assert_eq!(json_body(&body)["error"]["code"], "method_not_allowed");

    for path in ["/api/update-info/", "/api/update-info/extra"] {
        let (status, _, body) = send(&state, Method::GET, path, &[("cookie", &cookie)], None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(json_body(&body)["error"]["code"], "not_found", "{path}");
    }
}
