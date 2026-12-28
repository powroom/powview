//! Shared helpers for the powview-server integration tests.
//!
//! Every test runs in its own data directory, which it gives to the server in the configuration
//! ([`server_config`]). No test changes the process environment, so the tests of a binary run at
//! the same time.

#![allow(dead_code)]

pub mod cleanup;
#[path = "../../../powview-core/tests/common/program.rs"]
pub mod program;
pub mod requests;
pub mod seed;

pub use requests::send;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use axum::http::{HeaderMap, Method, StatusCode, header};
use powview_core::auth::file::{self, AuthFile, TokenConnections, TokenScope};
use powview_core::auth::password;
use powview_core::auth::token::{self, CreateTokenOptions, CreatedToken, TokenExpiry};
use powview_core::config::DataSettings;
use powview_core::connections::store::ConnectionStore;
use powview_core::connections::types::{
    AiAccess, ConnectionColor, ConnectionConfig, ConnectionInput, SshInputUpdate, SslMode,
};
use powview_core::postgres::{Cell, ConnectOptions, Pool};
use powview_core::query::cancel::CancelSignal;
use powview_core::query::execute::execute_sql;
use powview_server::{ApiState, ServerConfig, build_router};
use serde_json::{Value, json};

/// The admin password the tests create.
pub const PASSWORD: &str = "correct horse battery";
/// The address of a client on this machine.
pub const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A temp data dir that removes itself, even when a test fails.
pub struct TestDir(PathBuf);

impl TestDir {
    pub fn new(name: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let path =
            std::env::temp_dir().join(format!("powview-test-{}-{id}-{name}", std::process::id()));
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

pub async fn state_with(dir: &TestDir, configure: impl FnOnce(&mut ServerConfig)) -> ApiState {
    let mut config = server_config(dir.path().to_owned());
    configure(&mut config);
    ApiState::new(config).await.expect("state builds")
}

pub async fn state(dir: &TestDir) -> ApiState {
    state_with(dir, |_| {}).await
}

/// A fresh auth file with the `admin` account, hashed off the async runtime.
pub async fn auth_file_with_admin() -> AuthFile {
    tokio::task::spawn_blocking(|| {
        let mut file = AuthFile::fresh().expect("fresh auth file");
        password::setup_admin(&mut file, "admin", PASSWORD).expect("admin is created");
        file
    })
    .await
    .expect("task joins")
}

pub fn save_auth(dir: &TestDir, file: &AuthFile) {
    file::save(&dir.auth_path(), file).expect("auth file saves");
}

pub fn local_key(file: &AuthFile) -> String {
    file.local_key.clone()
}

/// Creates a token in `file` with the default expiry, as the server does, and returns it with its
/// secret value.
pub fn create_token(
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
        chrono::Utc::now(),
    )
    .expect("token creates")
}

/// A port of 127.0.0.1 that nothing listens on: for a server that a test starts, or for a
/// connection that must fail. It is found by binding port 0 and letting it go.
pub fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("a local port is free")
        .local_addr()
        .expect("the listener has an address")
        .port()
}

/// The keys of a JSON object, in order.
pub fn keys(value: &Value) -> Vec<&str> {
    value
        .as_object()
        .expect("an object")
        .keys()
        .map(String::as_str)
        .collect()
}

/// Writes an auth file with an admin (and no tokens).
pub async fn seed_admin(dir: &TestDir) -> AuthFile {
    let file = auth_file_with_admin().await;
    save_auth(dir, &file);
    file
}

/// Writes an auth file with an admin and the two fixture tokens.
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

/// Two stored API tokens: one read-only for all connections, one admin for `saved01`.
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

/// A `connections.json` with two saved connections, one with SSH and stored secrets.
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

/// The exact `GET /api/session` body before setup.
pub const STATE_BEFORE_SETUP: &str =
    r#"{"authEnabled":true,"setupRequired":true,"authenticated":false,"username":null}"#;

