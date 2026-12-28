//! The auth API: the session state, setup, the local-key password reset, the sign-in service and the body checks.

use super::*;

#[tokio::test]
async fn auth_state_before_setup() {
    let dir = TestDir::new("state");
    let state = state(&dir).await;
    let (status, headers, body) = send(&state, Method::GET, "/api/auth/state", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header(&headers, header::CONTENT_TYPE).as_deref(),
        Some("application/json")
    );
    assert_eq!(
        json_body(&body),
        json!({
            "authEnabled": true,
            "setupRequired": true,
            "authenticated": false,
            "username": null
        })
    );
    assert_eq!(
        header(&headers, header::CONTENT_LENGTH).as_deref(),
        Some("79")
    );
    assert!(dir.auth_path().exists());
}

#[tokio::test]
async fn auth_endpoint_shapes_and_methods() {
    let dir = TestDir::new("shape");
    let state = state(&dir).await;

    // A wrong method is a 405 with the JSON error body and the Allow header axum
    // sets from the method router (GET also lists HEAD).
    for (method, path, allow) in [
        (Method::POST, "/api/auth/state", "GET,HEAD"),
        (Method::PUT, "/api/auth/state", "GET,HEAD"),
        (Method::GET, "/api/auth/reset-password", "POST"),
        (Method::DELETE, "/api/auth/reset-password", "POST"),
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
            json_body(&body),
            json!({
                "error": {
                    "code": "method_not_allowed",
                    "message": "Use one of the methods listed in Allow for this endpoint."
                }
            }),
            "{method} {path}"
        );
    }

    // Unknown names, the browser's session paths, the trailing-slash duplicates and
    // percent-encoded spellings are not auth routes: the shared JSON 404.
    for (method, path) in [
        (Method::GET, "/api/auth/nope"),
        (Method::POST, "/api/auth/login"),
        (Method::POST, "/api/auth/setup"),
        (Method::POST, "/api/auth/logout"),
        (Method::POST, "/api/auth/password"),
        (Method::GET, "/api/auth"),
        (Method::GET, "/api/auth/"),
        (Method::GET, "/api/auth//state"),
        (Method::GET, "/api/auth/state/"),
        (Method::GET, "/api/auth/%73tate"),
        (Method::GET, "/api/auth/%zz"),
    ] {
        let (status, headers, body) = send(&state, method.clone(), path, &[], None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}");
        assert_eq!(header(&headers, header::ALLOW), None, "{method} {path}");
        assert_eq!(
            json_body(&body)["error"]["code"],
            "not_found",
            "{method} {path}"
        );
        assert_eq!(
            json_body(&body)["error"]["message"],
            "No such endpoint.",
            "{method} {path}"
        );
    }
}

