//! In-process checks of the job and transfer routes: the jobs panel, the database
//! export job, the restore upload and the table export.
//!
//! Every server uses its own temp data dir. Tests that read the process
//! environment (`POWVIEW_DATA_DIR` for the connection store,
//! `POWVIEW_PG_DUMP`/`POWVIEW_PG_BIN` for the tools, `POWVIEW_MAX_RESTORE_MB`
//! for the upload limit) hold one shared mutex and restore every value.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use http_body::Frame;
use http_body_util::BodyExt;
use powview_core::auth;
use powview_core::auth_file::{self, AuthFile};
use powview_core::jobs::{Job, JobStatus};
use powview_core::token::{self, CreateTokenOptions};
use powview_core::types::{
    AiAccess, ConnectionColor, ConnectionConfig, SshAuth, SshSettings, SslMode,
};
use powview_server::{ApiState, ServerConfig, build_router};
use serde_json::{Value, json};
use tower::ServiceExt;

const PASSWORD: &str = "correct horse battery";
const SESSION_COOKIE: &str = "powview_session";

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);
static ENV_LOCK: Mutex<()> = Mutex::new(());

/// A temp data dir that removes itself, even when a test fails.
struct TestDir(PathBuf);

impl TestDir {
    fn new(name: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "powview-jobs-http-{}-{id}-{name}",
            std::process::id()
        ));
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

