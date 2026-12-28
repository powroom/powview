//! The gate of the /api/v1 routes: authentication, the origin and content-type checks before it, and the document of the routes.

use super::*;

#[tokio::test]
async fn v1_answers_unauthenticated_requests() {
    let dir = TestDir::new("v1-gate");
    let (file, token) = seed_auth(&dir, true).await;
    let token = token.expect("token");
    let key = local_key(&file);
    let state = state(&dir).await;
    let session = state
        .auth()
        .sign_in("admin", PASSWORD, LOCALHOST)
        .await
        .expect("signs in");
    let cookie = format!("{SESSION_COOKIE}={}", session);

    let (status, headers, body) = send(&state, Method::GET, "/api/v1/connections", &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        json_body(&body),
        json!({
            "error": {
                "code": "unauthenticated",
                "message": "Sign in, or send a valid API token or the local key."
            }
        })
    );
    assert_eq!(
        header(&headers, header::CONTENT_TYPE).as_deref(),
        Some("application/json")
    );

    // The origin check runs before authentication.
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/v1/connections",
        &[
            ("origin", "https://evil.test"),
            ("content-type", "application/json"),
        ],
        Some("{}"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json_body(&body)["error"]["code"], "cross_origin");

    // A session-cookie mutation must send application/json, also before auth.
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/v1/connections",
        &[("cookie", &cookie), ("content-type", "text/plain")],
        Some("{}"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&body)["error"]["code"], "content_type");

    // Authenticated operations are mounted; an empty store lists nothing.
    for headers in [
        vec![("authorization", format!("Bearer {token}"))],
        vec![("x-powview-local-key", key.clone())],
        vec![("cookie", cookie.clone())],
    ] {
        let borrowed: Vec<(&str, &str)> = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        let (status, _, body) =
            send(&state, Method::GET, "/api/v1/connections", &borrowed, None).await;
        assert_eq!(status, StatusCode::OK, "{borrowed:?}");
        assert_eq!(json_body(&body), json!([]), "{borrowed:?}");
    }

    // The document has these paths with their methods.
    let (status, _, body) = send(&state, Method::GET, "/api/v1/openapi.json", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    let document = json_body(&body);
    assert_eq!(document["openapi"], "3.1.0");
    for (path, method) in [
        ("/api/v1/connections", "get"),
        ("/api/v1/connections", "post"),
        ("/api/v1/connections/{id}", "patch"),
        ("/api/v1/connections/{id}", "delete"),
        ("/api/v1/connections/{id}/test", "post"),
        ("/api/v1/connections/{id}/schemas", "get"),
        ("/api/v1/connections/{id}/tables", "get"),
        ("/api/v1/connections/{id}/tables/{schema}/{table}", "get"),
        ("/api/v1/query", "post"),
        ("/api/v1/tokens", "get"),
        ("/api/v1/tokens", "post"),
        ("/api/v1/tokens/{id}", "delete"),
        ("/api/v1/audit", "get"),
    ] {
        assert!(
            document["paths"][path][method].is_object(),
            "{method} {path} is missing from the document"
        );
    }
    assert!(document["paths"]["/api/v1/connections"]["put"].is_null());
}
