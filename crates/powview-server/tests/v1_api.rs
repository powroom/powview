//! In-process checks of the Phase 5D-1 `/api/v1` operations.
//!
//! Every test points the connection store and the audit log at its own temp
//! data folder through `POWVIEW_DATA_DIR`. The variable is process-global, so
//! [`EnvLock`] serializes the tests in this binary; other test binaries are
//! separate processes. The expected bodies for the deterministic cases were
//! captured from the TypeScript reference running on the same seeded files.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use powview_core::auth;
use powview_core::auth_file::{self, AuthFile, TokenConnections, TokenScope};
use powview_core::token::{self, CreateTokenOptions, CreatedToken, TokenExpiry};
use powview_core::types::{AiAccess, ConnectionColor, ConnectionInput, SslMode};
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
        let path =
            std::env::temp_dir().join(format!("powview-v1-{}-{id}-{name}", std::process::id()));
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

fn create_token(
    file: &mut AuthFile,
    name: &str,
    scope: TokenScope,
    connections: TokenConnections,
) -> CreatedToken {
    token::create_token(
        file,
        CreateTokenOptions {
            name: name.to_owned(),
            scope,
            connections,
            expires_in_days: TokenExpiry::Default,
        },
        now_ms(),
    )
    .expect("token creates")
}

