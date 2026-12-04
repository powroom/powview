//! Shared helpers for the Phase 5C-1 route tests.
//!
//! Every test runs in its own data directory and takes [`ENV_LOCK`] first: the
//! store, audit log and secret modules read `POWVIEW_DATA_DIR` from the
//! process environment on every call (like the reference), and Rust tests in a
//! binary run in parallel threads of one process.

#![allow(dead_code)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use powview_core::auth;
use powview_core::auth_file::{self, AuthFile};
use powview_server::{ApiState, ServerConfig, build_router};
use serde_json::{Value, json};
use tower::ServiceExt;

/// The admin password the tests create.
pub const PASSWORD: &str = "correct horse battery";

/// Serializes every test that touches the process environment.
pub static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const ENV_VARS: [&str; 9] = [
    "POWVIEW_DATA_DIR",
    "POWVIEW_CONFIG",
    "POWVIEW_CONNECTIONS",
    "POWVIEW_SECRET",
    "POWVIEW_AUTH",
    "POWVIEW_ADMIN_USER",
    "POWVIEW_ADMIN_PASSWORD",
    "POWVIEW_UPDATE_CHECK",
    "POWVIEW_UPDATE_URL",
];

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A temp data dir that removes itself, even when a test fails.
pub struct TestDir(PathBuf);