/// The exact `GET /api/connections` body for [`connections_fixture`]: newest
/// first, secrets reduced to `hasPassword`/`hasKey`.
pub const CONNECTIONS_LIST_BEFORE: &str = r#"[{"id":"newer001","name":"Newer","color":"emerald","host":"db2.invalid","port":5433,"database":"shop2","user":"app2","ssl":"require","readOnly":true,"production":true,"aiAccess":"write","managed":false,"createdAt":"2024-01-03T00:00:00.000Z","hasPassword":false},{"id":"saved01","name":"Saved","color":"blue","host":"db.invalid","port":5432,"database":"shop","user":"app","ssl":"disable","readOnly":false,"production":false,"aiAccess":"read","managed":false,"createdAt":"2024-01-01T00:00:00.000Z","lastUsedAt":"2024-01-02T00:00:00.000Z","hasPassword":true,"ssh":{"host":"bastion","port":22,"user":"deploy","auth":"password","hasPassword":true,"hasKey":false,"hostKey":"SHA256:abc"}}]"#;

/// The exact `GET /api/connections/saved01` body for [`connections_fixture`].
pub const CONNECTION_SAVED_BEFORE: &str = r#"{"id":"saved01","name":"Saved","color":"blue","host":"db.invalid","port":5432,"database":"shop","user":"app","ssl":"disable","readOnly":false,"production":false,"aiAccess":"read","managed":false,"createdAt":"2024-01-01T00:00:00.000Z","lastUsedAt":"2024-01-02T00:00:00.000Z","hasPassword":true,"ssh":{"host":"bastion","port":22,"user":"deploy","auth":"password","hasPassword":true,"hasKey":false,"hostKey":"SHA256:abc"}}"#;

/// The exact `GET /api/tokens` body for [`tokens_fixture`]: newest first, no hashes.
pub const TOKENS_BEFORE: &str = r#"[{"id":"tok00002","name":"New","prefix":"powview_def","scope":"admin","connections":["saved01"],"createdAt":"2024-01-02T00:00:00.000Z","expiresAt":"2024-02-01T00:00:00.000Z","lastUsedAt":"2024-01-03T00:00:00.000Z"},{"id":"tok00001","name":"Old","prefix":"powview_abc","scope":"read","connections":"all","createdAt":"2024-01-01T00:00:00.000Z","expiresAt":null}]"#;

/// The exact `GET /api/audit?limit=10` body for the seeded audit log, newest first.
pub const AUDIT_BEFORE: &str = r#"[{"at":"2024-01-02T00:00:00.000Z","source":"mcp","actor":"agent","tokenId":"tok00001","connectionId":"saved01","connectionName":"Saved","database":"shop","access":"write","sql":"update x set y=1","ok":false,"error":"boom","rowCount":null,"durationMs":3},{"at":"2024-01-01T00:00:00.000Z","source":"api","actor":"admin","connectionId":"saved01","connectionName":"Saved","database":"shop","access":"read","sql":"select 1","ok":true,"rowCount":1,"durationMs":2}]"#;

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

/// Options of our own client for the test database at `url`: no SSH tunnel, not read-only.
pub fn connect_options(url: &str) -> ConnectOptions {
    let target = pg_target(url);
    ConnectOptions {
        host: target.host,
        port: target.port,
        tunnel: None,
        user: target.user,
        password: Some(target.password).filter(|password| !password.is_empty()),
        database: target.database,
        ssl: SslMode::Disable,
        read_only: false,
    }
}

/// A pool of our own client for the test database at `url`.
pub fn pool(url: &str) -> Pool {
    Pool::new(connect_options(url)).expect("test database options are valid")
}

/// Runs a script of one or more statements. Panics with the script and the error when a statement
/// fails.
pub async fn run(pool: &Pool, sql: &str) {
    let result = execute_sql(pool, sql, 1, &CancelSignal::new())
        .await
        .unwrap_or_else(|error| panic!("{sql}\n{error}"));
    if let Some(error) = result.error {
        panic!("{sql}\n{error:?}");
    }
}

/// The rows of a query, with every value as text. Panics with the query when it fails.
pub async fn rows(pool: &Pool, sql: &str) -> Vec<Vec<Cell>> {
    let mut connection = pool.get().await.expect("a connection");
    let answer = connection
        .read(sql, usize::MAX)
        .await
        .unwrap_or_else(|error| panic!("{sql}\n{error}"));
    connection.release();
    answer.rows
}

/// The one text value of a query that returns one row with one column. Panics for any other
/// result.
pub async fn value(pool: &Pool, sql: &str) -> String {
    match rows(pool, sql).await.as_slice() {
        [row] => match row.as_slice() {
            [Cell::Text(text)] => text.clone(),
            other => panic!("{sql}\nexpected one text value, got {other:?}"),
        },
        other => panic!("{sql}\nexpected one row, got {} rows", other.len()),
    }
}