fn save_auth(dir: &TestDir, file: &AuthFile) {
    auth_file::save(&dir.path().join("auth.json"), file).expect("auth file saves");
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

fn text(value: &Value) -> String {
    serde_json::to_string(value).expect("serializes")
}

fn keys(value: &Value) -> Vec<&str> {
    value
        .as_object()
        .expect("an object")
        .keys()
        .map(String::as_str)
        .collect()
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

async fn seed_connection(input: ConnectionInput) -> powview_core::types::ConnectionConfig {
    tokio::task::spawn_blocking(move || powview_core::store::create_connection(input))
        .await
        .expect("task joins")
        .expect("connection creates")
}

fn connection_input(name: &str, ai: AiAccess, read_only: bool) -> ConnectionInput {
    ConnectionInput {
        name: name.to_owned(),
        color: ConnectionColor::Blue,
        host: "127.0.0.1".to_owned(),
        port: 55470,
        database: "shop".to_owned(),
        user: "demo".to_owned(),
        password: None,
        clear_password: false,
        ssl: SslMode::Disable,
        read_only,
        ai_access: Some(ai),
        production: Some(false),
        ssh: powview_core::types::SshInputUpdate::Keep,
    }
}

/// A fixed store file, so the list bodies are byte-comparable.
fn seed_fixed_store(dir: &TestDir) {
    let store = json!({
        "version": 1,
        "connections": [
            {
                "id": "prod",
                "name": "app @ db.invalid",
                "color": "neutral",
                "host": "db.invalid",
                "port": 5432,
                "database": "app",
                "user": "app_ro",
                "passwordEnv": "P5D1_TEST_PROD_PW",
                "ssl": "disable",
                "readOnly": true,
                "production": false,
                "aiAccess": "read",
                "managed": true,
                "createdAt": "2026-01-02T03:04:05.678Z"
            },
            {
                "id": "c0000001",
                "name": "Seeded",
                "color": "blue",
                "host": "db.example",
                "port": 5432,
                "database": "app",
                "user": "ann",
                "ssl": "disable",
                "readOnly": false,
                "production": false,
                "aiAccess": "write",
                "createdAt": "2026-01-02T03:04:05.678Z"
            }
        ]
    });
    std::fs::write(
        dir.path().join("connections.json"),
        serde_json::to_vec_pretty(&store).expect("serializes"),
    )
    .expect("store writes");
    std::fs::write(
        dir.path().join("powview.yaml"),
        "connections:\n  - id: prod\n    url: postgres://app_ro@db.invalid:5432/app\n    password_env: P5D1_TEST_PROD_PW\n    read_only: true\n",
    )
    .expect("yaml writes");
}

const SEEDED_USER_LIST: &str = concat!(
    "[{\"id\":\"prod\",\"name\":\"app @ db.invalid\",\"color\":\"neutral\",\"host\":\"db.invalid\",",
    "\"port\":5432,\"database\":\"app\",\"user\":\"app_ro\",\"ssl\":\"disable\",\"readOnly\":true,",
    "\"production\":false,\"aiAccess\":\"read\",\"managed\":true,",
    "\"createdAt\":\"2026-01-02T03:04:05.678Z\",\"hasPassword\":true,\"access\":\"read\"},",
    "{\"id\":\"c0000001\",\"name\":\"Seeded\",\"color\":\"blue\",\"host\":\"db.example\",\"port\":5432,",
    "\"database\":\"app\",\"user\":\"ann\",\"ssl\":\"disable\",\"readOnly\":false,\"production\":false,",
    "\"aiAccess\":\"write\",\"createdAt\":\"2026-01-02T03:04:05.678Z\",\"managed\":false,",
    "\"hasPassword\":false,\"access\":\"write\"}]"
);

const SEEDED_READ_LIST: &str = concat!(
    "[{\"id\":\"c0000001\",\"name\":\"Seeded\",\"color\":\"blue\",\"host\":\"db.example\",\"port\":5432,",
    "\"database\":\"app\",\"user\":\"ann\",\"ssl\":\"disable\",\"readOnly\":false,\"production\":false,",
    "\"aiAccess\":\"write\",\"createdAt\":\"2026-01-02T03:04:05.678Z\",\"managed\":false,",
    "\"hasPassword\":false,\"access\":\"read\"}]"
);

const UNAUTHENTICATED: &str = "{\"error\":{\"code\":\"unauthenticated\",\"message\":\"Sign in, or send a valid API token or the local key.\"}}";

// ---------------------------------------------------------------------------
// Credentials and routing
// ---------------------------------------------------------------------------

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
        stored.info.expires_at = Some("2000-01-01T00:00:00.000Z".to_owned());
    }
    save_auth(&dir, &file);
    let _env = EnvLock::for_dir(&dir);
    let state = state_for(&dir).await;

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
            Some("application/json;charset=utf-8")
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
async fn v1_routing_methods_and_paths_match_the_reference() {
    let dir = TestDir::new("routing");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let _env = EnvLock::for_dir(&dir);
    let state = state_for(&dir).await;

    let cases = [
        (Method::GET, "/api/v1", 404, None, "No such endpoint."),
        (Method::GET, "/api/v1/", 404, None, "No such endpoint."),
        (
            Method::GET,
            "/api/v1/nothing-here",
            404,
            None,
            "No such endpoint.",
        ),
        (
            Method::PUT,
            "/api/v1/connections",
            405,
            Some("GET, POST"),
            "Use GET or POST for this endpoint.",
        ),
        (
            Method::GET,
            "/api/v1/connections/x",
            405,
            Some("PATCH, DELETE"),
            "Use PATCH or DELETE for this endpoint.",
        ),
        (
            Method::GET,
            "/api/v1/connections/x/test",
            405,
            Some("POST"),
            "Use POST for this endpoint.",
        ),
        (
            Method::GET,
            "/api/v1/query",
            405,
            Some("POST"),
            "Use POST for this endpoint.",
        ),
        (
            Method::POST,
            "/api/v1/audit",
            405,
            Some("GET"),
            "Use GET for this endpoint.",
        ),
        (
            Method::GET,
            "/api/v1/tokens/x",
            405,
            Some("DELETE"),
            "Use DELETE for this endpoint.",
        ),
        (
            Method::GET,
            "/api/v1/tokens/a/b",
            404,
            None,
            "No such endpoint.",
        ),
        (
            Method::GET,
            "/api/v1/connections/x/schemas/y",
            404,
            None,
            "No such endpoint.",
        ),
        (
            Method::GET,
            "/api/v1/connections/x/tables/a/b/c",
            404,
            None,
            "No such endpoint.",
        ),
        (
            Method::POST,
            "/api/v1/connections/x/test/y",
            404,
            None,
            "No such endpoint.",
        ),
    ];
    for (method, path, expected, allow, message) in cases {
        let (status, headers, bytes) = send(
            &state,
            method.clone(),
            path,
            &[("x-powview-local-key", &key)],
            None,
        )
        .await;
        assert_eq!(status.as_u16(), expected, "{method} {path}");
        assert_eq!(header(&headers, header::ALLOW).as_deref(), allow, "{path}");
        let body = json_body(&bytes);
        assert_eq!(body["error"]["message"], Value::String(message.to_owned()));
    }

    // A malformed escape is the file router's bare 400, before the origin
    // check and authentication.
    let (status, headers, bytes) =
        send(&state, Method::GET, "/api/v1/connections/%zz", &[], None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(bytes.is_empty());
    assert_eq!(header(&headers, header::CONTENT_TYPE), None);
    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/%zz",
        &[
            ("origin", "https://evil.test"),
            ("content-type", "application/json"),
        ],
        Some("{}"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(bytes.is_empty());

    // A valid first decode whose second decode fails reaches the handler, so
    // authentication happens first and the JSON invalid_path body is used.
    let (status, _, bytes) =
        send(&state, Method::GET, "/api/v1/connections/%25zz", &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(std::str::from_utf8(&bytes).expect("utf8"), UNAUTHENTICATED);
    let (status, _, bytes) = send(
        &state,
        Method::GET,
        "/api/v1/connections/%25zz",
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        std::str::from_utf8(&bytes).expect("utf8"),
        "{\"error\":{\"code\":\"invalid_path\",\"message\":\"The path contains an invalid escape.\"}}"
    );

    // The router decodes the splat once and the handler decodes each part
    // again, so `%252F` is a slash inside one part and `%2F` is a separator.
    let created = seed_connection(connection_input("Slash/Name", AiAccess::Off, false)).await;
    for (path, expected) in [
        (
            "/api/v1/connections/Slash%252FName".to_owned(),
            StatusCode::OK,
        ),
        (
            "/api/v1/connections/Slash%2FName".to_owned(),
            StatusCode::NOT_FOUND,
        ),
        (
            "/api/v1/connections/%53lash%252FName".to_owned(),
            StatusCode::OK,
        ),
    ] {
        let (status, _, bytes) = send(
            &state,
            Method::PATCH,
            &path,
            &[
                ("x-powview-local-key", &key),
                ("content-type", "application/json"),
            ],
            Some("{}"),
        )
        .await;
        assert_eq!(status, expected, "{path}");
        if expected == StatusCode::NOT_FOUND {
            assert_eq!(json_body(&bytes)["error"]["message"], "No such endpoint.");
        } else {
            assert_eq!(json_body(&bytes)["id"], created.id);
        }
    }
}

// ---------------------------------------------------------------------------
// Connection list and create/patch/delete shapes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn v1_connection_lists_are_byte_exact_and_never_echo_secrets() {
    let dir = TestDir::new("list-shape");
    let mut file = auth_file_with_admin().await;
    let reader = create_token(
        &mut file,
        "reader",
        TokenScope::Read,
        TokenConnections::Ids(vec!["c0000001".to_owned()]),
    );
    let ghost = create_token(
        &mut file,
        "ghost",
        TokenScope::Read,
        TokenConnections::Ids(vec!["not-a-connection".to_owned()]),
    );
    let key = local_key(&file);
    save_auth(&dir, &file);
    seed_fixed_store(&dir);
    let _env = EnvLock::set(&[
        ("POWVIEW_DATA_DIR", dir.path().to_str().expect("utf8 path")),
        ("P5D1_TEST_PROD_PW", "from-env"),
    ]);
    let state = state_for(&dir).await;

    let (status, headers, bytes) = send(
        &state,
        Method::GET,
        "/api/v1/connections",
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header(&headers, header::CONTENT_TYPE).as_deref(),
        Some("application/json;charset=utf-8")
    );
    let body = std::str::from_utf8(&bytes).expect("utf8");
    assert_eq!(body, SEEDED_USER_LIST);
    assert_eq!(
        header(&headers, header::CONTENT_LENGTH),
        Some(bytes.len().to_string())
    );
    assert!(!body.contains("password"));
    assert!(!body.contains("passwordEnv"));
    assert!(!body.contains("from-env"));

    let (status, _, bytes) = send(
        &state,
        Method::GET,
        "/api/v1/connections",
        &[("authorization", format!("Bearer {}", reader.token).as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(std::str::from_utf8(&bytes).expect("utf8"), SEEDED_READ_LIST);

    for token in [&ghost.token] {
        let (status, _, bytes) = send(
            &state,
            Method::GET,
            "/api/v1/connections",
            &[("authorization", format!("Bearer {}", token).as_str())],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(std::str::from_utf8(&bytes).expect("utf8"), "[]");
    }

    // Managed entries refuse edit and delete before the body is read.
    let (status, _, bytes) = send(
        &state,
        Method::PATCH,
        "/api/v1/connections/prod",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(r#"{"name":"Renamed"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        std::str::from_utf8(&bytes).expect("utf8"),
        "{\"error\":{\"code\":\"managed\",\"message\":\"Managed by powview.yaml. Change the file and restart pow/view.\"}}"
    );
    let (status, _, bytes) = send(
        &state,
        Method::DELETE,
        "/api/v1/connections/prod",
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        json_body(&bytes)["error"]["message"],
        "Managed by powview.yaml. Change the file and restart pow/view."
    );

    let (status, _, bytes) = send(
        &state,
        Method::PATCH,
        "/api/v1/connections/nope",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some("{}"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        std::str::from_utf8(&bytes).expect("utf8"),
        "{\"error\":{\"code\":\"not_found\",\"message\":\"No connection matches \\\"nope\\\".\"}}"
    );
}

#[tokio::test]
async fn v1_connection_create_patch_delete_shapes() {
    let dir = TestDir::new("crud");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let _env = EnvLock::for_dir(&dir);
    let state = state_for(&dir).await;

    let body = json!({
        "name": "Made",
        "host": " db.example ",
        "port": 5433,
        "database": " app ",
        "user": " ro ",
        "password": "secret-pw-123",
        "readOnly": true,
        "aiAccess": "read"
    });
    let (status, headers, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/connections",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(&text(&body)),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        header(&headers, header::CONTENT_TYPE).as_deref(),
        Some("application/json;charset=utf-8")
    );
    let created = json_body(&bytes);
    assert_eq!(
        keys(&created),
        vec![
            "id",
            "name",
            "color",
            "host",
            "port",
            "database",
            "user",
            "ssl",
            "readOnly",
            "production",
            "aiAccess",
            "createdAt",
            "managed",
            "hasPassword",
        ]
    );
    assert_eq!(created["name"], "Made");
    assert_eq!(created["host"], "db.example");
    assert_eq!(created["port"], 5433);
    assert_eq!(created["database"], "app");
    assert_eq!(created["user"], "ro");
    assert_eq!(created["readOnly"], true);
    assert_eq!(created["aiAccess"], "read");
    assert_eq!(created["managed"], false);
    assert_eq!(created["hasPassword"], true);
    let created_text = std::str::from_utf8(&bytes).expect("utf8");
    assert!(!created_text.contains("secret-pw-123"));
    assert!(!created_text.contains("password"));

    // The list shows the same connection with `access` last.
    let (status, _, bytes) = send(
        &state,
        Method::GET,
        "/api/v1/connections",
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rows = json_body(&bytes);
    let row = &rows[0];
    assert_eq!(
        keys(row),
        vec![
            "id",
            "name",
            "color",
            "host",
            "port",
            "database",
            "user",
            "ssl",
            "readOnly",
            "production",
            "aiAccess",
            "createdAt",
            "managed",
            "hasPassword",
            "access",
        ]
    );
    assert_eq!(row["access"], "read");

    // PATCH keeps omitted fields and trims explicit ones.
    let (status, _, bytes) = send(
        &state,
        Method::PATCH,
        &format!(
            "/api/v1/connections/{}",
            created["id"].as_str().expect("id")
        ),
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(r#"{"name":" Renamed ","readOnly":false,"production":true}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let patched = json_body(&bytes);
    assert_eq!(patched["name"], "Renamed");
    assert_eq!(patched["readOnly"], false);
    assert_eq!(patched["production"], true);
    assert_eq!(patched["host"], "db.example");
    assert_eq!(patched["hasPassword"], true);

    // A URL replaces the location; explicit fields win over it.
    let (status, _, bytes) = send(
        &state,
        Method::PATCH,
        &format!("/api/v1/connections/{}", created["id"].as_str().expect("id")),
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(r#"{"url":"postgres://other:pw@other.example:5433/other?sslmode=require","user":"explicit"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let patched = json_body(&bytes);
    assert_eq!(patched["host"], "other.example");
    assert_eq!(patched["port"], 5433);
    assert_eq!(patched["database"], "other");
    assert_eq!(patched["user"], "explicit");
    assert_eq!(patched["ssl"], "require");

    let (status, _, bytes) = send(
        &state,
        Method::DELETE,
        &format!(
            "/api/v1/connections/{}",
            created["id"].as_str().expect("id")
        ),
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(std::str::from_utf8(&bytes).expect("utf8"), "{\"ok\":true}");
    let (status, _, _) = send(
        &state,
        Method::DELETE,
        &format!(
            "/api/v1/connections/{}",
            created["id"].as_str().expect("id")
        ),
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn v1_connection_validation_bodies_match_zod() {
    let dir = TestDir::new("validation");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let _env = EnvLock::for_dir(&dir);
    let state = state_for(&dir).await;

    let cases = [
        (
            "{}",
            "{\"error\":{\"code\":\"invalid_connection\",\"message\":\"Give a url, or host, database and user.\"}}",
        ),
        (
            r#"{"url":"mysql://x/y"}"#,
            "{\"error\":{\"code\":\"invalid_url\",\"message\":\"That is not a postgres:// connection URL.\"}}",
        ),
        (
            r#"{"host":"h"}"#,
            "{\"error\":{\"code\":\"invalid_connection\",\"message\":\"Give a url, or host, database and user.\"}}",
        ),
        (
            r#"{"host":"h","database":"d","user":"u","port":"5432"}"#,
            "{\"error\":{\"code\":\"invalid_request\",\"message\":\"port: Invalid input: expected number, received string\"}}",
        ),
        (
            r#"{"host":"h","database":"d","user":"u","port":0}"#,
            "{\"error\":{\"code\":\"invalid_request\",\"message\":\"port: Too small: expected number to be >=1\"}}",
        ),
        (
            r#"{"host":"h","database":"d","user":"u","color":"pink"}"#,
            "{\"error\":{\"code\":\"invalid_request\",\"message\":\"color: Invalid option: expected one of \\\"neutral\\\"|\\\"blue\\\"|\\\"emerald\\\"|\\\"amber\\\"|\\\"rose\\\"|\\\"violet\\\"|\\\"cyan\\\"|\\\"orange\\\"\"}}",
        ),
        (
            r#"{"host":"h","database":"d","user":"u","ssh":5}"#,
            "{\"error\":{\"code\":\"invalid_request\",\"message\":\"ssh: Invalid input: expected object, received number\"}}",
        ),
        (
            r#"{"host":"h","database":"d","user":"u","ssh":{"host":"s","user":"u","auth":"key","privateKey":"nope"}}"#,
            "{\"error\":{\"code\":\"invalid_request\",\"message\":\"ssh.privateKey: That does not look like a private key. Paste the whole key, including the BEGIN and END lines.\"}}",
        ),
        (
            r#"{"host":"h","database":"d","user":"u","ssh":{"host":"s","user":"u","auth":"password"}}"#,
            "{\"error\":{\"code\":\"invalid_connection\",\"message\":\"Enter the SSH password.\"}}",
        ),
        (
            "[1]",
            "{\"error\":{\"code\":\"invalid_request\",\"message\":\"Invalid input: expected object, received array\"}}",
        ),
        (
            "null",
            "{\"error\":{\"code\":\"invalid_request\",\"message\":\"Invalid input: expected object, received null\"}}",
        ),
        (
            "{oops",
            "{\"error\":{\"code\":\"invalid_json\",\"message\":\"The request body is not valid JSON.\"}}",
        ),
    ];
    for (body, expected) in cases {
        let (status, _, bytes) = send(
            &state,
            Method::POST,
            "/api/v1/connections",
            &[
                ("x-powview-local-key", &key),
                ("content-type", "application/json"),
            ],
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            std::str::from_utf8(&bytes).expect("utf8"),
            expected,
            "{body}"
        );
    }
}

// ---------------------------------------------------------------------------
// Access rules
// ---------------------------------------------------------------------------

#[tokio::test]
async fn v1_connection_access_rules_match_the_reference() {
    let dir = TestDir::new("access");
    let _env = EnvLock::for_dir(&dir);

    // Connections first: the token allow-lists need their ids.
    let rw = seed_connection(connection_input("Writable", AiAccess::Write, false)).await;
    let ro = seed_connection(connection_input("Read only", AiAccess::Read, true)).await;
    let off = seed_connection(connection_input("Off", AiAccess::Off, false)).await;
    let tmp = seed_connection(connection_input("Temporary", AiAccess::Write, false)).await;

    let mut file = auth_file_with_admin().await;
    let admin = create_token(
        &mut file,
        "admin-bot",
        TokenScope::Admin,
        TokenConnections::All,
    );
    let reader = create_token(&mut file, "reader", TokenScope::Read, TokenConnections::All);
    let limited = create_token(
        &mut file,
        "limited-ro",
        TokenScope::Read,
        TokenConnections::Ids(vec![ro.id.clone()]),
    );
    let off_only = create_token(
        &mut file,
        "off-only",
        TokenScope::Read,
        TokenConnections::Ids(vec![off.id.clone()]),
    );
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state_for(&dir).await;

    // The user sees every connection, with access ignoring aiAccess.
    let users = json_body(
        &send(
            &state,
            Method::GET,
            "/api/v1/connections",
            &[("x-powview-local-key", &key)],
            None,
        )
        .await
        .2,
    );
    let by_id = |id: &str| {
        users
            .as_array()
            .expect("rows")
            .iter()
            .find(|row| row["id"] == id)
            .expect("row")
            .clone()
    };
    assert_eq!(by_id(&rw.id)["access"], "write");
    assert_eq!(by_id(&ro.id)["access"], "read");
    assert_eq!(by_id(&off.id)["access"], "write");

    // A read token sees every connection that is not off for AI, at read.
    let rows = json_body(
        &send(
            &state,
            Method::GET,
            "/api/v1/connections",
            &[("authorization", format!("Bearer {}", reader.token).as_str())],
            None,
        )
        .await
        .2,
    );
    assert_eq!(rows.as_array().expect("rows").len(), 3);
    assert!(
        rows.as_array()
            .expect("rows")
            .iter()
            .all(|row| row["access"] == "read")
    );

    // A limited token sees only its connection; off-only sees nothing.
    let rows = json_body(
        &send(
            &state,
            Method::GET,
            "/api/v1/connections",
            &[(
                "authorization",
                format!("Bearer {}", limited.token).as_str(),
            )],
            None,
        )
        .await
        .2,
    );
    assert_eq!(rows.as_array().expect("rows").len(), 1);
    assert_eq!(rows[0]["id"], ro.id);
    let (status, _, bytes) = send(
        &state,
        Method::GET,
        &format!("/api/v1/connections/{}/tables", rw.id),
        &[(
            "authorization",
            format!("Bearer {}", limited.token).as_str(),
        )],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        std::str::from_utf8(&bytes).expect("utf8"),
        format!(
            "{{\"error\":{{\"code\":\"not_found\",\"message\":\"No connection matches \\\"{}\\\".\"}}}}",
            rw.id
        )
    );
    let rows = json_body(
        &send(
            &state,
            Method::GET,
            "/api/v1/connections",
            &[(
                "authorization",
                format!("Bearer {}", off_only.token).as_str(),
            )],
            None,
        )
        .await
        .2,
    );
    assert_eq!(rows, json!([]));

    // Agents may create only read-only or AI-off connections.
    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/connections",
        &[
            ("authorization", &format!("Bearer {}", admin.token)),
            ("content-type", "application/json"),
        ],
        Some(r#"{"host":"h","database":"d","user":"u","aiAccess":"write"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        json_body(&bytes)["error"]["message"],
        "Agents cannot give a connection AI write access. Only the admin can do that in pow/view."
    );
    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/connections",
        &[
            ("authorization", &format!("Bearer {}", admin.token)),
            ("content-type", "application/json"),
        ],
        Some(r#"{"host":"h","database":"d","user":"u","aiAccess":"off"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(json_body(&bytes)["aiAccess"], "off");
    let off_id = json_body(&bytes)["id"].as_str().expect("id").to_owned();

    // Agents cannot loosen aiAccess or readOnly on edit.
    let (status, _, bytes) = send(
        &state,
        Method::PATCH,
        &format!("/api/v1/connections/{}", ro.id),
        &[
            ("authorization", &format!("Bearer {}", admin.token)),
            ("content-type", "application/json"),
        ],
        Some(r#"{"readOnly":false}"#),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        json_body(&bytes)["error"]["message"],
        "Agents cannot make a read-only connection writable. Only the admin can do that."
    );
    let (status, _, bytes) = send(
        &state,
        Method::PATCH,
        &format!("/api/v1/connections/{}", off.id),
        &[
            ("authorization", &format!("Bearer {}", admin.token)),
            ("content-type", "application/json"),
        ],
        Some(r#"{"aiAccess":"read"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        json_body(&bytes)["error"]["message"],
        "Agents can make AI access stricter, not looser. Only the admin can raise it."
    );

    // Agents may tighten, and unchanged values are not a change.
    let (status, _, bytes) = send(
        &state,
        Method::PATCH,
        &format!("/api/v1/connections/{}", tmp.id),
        &[
            ("authorization", &format!("Bearer {}", admin.token)),
            ("content-type", "application/json"),
        ],
        Some(r#"{"aiAccess":"read","name":"Temporary renamed"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&bytes)["aiAccess"], "read");
    assert_eq!(json_body(&bytes)["name"], "Temporary renamed");
    let (status, _, _) = send(
        &state,
        Method::PATCH,
        &format!("/api/v1/connections/{}", ro.id),
        &[
            ("authorization", &format!("Bearer {}", admin.token)),
            ("content-type", "application/json"),
        ],
        Some(r#"{"aiAccess":"read","readOnly":true,"name":"Read only renamed"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // A user may loosen both.
    let (status, _, bytes) = send(
        &state,
        Method::PATCH,
        &format!("/api/v1/connections/{}", ro.id),
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(r#"{"readOnly":false,"aiAccess":"write"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&bytes)["readOnly"], false);
    assert_eq!(json_body(&bytes)["aiAccess"], "write");

    // A token cannot reach an AI-off connection with a query.
    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/query",
        &[
            ("authorization", &format!("Bearer {}", admin.token)),
            ("content-type", "application/json"),
        ],
        Some(&text(&json!({"connection": off.id, "sql": "select 1"}))),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json_body(&bytes)["error"]["code"], "no_access");
    assert_eq!(
        json_body(&bytes)["error"]["message"],
        "AI access is off for \"Off\". An admin can turn it on in the connection settings."
    );

    // Delete the extra connection the agent made.
    let (status, _, _) = send(
        &state,
        Method::DELETE,
        &format!("/api/v1/connections/{off_id}"),
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn v1_ambiguous_connection_names_are_409() {
    let dir = TestDir::new("ambiguous");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let _env = EnvLock::for_dir(&dir);
    let state = state_for(&dir).await;
    seed_connection(connection_input("Same", AiAccess::Read, false)).await;
    seed_connection(connection_input("Same", AiAccess::Read, false)).await;

    let (status, _, bytes) = send(
        &state,
        Method::PATCH,
        "/api/v1/connections/Same",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some("{}"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(json_body(&bytes)["error"]["code"], "ambiguous_connection");
    assert_eq!(
        json_body(&bytes)["error"]["message"],
        "More than one connection is named \"Same\". Use its id instead."
    );

    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/tokens",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(r#"{"name":"ambiguous","connections":["Same"]}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(json_body(&bytes)["error"]["code"], "ambiguous_connection");
}

// ---------------------------------------------------------------------------
// Queries and the audit log
// ---------------------------------------------------------------------------

#[tokio::test]
async fn v1_query_denials_are_audited() {
    let dir = TestDir::new("query-audit");
    let _env = EnvLock::for_dir(&dir);
    let rw = seed_connection(connection_input("Writable", AiAccess::Write, false)).await;
    let ro = seed_connection(connection_input("Locked", AiAccess::Write, true)).await;
    let off = seed_connection(connection_input("Off", AiAccess::Off, false)).await;

    let mut file = auth_file_with_admin().await;
    let reader = create_token(&mut file, "reader", TokenScope::Read, TokenConnections::All);
    let writer = create_token(
        &mut file,
        "writer",
        TokenScope::Write,
        TokenConnections::All,
    );
    let off_user = create_token(
        &mut file,
        "off-user",
        TokenScope::Admin,
        TokenConnections::Ids(vec![off.id.clone()]),
    );
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state_for(&dir).await;

    // A read token cannot write, even with write: true.
    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/query",
        &[
            ("authorization", &format!("Bearer {}", reader.token)),
            ("content-type", "application/json"),
        ],
        Some(&text(
            &json!({"connection": rw.id, "sql": "delete from customers where false", "write": true}),
        )),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json_body(&bytes)["error"]["code"], "write_denied");
    assert_eq!(
        json_body(&bytes)["error"]["message"],
        "This token has read scope. Use a token with write scope to run writes."
    );

    // A read-only connection refuses a write from a write-scope token.
    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/query",
        &[
            ("authorization", &format!("Bearer {}", writer.token)),
            ("content-type", "application/json"),
        ],
        Some(&text(
            &json!({"connection": ro.id, "sql": "delete from customers where false", "write": true}),
        )),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json_body(&bytes)["error"]["code"], "write_denied");
    assert_eq!(
        json_body(&bytes)["error"]["message"],
        "\"Locked\" is read-only. Writes need the connection to be writable."
    );

    // An unknown connection is 404 and still audited.
    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/query",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(r#"{"connection":"no-such","sql":"select 1"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        std::str::from_utf8(&bytes).expect("utf8"),
        "{\"error\":{\"code\":\"not_found\",\"message\":\"No connection matches \\\"no-such\\\".\"}}"
    );

    // An invalid body names the first bad field.
    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/query",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some("{\"connection\":\"x\"}"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        std::str::from_utf8(&bytes).expect("utf8"),
        "{\"error\":{\"code\":\"invalid_request\",\"message\":\"sql: Invalid input: expected string, received undefined\"}}"
    );

    // An AI-off connection refuses a token before any database call.
    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/query",
        &[
            ("authorization", &format!("Bearer {}", off_user.token)),
            ("content-type", "application/json"),
        ],
        Some(&text(&json!({"connection": off.id, "sql": "select 1"}))),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json_body(&bytes)["error"]["code"], "no_access");
    assert_eq!(
        json_body(&bytes)["error"]["message"],
        "AI access is off for \"Off\". An admin can turn it on in the connection settings."
    );

    // The refused write and the unknown connection are in the log with the
    // token's name and id.
    let (status, _, bytes) = send(
        &state,
        Method::GET,
        "/api/v1/audit",
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let entries = json_body(&bytes);
    let entry = entries
        .as_array()
        .expect("entries")
        .iter()
        .find(|entry| {
            entry["sql"] == "delete from customers where false" && entry["actor"] == "reader"
        })
        .expect("the refused write is logged");
    assert_eq!(entry["source"], "api");
    assert_eq!(entry["actor"], "reader");
    assert_eq!(entry["ok"], false);
    assert_eq!(entry["access"], "write");
    assert_eq!(entry["tokenId"], reader.info.id);
    assert_eq!(entry["connectionId"], rw.id);
    assert_eq!(
        keys(entry),
        vec![
            "at",
            "source",
            "actor",
            "tokenId",
            "connectionId",
            "connectionName",
            "database",
            "access",
            "sql",
            "ok",
            "error",
            "durationMs",
        ]
    );
    assert!(
        entries
            .as_array()
            .expect("entries")
            .iter()
            .any(|entry| entry["connectionId"] == "no-such"
                && entry["source"] == "api"
                && entry["ok"] == false)
    );

    // Only the signed-in admin (or local user) reads tokens and audit.
    for (method, path) in [
        (Method::GET, "/api/v1/tokens"),
        (Method::POST, "/api/v1/tokens"),
        (Method::GET, "/api/v1/audit"),
    ] {
        let (status, _, bytes) = send(
            &state,
            method.clone(),
            path,
            &[
                ("authorization", &format!("Bearer {}", reader.token)),
                ("content-type", "application/json"),
            ],
            Some("{}"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
        assert_eq!(
            json_body(&bytes)["error"]["message"],
            "Only the signed-in admin can manage tokens and read the audit log."
        );
    }

    // The audit limit must be a whole number from 1 to 1000.
    for query in ["?limit=0", "?limit=abc", "?limit=1001", "?limit=1.5"] {
        let (status, _, bytes) = send(
            &state,
            Method::GET,
            &format!("/api/v1/audit{query}"),
            &[("x-powview-local-key", &key)],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
        assert_eq!(
            std::str::from_utf8(&bytes).expect("utf8"),
            "{\"error\":{\"code\":\"invalid_request\",\"message\":\"limit must be a whole number from 1 to 1000.\"}}"
        );
    }
    let (status, _, bytes) = send(
        &state,
        Method::GET,
        "/api/v1/audit?limit=1",
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&bytes).as_array().expect("entries").len(), 1);
}

// ---------------------------------------------------------------------------
// Tokens
// ---------------------------------------------------------------------------

#[tokio::test]
async fn v1_token_lifecycle() {
    let dir = TestDir::new("tokens");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let _env = EnvLock::for_dir(&dir);
    let state = state_for(&dir).await;
    let seeded = seed_connection(connection_input("Read only renamed", AiAccess::Read, true)).await;

    let (status, headers, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/tokens",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(r#"{"name":"cli","scope":"read","connections":["Read only renamed"],"expiresInDays":null}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        header(&headers, header::CONTENT_TYPE).as_deref(),
        Some("application/json;charset=utf-8")
    );
    let created = json_body(&bytes);
    assert_eq!(keys(&created), vec!["token", "info"]);
    assert_eq!(
        keys(&created["info"]),
        vec![
            "id",
            "name",
            "prefix",
            "scope",
            "connections",
            "createdAt",
            "expiresAt",
        ]
    );
    let token = created["token"].as_str().expect("token");
    assert!(token.starts_with("powview_"));
    assert_eq!(created["info"]["name"], "cli");
    assert_eq!(created["info"]["scope"], "read");
    assert_eq!(created["info"]["expiresAt"], Value::Null);
    assert_eq!(created["info"]["connections"], json!([seeded.id]));

    // The list never includes the hash; a user may mint and use the token.
    let (status, _, bytes) = send(
        &state,
        Method::GET,
        "/api/v1/tokens",
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let list = json_body(&bytes);
    let row = list
        .as_array()
        .expect("tokens")
        .iter()
        .find(|row| row["id"] == created["info"]["id"])
        .expect("created token is listed");
    assert!(!keys(row).contains(&"hash"));
    assert_eq!(
        keys(row),
        vec![
            "id",
            "name",
            "prefix",
            "scope",
            "connections",
            "createdAt",
            "expiresAt",
        ]
    );
    let (status, _, _) = send(
        &state,
        Method::GET,
        "/api/v1/connections",
        &[("authorization", format!("Bearer {}", token).as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // An agent cannot revoke a token; a user can, and the token stops working.
    let (status, _, bytes) = send(
        &state,
        Method::DELETE,
        &format!(
            "/api/v1/tokens/{}",
            created["info"]["id"].as_str().expect("id")
        ),
        &[("authorization", format!("Bearer {}", token).as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        json_body(&bytes)["error"]["message"],
        "Only the signed-in admin can manage tokens and read the audit log."
    );
    let (status, _, bytes) = send(
        &state,
        Method::DELETE,
        &format!(
            "/api/v1/tokens/{}",
            created["info"]["id"].as_str().expect("id")
        ),
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(std::str::from_utf8(&bytes).expect("utf8"), "{\"ok\":true}");
    let (status, _, _) = send(
        &state,
        Method::GET,
        "/api/v1/connections",
        &[("authorization", format!("Bearer {}", token).as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, bytes) = send(
        &state,
        Method::DELETE,
        &format!(
            "/api/v1/tokens/{}",
            created["info"]["id"].as_str().expect("id")
        ),
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        std::str::from_utf8(&bytes).expect("utf8"),
        "{\"error\":{\"code\":\"not_found\",\"message\":\"Token not found.\"}}"
    );

    // A token cannot be limited to a connection that does not exist.
    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/tokens",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(r#"{"name":"bad","connections":["nope"]}"#),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        std::str::from_utf8(&bytes).expect("utf8"),
        "{\"error\":{\"code\":\"not_found\",\"message\":\"No connection matches \\\"nope\\\".\"}}"
    );

    let cases = [
        (
            "{}",
            "name: Invalid input: expected string, received undefined",
        ),
        (
            r#"{"name":"  "}"#,
            "name: Too small: expected string to have >=1 characters",
        ),
        (
            r#"{"name":"x","scope":"root"}"#,
            "scope: Invalid option: expected one of \"read\"|\"write\"|\"admin\"",
        ),
        (
            r#"{"name":"x","connections":[]}"#,
            "connections: Too small: expected array to have >=1 items",
        ),
        (
            r#"{"name":"x","connections":"nope"}"#,
            "connections: Invalid input",
        ),
        (
            r#"{"name":"x","connections":[" "]}"#,
            "connections.0: Too small: expected string to have >=1 characters",
        ),
        (
            r#"{"name":"x","expiresInDays":0}"#,
            "expiresInDays: Too small: expected number to be >=1",
        ),
        (
            r#"{"name":"x","expiresInDays":1.5}"#,
            "expiresInDays: Invalid input",
        ),
        (
            r#"{"name":"x","expiresInDays":3651}"#,
            "expiresInDays: Too big: expected number to be <=3650",
        ),
    ];
    for (body, message) in cases {
        let (status, _, bytes) = send(
            &state,
            Method::POST,
            "/api/v1/tokens",
            &[
                ("x-powview-local-key", &key),
                ("content-type", "application/json"),
            ],
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(json_body(&bytes)["error"]["code"], "invalid_request");
        assert_eq!(
            json_body(&bytes)["error"]["message"],
            Value::String(message.to_owned()),
            "{body}"
        );
    }
}

// ---------------------------------------------------------------------------
// Sessions, same-origin rules and auth off
// ---------------------------------------------------------------------------

#[tokio::test]
async fn v1_cookie_rules_and_auth_off() {
    let dir = TestDir::new("cookies");
    let file = auth_file_with_admin().await;
    save_auth(&dir, &file);
    let env = EnvLock::for_dir(&dir);
    let state = state_for(&dir).await;
    let session = state
        .auth()
        .sign_in("admin", PASSWORD, "127.0.0.1")
        .await
        .expect("signs in");
    let cookie = format!("{SESSION_COOKIE}={}", session.token);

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
    drop(env);
    let off_dir = TestDir::new("auth-off");
    let _off_env = EnvLock::for_dir(&off_dir);
    let disabled = ApiState::new(ServerConfig {
        auth_enabled: false,
        ..ServerConfig::for_tests(off_dir.path().to_owned())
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

// ---------------------------------------------------------------------------
// Live PostgreSQL (opt-in)
// ---------------------------------------------------------------------------

/// Exercises the database-backed happy paths against a real PostgreSQL server.
///
/// ```text
/// P5D1_TEST_DATABASE_URL=postgres://demo:demo@127.0.0.1:55470/shop \
///   cargo test -p powview-server --test v1_api -- --ignored
/// ```
#[tokio::test]
#[ignore = "needs P5D1_TEST_DATABASE_URL and a live PostgreSQL server"]
async fn v1_query_tables_and_describe_against_live_postgres() {
    let url = std::env::var("P5D1_TEST_DATABASE_URL").expect("P5D1_TEST_DATABASE_URL");
    let parsed = powview_core::store::parse_connection_url(&url).expect("postgres URL");
    let dir = TestDir::new("live-pg");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let _env = EnvLock::for_dir(&dir);
    let state = state_for(&dir).await;
    let mut input = connection_input("Live", AiAccess::Write, false);
    input.host = parsed.host;
    input.port = parsed.port;
    input.database = parsed.database;
    input.user = parsed.user;
    input.password = Some(parsed.password);
    input.ssl = parsed.ssl;
    let connection = seed_connection(input).await;
    // Self-seed the objects this test reads (and drop them at the end), so a
    // fresh database works without manual setup.
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .expect("seed pool connects");
    sqlx::query("DROP TABLE IF EXISTS public.p5d1_items")
        .execute(&pool)
        .await
        .expect("drop stale table");
    sqlx::query("CREATE TABLE public.p5d1_items (id serial PRIMARY KEY, name text NOT NULL)")
        .execute(&pool)
        .await
        .expect("seed table");

    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/query",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(&text(&json!({
            "connection": connection.id,
            "sql": "select 1 as one, 'two' as two",
            "maxRows": 10
        }))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let result = json_body(&bytes);
    assert_eq!(
        keys(&result),
        vec![
            "columns",
            "rows",
            "rowCount",
            "truncated",
            "durationMs",
            "command"
        ]
    );
    assert_eq!(
        result["columns"],
        json!([{"name":"one","type":"int4"},{"name":"two","type":"text"}])
    );
    assert_eq!(result["rows"], json!([{"one":"1","two":"two"}]));
    assert_eq!(result["rowCount"], 1);
    assert_eq!(result["truncated"], false);
    assert_eq!(result["command"], "SELECT");

    let (status, _, bytes) = send(
        &state,
        Method::GET,
        &format!("/api/v1/connections/{}/tables", connection.id),
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let tables = json_body(&bytes);
    assert!(tables.as_array().expect("tables").iter().any(|table| {
        table["schema"] == "public" && table["name"] == "p5d1_items" && table["kind"] == "r"
    }));

    let (status, _, bytes) = send(
        &state,
        Method::GET,
        &format!(
            "/api/v1/connections/{}/tables/public/p5d1_items",
            connection.id
        ),
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let description = json_body(&bytes);
    assert_eq!(description["schema"], "public");
    assert_eq!(description["name"], "p5d1_items");
    assert_eq!(
        keys(&description),
        vec!["schema", "name", "kind", "comment", "columns", "indexes"]
    );
    assert_eq!(
        keys(&description["columns"][0]),
        vec![
            "name",
            "type",
            "nullable",
            "default",
            "primaryKey",
            "references"
        ]
    );

    let (status, _, bytes) = send(
        &state,
        Method::GET,
        "/api/v1/audit?limit=1",
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let entries = json_body(&bytes);
    assert_eq!(entries[0]["source"], "api");
    assert_eq!(entries[0]["actor"], "local CLI");
    assert_eq!(entries[0]["ok"], true);
    assert_eq!(entries[0]["rowCount"], 1);
    assert_eq!(entries[0]["connectionId"], connection.id);

    sqlx::query("DROP TABLE IF EXISTS public.p5d1_items")
        .execute(&pool)
        .await
        .expect("drop seed table");
    pool.close().await;
}
