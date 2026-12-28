//! Who a request is: the Bearer token, the local key, the session cookie, and the scope header of MCP.

use super::*;

fn whoami_router(state: ApiState) -> Router {
    Router::new()
        .route(
            "/whoami",
            get(|Authenticated(principal): Authenticated| async move {
                axum::Json(json!({
                    "label": principal.label(),
                    "user": matches!(principal, Principal::User { .. }),
                }))
            }),
        )
        .with_state(state)
}

async fn whoami(state: &ApiState, headers: &[(&str, &str)]) -> (StatusCode, Value) {
    let mut builder = Request::builder().uri("/whoami").method(Method::GET);
    for (name, value) in headers {
        // As bytes: a header may hold text that is not ASCII.
        builder = builder.header(*name, value.as_bytes());
    }
    let response = whoami_router(state.clone())
        .oneshot(builder.body(Body::empty()).expect("request"))
        .await
        .expect("infallible");
    let status = response.status();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    (status, serde_json::from_slice(&body).expect("json"))
}

#[tokio::test]
async fn authentication_priority() {
    let dir = TestDir::new("principal");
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

    let (status, body) = whoami(&state, &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        body["error"]["message"],
        "Sign in, or send a valid API token or the local key."
    );

    let auth = format!("Bearer {token}");
    let (status, body) = whoami(&state, &[("authorization", &auth)]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "label": "Agent", "user": false }));

    let (status, body) = whoami(&state, &[("x-powview-local-key", &key)]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "label": "local CLI", "user": true }));

    let (status, body) = whoami(&state, &[("cookie", &cookie)]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "label": "admin", "user": true }));

    // A bad Bearer does not fall back to the local key or the cookie.
    let (status, _) = whoami(
        &state,
        &[
            ("authorization", "Bearer powview_nope"),
            ("x-powview-local-key", &key),
            ("cookie", &cookie),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // A present but wrong local key does not fall back to the cookie.
    let (status, _) = whoami(
        &state,
        &[("x-powview-local-key", "wrong"), ("cookie", &cookie)],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Auth off: no credentials is the local user; a bad Bearer is still 401.
    let dir = TestDir::new("principal-off");
    let off_state = state_with(&dir, |config| config.auth_enabled = false).await;
    let (status, body) = whoami(&off_state, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "label": "local", "user": true }));
    let (status, _) = whoami(&off_state, &[("authorization", "Bearer powview_nope")]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // A credential that is not ASCII text is a bad credential, not a missing one.
    for name in ["authorization", "x-powview-local-key"] {
        let (status, _) = whoami(&off_state, &[(name, "Bearer powview_\u{e9}")]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{name}");
        let (status, _) = whoami(
            &state,
            &[(name, "Bearer powview_\u{e9}"), ("cookie", &cookie)],
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{name}");
    }
}

/// All ports of `localhost` share their cookies, so the header can hold the cookies of other
/// applications, with any text in them.
#[tokio::test]
async fn cookies_of_other_applications_do_not_end_a_session() {
    let dir = TestDir::new("principal-cookies");
    seed_auth(&dir, false).await;
    let state = state(&dir).await;
    let session = state
        .auth()
        .sign_in("admin", PASSWORD, LOCALHOST)
        .await
        .expect("signs in");

    for cookies in [
        format!("city=K\u{f6}ln; {SESSION_COOKIE}={}", session),
        format!("{SESSION_COOKIE}={}; city=K\u{f6}ln", session),
    ] {
        let (status, body) = whoami(&state, &[("cookie", &cookies)]).await;
        assert_eq!(status, StatusCode::OK, "{cookies}");
        assert_eq!(body, json!({ "label": "admin", "user": true }));
    }
}

#[tokio::test]
async fn mcp_local_key_becomes_an_agent_with_the_scope_header() {
    let dir = TestDir::new("principal-mcp");
    let (file, _) = seed_auth(&dir, false).await;
    let key = local_key(&file);
    let state = state(&dir).await;
    let headers = [("x-powview-local-key", key.as_str())];
    let mut request_parts = Request::builder()
        .uri("/mcp")
        .body(Body::empty())
        .expect("request")
        .into_parts()
        .0;
    for (name, value) in headers {
        request_parts
            .headers
            .insert(name, value.parse().expect("header value"));
    }
    let principal = powview_server::http::principal::authenticate_parts(
        &request_parts.headers,
        Surface::Mcp,
        &state,
    )
    .await
    .expect("principal");
    match principal {
        Principal::Agent {
            scope, connections, ..
        } => {
            assert_eq!(scope, powview_core::auth::file::TokenScope::Read);
            assert_eq!(connections, powview_core::auth::file::TokenConnections::All);
        }
        Principal::User { .. } => panic!("local key on MCP must be an agent"),
    }

    request_parts
        .headers
        .insert("x-powview-agent-scope", "write".parse().expect("value"));
    let principal = powview_server::http::principal::authenticate_parts(
        &request_parts.headers,
        Surface::Mcp,
        &state,
    )
    .await
    .expect("principal");
    assert!(matches!(
        principal,
        Principal::Agent {
            scope: powview_core::auth::file::TokenScope::Write,
            ..
        }
    ));
}
