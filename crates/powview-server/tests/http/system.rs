//! The system routes: the transfer method refusals, the health check, the OpenAPI document, the error redaction, and the body limits.

use super::*;
use std::time::Duration;

#[tokio::test]
async fn transfer_routes_answer_wrong_methods_with_the_json_405() {
    let dir = TestDir::new("transfer-405");
    let state = state(&dir).await;

    // Each transfer path answers a method it does not serve with the shared
    // JSON 405 and its Allow header, never with the SPA shell.
    for (method, path, allow) in [
        (Method::GET, "/api/export/database", "POST"),
        (Method::POST, "/api/export/database/status", "GET,HEAD"),
        (Method::GET, "/api/import/restore", "POST"),
        (Method::PUT, "/api/export/table", "GET,HEAD"),
    ] {
        let (status, headers, body) = send(&state, method.clone(), path, &[], None).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{method} {path}");
        assert_eq!(
            header(&headers, header::ALLOW).as_deref(),
            Some(allow),
            "{method} {path}"
        );
        assert_eq!(
            header(&headers, header::CONTENT_TYPE).as_deref(),
            Some("application/json"),
            "{method} {path}"
        );
        assert_eq!(
            json_body(&body)["error"]["code"],
            "method_not_allowed",
            "{method} {path}"
        );
    }
}

#[tokio::test]
async fn health_and_openapi_are_served() {
    let dir = TestDir::new("docs");
    let state = state(&dir).await;

    let (status, headers, body) = send(&state, Method::GET, "/healthz", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header(&headers, header::CONTENT_TYPE).as_deref(),
        Some("application/json")
    );
    assert_eq!(json_body(&body), json!({ "status": "ok" }));

    let (status, headers, body) =
        send(&state, Method::GET, "/api/v1/openapi.json", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header(&headers, header::CONTENT_TYPE).as_deref(),
        Some("application/json")
    );
    let document = json_body(&body);
    assert_eq!(document["openapi"], "3.1.0");
    assert_eq!(document["info"]["title"], "pow/view API");
    assert_eq!(document["info"]["version"], powview_core::VERSION);
    for path in ["/healthz", "/api/auth/state", "/api/auth/reset-password"] {
        assert!(
            document["paths"].get(path).is_some(),
            "missing path {path}: {document}"
        );
    }
    assert!(document["components"]["schemas"]["AuthState"].is_object());
    assert!(document["components"]["schemas"]["ErrorBody"].is_object());
}

#[tokio::test]
async fn unexpected_errors_are_500s_and_redact_passwords() {
    let dir = TestDir::new("errors");
    let state = state(&dir).await;
    let router = Router::new()
        .route(
            "/boom",
            get(|| async {
                ApiError::internal("could not connect to postgres://admin:hunter2@db:5432/app")
            }),
        )
        .with_state(state);
    let response = router
        .oneshot(
            Request::builder()
                .uri("/boom")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("infallible");
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    let body = json_body(&body);
    assert_eq!(body["error"]["code"], "internal");
    let message = body["error"]["message"].as_str().expect("message");
    assert!(
        message.contains("postgres://admin:***@db:5432/app"),
        "{message}"
    );
    assert!(!message.contains("hunter2"), "{message}");
}

#[tokio::test]
async fn system_routes_answer_wrong_methods_with_the_json_405() {
    let dir = TestDir::new("system-405");
    let state = state(&dir).await;

    for (method, path, allow) in [
        (Method::POST, "/healthz", "GET,HEAD"),
        (Method::PUT, "/healthz", "GET,HEAD"),
        (Method::POST, "/api/v1/openapi.json", "GET,HEAD"),
    ] {
        let (status, headers, body) = send(&state, method.clone(), path, &[], None).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{method} {path}");
        assert_eq!(
            header(&headers, header::ALLOW).as_deref(),
            Some(allow),
            "{method} {path}"
        );
        assert_eq!(
            header(&headers, header::CONTENT_TYPE).as_deref(),
            Some("application/json"),
            "{method} {path}"
        );
        assert_eq!(
            json_body(&body)["error"]["code"],
            "method_not_allowed",
            "{method} {path}"
        );
    }
}

#[tokio::test]
async fn export_database_body_is_capped_at_one_megabyte_as_json() {
    let dir = TestDir::new("export-body-limit");
    let (file, _) = seed_auth(&dir, false).await;
    let key = local_key(&file);
    let state = state(&dir).await;
    // Larger than the 1 MB JSON cap, so it is refused before the handler runs.
    let oversized = json!({ "connection": "a".repeat(1024 * 1024 + 1) }).to_string();
    let (status, headers, body) = send(
        &state,
        Method::POST,
        "/api/export/database",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(&oversized),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        header(&headers, header::CONTENT_TYPE).as_deref(),
        Some("application/json")
    );
    assert_eq!(json_body(&body)["error"]["code"], "body_too_large");
    assert_eq!(
        json_body(&body)["error"]["message"],
        "The request body is larger than 1 MB."
    );
}

/// A browser reads the answer only after it has sent the whole body. The connection can then carry
/// the next request.
#[tokio::test]
async fn a_refused_body_is_read_to_its_end() {
    let dir = TestDir::new("refused-body");
    let state = state_with(&dir, |config| config.auth_enabled = false).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a port");
    let address = listener.local_addr().expect("an address");
    let server = tokio::spawn(async move { axum::serve(listener, build_router(state)).await });

    // The route takes 1 MB. The buffers of the sockets do not hold what is sent.
    let body = vec![b' '; 16 * 1024 * 1024];
    let head = format!(
        "POST /api/query HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n",
        body.len()
    );
    let mut client = tokio::net::TcpStream::connect(address)
        .await
        .expect("a connection");
    // The deadline stops a hung server from hanging the test.
    let exchanges = async {
        for _ in 0..2 {
            client.write_all(head.as_bytes()).await.expect("the head");
            client.write_all(&body).await.expect("the whole body");
            let mut answer = Vec::new();
            while !answer.ends_with(b"}}") {
                let read = client.read_buf(&mut answer).await.expect("an answer");
                assert_ne!(read, 0, "the server closed the connection");
            }
            let answer = String::from_utf8(answer).expect("text");
            assert!(answer.starts_with("HTTP/1.1 400 "), "{answer}");
            assert!(answer.contains("\"body_too_large\""), "{answer}");
        }
    };
    tokio::time::timeout(Duration::from_secs(30), exchanges)
        .await
        .expect("the server answers both requests within 30 seconds");
    assert!(
        !server.is_finished(),
        "the server stopped while the test ran"
    );
    server.abort();
}