#[tokio::test]
async fn reset_password_checks_the_key_origin_and_body_in_order() {
    let dir = TestDir::new("reset-check");
    let (file, _) = seed_auth(&dir, false).await;
    let key = local_key(&file);
    let state = state(&dir).await;

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/auth/reset-password",
        &[("content-type", "application/json")],
        Some(r#"{"password":"another long password"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(json_body(&body)["error"]["code"], "unauthenticated");
    assert_eq!(
        json_body(&body)["error"]["message"],
        "The local key is required to reset the password."
    );

    let (status, _, _) = send(
        &state,
        Method::POST,
        "/api/auth/reset-password",
        &[
            ("x-powview-local-key", "wrong"),
            ("content-type", "application/json"),
        ],
        Some(r#"{"password":"another long password"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // The origin check runs before the local key check and the body.
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/auth/reset-password",
        &[
            ("x-powview-local-key", &key),
            ("origin", "https://evil.test"),
            ("content-type", "application/json"),
        ],
        Some(r#"{"password":"another long password"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json_body(&body)["error"]["code"], "cross_origin");

    // A session-cookie mutation must send application/json.
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/auth/reset-password",
        &[
            ("x-powview-local-key", &key),
            ("cookie", "powview_session=abc"),
            ("content-type", "text/plain"),
        ],
        Some(r#"{"password":"another long password"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&body)["error"]["code"], "content_type");

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/auth/reset-password",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some("{"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&body)["error"]["code"], "invalid_json");
    assert!(
        json_body(&body)["error"]["message"]
            .as_str()
            .expect("message")
            .starts_with("Failed to parse the request body as JSON"),
        "{}",
        String::from_utf8_lossy(&body)
    );

    for (body_text, message) in [
        (
            r#""text""#,
            "invalid type: string \"text\", expected a JSON object",
        ),
        (
            r#"{"password":5}"#,
            "invalid type: integer `5`, expected a string",
        ),
        ("{}", "missing field `password`"),
    ] {
        let (status, _, body) = send(
            &state,
            Method::POST,
            "/api/auth/reset-password",
            &[
                ("x-powview-local-key", &key),
                ("content-type", "application/json"),
            ],
            Some(body_text),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body_text}");
        assert_eq!(json_body(&body)["error"]["code"], "invalid_request");
        let text = json_body(&body)["error"]["message"]
            .as_str()
            .expect("message")
            .to_owned();
        assert!(text.contains(message), "{body_text}: {text}");
    }

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/auth/reset-password",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(r#"{"password":"short"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&body)["error"]["code"], "invalid_input");
    assert_eq!(
        json_body(&body)["error"]["message"],
        "Password must be at least 8 characters."
    );
}

#[tokio::test]
async fn reset_password_refuses_a_byte_order_mark_before_the_json() {
    let dir = TestDir::new("reset-bom");
    let state = state(&dir).await;
    let file = file::load(&dir.auth_path()).expect("auth loads");
    let key = local_key(&file);
    let body = format!("\u{feff}{}", r#"{"password":"correct horse battery"}"#);
    let (status, _, response) = send(
        &state,
        Method::POST,
        "/api/auth/reset-password",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(&body),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&response)["error"]["code"], "invalid_json");
    assert!(
        json_body(&response)["error"]["message"]
            .as_str()
            .expect("message")
            .starts_with("Failed to parse the request body as JSON"),
        "{}",
        String::from_utf8_lossy(&response)
    );
}

#[tokio::test]
async fn unknown_auth_endpoints_are_404_before_the_origin_check() {
    let dir = TestDir::new("auth-order");
    let state = state(&dir).await;
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/auth/nope",
        &[
            ("origin", "https://evil.test"),
            ("content-type", "application/json"),
        ],
        Some("{}"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json_body(&body)["error"]["code"], "not_found");
}

#[tokio::test]
async fn reset_password_creates_the_admin_and_state_follows() {
    let dir = TestDir::new("reset-ok");
    let state = state(&dir).await;
    let file = file::load(&dir.auth_path()).expect("auth loads");
    let key = local_key(&file);
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/auth/reset-password",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(r#"{"password":"correct horse battery","unknown":true}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body), json!({ "ok": true }));

    let saved = file::load(&dir.auth_path()).expect("auth loads");
    assert_eq!(saved.admin.as_ref().expect("admin").username, "admin");

    let (_, _, body) = send(&state, Method::GET, "/api/auth/state", &[], None).await;
    assert_eq!(
        json_body(&body),
        json!({
            "authEnabled": true,
            "setupRequired": false,
            "authenticated": false,
            "username": null
        })
    );
}

#[tokio::test]
async fn reset_password_with_env_admin_user_uses_the_configured_name() {
    let dir = TestDir::new("reset-user");
    let state = state_with(&dir, |config| {
        config.admin_user = "boss".to_owned();
    })
    .await;
    let file = file::load(&dir.auth_path()).expect("auth loads");
    let key = local_key(&file);
    let (status, _, _) = send(
        &state,
        Method::POST,
        "/api/auth/reset-password",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(r#"{"password":"correct horse battery"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let saved = file::load(&dir.auth_path()).expect("auth loads");
    assert_eq!(saved.admin.as_ref().expect("admin").username, "boss");
}

#[tokio::test]
async fn reset_password_invalidates_old_sessions() {
    let dir = TestDir::new("reset-session");
    let (file, _) = seed_auth(&dir, false).await;
    let key = local_key(&file);
    let state = state(&dir).await;
    let session = state
        .auth()
        .sign_in("admin", PASSWORD, LOCALHOST)
        .await
        .expect("signs in");
    let cookie = format!("{SESSION_COOKIE}={}", session);
    let (_, _, body) = send(
        &state,
        Method::GET,
        "/api/auth/state",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(json_body(&body)["authenticated"], true);

    let (status, _, _) = send(
        &state,
        Method::POST,
        "/api/auth/reset-password",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(r#"{"password":"another long password"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (_, _, body) = send(
        &state,
        Method::GET,
        "/api/auth/state",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(json_body(&body)["authenticated"], false);
}

#[tokio::test]
async fn bodies_over_one_megabyte_are_refused_before_reading() {
    let dir = TestDir::new("body-limit");
    let (file, _) = seed_auth(&dir, false).await;
    let key = local_key(&file);
    let state = state(&dir).await;
    let oversized = "a".repeat(1024 * 1024 + 1);
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/auth/reset-password",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(&oversized),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&body)["error"]["code"], "body_too_large");
    assert_eq!(
        json_body(&body)["error"]["message"],
        "The request body is larger than 1 MB."
    );

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/auth/reset-password",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
            ("content-length", &oversized.len().to_string()),
        ],
        Some(&oversized),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&body)["error"]["code"], "body_too_large");
}

#[tokio::test]
async fn sign_in_setup_and_password_change() {
    let dir = TestDir::new("flows");
    let (_, _) = seed_auth(&dir, false).await;
    let state = state(&dir).await;
    let address = IpAddr::from([198, 51, 100, 20]);

    let error = state
        .auth()
        .sign_in("admin", "wrong password", address)
        .await
        .expect_err("wrong password");
    assert_eq!(error.to_string(), "Wrong username or password.");
    let error = state
        .auth()
        .sign_in("root", PASSWORD, address)
        .await
        .expect_err("wrong user");
    assert_eq!(error.to_string(), "Wrong username or password.");

    let session = state
        .auth()
        .sign_in("admin", PASSWORD, address)
        .await
        .expect("signs in");
    let auth_state = state.auth().state(Some(&session));
    assert_eq!(auth_state.username.as_deref(), Some("admin"));
    assert!(auth_state.authenticated);

    let changed = state
        .auth()
        .change_own_password(Some(&session), PASSWORD, "another long password")
        .await
        .expect("changes");
    assert_ne!(changed, session);
    assert!(!state.auth().state(Some(&session)).authenticated);
    assert!(state.auth().state(Some(&changed)).authenticated);
    let old = state
        .auth()
        .sign_in("admin", PASSWORD, address)
        .await
        .expect_err("old password");
    assert_eq!(old.to_string(), "Wrong username or password.");

    // Setup refuses a second admin with the sign-in message.
    let error = state
        .auth()
        .set_up_first_admin("other", PASSWORD)
        .await
        .expect_err("already set up");
    assert_eq!(
        error.to_string(),
        "An admin account already exists. Sign in instead."
    );

    let dir = TestDir::new("flows-setup");
    let setup_state = support::state(&dir).await;
    let session = setup_state
        .auth()
        .set_up_first_admin("admin", PASSWORD)
        .await
        .expect("sets up");
    assert!(setup_state.auth().state(Some(&session)).authenticated);
    assert!(!setup_state.auth().state(None).setup_required);
}

#[tokio::test]
async fn auth_off_marks_state_authenticated_and_refuses_sign_in() {
    let dir = TestDir::new("auth-off");
    let (_, _) = seed_auth(&dir, false).await;
    let state = state_with(&dir, |config| config.auth_enabled = false).await;
    let (_, _, body) = send(&state, Method::GET, "/api/auth/state", &[], None).await;
    assert_eq!(
        json_body(&body),
        json!({
            "authEnabled": false,
            "setupRequired": false,
            "authenticated": true,
            "username": null
        })
    );
    let error = state
        .auth()
        .sign_in("admin", PASSWORD, LOCALHOST)
        .await
        .expect_err("disabled");
    assert_eq!(
        error.to_string(),
        "Sign-in is turned off (POWVIEW_AUTH=off)."
    );
}