/// Sets process environment variables for one test and puts every previous
/// value back on drop. Holds the one environment mutex for its lifetime, so
/// the tests that read the environment never overlap.
struct Env {
    _guard: MutexGuard<'static, ()>,
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl Env {
    fn set(pairs: &[(&'static str, &str)]) -> Self {
        let guard = ENV_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let mut env = Self {
            _guard: guard,
            saved: Vec::new(),
        };
        for (name, value) in pairs {
            env.saved.push((*name, std::env::var_os(name)));
            // SAFETY: this test binary only touches the environment through
            // `Env`, which serializes every mutation and restores the value.
            unsafe { std::env::set_var(name, value) };
        }
        env
    }

    /// Replaces one variable while the guard is held.
    fn change(&mut self, name: &'static str, value: &str) {
        if !self.saved.iter().any(|(saved, _)| *saved == name) {
            self.saved.push((name, std::env::var_os(name)));
        }
        // SAFETY: see `Env::set`.
        unsafe { std::env::set_var(name, value) };
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        for (name, value) in self.saved.drain(..) {
            // SAFETY: see `Env::set`.
            unsafe {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }
}

fn connection(id: &str, name: &str, read_only: bool) -> ConnectionConfig {
    ConnectionConfig {
        id: id.to_owned(),
        name: name.to_owned(),
        color: ConnectionColor::Blue,
        host: "127.0.0.1".to_owned(),
        port: 59_999,
        database: "shop".to_owned(),
        user: "demo".to_owned(),
        password: None,
        password_env: None,
        ssl: SslMode::Disable,
        read_only,
        production: false,
        ai_access: AiAccess::Off,
        ssh: None,
        managed: None,
        created_at: "2026-01-01T00:00:00.000Z".to_owned(),
        last_used_at: None,
    }
}

/// A connection whose SSH tunnel fails before any socket is opened. The
/// version check that restore runs first returns `false` immediately instead
/// of waiting out sqlx's acquire timeout on a closed port, which keeps the
/// upload-error tests fast.
fn connection_with_missing_ssh(id: &str) -> ConnectionConfig {
    let mut connection = connection(id, "SSH without a password", false);
    connection.ssh = Some(SshSettings {
        host: "127.0.0.1".to_owned(),
        port: 22,
        user: "demo".to_owned(),
        auth: SshAuth::Password,
        password: None,
        private_key: None,
        passphrase: None,
        host_key: None,
        password_env: None,
        private_key_env: None,
        private_key_file: None,
        passphrase_env: None,
    });
    connection
}

fn write_connections(dir: &TestDir, connections: &[ConnectionConfig]) {
    let file = json!({
        "version": 1,
        "connections": connections,
    });
    std::fs::write(
        dir.path().join("connections.json"),
        serde_json::to_vec(&file).expect("connections serialize"),
    )
    .expect("connections write");
}

/// An executable fake tool.
fn tool(dir: &TestDir, name: &str, body: &str) -> PathBuf {
    let file = dir.path().join(name);
    std::fs::write(&file, format!("#!/bin/sh\n{body}\n")).expect("tool writes");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755))
            .expect("tool is executable");
    }
    file
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Seeds an admin (and optionally an API token) before the state loads it.
async fn seed_admin(dir: &TestDir, with_token: bool) -> (AuthFile, Option<String>) {
    let mut file = AuthFile::fresh().expect("fresh auth file");
    let mut setup = file.clone();
    file = tokio::task::spawn_blocking(move || {
        auth::setup_admin(&mut setup, "admin", PASSWORD).map(|()| setup)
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
    auth_file::save(&dir.path().join("auth.json"), &file).expect("auth file saves");
    (file, token)
}

async fn state_auth(dir: &TestDir, with_token: bool) -> (ApiState, AuthFile, Option<String>) {
    let (file, token) = seed_admin(dir, with_token).await;
    let state = ApiState::new(ServerConfig::for_tests(dir.path().to_owned()))
        .await
        .expect("state builds");
    (state, file, token)
}

async fn state_auth_off(dir: &TestDir) -> ApiState {
    let mut config = ServerConfig::for_tests(dir.path().to_owned());
    config.auth_enabled = false;
    ApiState::new(config).await.expect("state builds")
}

async fn session_cookie(state: &ApiState) -> String {
    let session = state
        .auth()
        .sign_in("admin", PASSWORD, "127.0.0.1")
        .await
        .expect("sign in");
    format!("{SESSION_COOKIE}={}", session.token)
}

async fn send(
    state: &ApiState,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<Vec<u8>>,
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
    // Hyper adds a Content-Length (or chunked encoding) in production; the
    // in-process router needs the same header for the upload's body checks.
    if let Some(bytes) = &body
        && !headers.iter().any(|(name, _)| {
            name.eq_ignore_ascii_case("content-length")
                || name.eq_ignore_ascii_case("transfer-encoding")
        })
    {
        builder = builder.header("content-length", bytes.len().to_string());
    }
    let request = builder
        .body(body.map_or_else(Body::empty, Body::from))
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

fn error_code(body: &[u8]) -> String {
    json_body(body)["error"]["code"]
        .as_str()
        .expect("an error code")
        .to_owned()
}

fn error_message(body: &[u8]) -> String {
    json_body(body)["error"]["message"]
        .as_str()
        .expect("an error message")
        .to_owned()
}

fn job_summary(json: &Value) -> &Value {
    &json["job"]
}

fn keys(value: &Value) -> Vec<&str> {
    value
        .as_object()
        .expect("an object")
        .keys()
        .map(String::as_str)
        .collect()
}

async fn wait_for(
    state: &ApiState,
    id: &str,
    done: impl Fn(&Job) -> bool,
    timeout: Duration,
) -> Job {
    let started = std::time::Instant::now();
    loop {
        let job = state
            .jobs()
            .get(id)
            .await
            .expect("job read")
            .expect("the job exists");
        if done(&job) {
            return job;
        }
        assert!(
            started.elapsed() < timeout,
            "the job stayed {:?}: {job:?}",
            job.status
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn local_key(file: &AuthFile) -> String {
    file.local_key.clone()
}

fn bearer(token: &str) -> String {
    format!("Bearer {token}")
}

// ---------------------------------------------------------------------------
// Job route shapes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn jobs_routes_follow_the_reference_order_and_auth() {
    let dir = TestDir::new("jobs-auth");
    let (state, file, token) = state_auth(&dir, true).await;
    let token = token.expect("token");
    let key = local_key(&file);
    let unknown = "11111111-1111-4111-8111-111111111111";

    let (status, _headers, body) = send(&state, Method::GET, "/api/jobs", &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        error_message(&body),
        "Sign in, or send the local key, to see jobs."
    );
    assert_eq!(error_code(&body), "unauthenticated");

    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/jobs",
        &[("authorization", &bearer(&token))],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        error_message(&body),
        "Jobs are for signed-in users only. API tokens cannot see them."
    );

    let (status, headers, body) = send(
        &state,
        Method::GET,
        "/api/jobs",
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"{\"jobs\":[]}");
    assert_eq!(
        header(&headers, header::CACHE_CONTROL).as_deref(),
        Some("no-store")
    );
    assert_eq!(
        header(&headers, header::CONTENT_TYPE).as_deref(),
        Some("application/json;charset=utf-8")
    );

    // An invalid id is a 404 before any credential is checked.
    for path in [
        "/api/jobs/nope".to_owned(),
        format!("/api/jobs/{unknown}/bogus"),
        format!("/api/jobs/{unknown}/download/x"),
        "/api/jobs/%zz".to_owned(),
    ] {
        let (status, _, body) = send(&state, Method::GET, &path, &[], None).await;
        if path.ends_with("%zz") {
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(body.is_empty());
        } else {
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
            assert_eq!(error_message(&body), "Job not found.");
        }
    }

    // A valid id: auth is required before existence.
    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!("/api/jobs/{unknown}"),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        error_message(&body),
        "Sign in, or send the local key, to see jobs."
    );

    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!("/api/jobs/{unknown}"),
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error_message(&body), "Job not found.");

    // Download and manage name their own actions.
    for (method, path, message) in [
        (
            Method::GET,
            format!("/api/jobs/{unknown}/download"),
            "Sign in, or send the local key, to download a backup.",
        ),
        (
            Method::DELETE,
            format!("/api/jobs/{unknown}"),
            "Sign in, or send the local key, to manage jobs.",
        ),
        (
            Method::POST,
            format!("/api/jobs/{unknown}/cancel"),
            "Sign in, or send the local key, to manage jobs.",
        ),
    ] {
        let (status, _, body) = send(&state, method, &path, &[], None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        assert_eq!(error_message(&body), message, "{path}");
    }

    // Method refusals keep the reference's Allow header and body text.
    for (method, path, allow) in [
        (Method::POST, "/api/jobs".to_owned(), "GET"),
        (Method::HEAD, "/api/jobs".to_owned(), "GET"),
        (Method::POST, format!("/api/jobs/{unknown}"), "GET, DELETE"),
        (Method::GET, format!("/api/jobs/{unknown}/cancel"), "POST"),
        (Method::POST, format!("/api/jobs/{unknown}/download"), "GET"),
    ] {
        let is_head = method == Method::HEAD;
        let (status, headers, body) = send(&state, method, &path, &[], None).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{path}");
        assert_eq!(
            header(&headers, header::ALLOW).as_deref(),
            Some(allow),
            "{path}"
        );
        if !is_head {
            assert_eq!(error_code(&body), "method_not_allowed", "{path}");
            assert_eq!(error_message(&body), "Method not allowed.", "{path}");
        }
    }

    // Auth first, then the mutation guard: a foreign Origin is a 403, and a
    // session-cookie mutation without JSON is a 400.
    let (status, _, body) = send(
        &state,
        Method::DELETE,
        &format!("/api/jobs/{unknown}"),
        &[
            ("x-powview-local-key", &key),
            ("origin", "https://evil.example"),
        ],
        Some(b"{}".to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(error_code(&body), "cross_origin");

    let cookie = session_cookie(&state).await;
    let (status, _, body) = send(
        &state,
        Method::DELETE,
        &format!("/api/jobs/{unknown}"),
        &[("cookie", &cookie), ("content-type", "text/plain")],
        Some(b"{}".to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error_code(&body), "content_type");

    // Restore has no mutation guard: the origin is checked only when the
    // session cookie is present, and before the query string is parsed.
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/import/restore",
        &[
            ("cookie", &cookie),
            ("origin", "https://evil.example"),
            ("content-type", "application/sql"),
        ],
        Some(b"SELECT 1;\n".to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(error_code(&body), "cross_origin");

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/import/restore",
        &[("cookie", &cookie)],
        Some(b"SELECT 1;\n".to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error_message(&body), "connection is required.");
}

#[tokio::test]
async fn methods_the_reference_does_not_implement_fall_through_to_the_spa() {
    let dir = TestDir::new("transfer-methods");
    let state = state_auth_off(&dir).await;
    for (method, path) in [
        (Method::GET, "/api/export/database"),
        (Method::PUT, "/api/import/restore"),
        (Method::DELETE, "/api/export/database"),
        (Method::POST, "/api/export/table"),
    ] {
        let (status, headers, body) = send(&state, method, path, &[], Some(b"{}".to_vec())).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(
            header(&headers, header::CONTENT_TYPE).as_deref(),
            Some("text/html; charset=utf-8"),
            "{path}"
        );
        assert!(
            body.to_ascii_lowercase().starts_with(b"<!doctype html>"),
            "{path}"
        );
    }
    // HEAD on a POST-only route is the SPA document without a body.
    let (status, headers, body) =
        send(&state, Method::HEAD, "/api/export/database", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header(&headers, header::CONTENT_TYPE).as_deref(),
        Some("text/html; charset=utf-8")
    );
    assert!(body.is_empty());
}

#[tokio::test]
async fn a_job_loaded_from_disk_uses_the_reference_schema_key_order() {
    let dir = TestDir::new("loaded-job");
    let id = "11111111-1111-4111-8111-111111111111";
    let job_dir = dir.path().join("jobs").join(id);
    std::fs::create_dir_all(&job_dir).expect("job dir");
    // Within the default retention window: an older finished job is removed
    // by the cleanup that runs right after loading.
    let now = chrono::Utc::now();
    let stamp = |offset: chrono::Duration| {
        (now + offset).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    };
    let meta = json!({
        "id": id,
        "kind": "export",
        "status": "done",
        "connectionId": "c1",
        "connectionName": "Demo",
        "database": "shop",
        "format": "sql",
        "content": "all",
        "createdAt": stamp(-chrono::Duration::hours(2)),
        "filename": "shop.sql",
        "startedAt": stamp(-chrono::Duration::hours(2)),
        "bytes": 10,
        "exitCode": 0,
        "finishedAt": stamp(-chrono::Duration::hours(1)),
    });
    std::fs::write(
        job_dir.join("meta.json"),
        serde_json::to_vec_pretty(&meta).expect("meta serializes"),
    )
    .expect("meta writes");
    let (state, file, _) = state_auth(&dir, false).await;
    let key = local_key(&file);

    let (status, _, answer) = send(
        &state,
        Method::GET,
        &format!("/api/jobs/{id}"),
        &[("x-powview-local-key", key.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        keys(&json_body(&answer)["job"]),
        [
            "id",
            "kind",
            "status",
            "connectionId",
            "connectionName",
            "database",
            "format",
            "content",
            "createdAt",
            "startedAt",
            "finishedAt",
            "bytes",
            "exitCode",
            "filename"
        ]
    );

    let (status, _, answer) = send(
        &state,
        Method::GET,
        "/api/jobs",
        &[("x-powview-local-key", key.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let list = json_body(&answer);
    assert_eq!(
        keys(&list["jobs"][0]),
        [
            "id",
            "kind",
            "status",
            "connectionId",
            "connectionName",
            "database",
            "format",
            "content",
            "createdAt",
            "startedAt",
            "finishedAt",
            "bytes",
            "exitCode",
            "filename"
        ]
    );
}

// ---------------------------------------------------------------------------
// POST /api/export/database
// ---------------------------------------------------------------------------

#[tokio::test]
async fn export_body_validation_matches_the_reference() {
    let dir = TestDir::new("export-body");
    let _env = Env::set(&[("POWVIEW_DATA_DIR", dir.path().to_str().expect("utf8"))]);
    write_connections(&dir, &[connection("c1", "Demo", false)]);
    let (state, file, _) = state_auth(&dir, false).await;
    let key = local_key(&file);
    let headers = [
        ("x-powview-local-key", key.as_str()),
        ("content-type", "application/json"),
    ];
    let long_database = format!(
        r#"{{"connection":"c1","database":"{}","content":"all","format":"sql"}}"#,
        "d".repeat(256)
    );
    let cases: Vec<(&str, &str, &str)> = vec![
        (
            "",
            "connection: Invalid input: expected string, received undefined",
            "invalid_request",
        ),
        (
            "null",
            "Invalid input: expected object, received null",
            "invalid_request",
        ),
        (
            "[]",
            "Invalid input: expected object, received array",
            "invalid_request",
        ),
        (
            r#"{"connection":"","database":"","content":"all","format":"sql"}"#,
            "connection: Too small: expected string to have >=1 characters",
            "invalid_request",
        ),
        (
            r#"{"connection":"c1","database":"shop","content":"x","format":"sql"}"#,
            r#"content: Invalid option: expected one of "all"|"schema"|"data""#,
            "invalid_request",
        ),
        (
            r#"{"connection":"c1","database":"shop","content":"all","format":"x"}"#,
            r#"format: Invalid option: expected one of "sql"|"sql-gz"|"custom""#,
            "invalid_request",
        ),
        (
            r#"{"connection":"c1","database":"shop","content":"all","format":"sql","schemas":"x"}"#,
            "schemas: Invalid input: expected array, received string",
            "invalid_request",
        ),
        (
            r#"{"connection":"c1","database":"shop","content":"all","format":"sql","schemas":[1]}"#,
            "schemas.0: Invalid input: expected string, received number",
            "invalid_request",
        ),
        (
            r#"{"connection":"c1","database":"shop","content":"all","format":"sql","tables":[{"schema":"s"}]}"#,
            "tables.0.name: Invalid input: expected string, received undefined",
            "invalid_request",
        ),
        (
            r#"{"connection":"c1","database":"shop","content":"all","format":"sql","schemas":["s"],"tables":[{"schema":"s","name":"t"}]}"#,
            "Choose schemas or tables, not both.",
            "invalid_request",
        ),
        (
            &long_database,
            "Database is not a valid name.",
            "invalid_request",
        ),
    ];
    for (body, message, code) in cases {
        let (status, _, answer) = send(
            &state,
            Method::POST,
            "/api/export/database",
            &headers,
            Some(body.as_bytes().to_vec()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(error_message(&answer), message, "{body}");
        assert_eq!(error_code(&answer), code, "{body}");
    }

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/export/database",
        &headers,
        Some(b"{".to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error_code(&body), "invalid_json");

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/export/database",
        &headers,
        Some(br#"{"connection":"nope","database":"shop","content":"all","format":"sql"}"#.to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        error_message(&body),
        "Connection not found. It may have been deleted."
    );

    // Auth names the action, and an API token is refused before the body.
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/export/database",
        &[("content-type", "application/json")],
        Some(b"{}".to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        error_message(&body),
        "Sign in, or send the local key, to export a database."
    );
}

#[tokio::test]
async fn export_job_download_ranges_and_dismiss_match_the_reference() {
    let dir = TestDir::new("export-job");
    let body = b"FAKE-DUMP-BODY-0123456789-abcdefghij";
    let pg_dump = tool(
        &dir,
        "pg_dump",
        "printf 'FAKE-DUMP-BODY-0123456789-abcdefghij'\necho 'fake pg_dump stderr' >&2\nexit 0",
    );
    let _env = Env::set(&[
        ("POWVIEW_DATA_DIR", dir.path().to_str().expect("utf8")),
        ("POWVIEW_PG_DUMP", pg_dump.to_str().expect("utf8")),
    ]);
    write_connections(&dir, &[connection("c1", "Demo", false)]);
    let (state, file, _) = state_auth(&dir, false).await;
    let key = local_key(&file);

    let (status, headers, answer) = send(
        &state,
        Method::POST,
        "/api/export/database",
        &[
            ("x-powview-local-key", key.as_str()),
            ("content-type", "application/json"),
        ],
        Some(br#"{"connection":"c1","database":"shop","content":"all","format":"sql"}"#.to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        header(&headers, header::CACHE_CONTROL).as_deref(),
        Some("no-store")
    );
    let created = json_body(&answer);
    let summary = job_summary(&created);
    let id = summary["id"].as_str().expect("id").to_owned();
    assert_eq!(
        keys(summary),
        [
            "id",
            "kind",
            "status",
            "connectionId",
            "connectionName",
            "database",
            "format",
            "content",
            "createdAt",
            "filename",
            "startedAt"
        ]
    );
    assert_eq!(summary["kind"], "export");
    assert_eq!(summary["status"], "running");
    assert_eq!(summary["content"], "all");
    assert!(
        summary["filename"]
            .as_str()
            .expect("filename")
            .starts_with("shop-")
    );
    assert!(
        summary["filename"]
            .as_str()
            .expect("filename")
            .ends_with(".sql")
    );

    let job = wait_for(
        &state,
        &id,
        |job| job.status == JobStatus::Done,
        Duration::from_secs(10),
    )
    .await;
    assert_eq!(job.bytes, Some(body.len() as u64));
    assert_eq!(job.exit_code, Some(0));
    assert_eq!(job.log.as_deref(), Some("fake pg_dump stderr"));

    let (status, _, answer) = send(
        &state,
        Method::GET,
        &format!("/api/jobs/{id}"),
        &[("x-powview-local-key", key.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let full = json_body(&answer);
    let full_job = job_summary(&full);
    assert_eq!(
        keys(full_job),
        [
            "id",
            "kind",
            "status",
            "connectionId",
            "connectionName",
            "database",
            "format",
            "content",
            "createdAt",
            "filename",
            "startedAt",
            "bytes",
            "exitCode",
            "finishedAt",
            "log"
        ]
    );

    let (status, headers, answer) = send(
        &state,
        Method::GET,
        &format!("/api/jobs/{id}/download"),
        &[("x-powview-local-key", key.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer, body, "the full download");
    assert_eq!(
        header(&headers, header::CONTENT_TYPE).as_deref(),
        Some("application/octet-stream")
    );
    assert_eq!(
        header(&headers, header::CONTENT_DISPOSITION),
        Some(format!(
            "attachment; filename=\"{}\"",
            full_job["filename"].as_str().expect("filename")
        ))
    );
    assert_eq!(
        header(&headers, header::CACHE_CONTROL).as_deref(),
        Some("no-store")
    );
    assert_eq!(
        header(&headers, header::ACCEPT_RANGES).as_deref(),
        Some("bytes")
    );
    let expected_length = body.len().to_string();
    assert_eq!(
        header(&headers, header::CONTENT_LENGTH).as_deref(),
        Some(expected_length.as_str())
    );
    assert_eq!(
        header(
            &headers,
            axum::http::HeaderName::from_static("x-content-type-options")
        )
        .as_deref(),
        Some("nosniff")
    );

    for (range, start, end) in [
        ("bytes=0-9", 0_usize, 9_usize),
        ("bytes=10-", 10, body.len() - 1),
        ("bytes=-5", body.len() - 5, body.len() - 1),
        ("bytes=0-999", 0, body.len() - 1),
    ] {
        let (status, headers, answer) = send(
            &state,
            Method::GET,
            &format!("/api/jobs/{id}/download"),
            &[("x-powview-local-key", key.as_str()), ("range", range)],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT, "{range}");
        assert_eq!(
            answer,
            &body[start..=end],
            "{range}: {:?}",
            String::from_utf8_lossy(&answer)
        );
        assert_eq!(
            header(&headers, header::CONTENT_RANGE),
            Some(format!("bytes {start}-{end}/{}", body.len())),
            "{range}"
        );
        assert_eq!(
            header(&headers, header::CONTENT_LENGTH),
            Some((end - start + 1).to_string()),
            "{range}"
        );
    }

    for range in ["bytes=999-", "bytes=0-1,3-4", "bytes=-0", "items=0-1"] {
        let (status, headers, answer) = send(
            &state,
            Method::GET,
            &format!("/api/jobs/{id}/download"),
            &[("x-powview-local-key", key.as_str()), ("range", range)],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE, "{range}");
        assert_eq!(
            header(&headers, header::CONTENT_RANGE),
            Some(format!("bytes */{}", body.len())),
            "{range}"
        );
        assert!(answer.is_empty(), "{range}");
        assert_eq!(header(&headers, header::CONTENT_TYPE), None, "{range}");
    }

    // A finished job can be removed; the second look is a 404.
    let (status, _, answer) = send(
        &state,
        Method::DELETE,
        &format!("/api/jobs/{id}"),
        &[
            ("x-powview-local-key", key.as_str()),
            ("content-type", "application/json"),
        ],
        Some(b"{}".to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(answer.is_empty());
    let (status, _, _) = send(
        &state,
        Method::GET,
        &format!("/api/jobs/{id}"),
        &[("x-powview-local-key", key.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_running_job_cannot_be_dismissed_and_cancel_stops_it() {
    let dir = TestDir::new("cancel-job");
    let pg_dump = tool(&dir, "pg_dump", "exec sleep 30");
    let _env = Env::set(&[("POWVIEW_DATA_DIR", dir.path().to_str().expect("utf8"))]);
    write_connections(&dir, &[connection("c1", "Demo", false)]);
    let (state, file, _) = state_auth(&dir, false).await;
    let key = local_key(&file);
    let cookie = session_cookie(&state).await;

    let created = state
        .jobs()
        .create_export(powview_core::jobs::ExportJobInput {
            connection: connection("c1", "Demo", false),
            database: "shop".to_owned(),
            request: powview_core::dump::DatabaseExportRequest {
                connection: "c1".to_owned(),
                database: "shop".to_owned(),
                content: powview_core::dump::ExportContent::All,
                format: powview_core::dump::ExportFormat::Sql,
                schemas: Vec::new(),
                tables: Vec::new(),
            },
            pg_dump: pg_dump.to_str().expect("utf8").to_owned(),
        })
        .await
        .expect("job creates");
    let id = created.id.clone();
    wait_for(
        &state,
        &id,
        |job| job.status == JobStatus::Running,
        Duration::from_secs(10),
    )
    .await;

    let (status, _, answer) = send(
        &state,
        Method::DELETE,
        &format!("/api/jobs/{id}"),
        &[("x-powview-local-key", key.as_str())],
        Some(b"{}".to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error_code(&answer), "not_finished");
    assert_eq!(
        error_message(&answer),
        "Only a finished job can be removed."
    );

    let (status, headers, answer) = send(
        &state,
        Method::POST,
        &format!("/api/jobs/{id}/cancel"),
        &[("cookie", &cookie), ("content-type", "application/json")],
        Some(b"{}".to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header(&headers, header::CACHE_CONTROL).as_deref(),
        Some("no-store")
    );
    let cancelled = json_body(&answer);
    assert_eq!(cancelled["job"]["status"], "cancelled");
    // The runner may or may not have settled before the route re-reads the
    // record; both texts are reference states (the persisted one wins below).
    assert!(
        matches!(
            cancelled["job"]["message"].as_str(),
            Some("The job was cancelled.") | Some("The backup was cancelled.")
        ),
        "{cancelled}"
    );
    assert!(cancelled["job"].get("log").is_none());

    // Wait for the runner to settle too: until it does, the record still has
    // the cancel route's own message, and the exit code is written just
    // before the runner's final status.
    let job = wait_for(
        &state,
        &id,
        |job| job.message.as_deref() == Some("The backup was cancelled."),
        Duration::from_secs(10),
    )
    .await;
    // Once the runner settles, `finish` writes the runner's own cancel text,
    // exactly like the reference.
    assert_eq!(job.message.as_deref(), Some("The backup was cancelled."));
    assert!(job.started_at.is_some());
    assert!(job.finished_at.is_some());
    assert_eq!(job.log.as_deref(), Some(""));

    let (status, _, _) = send(
        &state,
        Method::DELETE,
        &format!("/api/jobs/{id}"),
        &[("x-powview-local-key", key.as_str())],
        Some(b"{}".to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    state.jobs().stop().await;
}

#[tokio::test]
async fn stop_marks_a_running_job_interrupted_and_removes_its_files() {
    let dir = TestDir::new("stop-job");
    let pg_dump = tool(&dir, "pg_dump", "exec sleep 30");
    let _env = Env::set(&[("POWVIEW_DATA_DIR", dir.path().to_str().expect("utf8"))]);
    write_connections(&dir, &[connection("c1", "Demo", false)]);
    let (state, file, _) = state_auth(&dir, false).await;
    let key = local_key(&file);

    let created = state
        .jobs()
        .create_export(powview_core::jobs::ExportJobInput {
            connection: connection("c1", "Demo", false),
            database: "shop".to_owned(),
            request: powview_core::dump::DatabaseExportRequest {
                connection: "c1".to_owned(),
                database: "shop".to_owned(),
                content: powview_core::dump::ExportContent::All,
                format: powview_core::dump::ExportFormat::Sql,
                schemas: Vec::new(),
                tables: Vec::new(),
            },
            pg_dump: pg_dump.to_str().expect("utf8").to_owned(),
        })
        .await
        .expect("job creates");
    let id = created.id.clone();
    wait_for(
        &state,
        &id,
        |job| job.status == JobStatus::Running,
        Duration::from_secs(10),
    )
    .await;
    let part = dir.path().join("jobs").join(&id).join("export.part");

    state.jobs().stop_sync();
    state.jobs().stop().await;

    let (status, _, answer) = send(
        &state,
        Method::GET,
        &format!("/api/jobs/{id}"),
        &[("x-powview-local-key", key.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let job = json_body(&answer);
    assert_eq!(job["job"]["status"], "interrupted");
    assert_eq!(
        job["job"]["message"],
        "pow/view stopped before the job finished."
    );
    assert!(job["job"]["finishedAt"].is_string());
    assert!(!part.exists());
}

// ---------------------------------------------------------------------------
// POST /api/import/restore
// ---------------------------------------------------------------------------

#[tokio::test]
async fn restore_upload_runs_the_job_and_reports_upload_errors() {
    let dir = TestDir::new("restore-job");
    let psql = tool(&dir, "psql", "echo 'psql fake restore ok' >&2\nexit 0");
    let tools = psql.parent().expect("tools dir").to_owned();
    let _env = Env::set(&[
        ("POWVIEW_DATA_DIR", dir.path().to_str().expect("utf8")),
        ("POWVIEW_PG_BIN", tools.to_str().expect("utf8")),
    ]);
    write_connections(
        &dir,
        &[
            connection("c1", "Demo", false),
            connection("c2", "Read only", true),
            connection_with_missing_ssh("c3"),
        ],
    );
    let (state, file, _) = state_auth(&dir, false).await;
    let key = local_key(&file);

    let upload = b"SELECT 1;\n";
    let (status, headers, answer) = send(
        &state,
        Method::POST,
        "/api/import/restore?connection=c1&database=restoredb&format=sql&atomic=1&clean=0",
        &[("x-powview-local-key", key.as_str())],
        Some(upload.to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        header(&headers, header::CACHE_CONTROL).as_deref(),
        Some("no-store")
    );
    let created = json_body(&answer);
    let id = created["job"]["id"].as_str().expect("id").to_owned();
    assert_eq!(created["job"]["kind"], "restore");
    assert_eq!(created["job"]["status"], "running");
    assert_eq!(created["job"]["atomic"], true);
    assert_eq!(created["job"]["clean"], false);
    assert_eq!(created["job"]["bytes"], upload.len());
    let job = wait_for(
        &state,
        &id,
        |job| job.status == JobStatus::Done,
        Duration::from_secs(10),
    )
    .await;
    assert_eq!(job.errors, Some(0));
    assert_eq!(job.exit_code, Some(0));
    assert_eq!(job.log.as_deref(), Some("psql fake restore ok"));
    let (status, _, answer) = send(
        &state,
        Method::GET,
        &format!("/api/jobs/{id}"),
        &[("x-powview-local-key", key.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let full = json_body(&answer);
    assert_eq!(
        keys(&full["job"]),
        [
            "id",
            "kind",
            "status",
            "connectionId",
            "connectionName",
            "database",
            "format",
            "atomic",
            "clean",
            "createdAt",
            "bytes",
            "startedAt",
            "errors",
            "exitCode",
            "finishedAt",
            "log"
        ]
    );

    // A restore job is not downloadable.
    let (status, _, answer) = send(
        &state,
        Method::GET,
        &format!("/api/jobs/{id}/download"),
        &[("x-powview-local-key", key.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error_code(&answer), "not_ready");

    // Parameters are checked before anything is created.
    let cases: Vec<(&str, StatusCode, &str, &str)> = vec![
        (
            "/api/import/restore",
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "connection is required.",
        ),
        (
            "/api/import/restore?connection=c1&format=sql&atomic=1&clean=0",
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "database is required.",
        ),
        (
            "/api/import/restore?connection=c1&database=x&format=zip&atomic=1&clean=0",
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "format must be one of: sql, sql-gz, custom.",
        ),
        (
            "/api/import/restore?connection=c1&database=x&format=sql&clean=0",
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "atomic must be 0 or 1.",
        ),
        (
            "/api/import/restore?connection=c1&database=x&format=sql&atomic=1&clean=1",
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "clean only applies to pg_dump custom files.",
        ),
        (
            "/api/import/restore?connection=nope&database=x&format=sql&atomic=1&clean=0",
            StatusCode::NOT_FOUND,
            "not_found",
            "Connection not found. It may have been deleted.",
        ),
        (
            "/api/import/restore?connection=c2&database=x&format=sql&atomic=1&clean=0",
            StatusCode::FORBIDDEN,
            "read_only",
            "This connection is read-only.",
        ),
    ];
    for (path, status, code, message) in cases {
        let (answer_status, _, answer) = send(
            &state,
            Method::POST,
            path,
            &[("x-powview-local-key", key.as_str())],
            Some(upload.to_vec()),
        )
        .await;
        assert_eq!(answer_status, status, "{path}");
        assert_eq!(error_code(&answer), code, "{path}");
        assert_eq!(error_message(&answer), message, "{path}");
    }

    // No body at all, an empty chunked body, and a format mismatch.
    let (status, _, answer) = send(
        &state,
        Method::POST,
        "/api/import/restore?connection=c3&database=x&format=sql&atomic=1&clean=0",
        &[("x-powview-local-key", key.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error_message(&answer), "The request has no file.");

    let (status, _, answer) = send(
        &state,
        Method::POST,
        "/api/import/restore?connection=c3&database=x&format=sql&atomic=1&clean=0",
        &[
            ("x-powview-local-key", key.as_str()),
            ("transfer-encoding", "chunked"),
        ],
        Some(Vec::new()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error_message(&answer), "The file is empty.");

    let (status, _, answer) = send(
        &state,
        Method::POST,
        "/api/import/restore?connection=c3&database=x&format=sql&atomic=1&clean=0",
        &[("x-powview-local-key", key.as_str())],
        Some(vec![0x1f, 0x8b, 0x08, 0x00, 0x00]),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error_message(&answer),
        "The file looks like Compressed SQL, not SQL."
    );

    // A plain file named sql-gz is the format mismatch, not a damaged gzip;
    // a gzip header with garbage after it is damaged.
    let (status, _, answer) = send(
        &state,
        Method::POST,
        "/api/import/restore?connection=c3&database=x&format=sql-gz&atomic=1&clean=0",
        &[("x-powview-local-key", key.as_str())],
        Some(upload.to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error_message(&answer),
        "The file looks like SQL, not Compressed SQL."
    );
    let (status, _, answer) = send(
        &state,
        Method::POST,
        "/api/import/restore?connection=c3&database=x&format=sql-gz&atomic=1&clean=0",
        &[("x-powview-local-key", key.as_str())],
        Some(vec![0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, b'g', b'a', b'r']),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error_message(&answer),
        "The compressed file is damaged or incomplete."
    );

    // Every failed upload leaves its job behind with the reason.
    let failed = state.jobs().list().await.expect("jobs list");
    let mismatch = failed
        .iter()
        .find(|job| {
            job.database == "x"
                && job.message.as_deref() == Some("The file looks like Compressed SQL, not SQL.")
        })
        .expect("the mismatch job");
    assert_eq!(mismatch.status, JobStatus::Failed);
    assert_eq!(mismatch.kind, powview_core::jobs::JobKind::Restore);

    // The declared size is refused before the body is read.
    let mut env = _env;
    env.change("POWVIEW_MAX_RESTORE_MB", "0.001");
    let (status, _, answer) = send(
        &state,
        Method::POST,
        "/api/import/restore?connection=c3&database=x&format=sql&atomic=1&clean=0",
        &[
            ("x-powview-local-key", key.as_str()),
            ("content-length", "2000"),
        ],
        Some(upload.to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(error_code(&answer), "too_large");
    assert_eq!(
        error_message(&answer),
        "The file is larger than 0.001 MB. Set POWVIEW_MAX_RESTORE_MB to allow more."
    );
}

/// A body that fails on its first frame, like a client that went away.
struct FailingBody;

impl http_body::Body for FailingBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        _context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<Frame<Bytes>, std::io::Error>>> {
        std::task::Poll::Ready(Some(Err(std::io::Error::other("client went away"))))
    }
}

#[tokio::test]
async fn a_client_disconnect_marks_the_upload_cancelled() {
    let dir = TestDir::new("restore-disconnect");
    let psql = tool(&dir, "psql", "exit 0");
    let tools = psql.parent().expect("tools dir").to_owned();
    let _env = Env::set(&[
        ("POWVIEW_DATA_DIR", dir.path().to_str().expect("utf8")),
        ("POWVIEW_PG_BIN", tools.to_str().expect("utf8")),
    ]);
    write_connections(&dir, &[connection_with_missing_ssh("c3")]);
    let (state, file, _) = state_auth(&dir, false).await;
    let key = local_key(&file);

    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/import/restore?connection=c3&database=x&format=sql&atomic=1&clean=0")
        .header("host", "127.0.0.1:3333")
        .header("x-powview-local-key", key)
        .header("transfer-encoding", "chunked")
        .body(Body::new(FailingBody))
        .expect("request builds");
    let response = build_router(state.clone())
        .oneshot(request)
        .await
        .expect("router is infallible");
    let status = response.status();
    let answer = response
        .into_body()
        .collect()
        .await
        .expect("body reads")
        .to_bytes()
        .to_vec();
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error_code(&answer), "aborted");
    assert_eq!(error_message(&answer), "The upload was cancelled.");

    let jobs = state.jobs().list().await.expect("jobs list");
    let failed = jobs
        .iter()
        .find(|job| job.database == "x")
        .expect("the failed upload");
    assert_eq!(failed.status, JobStatus::Failed);
    assert_eq!(failed.message.as_deref(), Some("The upload was cancelled."));
}

// ---------------------------------------------------------------------------
// GET /api/export/table
// ---------------------------------------------------------------------------

#[tokio::test]
async fn table_export_auth_and_parameters_match_the_reference() {
    let dir = TestDir::new("table-export");
    let _env = Env::set(&[("POWVIEW_DATA_DIR", dir.path().to_str().expect("utf8"))]);
    let mut twice_a = connection_with_missing_ssh("c8");
    twice_a.name = "Twice".to_owned();
    let mut twice_b = connection_with_missing_ssh("c9");
    twice_b.name = "Twice".to_owned();
    write_connections(&dir, &[connection_with_missing_ssh("c1"), twice_a, twice_b]);
    let (state, file, token) = state_auth(&dir, true).await;
    let key = local_key(&file);
    let token = token.expect("token");
    let query = "connection=c1&schema=public&table=orders&format=csv";

    let (status, _, answer) = send(
        &state,
        Method::GET,
        &format!("/api/export/table?{query}"),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(error_message(&answer), "Sign in, or send the local key.");

    let (status, _, answer) = send(
        &state,
        Method::GET,
        &format!("/api/export/table?{query}"),
        &[("authorization", &bearer(&token))],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        error_message(&answer),
        "API tokens and AI agents cannot export whole tables. Sign in to pow/view, or use the local key."
    );

    // The origin is checked before the credentials.
    let (status, _, answer) = send(
        &state,
        Method::GET,
        &format!("/api/export/table?{query}"),
        &[
            ("x-powview-local-key", key.as_str()),
            ("origin", "https://evil.example"),
        ],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(error_code(&answer), "cross_origin");

    for (path, message) in [
        (
            "connection=c1&schema=public&table=orders&format=xlsx",
            "format must be csv, json, ndjson or sql.",
        ),
        (
            "schema=public&table=orders&format=csv",
            "connection is required.",
        ),
        (
            "connection=c1&table=orders&format=csv",
            "schema is required.",
        ),
        (
            "connection=c1&schema=public&format=csv",
            "table is required.",
        ),
    ] {
        let (status, _, answer) = send(
            &state,
            Method::GET,
            &format!("/api/export/table?{path}"),
            &[("x-powview-local-key", key.as_str())],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(error_message(&answer), message, "{path}");
    }

    let (status, _, answer) = send(
        &state,
        Method::GET,
        "/api/export/table?connection=nope&schema=public&table=orders&format=csv",
        &[("x-powview-local-key", key.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error_message(&answer), "No connection matches \"nope\".");

    let (status, _, answer) = send(
        &state,
        Method::GET,
        "/api/export/table?connection=Twice&schema=public&table=orders&format=csv",
        &[("x-powview-local-key", key.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error_code(&answer), "ambiguous_connection");
    assert_eq!(
        error_message(&answer),
        "More than one connection is named \"Twice\". Use its id instead."
    );

    for (extra, message) in [
        ("&filters=oops", "filters is not valid JSON."),
        (
            "&filters=%7B%7D",
            "filters: Invalid input: expected array, received object",
        ),
        (
            "&filters=%5B%7B%22column%22%3A%22id%22%7D%5D",
            "filters.0.op: Invalid option: expected one of \"eq\"|\"neq\"|\"gt\"|\"gte\"|\"lt\"|\"lte\"|\"contains\"|\"not_contains\"|\"starts_with\"|\"ends_with\"|\"in\"|\"is_null\"|\"not_null\"",
        ),
        (
            "&sort=%5B%7B%22column%22%3A%22id%22%2C%22direction%22%3A%22sideways%22%7D%5D",
            "sort.0.direction: Invalid option: expected one of \"asc\"|\"desc\"",
        ),
    ] {
        let (status, _, answer) = send(
            &state,
            Method::GET,
            &format!(
                "/api/export/table?connection=c1&schema=public&table=orders&format=csv{extra}"
            ),
            &[("x-powview-local-key", key.as_str())],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{extra}");
        assert_eq!(error_message(&answer), message, "{extra}");
    }

    // The closed port fails before the stream, as a JSON 500.
    let (status, headers, answer) = send(
        &state,
        Method::GET,
        &format!("/api/export/table?{query}"),
        &[("x-powview-local-key", key.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error_code(&answer), "internal");
    assert!(
        header(&headers, header::CONTENT_TYPE)
            .as_deref()
            .is_some_and(|value| value.contains("application/json"))
    );
}
