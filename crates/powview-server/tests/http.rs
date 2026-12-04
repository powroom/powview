//! In-process checks of the Phase 5A router: middleware, the auth API, static
//! assets and the OpenAPI document. Every server uses its own temp data dir.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::routing::get;
use http_body_util::BodyExt;
use powview_core::auth;
use powview_core::auth_file::{self, AuthFile};
use powview_core::token::{self, CreateTokenOptions, Principal};
use powview_server::http::principal::Authenticated;
use powview_server::http::static_assets::{AssetTable, SourceFile, content_type_for};
use powview_server::{ApiError, ApiState, ServerConfig, build_router};
use serde_json::{Value, json};
use tower::ServiceExt;

const PASSWORD: &str = "correct horse battery";
const SESSION_COOKIE: &str = "powview_session";

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A temp data dir that removes itself, even when a test fails.
struct TestDir(PathBuf);

impl TestDir {
    fn new(name: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let path =
            std::env::temp_dir().join(format!("powview-http-{}-{id}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("temp dir creates");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn auth_path(&self) -> PathBuf {
        self.0.join("auth.json")
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A state on a fresh data dir. `configure` edits the settings before the state
/// is built.
async fn state_with(dir: &TestDir, configure: impl FnOnce(&mut ServerConfig)) -> ApiState {
    let mut config = ServerConfig::for_tests(dir.path().to_owned());
    configure(&mut config);
    ApiState::new(config).await.expect("state builds")
}

async fn new_state(dir: &TestDir) -> ApiState {
    state_with(dir, |_| {}).await
}

/// Writes an auth file into the temp dir before the state loads it.
fn seed_auth_file(dir: &TestDir, file: &AuthFile) {
    auth_file::save(&dir.auth_path(), file).expect("auth file saves");
}

/// A file with an admin, and optionally a token.
async fn admin_file(dir: &TestDir, with_token: bool) -> (AuthFile, Option<String>) {
    let mut file = AuthFile::fresh().expect("fresh auth file");
    let password = PASSWORD.to_owned();
    let mut setup = file.clone();
    file = tokio::task::spawn_blocking(move || {
        auth::setup_admin(&mut setup, "admin", &password).map(|()| setup)
    })
    .await
    .expect("task joins")
    .expect("admin is created");
    let token = if with_token {
        let created = token::create_token(&mut file, CreateTokenOptions::new("Agent"), now_ms())
            .expect("token creates");
        Some(created.token)
    } else {
        None
    };
    seed_auth_file(dir, &file);
    (file, token)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Runs one request with a default allowed Host.
async fn send(
    state: &ApiState,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(path);
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("host"))
    {
        builder = builder.header("host", "127.0.0.1:3333");
    }
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let request = builder
        .body(body.map_or_else(Body::empty, |text| Body::from(text.to_owned())))
        .expect("request builds");
    let response = build_router(state.clone())
        .oneshot(request)
        .await
        .expect("router is infallible");
    let status = response.status();
    let headers = response.headers().clone();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body reads")
        .to_bytes()
        .to_vec();
    (status, headers, body)
}

fn json_body(body: &[u8]) -> Value {
    serde_json::from_slice(body).expect("body is JSON")
}

fn header(headers: &HeaderMap, name: header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

fn local_key(file: &AuthFile) -> String {
    file.local_key.clone()
}

// ---------------------------------------------------------------------------
// Host allowlist
// ---------------------------------------------------------------------------

#[tokio::test]
async fn host_allowlist_matches_the_reference() {
    let dir = TestDir::new("host");
    let state = new_state(&dir).await;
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
        Some("text/plain;charset=utf-8")
    );
    assert_eq!(
        std::str::from_utf8(&body).expect("utf8"),
        "Forbidden: unknown host. Add it to POWVIEW_ALLOWED_HOSTS."
    );
    assert_eq!(
        header(&headers, header::CONTENT_LENGTH).as_deref(),
        Some("57")
    );

    // No Host at all is refused, like `(headers.get('host') ?? '')`.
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

// ---------------------------------------------------------------------------
// /api/auth/*
// ---------------------------------------------------------------------------

#[tokio::test]
async fn auth_state_before_and_after_setup() {
    let dir = TestDir::new("state");
    let state = new_state(&dir).await;
    let (status, headers, body) = send(&state, Method::GET, "/api/auth/state", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header(&headers, header::CONTENT_TYPE).as_deref(),
        Some("application/json;charset=utf-8")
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
async fn auth_endpoint_shapes_and_methods_match_the_reference() {
    let dir = TestDir::new("shape");
    let state = new_state(&dir).await;
    for (method, path, expected, allow, message) in [
        (
            Method::POST,
            "/api/auth/state",
            405,
            Some("GET"),
            "Use GET for this endpoint.",
        ),
        (
            Method::GET,
            "/api/auth/reset-password",
            405,
            Some("POST"),
            "Use POST for this endpoint.",
        ),
        (
            Method::GET,
            "/api/auth/nope",
            404,
            None,
            "No such auth endpoint.",
        ),
        (
            Method::POST,
            "/api/auth/login",
            404,
            None,
            "No such auth endpoint.",
        ),
        (
            Method::POST,
            "/api/auth/setup",
            404,
            None,
            "No such auth endpoint.",
        ),
        (
            Method::POST,
            "/api/auth/logout",
            404,
            None,
            "No such auth endpoint.",
        ),
        (
            Method::POST,
            "/api/auth/password",
            404,
            None,
            "No such auth endpoint.",
        ),
        (
            Method::GET,
            "/api/auth",
            404,
            None,
            "No such auth endpoint.",
        ),
        (
            Method::GET,
            "/api/auth/",
            404,
            None,
            "No such auth endpoint.",
        ),
    ] {
        let (status, headers, body) = send(&state, method.clone(), path, &[], None).await;
        assert_eq!(status.as_u16(), expected, "{method} {path}");
        assert_eq!(
            header(&headers, header::ALLOW).as_deref(),
            allow,
            "{method} {path}"
        );
        if allow.is_some() {
            assert_eq!(
                json_body(&body)["error"]["code"],
                Value::String("method_not_allowed".to_owned())
            );
        } else {
            assert_eq!(
                json_body(&body)["error"]["code"],
                Value::String("not_found".to_owned())
            );
        }
        assert_eq!(
            json_body(&body)["error"]["message"],
            Value::String(message.to_owned())
        );
    }

    for path in ["/api/auth//state", "/api/auth/state/", "/api/auth/%73tate"] {
        let (status, _, body) = send(&state, Method::GET, path, &[], None).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(json_body(&body)["setupRequired"], true, "{path}");
    }

    let (status, headers, body) = send(&state, Method::GET, "/api/auth/%zz", &[], None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.is_empty());
    assert_eq!(header(&headers, header::CONTENT_TYPE), None);
}

#[tokio::test]
async fn reset_password_checks_the_key_origin_and_body_in_order() {
    let dir = TestDir::new("reset-check");
    let (file, _) = admin_file(&dir, false).await;
    let key = local_key(&file);
    let state = new_state(&dir).await;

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
    assert_eq!(
        json_body(&body)["error"]["message"],
        "The request body is not valid JSON."
    );

    for (body_text, message) in [
        ("[1]", "Invalid input: expected object, received array"),
        (
            r#"{"password":5}"#,
            "password: Invalid input: expected string, received number",
        ),
        (
            "{}",
            "password: Invalid input: expected string, received undefined",
        ),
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
        assert_eq!(json_body(&body)["error"]["message"], message);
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
async fn reset_password_accepts_a_utf8_bom_like_request_text() {
    let dir = TestDir::new("reset-bom");
    let state = new_state(&dir).await;
    let file = auth_file::load(&dir.auth_path()).expect("auth loads");
    let key = local_key(&file);
    let body = format!("\u{feff}{}", r#"{"password":"correct horse battery"}"#);
    let (status, _, _) = send(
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
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn unknown_auth_endpoints_are_404_before_the_origin_check() {
    let dir = TestDir::new("auth-order");
    let state = new_state(&dir).await;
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
    let state = new_state(&dir).await;
    let file = auth_file::load(&dir.auth_path()).expect("auth loads");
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

    let saved = auth_file::load(&dir.auth_path()).expect("auth loads");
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
        config.admin_user = Some("  boss  ".to_owned());
    })
    .await;
    let file = auth_file::load(&dir.auth_path()).expect("auth loads");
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
    let saved = auth_file::load(&dir.auth_path()).expect("auth loads");
    assert_eq!(saved.admin.as_ref().expect("admin").username, "boss");
}

#[tokio::test]
async fn reset_password_rejects_an_invalid_env_username_only_when_creating() {
    let dir = TestDir::new("reset-bad-user");
    let state = state_with(&dir, |config| {
        config.admin_user = Some("   ".to_owned());
    })
    .await;
    let file = auth_file::load(&dir.auth_path()).expect("auth loads");
    let key = local_key(&file);
    let (status, _, body) = send(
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
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(&body)["error"]["message"],
        "Username must be 1-64 characters."
    );
    assert!(
        auth_file::load(&dir.auth_path())
            .expect("auth loads")
            .admin
            .is_none()
    );

    // With an admin present, the invalid name is irrelevant: the reset keeps it.
    let dir = TestDir::new("reset-bad-user-existing");
    let (_, _) = admin_file(&dir, false).await;
    let state = state_with(&dir, |config| {
        config.admin_user = Some("   ".to_owned());
    })
    .await;
    let file = auth_file::load(&dir.auth_path()).expect("auth loads");
    let key = local_key(&file);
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
}

#[tokio::test]
async fn reset_password_invalidates_old_sessions() {
    let dir = TestDir::new("reset-session");
    let (file, _) = admin_file(&dir, false).await;
    let key = local_key(&file);
    let state = new_state(&dir).await;
    let session = state
        .auth()
        .sign_in("admin", PASSWORD, "127.0.0.1")
        .await
        .expect("signs in");
    let cookie = format!("{SESSION_COOKIE}={}", session.token);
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
    let (file, _) = admin_file(&dir, false).await;
    let key = local_key(&file);
    let state = new_state(&dir).await;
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
            ("content-length", &(1024 * 1024 + 1).to_string()),
        ],
        Some("{}"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&body)["error"]["code"], "body_too_large");
}

// ---------------------------------------------------------------------------
// Auth service flows the browser server functions use
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sign_in_setup_and_password_change_follow_the_reference() {
    let dir = TestDir::new("flows");
    let (_, _) = admin_file(&dir, false).await;
    let state = new_state(&dir).await;

    let error = state
        .auth()
        .sign_in("admin", "wrong password", "198.51.100.20")
        .await
        .expect_err("wrong password");
    assert_eq!(error.to_string(), "Wrong username or password.");
    let error = state
        .auth()
        .sign_in("root", PASSWORD, "198.51.100.20")
        .await
        .expect_err("wrong user");
    assert_eq!(error.to_string(), "Wrong username or password.");

    let session = state
        .auth()
        .sign_in("admin", PASSWORD, "198.51.100.20")
        .await
        .expect("signs in");
    let auth_state = state.auth().state(Some(&session.token)).await;
    assert_eq!(auth_state.username.as_deref(), Some("admin"));
    assert!(auth_state.authenticated);

    let changed = state
        .auth()
        .change_own_password(Some(&session.token), PASSWORD, "another long password")
        .await
        .expect("changes");
    assert_ne!(changed.token, session.token);
    assert!(!state.auth().verify_session(Some(&session.token)).await);
    assert!(state.auth().verify_session(Some(&changed.token)).await);
    let old = state
        .auth()
        .sign_in("admin", PASSWORD, "198.51.100.20")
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
    let setup_state = new_state(&dir).await;
    let session = setup_state
        .auth()
        .set_up_first_admin("admin", PASSWORD)
        .await
        .expect("sets up");
    assert!(
        setup_state
            .auth()
            .verify_session(Some(&session.token))
            .await
    );
    assert!(!setup_state.auth().is_setup_required().await);
}

#[tokio::test]
async fn auth_off_marks_state_authenticated_and_refuses_sign_in() {
    let dir = TestDir::new("auth-off");
    let (_, _) = admin_file(&dir, false).await;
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
        .sign_in("admin", PASSWORD, "127.0.0.1")
        .await
        .expect_err("disabled");
    assert_eq!(
        error.to_string(),
        "Sign-in is turned off (POWVIEW_AUTH=off)."
    );
}

// ---------------------------------------------------------------------------
// Auth resolution
// ---------------------------------------------------------------------------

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
        builder = builder.header(*name, *value);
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
async fn authentication_uses_the_reference_priority() {
    let dir = TestDir::new("principal");
    let (file, token) = admin_file(&dir, true).await;
    let token = token.expect("token");
    let key = local_key(&file);
    let state = new_state(&dir).await;
    let session = state
        .auth()
        .sign_in("admin", PASSWORD, "127.0.0.1")
        .await
        .expect("signs in");
    let cookie = format!("{SESSION_COOKIE}={}", session.token);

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
}

#[tokio::test]
async fn mcp_local_key_becomes_an_agent_with_the_scope_header() {
    let dir = TestDir::new("principal-mcp");
    let (file, _) = admin_file(&dir, false).await;
    let key = local_key(&file);
    let state = new_state(&dir).await;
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
    let principal =
        powview_server::http::principal::authenticate_parts(&request_parts.headers, true, &state)
            .await
            .expect("authenticates")
            .expect("principal");
    match principal {
        Principal::Agent {
            scope, connections, ..
        } => {
            assert_eq!(scope, powview_core::auth_file::TokenScope::Read);
            assert_eq!(connections, powview_core::auth_file::TokenConnections::All);
        }
        Principal::User { .. } => panic!("local key on MCP must be an agent"),
    }

    request_parts
        .headers
        .insert("x-powview-agent-scope", "write".parse().expect("value"));
    let principal =
        powview_server::http::principal::authenticate_parts(&request_parts.headers, true, &state)
            .await
            .expect("authenticates")
            .expect("principal");
    assert!(matches!(
        principal,
        Principal::Agent {
            scope: powview_core::auth_file::TokenScope::Write,
            ..
        }
    ));
}

// ---------------------------------------------------------------------------
// Static assets and the SPA fallback
// ---------------------------------------------------------------------------

fn fixture_assets() -> Arc<AssetTable> {
    fn source(path: &str, bytes: &[u8]) -> SourceFile {
        SourceFile {
            path: path.to_owned(),
            bytes: bytes.to_vec(),
            content_type: content_type_for(path).to_owned(),
        }
    }
    Arc::new(AssetTable::from_sources(vec![
        source("index.html", b"<!doctype html><title>pow/view</title>"),
        source("assets/app.js", b"console.log(1)"),
        source("assets/app.js.br", b"brotli-bytes"),
        source("assets/app.js.gz", b"gzip-bytes"),
        source("assets/app.css", b"body{}"),
        source("favicon.ico", b"icon"),
        source("robots.txt", b"User-agent: *"),
        source("assets/app.js.map", b"{}"),
    ]))
}

async fn static_state(dir: &TestDir) -> ApiState {
    new_state(dir).await.with_assets(fixture_assets())
}

#[tokio::test]
async fn static_assets_use_the_reference_cache_and_encoding_rules() {
    let dir = TestDir::new("static");
    let state = static_state(&dir).await;

    let (status, headers, body) = send(&state, Method::GET, "/", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header(&headers, header::CONTENT_TYPE).as_deref(),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(header(&headers, header::CACHE_CONTROL), None);
    assert_eq!(header(&headers, header::VARY), None);
    assert_eq!(header(&headers, header::ETAG), None);
    assert_eq!(body, b"<!doctype html><title>pow/view</title>");

    let (status, _headers, body) = send(&state, Method::GET, "/login", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"<!doctype html><title>pow/view</title>");

    let (status, _headers, body) =
        send(&state, Method::GET, "/c/one/shop/t/public/users", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"<!doctype html><title>pow/view</title>");

    let (status, headers, body) = send(
        &state,
        Method::GET,
        "/assets/app.js",
        &[("accept-encoding", "gzip, br")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header(&headers, header::CONTENT_ENCODING).as_deref(),
        Some("br")
    );
    assert_eq!(
        header(&headers, header::CACHE_CONTROL).as_deref(),
        Some("public, max-age=31536000, immutable")
    );
    assert_eq!(body, b"brotli-bytes");

    let (_, headers, body) = send(
        &state,
        Method::GET,
        "/assets/app.js",
        &[("accept-encoding", "br;q=0, gzip")],
        None,
    )
    .await;
    assert_eq!(
        header(&headers, header::CONTENT_ENCODING).as_deref(),
        Some("gzip")
    );
    assert_eq!(body, b"gzip-bytes");

    let (_, _, body) = send(&state, Method::GET, "/assets/app.js", &[], None).await;
    assert_eq!(body, b"console.log(1)");

    let (status, headers, _) = send(
        &state,
        Method::GET,
        "/assets/app.js",
        &[("accept-encoding", "br")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let etag = header(&headers, header::ETAG).expect("etag");
    let (status, headers, body) = send(
        &state,
        Method::GET,
        "/assets/app.js",
        &[
            ("accept-encoding", "br"),
            ("if-none-match", &format!("W/{etag}")),
        ],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());
    assert_eq!(header(&headers, header::CONTENT_LENGTH), None);

    let (status, headers, body) = send(
        &state,
        Method::HEAD,
        "/assets/app.js",
        &[("accept-encoding", "gzip")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
    assert_eq!(
        header(&headers, header::CONTENT_LENGTH).as_deref(),
        Some("10")
    );
}

#[tokio::test]
async fn static_misses_and_api_misses_are_404s() {
    let dir = TestDir::new("static-miss");
    let state = static_state(&dir).await;

    for path in ["/assets/nope.js", "/app.js.map", "/assets/../index.html"] {
        let (status, headers, body) = send(&state, Method::GET, path, &[], None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(
            header(&headers, header::CONTENT_TYPE).as_deref(),
            Some("text/plain;charset=utf-8"),
            "{path}"
        );
        assert_eq!(
            header(&headers, header::CACHE_CONTROL).as_deref(),
            Some("no-cache")
        );
        assert_eq!(body, b"Not Found", "{path}");
    }

    let (status, _, body) = send(&state, Method::GET, "/api/nope", &[], None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json_body(&body)["error"]["code"], "not_found");

    // /mcp exists now: GET is 405 (the endpoint accepts POST only).
    let (status, headers, _) = send(&state, Method::GET, "/mcp", &[], None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(header(&headers, header::ALLOW).as_deref(), Some("POST"));

    let (status, headers, body) = send(&state, Method::GET, "/assets/%zz", &[], None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.is_empty());
    assert_eq!(header(&headers, header::CONTENT_TYPE), None);

    for path in ["/whatever", "/favicon.ico.bak"] {
        let (status, headers, body) = send(&state, Method::GET, path, &[], None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(
            header(&headers, header::CONTENT_TYPE).as_deref(),
            Some("text/html; charset=utf-8"),
            "{path}"
        );
        assert_eq!(body, b"<!doctype html><title>pow/view</title>", "{path}");
    }

    let (status, _, body) = send(&state, Method::GET, "/index.html", &[], None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, b"<!doctype html><title>pow/view</title>");

    let (status, headers, body) = send(&state, Method::HEAD, "/", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
    assert_eq!(
        header(&headers, header::CONTENT_LENGTH).as_deref(),
        Some("0")
    );

    let (status, _, body) = send(&state, Method::POST, "/", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"<!doctype html><title>pow/view</title>");
}

// ---------------------------------------------------------------------------
// Health and OpenAPI
// ---------------------------------------------------------------------------

#[tokio::test]
async fn health_and_openapi_are_served() {
    let dir = TestDir::new("docs");
    let state = new_state(&dir).await;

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

// ---------------------------------------------------------------------------
// Error redaction
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unexpected_errors_are_500s_and_redact_passwords() {
    let dir = TestDir::new("errors");
    let state = new_state(&dir).await;
    let router = Router::new()
        .route(
            "/boom",
            get(|| async {
                ApiError::Internal(
                    "could not connect to postgres://admin:hunter2@db:5432/app".to_owned(),
                )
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

// ---------------------------------------------------------------------------
// /api/v1 authentication gate
// ---------------------------------------------------------------------------

#[tokio::test]
async fn v1_answers_unauthenticated_requests_like_the_reference() {
    let dir = TestDir::new("v1-gate");
    let (file, token) = admin_file(&dir, true).await;
    let token = token.expect("token");
    let key = local_key(&file);
    let state = new_state(&dir).await;
    let session = state
        .auth()
        .sign_in("admin", PASSWORD, "127.0.0.1")
        .await
        .expect("signs in");
    let cookie = format!("{SESSION_COOKIE}={}", session.token);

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
        Some("application/json;charset=utf-8")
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

    // The document is registered before the splat route.
    let (status, _, body) = send(&state, Method::GET, "/api/v1/openapi.json", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["openapi"], "3.1.0");
}
