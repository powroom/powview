//! Credentials of `/api/v1`: the 401 answers, the cookie rules and the auth-off mode.

use super::*;

#[tokio::test]
async fn v1_answers_401_for_every_credential_failure() {
    let dir = TestDir::new("credentials");
    let mut file = auth_file_with_admin().await;
    let expired = create_token(
        &mut file,
        "expired",
        TokenScope::Read,
        TokenConnections::All,
    );
    if let Some(stored) = file
        .tokens
        .iter_mut()
        .find(|stored| stored.info.id == expired.info.id)
    {
        stored.info.expires_at = Some("2000-01-01T00:00:00.000Z".parse().expect("a time"));
    }
    save_auth(&dir, &file);
    let state = state(&dir).await;

    for (method, path, body) in [
        (Method::GET, "/api/v1/connections", None),
        (
            Method::POST,
            "/api/v1/query",
            Some(r#"{"connection":"x","sql":"select 1"}"#),
        ),
        (Method::GET, "/api/v1/tokens", None),
        (Method::GET, "/api/v1/audit", None),
        (Method::POST, "/api/v1/tokens", Some(r#"{"name":"x"}"#)),
    ] {
        let (status, headers, bytes) = send(&state, method.clone(), path, &[], body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
        assert_eq!(
            header(&headers, header::CONTENT_TYPE).as_deref(),
            Some("application/json")
        );
        assert_eq!(
            std::str::from_utf8(&bytes).expect("utf8"),
            UNAUTHENTICATED,
            "{method} {path}"
        );
    }

    for token in [
        "powview_not-a-real-token".to_owned(),
        expired.token.clone(),
        "nonsense".to_owned(),
    ] {
        let (status, _, bytes) = send(
            &state,
            Method::GET,
            "/api/v1/connections",
            &[("authorization", format!("Bearer {}", token).as_str())],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{token}");
        assert_eq!(std::str::from_utf8(&bytes).expect("utf8"), UNAUTHENTICATED);
    }
}

#[tokio::test]
async fn v1_cookie_rules_and_auth_off() {
    let dir = TestDir::new("cookies");
    let file = auth_file_with_admin().await;
    save_auth(&dir, &file);
    let state = state(&dir).await;
    let session = state
        .auth()
        .sign_in("admin", PASSWORD, LOCALHOST)
        .await
        .expect("signs in");
    let cookie = format!("{SESSION_COOKIE}={}", session);

    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/connections",
        &[
            ("cookie", &cookie),
            ("origin", "https://evil.test"),
            ("content-type", "application/json"),
        ],
        Some(r#"{"host":"h","database":"d","user":"u"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        std::str::from_utf8(&bytes).expect("utf8"),
        "{\"error\":{\"code\":\"cross_origin\",\"message\":\"Requests from another site are not allowed.\"}}"
    );

    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/connections",
        &[("cookie", &cookie), ("content-type", "text/plain")],
        Some("{}"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        std::str::from_utf8(&bytes).expect("utf8"),
        "{\"error\":{\"code\":\"content_type\",\"message\":\"Send this request with Content-Type: application/json.\"}}"
    );

    let (status, _, _) = send(
        &state,
        Method::POST,
        "/api/v1/connections",
        &[
            ("cookie", &cookie),
            ("origin", "http://127.0.0.1:3333"),
            ("content-type", "application/json"),
        ],
        Some(r#"{"host":"h","database":"d","user":"u","aiAccess":"off"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, _, _) = send(
        &state,
        Method::GET,
        "/api/v1/connections",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // With auth off, a request without credentials is the local user; a bad
    // bearer still fails instead of falling back.
    let off_dir = TestDir::new("auth-off");
    let disabled = ApiState::new(ServerConfig {
        auth_enabled: false,
        ..support::server_config(off_dir.path().to_owned())
    })
    .await
    .expect("state builds");
    let (status, _, bytes) = send(&disabled, Method::GET, "/api/v1/connections", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(std::str::from_utf8(&bytes).expect("utf8"), "[]");
    let (status, _, bytes) = send(
        &disabled,
        Method::GET,
        "/api/v1/connections",
        &[("authorization", "Bearer powview_bad")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(std::str::from_utf8(&bytes).expect("utf8"), UNAUTHENTICATED);
}

#[tokio::test]
async fn v1_a_cross_site_request_without_credentials_is_refused_with_auth_off() {
    let dir = TestDir::new("cross-site-auth-off");
    let disabled = ApiState::new(ServerConfig {
        auth_enabled: false,
        ..support::server_config(dir.path().to_owned())
    })
    .await
    .expect("state builds");
    let (status, _, bytes) = send(
        &disabled,
        Method::POST,
        "/api/v1/connections",
        &[
            ("origin", "https://evil.test"),
            ("content-type", "application/json"),
        ],
        Some(r#"{"host":"h","database":"d","user":"u"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json_body(&bytes)["error"]["code"], "cross_origin");

    // The same request from the same site is the local user's, and it is allowed.
    let (status, _, _) = send(
        &disabled,
        Method::POST,
        "/api/v1/connections",
        &[
            ("origin", "http://127.0.0.1:3333"),
            ("content-type", "application/json"),
        ],
        Some(r#"{"host":"h","database":"d","user":"u"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
}