/// Polls `check` until it is true. The test fails when that does not happen within 30 seconds.
pub async fn wait_until(description: &str, mut check: impl AsyncFnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        if check().await {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{description} did not hold within 30 seconds"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// Serves `state` over TCP on a free port of 127.0.0.1, like the real server does. The server
/// runs until the returned task is aborted.
pub async fn serve(state: &ApiState) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a local port is free");
    let address = listener.local_addr().expect("the listener has an address");
    let router = build_router(state.clone()).into_make_service_with_connect_info::<SocketAddr>();
    let task = tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("the server runs until it is aborted");
    });
    (address, task)
}

/// Sends one POST request on a new TCP connection and returns that connection without reading the
/// answer. Dropping the returned stream is what a client does when it gives up.
pub async fn post_and_leave(
    address: SocketAddr,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> tokio::net::TcpStream {
    send_and_leave(address, "POST", path, headers, body).await
}

/// Like [`post_and_leave`], for any method that has a JSON body (`PUT`, `PATCH`, ...).
pub async fn send_and_leave(
    address: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> tokio::net::TcpStream {
    use tokio::io::AsyncWriteExt;
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    request.push_str(body);
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("the server accepts the connection");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("the request is sent");
    stream
}

/// How many statements that contain `marker` are running on the server right now.
pub async fn running_with_marker(pool: &Pool, marker: &str) -> String {
    value(
        pool,
        &format!(
            "select count(*)::text from pg_stat_activity \
             where pid <> pg_backend_pid() and state = 'active' and query like '%{marker}%'"
        ),
    )
    .await
}

/// Saves a connection to the test database, named `name`, and returns it as stored.
pub async fn seed_live_connection(
    dir: &TestDir,
    url: &str,
    name: &str,
    ai_access: AiAccess,
) -> ConnectionConfig {
    let parsed = powview_core::connections::url::parse_connection_url(url).expect("postgres URL");
    let input = ConnectionInput {
        name: name.to_owned(),
        color: ConnectionColor::Blue,
        host: parsed.host,
        port: parsed.port,
        database: parsed.database,
        user: parsed
            .user
            .unwrap_or_else(|| powview_core::connections::url::DEFAULT_USER.to_owned()),
        password: parsed.password,
        clear_password: false,
        ssl: parsed
            .ssl
            .unwrap_or(powview_core::connections::url::DEFAULT_SSL),
        read_only: false,
        ai_access: Some(ai_access),
        production: Some(false),
        ssh: SshInputUpdate::Keep,
    };
    ConnectionStore::new(DataSettings::in_dir(dir.path().to_owned()))
        .create(input)
        .await
        .expect("the connection is saved")
}

/// The configuration of the tests: `data_dir` for the files, `localhost`, `127.0.0.1` and `[::1]`
/// accepted, auth on, 30-day sessions, and the default port.
pub fn server_config(data_dir: std::path::PathBuf) -> powview_server::ServerConfig {
    let allowed_hosts = powview_core::config::allowed_hosts(None, "127.0.0.1");
    powview_server::ServerConfig {
        host: "127.0.0.1".to_owned(),
        port: powview_core::config::DEFAULT_PORT,
        allowed_hosts,
        data: powview_core::config::DataSettings::in_dir(data_dir),
        trust_proxy: false,
        secure_cookies: powview_core::config::SecureCookieMode::Auto,
        auth_enabled: true,
        session_days: powview_core::config::DEFAULT_SESSION_DAYS,
        admin_user: powview_core::config::DEFAULT_ADMIN_USER.to_owned(),
        admin_password: None,
        import_limit: powview_core::config::DEFAULT_IMPORT_LIMIT,
        restore_limit: powview_core::config::DEFAULT_RESTORE_LIMIT,
        max_running_jobs: powview_core::config::DEFAULT_MAX_JOBS,
        job_retention: powview_core::config::DEFAULT_JOB_RETENTION,
        install_method: powview_core::config::InstallMethod::Source,
        update_check_enabled: true,
        update_url: powview_core::config::DEFAULT_RELEASE_URL.to_owned(),
        pg_tools: powview_core::config::PgToolPaths::default(),
    }
}