impl TestDir {
    pub fn new(name: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let path =
            std::env::temp_dir().join(format!("powview-5c1-{}-{id}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("temp dir creates");
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn auth_path(&self) -> PathBuf {
        self.0.join("auth.json")
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A test directory plus the environment pointing at it. The previous values
/// are restored when the guard drops.
pub struct EnvDir {
    pub dir: TestDir,
    previous: Vec<(&'static str, Option<String>)>,
}

impl EnvDir {
    pub fn new(name: &str) -> Self {
        let dir = TestDir::new(name);
        let previous: Vec<(&'static str, Option<String>)> = ENV_VARS
            .iter()
            .map(|name| (*name, std::env::var(name).ok()))
            .collect();
        // SAFETY: every test in this binary takes ENV_LOCK for its whole body,
        // so no other thread reads or writes these variables concurrently.
        unsafe {
            for name in ENV_VARS {
                std::env::remove_var(name);
            }
            std::env::set_var("POWVIEW_DATA_DIR", dir.path());
        }
        Self { dir, previous }
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }
}

impl Drop for EnvDir {
    fn drop(&mut self) {
        // SAFETY: see `EnvDir::new`.
        unsafe {
            for (name, value) in &self.previous {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }
}

pub async fn state_with(dir: &TestDir, configure: impl FnOnce(&mut ServerConfig)) -> ApiState {
    let mut config = ServerConfig::for_tests(dir.path().to_owned());
    configure(&mut config);
    ApiState::new(config).await.expect("state builds")
}

pub async fn state(dir: &TestDir) -> ApiState {
    state_with(dir, |_| {}).await
}

/// Writes an auth file with an admin (and no tokens).
pub async fn seed_admin(dir: &TestDir) -> AuthFile {
    let mut file = AuthFile::fresh().expect("fresh auth file");
    let password = PASSWORD.to_owned();
    let mut working = file.clone();
    file = tokio::task::spawn_blocking(move || {
        auth::setup_admin(&mut working, "admin", &password).map(|()| working)
    })
    .await
    .expect("task joins")
    .expect("admin creates");
    auth_file::save(&dir.auth_path(), &file).expect("auth file saves");
    file
}

/// Writes an auth file with an admin and the reference's two fixture tokens.
pub async fn seed_admin_with_tokens(dir: &TestDir) -> AuthFile {
    let file = seed_admin(dir).await;
    let text = std::fs::read_to_string(dir.auth_path()).expect("auth file reads");
    let mut value: Value = serde_json::from_str(&text).expect("auth json");
    value["tokens"] = tokens_fixture();
    std::fs::write(
        dir.auth_path(),
        serde_json::to_string(&value).expect("json"),
    )
    .expect("auth file writes");
    file
}

/// The tokens the Bun oracle listed for `shapes.ts`.
pub fn tokens_fixture() -> Value {
    json!([
        {
            "id": "tok00001",
            "name": "Old",
            "prefix": "powview_abc",
            "scope": "read",
            "connections": "all",
            "createdAt": "2024-01-01T00:00:00.000Z",
            "expiresAt": null,
            "hash": "2d3f5b0cbf3b6c1f3a5c0f3b8f4e9a1d2c3b4a59687766554433221100ffeedd"
        },
        {
            "id": "tok00002",
            "name": "New",
            "prefix": "powview_def",
            "scope": "admin",
            "connections": ["saved01"],
            "createdAt": "2024-01-02T00:00:00.000Z",
            "expiresAt": "2024-02-01T00:00:00.000Z",
            "lastUsedAt": "2024-01-03T00:00:00.000Z",
            "hash": "3e4f6c1dc04c7d2f4b6d1f4c9f5fab2e3d4c5b6a79887766554433221100ffaa"
        }
    ])
}

/// The connections fixture the Bun oracle serialized for `shapes.ts`.
pub fn connections_fixture() -> Value {
    json!({
        "version": 1,
        "connections": [
            {
                "id": "saved01",
                "name": "Saved",
                "color": "blue",
                "host": "db.invalid",
                "port": 5432,
                "database": "shop",
                "user": "app",
                "ssl": "disable",
                "readOnly": false,
                "production": false,
                "aiAccess": "read",
                "createdAt": "2024-01-01T00:00:00.000Z",
                "lastUsedAt": "2024-01-02T00:00:00.000Z",
                "managed": false,
                "password": "enc:v1:iv:body",
                "ssh": {
                    "host": "bastion",
                    "port": 22,
                    "user": "deploy",
                    "auth": "password",
                    "password": "enc:v1:iv:ssh",
                    "hostKey": "SHA256:abc"
                }
            },
            {
                "id": "newer001",
                "name": "Newer",
                "color": "emerald",
                "host": "db2.invalid",
                "port": 5433,
                "database": "shop2",
                "user": "app2",
                "ssl": "require",
                "readOnly": true,
                "production": true,
                "aiAccess": "write",
                "createdAt": "2024-01-03T00:00:00.000Z",
                "managed": false
            }
        ]
    })
}

pub fn write_connections(dir: &TestDir, value: &Value) {
    std::fs::write(
        dir.path().join("connections.json"),
        serde_json::to_string(value).expect("json"),
    )
    .expect("connections file writes");
}

/// `GET /api/session` as the Bun oracle printed it before setup.
pub const STATE_BEFORE_SETUP: &str =
    r#"{"authEnabled":true,"setupRequired":true,"authenticated":false,"username":null}"#;

/// The list `listConnections().map(toInfo)` produced in Bun for
/// [`connections_fixture`], byte for byte.
pub const CONNECTIONS_LIST_BEFORE: &str = r#"[{"id":"newer001","name":"Newer","color":"emerald","host":"db2.invalid","port":5433,"database":"shop2","user":"app2","ssl":"require","readOnly":true,"production":true,"aiAccess":"write","managed":false,"createdAt":"2024-01-03T00:00:00.000Z","hasPassword":false},{"id":"saved01","name":"Saved","color":"blue","host":"db.invalid","port":5432,"database":"shop","user":"app","ssl":"disable","readOnly":false,"production":false,"aiAccess":"read","managed":false,"createdAt":"2024-01-01T00:00:00.000Z","lastUsedAt":"2024-01-02T00:00:00.000Z","hasPassword":true,"ssh":{"host":"bastion","port":22,"user":"deploy","auth":"password","hasPassword":true,"hasKey":false,"hostKey":"SHA256:abc"}}]"#;

/// `toInfo(await getConnection('saved01'))` from Bun, byte for byte.
pub const CONNECTION_SAVED_BEFORE: &str = r#"{"id":"saved01","name":"Saved","color":"blue","host":"db.invalid","port":5432,"database":"shop","user":"app","ssl":"disable","readOnly":false,"production":false,"aiAccess":"read","managed":false,"createdAt":"2024-01-01T00:00:00.000Z","lastUsedAt":"2024-01-02T00:00:00.000Z","hasPassword":true,"ssh":{"host":"bastion","port":22,"user":"deploy","auth":"password","hasPassword":true,"hasKey":false,"hostKey":"SHA256:abc"}}"#;

/// `await listApiTokens()` from Bun, byte for byte.
pub const TOKENS_BEFORE: &str = r#"[{"id":"tok00002","name":"New","prefix":"powview_def","scope":"admin","connections":["saved01"],"createdAt":"2024-01-02T00:00:00.000Z","expiresAt":"2024-02-01T00:00:00.000Z","lastUsedAt":"2024-01-03T00:00:00.000Z"},{"id":"tok00001","name":"Old","prefix":"powview_abc","scope":"read","connections":"all","createdAt":"2024-01-01T00:00:00.000Z","expiresAt":null}]"#;

/// `readAudit(10)` from Bun, byte for byte.
pub const AUDIT_BEFORE: &str = r#"[{"at":"2024-01-02T00:00:00.000Z","source":"mcp","actor":"agent","tokenId":"tok00001","connectionId":"saved01","connectionName":"Saved","database":"shop","access":"write","sql":"update x set y=1","ok":false,"error":"boom","rowCount":null,"durationMs":3},{"at":"2024-01-01T00:00:00.000Z","source":"api","actor":"admin","connectionId":"saved01","connectionName":"Saved","database":"shop","access":"read","sql":"select 1","ok":true,"rowCount":1,"durationMs":2}]"#;

/// Runs one request with a default allowed Host and a socket address.
pub async fn send(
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
    let mut request = builder
        .body(body.map_or_else(Body::empty, |text| Body::from(text.to_owned())))
        .expect("request builds");
    request.extensions_mut().insert(ConnectInfo(
        "127.0.0.1:45678".parse::<SocketAddr>().expect("socket"),
    ));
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

pub fn json_body(body: &[u8]) -> Value {
    serde_json::from_slice(body).expect("body is JSON")
}

pub fn text_body(body: &[u8]) -> String {
    std::str::from_utf8(body).expect("utf8 body").to_owned()
}

pub fn header(headers: &HeaderMap, name: header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

/// The `powview_session=...` pair from a `Set-Cookie` header.
pub fn session_cookie(headers: &HeaderMap) -> String {
    let cookie = header(headers, header::SET_COOKIE).expect("set-cookie");
    cookie.split(';').next().expect("pair").to_owned()
}

/// Signs in and returns the cookie, failing the test on any problem.
pub async fn login(state: &ApiState, username: &str, password: &str) -> String {
    let body = json!({ "username": username, "password": password }).to_string();
    let (status, headers, response) = send(
        state,
        Method::POST,
        "/api/session/login",
        &[("content-type", "application/json")],
        Some(&body),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "login: {}", text_body(&response));
    session_cookie(&headers)
}

/// The test database URL, when the live suite is enabled.
pub fn test_database_url() -> Option<String> {
    std::env::var("POWVIEW_TEST_DATABASE_URL")
        .ok()
        .filter(|value| !value.is_empty())
}

/// Host, port, user, password and database of the test server.
pub struct PgTarget {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub database: String,
}

pub fn pg_target(url: &str) -> PgTarget {
    let url = url::Url::parse(url).expect("test database URL parses");
    PgTarget {
        host: url.host_str().expect("host").to_owned(),
        port: url.port().expect("port"),
        user: url.username().to_owned(),
        password: url.password().unwrap_or_default().to_owned(),
        database: url.path().trim_start_matches('/').to_owned(),
    }
}

/// The body of a live connection input for the test server.
pub fn live_connection_body(target: &PgTarget, name: &str) -> Value {
    json!({
        "name": name,
        "color": "blue",
        "host": target.host,
        "port": target.port,
        "database": target.database,
        "user": target.user,
        "password": target.password,
        "ssl": "disable",
        "readOnly": false
    })
}
