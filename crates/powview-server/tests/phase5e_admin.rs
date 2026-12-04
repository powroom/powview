//! Phase 5E: database admin, roles, explorer reads and saved views over HTTP.
//!
//! In-process router tests (auth, routing, validation messages) run always;
//! the live tests need `POWVIEW_TEST_DATABASE_URL` and a PostgreSQL server.
//!
//! ```text
//! POWVIEW_TEST_DATABASE_URL=postgres://demo:demo@127.0.0.1:55473/shop \
//!   cargo test -p powview-server --test phase5e_admin
//! ```

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use powview_core::auth;
use powview_core::auth_file::{self, AuthFile, TokenConnections, TokenScope};
use powview_core::token::{self, CreateTokenOptions, TokenExpiry};
use powview_server::{ApiState, ServerConfig, build_router};
use serde_json::Value;
use tower::ServiceExt;

const PASSWORD: &str = "correct horse battery";
const LOCAL_KEY: &str = "x-powview-local-key";

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);
static ENV_LOCK: Mutex<()> = Mutex::new(());

/// A temp data dir that removes itself, even when a test fails.
struct TestDir(PathBuf);

impl TestDir {
    fn new(name: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let path =
            std::env::temp_dir().join(format!("powview-5e-{}-{id}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("temp dir creates");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Points `POWVIEW_DATA_DIR` (and any extra variables) at the test folder and
/// restores them at the end. The lock keeps the process-global environment
/// stable for the whole test.
struct EnvLock {
    _guard: MutexGuard<'static, ()>,
    restore: Vec<(&'static str, Option<String>)>,
}

impl EnvLock {
    fn set(pairs: &[(&'static str, &str)]) -> Self {
        let guard = ENV_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let mut restore = Vec::new();
        for (key, value) in pairs {
            restore.push((*key, std::env::var(key).ok()));
            // SAFETY: tests in this binary serialize environment writes with
            // `ENV_LOCK`, and no other thread reads these variables here.
            unsafe { std::env::set_var(key, value) };
        }
        Self {
            _guard: guard,
            restore,
        }
    }

    fn for_dir(dir: &TestDir) -> Self {
        let path = dir.path().to_string_lossy().into_owned();
        Self::set(&[("POWVIEW_DATA_DIR", &path)])
    }

    /// Sets more variables while already holding the lock (a second `set`
    /// would wait for this guard forever).
    fn also(&mut self, pairs: &[(&'static str, &str)]) {
        for (key, value) in pairs {
            self.restore.push((*key, std::env::var(key).ok()));
            // SAFETY: the guard is held; see `EnvLock::set`.
            unsafe { std::env::set_var(key, value) };
        }
    }
}

impl Drop for EnvLock {
    fn drop(&mut self) {
        for (key, value) in self.restore.drain(..).rev() {
            // SAFETY: see `EnvLock::set`; the guard is still held.
            unsafe {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

async fn state_for(dir: &TestDir) -> ApiState {
    ApiState::new(ServerConfig::for_tests(dir.path().to_owned()))
        .await
        .expect("state builds")
}

async fn auth_file_with_admin() -> AuthFile {
    tokio::task::spawn_blocking(|| {
        let mut file = AuthFile::fresh().expect("fresh auth file");
        auth::setup_admin(&mut file, "admin", PASSWORD).expect("admin is created");
        file
    })
    .await
    .expect("task joins")
}

fn save_auth(dir: &TestDir, file: &AuthFile) {
    auth_file::save(&dir.path().join("auth.json"), file).expect("auth file saves");
}

fn local_key(file: &AuthFile) -> String {
    file.local_key.clone()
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

fn authed(key: &str) -> Vec<(&str, &str)> {
    vec![(LOCAL_KEY, key), ("content-type", "application/json")]
}

fn error_body(body: &[u8]) -> (String, String) {
    let value = json_body(body);
    (
        value["error"]["code"].as_str().expect("code").to_owned(),
        value["error"]["message"]
            .as_str()
            .expect("message")
            .to_owned(),
    )
}

// ---------------------------------------------------------------------------
// Auth: every new route needs a signed-in user; tokens do not count.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn browser_routes_need_a_session() {
    let dir = TestDir::new("auth");
    let _env = EnvLock::for_dir(&dir);
    let file = auth_file_with_admin().await;
    save_auth(&dir, &file);
    let state = state_for(&dir).await;

    // No credentials anywhere: 401.
    for (method, path, body) in [
        (Method::GET, "/api/databases?connectionId=c1", None),
        (Method::GET, "/api/databases/all?connectionId=c1", None),
        (
            Method::GET,
            "/api/databases/create-options?connectionId=c1",
            None,
        ),
        (
            Method::GET,
            "/api/databases/server-info?connectionId=c1&database=shop",
            None,
        ),
        (
            Method::GET,
            "/api/databases/shop/overview?connectionId=c1",
            None,
        ),
        (
            Method::POST,
            "/api/databases",
            Some(r#"{"connectionId":"c1","draft":{}}"#),
        ),
        (
            Method::PUT,
            "/api/databases/shop",
            Some(r#"{"connectionId":"c1"}"#),
        ),
        (
            Method::DELETE,
            "/api/databases/shop",
            Some(r#"{"connectionId":"c1","force":false}"#),
        ),
        (Method::GET, "/api/roles?connectionId=c1", None),
        (Method::GET, "/api/roles/names?connectionId=c1", None),
        (Method::POST, "/api/roles", Some(r#"{"connectionId":"c1"}"#)),
        (
            Method::PUT,
            "/api/roles/app",
            Some(r#"{"connectionId":"c1"}"#),
        ),
        (
            Method::DELETE,
            "/api/roles/app",
            Some(r#"{"connectionId":"c1"}"#),
        ),
        (
            Method::GET,
            "/api/roles/app/privileges?connectionId=c1&database=shop",
            None,
        ),
        (
            Method::POST,
            "/api/roles/app/privileges",
            Some(r#"{"connectionId":"c1"}"#),
        ),
        (
            Method::GET,
            "/api/explorer/schemas?connectionId=c1&database=shop",
            None,
        ),
        (
            Method::GET,
            "/api/explorer/relations?connectionId=c1&database=shop",
            None,
        ),
        (
            Method::POST,
            "/api/explorer/reference-labels",
            Some(r#"{"connectionId":"c1"}"#),
        ),
        (
            Method::GET,
            "/api/explorer/diagram?connectionId=c1&database=shop&schema=public",
            None,
        ),
        (Method::GET, "/api/saved/queries?connectionId=c1", None),
        (
            Method::POST,
            "/api/saved/queries",
            Some(r#"{"name":"Q","sql":"select 1"}"#),
        ),
        (Method::PUT, "/api/saved/queries/abcd1234", Some("{}")),
        (Method::DELETE, "/api/saved/queries/abcd1234", None),
        (
            Method::GET,
            "/api/saved/views?connectionId=c1&database=d&schema=s&table=t",
            None,
        ),
        (
            Method::GET,
            "/api/saved/views/for-database?connectionId=c1&database=shop",
            None,
        ),
        (
            Method::POST,
            "/api/saved/views",
            Some(r#"{"connectionId":"c1"}"#),
        ),
        (Method::PUT, "/api/saved/views/abcd1234", Some("{}")),
        (Method::DELETE, "/api/saved/views/abcd1234", None),
        (Method::GET, "/api/export/database/status", None),
    ] {
        let (status, _, body) = send(&state, method.clone(), path, &[], body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
        let (code, _) = error_body(&body);
        assert_eq!(code, "unauthenticated", "{method} {path}");
    }
}

#[tokio::test]
async fn api_tokens_are_not_credentials_on_browser_routes() {
    let dir = TestDir::new("token-rejected");
    let _env = EnvLock::for_dir(&dir);
    let mut file = auth_file_with_admin().await;
    let created = token::create_token(
        &mut file,
        CreateTokenOptions {
            name: "t".to_owned(),
            scope: TokenScope::Read,
            connections: TokenConnections::All,
            expires_in_days: TokenExpiry::Default,
        },
        0,
    )
    .expect("token creates");
    save_auth(&dir, &file);
    let state = state_for(&dir).await;
    let bearer = format!("Bearer {}", created.token);

    // A valid API token is still not a browser credential.
    for (method, path) in [
        (Method::GET, "/api/databases?connectionId=c1"),
        (Method::POST, "/api/roles"),
        (
            Method::GET,
            "/api/explorer/schemas?connectionId=c1&database=shop",
        ),
        (Method::GET, "/api/saved/queries?connectionId=c1"),
        (Method::GET, "/api/export/database/status"),
    ] {
        let (status, _, _) = send(
            &state,
            method.clone(),
            path,
            &[("authorization", bearer.as_str())],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
    }
}

// ---------------------------------------------------------------------------
// Method routing and unknown endpoints.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn method_routing_matches_the_reference() {
    let dir = TestDir::new("methods");
    let _env = EnvLock::for_dir(&dir);
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state_for(&dir).await;
    let auth = authed(&key);

    // Wrong method on a known shape: 405 with the exact Allow list.
    for (method, path, allow) in [
        (Method::PUT, "/api/databases", "GET, POST"),
        (Method::POST, "/api/databases/all?connectionId=c", "GET"),
        (
            Method::POST,
            "/api/databases/shop/overview?connectionId=c",
            "GET",
        ),
        (Method::GET, "/api/roles/app", "PUT, DELETE"),
        (Method::DELETE, "/api/roles", "GET, POST"),
        (Method::PUT, "/api/roles/app/privileges", "GET, POST"),
        (Method::GET, "/api/saved/queries/abcd1234", "PUT, DELETE"),
        (Method::POST, "/api/saved/views/for-database", "GET"),
        (Method::GET, "/api/explorer/reference-labels", "POST"),
        (Method::POST, "/api/explorer/diagram", "GET"),
    ] {
        let (status, headers, _) = send(&state, method.clone(), path, &auth, None).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{method} {path}");
        assert_eq!(
            headers
                .get(header::ALLOW)
                .and_then(|value| value.to_str().ok()),
            Some(allow),
            "{method} {path}"
        );
    }

    // Unknown endpoints: the reference's 404 shape.
    // A doubled slash collapses like the sibling routes: "overview" is a
    // database name here, so GET is 405.
    let (status, headers, _) =
        send(&state, Method::GET, "/api/databases//overview", &auth, None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        headers
            .get(header::ALLOW)
            .and_then(|value| value.to_str().ok()),
        Some("PUT, DELETE")
    );

    for path in [
        "/api/databases/shop/owner",
        "/api/roles/app/groups",
        "/api/explorer/nope",
        "/api/saved/queries/abcd/extra",
        "/api/saved/views/for-database/extra",
    ] {
        let (status, _, body) = send(&state, Method::GET, path, &auth, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        let (code, message) = error_body(&body);
        assert_eq!(code, "not_found", "{path}");
        assert!(message.ends_with("endpoint."), "{path}: {message}");
    }

    // A malformed escape is the reference's empty 400.
    let (status, _, body) = send(&state, Method::GET, "/api/databases/%zz", &auth, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.is_empty());
}

// ---------------------------------------------------------------------------
// Validation: exact reference messages.
// ---------------------------------------------------------------------------

async fn bad_request(
    state: &ApiState,
    key: &str,
    method: Method,
    path: &str,
    body: Option<&str>,
) -> String {
    let (status, _, bytes) = send(state, method, path, &authed(key), body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
    let (code, message) = error_body(&bytes);
    assert_eq!(code, "invalid_request", "{path}");
    message
}

#[tokio::test]
async fn database_validation_matches_the_reference() {
    let dir = TestDir::new("db-validation");
    let _env = EnvLock::for_dir(&dir);
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state_for(&dir).await;

    // Missing and mistyped top-level fields.
    assert_eq!(
        bad_request(&state, &key, Method::POST, "/api/databases", Some("{}")).await,
        "connectionId: Invalid input: expected string, received undefined"
    );
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::POST,
            "/api/databases",
            Some(r#"{"connectionId":"c"}"#),
        )
        .await,
        "draft: Invalid input: expected object, received undefined"
    );
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::POST,
            "/api/databases",
            Some(r#"{"connectionId":"c","draft":{"owner":null,"template":null,"encoding":null,"localeProvider":null,"locale":null,"lcCollate":null,"lcCtype":null,"icuLocale":null,"icuRules":null,"builtinLocale":null,"collationVersion":null,"tablespace":null,"strategy":null,"allowConnections":true,"connectionLimit":null,"isTemplate":false,"oid":null,"comment":null,"settings":[]}}"#),
        )
        .await,
        "draft.name: Invalid input: expected string, received undefined"
    );
    // A name of 201 characters is too long.
    let long = format!(
        r#"{{"connectionId":"c","draft":{{"name":"{}","owner":null,"template":null,"encoding":null,"localeProvider":null,"locale":null,"lcCollate":null,"lcCtype":null,"icuLocale":null,"icuRules":null,"builtinLocale":null,"collationVersion":null,"tablespace":null,"strategy":null,"allowConnections":true,"connectionLimit":null,"isTemplate":false,"oid":null,"comment":null,"settings":[]}}}}"#,
        "x".repeat(201)
    );
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::POST,
            "/api/databases",
            Some(long.as_str())
        )
        .await,
        "draft.name: Too big: expected string to have <=200 characters"
    );
    // A non-string owner.
    let owner = r#"{"connectionId":"c","draft":{"name":"n","owner":5,"template":null,"encoding":null,"localeProvider":null,"locale":null,"lcCollate":null,"lcCtype":null,"icuLocale":null,"icuRules":null,"builtinLocale":null,"collationVersion":null,"tablespace":null,"strategy":null,"allowConnections":true,"connectionLimit":null,"isTemplate":false,"oid":null,"comment":null,"settings":[]}}"#;
    assert_eq!(
        bad_request(&state, &key, Method::POST, "/api/databases", Some(owner)).await,
        "draft.owner: Invalid input: expected string, received number"
    );
    // Unknown enum values.
    let clean_owner = owner.replace(r#""owner":5"#, r#""owner":null"#);
    let strategy = clean_owner.replace(r#""strategy":null"#, r#""strategy":"zip""#);
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::POST,
            "/api/databases",
            Some(strategy.as_str())
        )
        .await,
        "draft.strategy: Invalid option: expected one of \"wal_log\"|\"file_copy\""
    );
    // A missing nullable enum runs the enum check, like the reference.
    let no_provider = clean_owner.replace(r#""localeProvider":null,"#, "");
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::POST,
            "/api/databases",
            Some(no_provider.as_str())
        )
        .await,
        "draft.localeProvider: Invalid option: expected one of \"libc\"|\"icu\"|\"builtin\""
    );
    // Settings: the custom length message wins over element errors only when
    // every element is valid; an invalid element is reported first.
    let many = format!(
        r#"{{"connectionId":"c","draft":{{"name":"n","owner":null,"template":null,"encoding":null,"localeProvider":null,"locale":null,"lcCollate":null,"lcCtype":null,"icuLocale":null,"icuRules":null,"builtinLocale":null,"collationVersion":null,"tablespace":null,"strategy":null,"allowConnections":true,"connectionLimit":null,"isTemplate":false,"oid":null,"comment":null,"settings":[{}]}}}}"#,
        (0..101)
            .map(|_| r#"{"name":"a","value":"b"}"#)
            .collect::<Vec<_>>()
            .join(",")
    );
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::POST,
            "/api/databases",
            Some(many.as_str())
        )
        .await,
        "draft.settings: Too many settings (max 100)."
    );
    let bad_setting = many.replacen(
        r#"{"name":"a","value":"b"}"#,
        r#"{"name":5,"value":"b"}"#,
        1,
    );
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::POST,
            "/api/databases",
            Some(bad_setting.as_str())
        )
        .await,
        "draft.settings.0.name: Invalid input: expected string, received number"
    );
    // Union limits: bounds pass through, type failures do not.
    for (limit, message) in [
        (
            "-2147483649",
            "draft.connectionLimit: Too small: expected number to be >=-2147483648",
        ),
        (
            "2147483648",
            "draft.connectionLimit: Too big: expected number to be <=2147483647",
        ),
        ("1.5", "draft.connectionLimit: Invalid input"),
        ("\"5\"", "draft.connectionLimit: Invalid input"),
    ] {
        let body = format!(
            r#"{{"connectionId":"c","draft":{{"name":"n","owner":null,"template":null,"encoding":null,"localeProvider":null,"locale":null,"lcCollate":null,"lcCtype":null,"icuLocale":null,"icuRules":null,"builtinLocale":null,"collationVersion":null,"tablespace":null,"strategy":null,"allowConnections":true,"connectionLimit":{limit},"isTemplate":false,"oid":null,"comment":null,"settings":[]}}}}"#
        );
        assert_eq!(
            bad_request(
                &state,
                &key,
                Method::POST,
                "/api/databases",
                Some(body.as_str())
            )
            .await,
            message,
            "limit {limit}"
        );
    }
    // OID bounds.
    for (oid, message) in [
        (
            "4294967296",
            "draft.oid: Too big: expected number to be <=4294967295",
        ),
        ("1.5", "draft.oid: Invalid input"),
    ] {
        let body = format!(
            r#"{{"connectionId":"c","draft":{{"name":"n","owner":null,"template":null,"encoding":null,"localeProvider":null,"locale":null,"lcCollate":null,"lcCtype":null,"icuLocale":null,"icuRules":null,"builtinLocale":null,"collationVersion":null,"tablespace":null,"strategy":null,"allowConnections":true,"connectionLimit":null,"isTemplate":false,"oid":{oid},"comment":null,"settings":[]}}}}"#
        );
        assert_eq!(
            bad_request(
                &state,
                &key,
                Method::POST,
                "/api/databases",
                Some(body.as_str())
            )
            .await,
            message,
            "oid {oid}"
        );
    }
    // A missing boolean is undefined, not false.
    let no_allow = clean_owner.replace(r#""allowConnections":true,"#, "");
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::POST,
            "/api/databases",
            Some(no_allow.as_str())
        )
        .await,
        "draft.allowConnections: Invalid input: expected boolean, received undefined"
    );

    // Alter: the union and owner messages.
    let alter = |desired: &str| format!(r#"{{"connectionId":"c","desired":{desired}}}"#);
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::PUT,
            "/api/databases/shop",
            Some(alter(r#"{"name":"n","owner":"  ","comment":null,"connectionLimit":null,"allowConnections":true,"settings":[]}"#).as_str()),
        )
        .await,
        "desired.owner: Owner is required."
    );
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::PUT,
            "/api/databases/shop",
            Some(alter(r#"{"name":"n","owner":"o","comment":null,"connectionLimit":-2,"allowConnections":true,"settings":[]}"#).as_str()),
        )
        .await,
        "desired.connectionLimit: Too small: expected number to be >=-1"
    );
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::PUT,
            "/api/databases/shop",
            Some(alter(r#"{"name":"n","owner":"o","comment":null,"connectionLimit":1.5,"allowConnections":true,"settings":[]}"#).as_str()),
        )
        .await,
        "desired.connectionLimit: Invalid input"
    );
    // Alter settings over the default cap.
    let many_settings = format!(
        "[{}]",
        (0..501)
            .map(|_| r#"{"name":"a","value":"b"}"#)
            .collect::<Vec<_>>()
            .join(",")
    );
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::PUT,
            "/api/databases/shop",
            Some(alter(&format!(
                r#"{{"name":"n","owner":"o","comment":null,"connectionLimit":null,"allowConnections":true,"settings":{many_settings}}}"#
            )).as_str()),
        )
        .await,
        "desired.settings: Too big: expected array to have <=500 items"
    );

    // Drop needs a boolean force.
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::DELETE,
            "/api/databases/shop",
            Some(r#"{"connectionId":"c"}"#),
        )
        .await,
        "force: Invalid input: expected boolean, received undefined"
    );
}

#[tokio::test]
async fn role_validation_matches_the_reference() {
    let dir = TestDir::new("role-validation");
    let _env = EnvLock::for_dir(&dir);
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state_for(&dir).await;

    fn draft(body: &str) -> String {
        format!(r#"{{"connectionId":"c","draft":{body}}}"#)
    }
    // Missing and mistyped top-level fields.
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::POST,
            "/api/roles",
            Some(r#"{"connectionId":"c"}"#),
        )
        .await,
        "draft: Invalid input: expected object, received undefined"
    );
    // memberOf: an invalid element beats the length check.
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::POST,
            "/api/roles",
            Some(
                draft(r#"{"name":"r","canLogin":true,"password":null,"superuser":false,"createDb":false,"createRole":false,"inherit":true,"replication":false,"bypassRls":false,"connectionLimit":null,"validUntil":null,"memberOf":["g",5],"comment":null,"settings":[]}"#).as_str(),
            ),
        )
        .await,
        "draft.memberOf.1: Invalid input: expected string, received number"
    );
    let many_groups = format!(
        "[{}]",
        (0..501).map(|_| r#""g""#).collect::<Vec<_>>().join(",")
    );
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::POST,
            "/api/roles",
            Some(
                draft(&format!(
                    r#"{{"name":"r","canLogin":true,"password":null,"superuser":false,"createDb":false,"createRole":false,"inherit":true,"replication":false,"bypassRls":false,"connectionLimit":null,"validUntil":null,"memberOf":{many_groups},"comment":null,"settings":[]}}"#
                ))
                .as_str(),
            ),
        )
        .await,
        "draft.memberOf: Too big: expected array to have <=500 items"
    );
    // Connection-limit bounds are the full int32 range here.
    for (limit, message) in [
        (
            "-2147483649",
            "draft.connectionLimit: Too small: expected number to be >=-2147483648",
        ),
        (
            "2147483648",
            "draft.connectionLimit: Too big: expected number to be <=2147483647",
        ),
        ("1.5", "draft.connectionLimit: Invalid input"),
    ] {
        let body = draft(&format!(
            r#"{{"name":"r","canLogin":true,"password":null,"superuser":false,"createDb":false,"createRole":false,"inherit":true,"replication":false,"bypassRls":false,"connectionLimit":{limit},"validUntil":null,"memberOf":[],"comment":null,"settings":[]}}"#
        ));
        assert_eq!(
            bad_request(
                &state,
                &key,
                Method::POST,
                "/api/roles",
                Some(body.as_str())
            )
            .await,
            message,
            "limit {limit}"
        );
    }
    // An over-long expiry is the validator's message.
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::POST,
            "/api/roles",
            Some(
                draft(&format!(
                    r#"{{"name":"r","canLogin":true,"password":null,"superuser":false,"createDb":false,"createRole":false,"inherit":true,"replication":false,"bypassRls":false,"connectionLimit":null,"validUntil":"{}","memberOf":[],"comment":null,"settings":[]}}"#,
                    "x".repeat(65)
                ))
                .as_str(),
            ),
        )
        .await,
        "draft.validUntil: Too big: expected string to have <=64 characters"
    );
}

#[tokio::test]
async fn saved_validation_matches_the_reference() {
    let dir = TestDir::new("saved-validation");
    let _env = EnvLock::for_dir(&dir);
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state_for(&dir).await;

    // Missing and mistyped create fields.
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::POST,
            "/api/saved/queries",
            Some(r#"{"sql":"select 1","connectionId":null,"database":null}"#),
        )
        .await,
        "name: Invalid input: expected string, received undefined"
    );
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::POST,
            "/api/saved/queries",
            Some(r#"{"name":"  ","sql":"select 1","connectionId":null,"database":null}"#),
        )
        .await,
        "name: Name is required."
    );
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::POST,
            "/api/saved/queries",
            Some(&format!(
                r#"{{"name":"{}","sql":"select 1","connectionId":null,"database":null}}"#,
                "x".repeat(121)
            )),
        )
        .await,
        "name: Name must be 120 characters or fewer."
    );
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::POST,
            "/api/saved/queries",
            Some(r#"{"name":"Q","sql":5,"connectionId":null,"database":null}"#),
        )
        .await,
        "sql: Invalid input: expected string, received number"
    );
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::POST,
            "/api/saved/queries",
            Some(r#"{"name":"Q","sql":"select 1","connectionId":5,"database":null}"#),
        )
        .await,
        "connectionId: Invalid input: expected string, received number"
    );
    // Patch: absent keeps, null clears, anything else must be a string.
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::PUT,
            "/api/saved/queries/abc",
            Some(r#"{"patch":{"name":5}}"#),
        )
        .await,
        "patch.name: Invalid input: expected string, received number"
    );
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::PUT,
            "/api/saved/queries/abc",
            Some(r#"{"id":"abc"}"#),
        )
        .await,
        "patch: Invalid input: expected object, received undefined"
    );
    // Views: state limits with the reference's custom messages.
    let view = |state_json: &str| {
        format!(
            r#"{{"connectionId":"c","database":"d","schema":"s","table":"t","name":"V","state":{state_json}}}"#
        )
    };
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::POST,
            "/api/saved/views",
            Some(view(r#"{"sort":[],"filters":[],"q":null,"hiddenColumns":[]}"#).as_str()),
        )
        .await,
        "state.where: Invalid input: expected string, received undefined"
    );
    let sorts = format!(
        "[{}]",
        (0..21)
            .map(|_| r#"{"column":"c","direction":"asc"}"#)
            .collect::<Vec<_>>()
            .join(",")
    );
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::POST,
            "/api/saved/views",
            Some(
                view(&format!(
                    r#"{{"sort":{sorts},"filters":[],"where":null,"q":null,"hiddenColumns":[]}}"#
                ))
                .as_str(),
            ),
        )
        .await,
        "state.sort: Too many sort columns (max 20)."
    );
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::POST,
            "/api/saved/views",
            Some(
                view(r#"{"sort":[{"column":"c","direction":"up"}],"filters":[],"where":null,"q":null,"hiddenColumns":[]}"#)
                    .as_str(),
            ),
        )
        .await,
        "state.sort.0.direction: Invalid option: expected one of \"asc\"|\"desc\""
    );
    // Unknown view ids are 404.
    let (status, _, _) = send(
        &state,
        Method::DELETE,
        "/api/saved/views/01234567",
        &authed(&key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = send(
        &state,
        Method::DELETE,
        "/api/saved/queries/01234567",
        &authed(&key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn explorer_validation_matches_the_reference() {
    let dir = TestDir::new("explorer-validation");
    let _env = EnvLock::for_dir(&dir);
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state_for(&dir).await;

    // Missing query params read like missing object fields.
    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/explorer/schemas?database=shop",
        &authed(&key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error_body(&body),
        (
            "invalid_request".to_owned(),
            "connectionId: Invalid input: expected string, received undefined".to_owned()
        )
    );
    // Numbers validate like deserialized JSON numbers.
    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/explorer/lookup-references?connectionId=c&database=d&schema=s&table=t&column=c&search=x&limit=abc",
        &authed(&key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error_body(&body),
        (
            "invalid_request".to_owned(),
            "limit: Invalid input: expected number, received string".to_owned()
        )
    );
    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/explorer/lookup-references?connectionId=c&database=d&schema=s&table=t&column=c&search=x&limit=0",
        &authed(&key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error_body(&body),
        (
            "invalid_request".to_owned(),
            "limit: Too small: expected number to be >=1".to_owned()
        )
    );
    // A missing enum reports the enum's options, like the reference.
    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/explorer/object-definition?connectionId=c&database=d&oid=1",
        &authed(&key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error_body(&body),
        (
            "invalid_request".to_owned(),
            "kind: Invalid option: expected one of \"function\"|\"type\"".to_owned()
        )
    );
}

// ---------------------------------------------------------------------------
// Live PostgreSQL.
// ---------------------------------------------------------------------------

fn test_url() -> Option<String> {
    std::env::var("POWVIEW_TEST_DATABASE_URL").ok()
}

fn unique(tag: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let index = NEXT.fetch_add(1, Ordering::SeqCst);
    format!("p5e_{tag}_{}_{index}", std::process::id())
}

async fn seed_connection(state: &ApiState, key: &str, name: &str, read_only: bool) -> Value {
    let (status, _, body) = send(
        state,
        Method::POST,
        "/api/connections",
        &authed(key),
        Some(&format!(
            r#"{{"name":"{name}","color":"blue","host":"{host}","port":{port},"database":"{db}","user":"{user}","password":"{pw}","ssl":"disable","readOnly":{ro}}}"#,
            host = test_host(),
            port = test_port(),
            db = test_database(),
            user = test_user(),
            pw = test_password(),
            ro = read_only,
        )),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{name}: {}",
        String::from_utf8_lossy(&body)
    );
    json_body(&body)
}

fn test_host() -> String {
    test_url_parts().0
}
fn test_port() -> u16 {
    test_url_parts().1
}
fn test_database() -> String {
    test_url_parts().2
}
fn test_user() -> String {
    test_url_parts().3
}
fn test_password() -> String {
    test_url_parts().4
}

fn test_url_parts() -> (String, u16, String, String, String) {
    let url = test_url().expect("POWVIEW_TEST_DATABASE_URL");
    let parsed = powview_core::store::parse_connection_url(&url).expect("test URL parses");
    (
        parsed.host,
        parsed.port,
        parsed.database,
        parsed.user,
        parsed.password,
    )
}

#[tokio::test]
async fn databases_crud_against_live_postgres() {
    let Some(_) = test_url() else {
        return;
    };
    let dir = TestDir::new("db-crud");
    let _env = EnvLock::for_dir(&dir);
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state_for(&dir).await;
    let auth = authed(&key);
    let created = seed_connection(&state, &key, "live", false).await;
    let connection_id = created["id"].as_str().expect("id").to_owned();

    // Create with options: owner, comment, limit.
    let name = unique("db");
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/databases",
        &auth,
        Some(&format!(
            r#"{{"connectionId":"{connection_id}","draft":{{"name":"{name}","owner":"demo","template":null,"encoding":null,"localeProvider":null,"locale":null,"lcCollate":null,"lcCtype":null,"icuLocale":null,"icuRules":null,"builtinLocale":null,"collationVersion":null,"tablespace":null,"strategy":null,"allowConnections":true,"connectionLimit":7,"isTemplate":false,"oid":null,"comment":"A shop","settings":[]}}}}"#
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let created_db = json_body(&body);
    assert_eq!(created_db["ok"], true);
    assert!(created_db["ran"].as_u64().expect("ran") >= 2);

    // The new database is listed, with its options and create options intact.
    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!("/api/databases?connectionId={connection_id}"),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let databases = json_body(&body);
    let found = databases
        .as_array()
        .expect("array")
        .iter()
        .find(|database| database["name"] == name)
        .expect("created database is listed")
        .clone();
    assert_eq!(found["owner"], "demo");
    assert_eq!(found["connectionLimit"], 7);
    assert_eq!(found["comment"], "A shop");

    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!("/api/databases/create-options?connectionId={connection_id}"),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let options = json_body(&body);
    assert!(options["versionNum"].as_i64().expect("version") >= 170000);
    assert!(
        !options["encodings"]
            .as_array()
            .expect("encodings")
            .is_empty()
    );

    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!("/api/databases/server-info?connectionId={connection_id}&database=shop"),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !json_body(&body)["version"]
            .as_str()
            .expect("version")
            .is_empty()
    );

    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!("/api/databases/{name}/overview?connectionId={connection_id}"),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let overview = json_body(&body);
    assert!(overview.get("counts").is_some());
    assert!(overview.get("extensions").is_some());
    let renamed = format!("{name}_renamed");
    let (status, _, body) = send(
        &state,
        Method::PUT,
        &format!("/api/databases/{name}"),
        &auth,
        Some(&format!(
            r#"{{"connectionId":"{connection_id}","desired":{{"name":"{renamed}","owner":"demo","comment":"Renamed","connectionLimit":null,"allowConnections":true,"settings":[]}}}}"#
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(json_body(&body)["ok"], true);

    // Renaming the connection's default database is refused.
    let (status, _, body) = send(
        &state,
        Method::PUT,
        "/api/databases/shop",
        &auth,
        Some(&format!(
            r#"{{"connectionId":"{connection_id}","desired":{{"name":"shop2","owner":"demo","comment":null,"connectionLimit":null,"allowConnections":true,"settings":[]}}}}"#
        )),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        error_body(&body).1,
        "This is the connection's default database. Change the connection's database first."
    );

    // A read-only connection cannot change anything.
    let ro = seed_connection(&state, &key, "live-ro", true).await;
    let ro_id = ro["id"].as_str().expect("id");
    let (status, _, body) = send(
        &state,
        Method::PUT,
        &format!("/api/databases/{renamed}"),
        &auth,
        Some(&format!(
            r#"{{"connectionId":"{ro_id}","desired":{{"name":"{renamed}","owner":"demo","comment":null,"connectionLimit":null,"allowConnections":true,"settings":[]}}}}"#
        )),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error_body(&body).1, "This connection is read-only.");

    // A duplicate name is refused before anything runs.
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/databases",
        &auth,
        Some(&format!(
            r#"{{"connectionId":"{connection_id}","draft":{{"name":"{renamed}","owner":null,"template":null,"encoding":null,"localeProvider":null,"locale":null,"lcCollate":null,"lcCtype":null,"icuLocale":null,"icuRules":null,"builtinLocale":null,"collationVersion":null,"tablespace":null,"strategy":null,"allowConnections":true,"connectionLimit":null,"isTemplate":false,"oid":null,"comment":null,"settings":[]}}}}"#
        )),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error_body(&body).1, "Already used");

    // Drop the renamed database.
    let (status, _, body) = send(
        &state,
        Method::DELETE,
        &format!("/api/databases/{renamed}"),
        &auth,
        Some(&format!(
            r#"{{"connectionId":"{connection_id}","force":false}}"#
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(json_body(&body)["ok"], true);

    // Dropping a missing database reports the SQL error in the result.
    let (status, _, body) = send(
        &state,
        Method::DELETE,
        "/api/databases/p5e_missing_database",
        &auth,
        Some(&format!(
            r#"{{"connectionId":"{connection_id}","force":false}}"#
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let missing = json_body(&body);
    assert_eq!(missing["ok"], false);
    assert_eq!(missing["error"]["code"], "3D000");
}

#[tokio::test]
async fn roles_crud_against_live_postgres() {
    let Some(_) = test_url() else {
        return;
    };
    let dir = TestDir::new("role-crud");
    let _env = EnvLock::for_dir(&dir);
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state_for(&dir).await;
    let auth = authed(&key);
    let created = seed_connection(&state, &key, "live", false).await;
    let connection_id = created["id"].as_str().expect("id").to_owned();
    let name = unique("role");

    // Create a group first, then the role as its member with a password.
    for (role, login) in [(format!("{name}_group"), false), (name.clone(), true)] {
        let (status, _, body) = send(
            &state,
            Method::POST,
            "/api/roles",
            &auth,
            Some(&format!(
                r#"{{"connectionId":"{connection_id}","draft":{{"name":"{role}","canLogin":{login},"password":null,"superuser":false,"createDb":false,"createRole":false,"inherit":true,"replication":false,"bypassRls":false,"connectionLimit":null,"validUntil":null,"memberOf":[],"comment":null,"settings":[]}}}}"#
            )),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        assert_eq!(json_body(&body)["ok"], true);
    }
    let group = format!("{name}_group");
    // Names list both, details show one.
    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!("/api/roles/names?connectionId={connection_id}"),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let names = json_body(&body);
    assert!(names.as_array().expect("array").iter().any(|n| n == &name));
    assert!(names.as_array().expect("array").iter().any(|n| n == &group));

    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!("/api/roles?connectionId={connection_id}"),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        json_body(&body)
            .as_array()
            .expect("array")
            .iter()
            .any(|role| role["name"] == name)
    );

    // Join the group and set a password.
    let (status, _, body) = send(
        &state,
        Method::PUT,
        &format!("/api/roles/{name}"),
        &auth,
        Some(&format!(
            r#"{{"connectionId":"{connection_id}","draft":{{"name":"{name}","canLogin":true,"password":"s3cret","superuser":false,"createDb":false,"createRole":false,"inherit":true,"replication":false,"bypassRls":false,"connectionLimit":null,"validUntil":null,"memberOf":["{group}"],"comment":"app role","settings":[]}}}}"#
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(json_body(&body)["ok"], true);

    // Privileges start at none; grant read on a scratch database.
    let scratch = unique("privdb");
    let (status, _, _) = send(
        &state,
        Method::POST,
        "/api/databases",
        &auth,
        Some(&format!(
            r#"{{"connectionId":"{connection_id}","draft":{{"name":"{scratch}","owner":null,"template":null,"encoding":null,"localeProvider":null,"locale":null,"lcCollate":null,"lcCtype":null,"icuLocale":null,"icuRules":null,"builtinLocale":null,"collationVersion":null,"tablespace":null,"strategy":null,"allowConnections":true,"connectionLimit":null,"isTemplate":false,"oid":null,"comment":null,"settings":[]}}}}"#
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!("/api/roles/{name}/privileges?connectionId={connection_id}&database={scratch}"),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["superuser"], false);
    let (status, _, body) = send(
        &state,
        Method::POST,
        &format!("/api/roles/{name}/privileges"),
        &auth,
        Some(&format!(
            r#"{{"connectionId":"{connection_id}","database":"{scratch}","draft":{{"databases":[{{"name":"{scratch}","connect":true,"create":false,"temporary":false}}],"schemas":[]}}}}"#
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(json_body(&body)["ok"], true);
    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!("/api/roles/{name}/privileges?connectionId={connection_id}&database={scratch}"),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let current = json_body(&body);
    assert!(
        current["databases"]
            .as_array()
            .expect("array")
            .iter()
            .any(|database| database["name"] == scratch && database["connect"] == true)
    );

    // An open session blocks the drop.
    let session = connect_as(&name, "s3cret").await;
    let (status, _, body) = send(
        &state,
        Method::DELETE,
        &format!("/api/roles/{name}"),
        &auth,
        Some(&format!(
            r#"{{"connectionId":"{connection_id}","reassignTo":null,"dropOwned":false}}"#
        )),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        error_body(&body).1,
        "1 session is logged in as this role. End it first."
    );
    session.close().await;

    // pow/view's own user cannot be renamed from here.
    let (status, _, body) = send(
        &state,
        Method::PUT,
        "/api/roles/demo",
        &auth,
        Some(&format!(
            r#"{{"connectionId":"{connection_id}","draft":{{"name":"demo2","canLogin":true,"password":null,"superuser":true,"createDb":true,"createRole":true,"inherit":true,"replication":false,"bypassRls":true,"connectionLimit":null,"validUntil":null,"memberOf":[],"comment":null,"settings":[]}}}}"#
        )),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        error_body(&body).1,
        "This is the user pow/view connects as. Change it from another connection."
    );

    // Clean up: drop the scratch database first (its CONNECT grant would
    // otherwise block the role drop), then the role and its group.
    let (status, _, body) = send(
        &state,
        Method::DELETE,
        &format!("/api/databases/{scratch}"),
        &auth,
        Some(&format!(
            r#"{{"connectionId":"{connection_id}","force":true}}"#
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(json_body(&body)["ok"], true);
    for target in [&name, &group] {
        let (status, _, body) = send(
            &state,
            Method::DELETE,
            &format!("/api/roles/{target}"),
            &auth,
            Some(&format!(
                r#"{{"connectionId":"{connection_id}","reassignTo":null,"dropOwned":false}}"#
            )),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{target}: {}",
            String::from_utf8_lossy(&body)
        );
        assert_eq!(json_body(&body)["ok"], true, "{target}");
    }
}

async fn connect_as(user: &str, password: &str) -> sqlx::PgPool {
    let (host, port, database, _, _) = test_url_parts();
    let options = sqlx::postgres::PgConnectOptions::new()
        .host(&host)
        .port(port)
        .database(&database)
        .username(user)
        .password(password);
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("connects as the role")
}

async fn direct_pool() -> sqlx::PgPool {
    let (host, port, database, user, password) = test_url_parts();
    let options = sqlx::postgres::PgConnectOptions::new()
        .host(&host)
        .port(port)
        .database(&database)
        .username(&user)
        .password(&password);
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .connect_with(options)
        .await
        .expect("direct pool connects")
}

async fn direct_exec(pool: &sqlx::PgPool, sql: String) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.clone()))
        .execute(pool)
        .await
        .unwrap_or_else(|error| panic!("{sql}\n{error}"));
}

#[tokio::test]
async fn explorer_reads_against_live_postgres() {
    let Some(_) = test_url() else {
        return;
    };
    let dir = TestDir::new("explorer-reads");
    let _env = EnvLock::for_dir(&dir);
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state_for(&dir).await;
    let auth = authed(&key);
    let pool = direct_pool().await;
    let schema = unique("ex");
    direct_exec(
        &pool,
        format!(
            "CREATE SCHEMA {schema}; \
             CREATE TABLE {schema}.parent (id serial PRIMARY KEY, name text NOT NULL); \
             CREATE TABLE {schema}.child (id serial PRIMARY KEY, parent_id integer NOT NULL REFERENCES {schema}.parent(id), note text); \
             INSERT INTO {schema}.parent (name) VALUES ('one'), ('two'); \
             INSERT INTO {schema}.child (parent_id, note) VALUES (1, 'first'); \
             CREATE VIEW {schema}.parents_view AS SELECT * FROM {schema}.parent; \
             CREATE FUNCTION {schema}.shout(text) RETURNS text AS $$ SELECT upper($1) $$ LANGUAGE sql; \
             CREATE TYPE {schema}.mood AS ENUM ('ok', 'bad');"
        ),
    )
    .await;
    let created = seed_connection(&state, &key, "live", false).await;
    let connection_id = created["id"].as_str().expect("id").to_owned();

    // Schemas list the new schema.
    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!("/api/explorer/schemas?connectionId={connection_id}&database=shop"),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert!(
        json_body(&body)
            .as_array()
            .expect("array")
            .iter()
            .any(|schema_json| schema_json["name"] == schema)
    );

    // Schema objects, relations, details, DDL.
    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!("/api/explorer/schema-objects?connectionId={connection_id}&database=shop&schema={schema}"),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert!(
        !json_body(&body)["relations"]
            .as_array()
            .expect("relations")
            .is_empty()
    );

    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!("/api/explorer/relations?connectionId={connection_id}&database=shop"),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let relations = json_body(&body);
    assert!(
        relations
            .as_array()
            .expect("array")
            .iter()
            .any(|relation| relation["schema"] == schema && relation["name"] == "child")
    );

    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!("/api/explorer/relation-details?connectionId={connection_id}&database=shop&schema={schema}&table=child"),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let details = json_body(&body);
    assert_eq!(details["name"], "child");
    assert!(details["columns"].as_array().expect("columns").len() >= 3);

    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!("/api/explorer/relation-ddl?connectionId={connection_id}&database=shop&schema={schema}&table=child"),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert!(String::from_utf8_lossy(&body).contains("CREATE TABLE"));

    // Function and type definitions resolve by oid.
    let oid: i32 = sqlx::query_scalar(
        "SELECT p.oid::int FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace WHERE p.proname = $1 AND n.nspname = $2",
    )
    .bind("shout")
    .bind(&schema)
    .fetch_one(&pool)
    .await
    .expect("function oid");
    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!("/api/explorer/object-definition?connectionId={connection_id}&database=shop&kind=function&oid={oid}"),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert!(
        String::from_utf8_lossy(&body)
            .to_uppercase()
            .contains("SELECT")
    );
    let type_oid: i32 = sqlx::query_scalar(
        "SELECT t.oid::int FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace WHERE t.typname = $1 AND n.nspname = $2",
    )
    .bind("mood")
    .bind(&schema)
    .fetch_one(&pool)
    .await
    .expect("type oid");
    let (status, _, _) = send(
        &state,
        Method::GET,
        &format!("/api/explorer/object-definition?connectionId={connection_id}&database=shop&kind=type&oid={type_oid}"),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Completion schema, overview, server info and diagram.
    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!("/api/explorer/completion-schema?connectionId={connection_id}&database=shop"),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(json_body(&body).get("tables").is_some());

    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!("/api/explorer/database-overview?connectionId={connection_id}&database=shop"),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(json_body(&body).get("counts").is_some());

    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!(
            "/api/explorer/diagram?connectionId={connection_id}&database=shop&schema={schema}"
        ),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let diagram = json_body(&body);
    assert!(
        diagram["tables"]
            .as_array()
            .expect("tables")
            .iter()
            .any(|table| table["name"] == "child")
    );
    assert!(
        !diagram["foreignKeys"]
            .as_array()
            .expect("foreignKeys")
            .is_empty()
    );

    // Lookup references and labels on the foreign key.
    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!("/api/explorer/lookup-references?connectionId={connection_id}&database=shop&schema={schema}&table=parent&column=id&search=o&limit=10"),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert!(
        !json_body(&body)["items"]
            .as_array()
            .expect("items")
            .is_empty()
    );

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/explorer/reference-labels",
        &auth,
        Some(&format!(
            r#"{{"connectionId":"{connection_id}","database":"shop","schema":"{schema}","table":"parent","column":"id","values":["1","2"]}}"#
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(
        json_body(&body)["items"].as_array().expect("items").len(),
        2
    );

    direct_exec(&pool, format!("DROP SCHEMA {schema} CASCADE")).await;
    pool.close().await;
}

#[tokio::test]
async fn saved_queries_and_views_crud() {
    let dir = TestDir::new("saved-crud");
    let _env = EnvLock::for_dir(&dir);
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state_for(&dir).await;
    let auth = authed(&key);

    // Queries: create, list, update, delete.
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/saved/queries",
        &auth,
        Some(r#"{"name":"  Monthly  ","sql":"select 1","connectionId":"c1","database":"shop"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let created = json_body(&body);
    assert_eq!(created["name"], "Monthly");
    assert_eq!(created["connectionId"], "c1");
    let id = created["id"].as_str().expect("id").to_owned();

    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/saved/queries?connectionId=c1",
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body).as_array().expect("array").len(), 1);

    // Other connections do not see it, unless it is shared.
    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/saved/queries?connectionId=c2",
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(json_body(&body).as_array().expect("array").is_empty());

    let (status, _, body) = send(
        &state,
        Method::PUT,
        &format!("/api/saved/queries/{id}"),
        &auth,
        Some(r#"{"patch":{"name":"Renamed","connectionId":null,"database":null}}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let updated = json_body(&body);
    assert_eq!(updated["name"], "Renamed");
    assert_eq!(updated["connectionId"], Value::Null);

    let (status, _, body) = send(
        &state,
        Method::DELETE,
        &format!("/api/saved/queries/{id}"),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body), serde_json::json!({ "ok": true }));

    // Views: create, list, rename, for-database, duplicate, delete.
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/saved/views",
        &auth,
        Some(
            r#"{"connectionId":"c1","database":"shop","schema":"public","table":"orders","name":"Open","state":{"sort":[{"column":"id","direction":"desc"}],"filters":[],"where":"id > 1","q":null,"hiddenColumns":["secret","secret"]}}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let created = json_body(&body);
    assert_eq!(created["name"], "Open");
    assert_eq!(created["state"]["where"], "id > 1");
    assert_eq!(
        created["state"]["hiddenColumns"],
        serde_json::json!(["secret"])
    );
    let view_id = created["id"].as_str().expect("id").to_owned();

    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/saved/views?connectionId=c1&database=shop&schema=public&table=orders",
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body).as_array().expect("array").len(), 1);

    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/saved/views/for-database?connectionId=c1&database=shop",
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body).as_array().expect("array").len(), 1);

    // A duplicate name on the same table is refused.
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/saved/views",
        &auth,
        Some(
            r#"{"connectionId":"c1","database":"shop","schema":"public","table":"orders","name":"open","state":{"sort":[],"filters":[],"where":null,"q":null,"hiddenColumns":[]}}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        error_body(&body).1,
        "A view named \"open\" already exists for this table."
    );

    let (status, _, body) = send(
        &state,
        Method::PUT,
        &format!("/api/saved/views/{view_id}"),
        &auth,
        Some(r#"{"patch":{"name":"Closed"}}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(json_body(&body)["name"], "Closed");

    let (status, _, _) = send(
        &state,
        Method::DELETE,
        &format!("/api/saved/views/{view_id}"),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn export_status_matches_the_reference() {
    let dir = TestDir::new("export-status");
    let mut _env = EnvLock::for_dir(&dir);
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state_for(&dir).await;
    let auth = authed(&key);

    // With pg_dump on the path the version is reported.
    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/export/database/status",
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let status_body = json_body(&body);
    assert_eq!(status_body["available"], true);
    assert!(!status_body["version"].as_str().expect("version").is_empty());

    // Without pg_dump the endpoint reports it as missing.
    _env.also(&[("POWVIEW_PG_DUMP", "/nonexistent/pg_dump")]);
    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/export/database/status",
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let status_body = json_body(&body);
    assert_eq!(status_body["available"], false);
    assert_eq!(status_body["version"], Value::Null);
}
