//! In-process router tests for the data routes.
//!
//! The tests with a database need `POWVIEW_TEST_DATABASE_URL` and return early without it. Each
//! one works in its own schema and its own data directory.

#[path = "../support/mod.rs"]
mod support;

mod export;
mod grid;
mod import;
mod routes;
mod scripts;

use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::{HeaderMap, Method, StatusCode, header};
use postgres_types::Type;
use powview_core::auth::file;
use powview_core::config::DataSettings;
use powview_core::connections::store::ConnectionStore;
use powview_core::connections::types::{
    AiAccess, ConnectionColor, ConnectionInput, SshInputUpdate, SslMode,
};
use powview_core::postgres::Pool;
use powview_server::{ApiState, build_router};
use serde_json::{Value, json};
use support::cleanup::Cleanup;
use support::requests::{Reply, send_bytes, send_router};
use support::{TestDir, header, value};
use tower::ServiceExt;

static NEXT_OBJECT: AtomicU64 = AtomicU64::new(0);

fn object_name(tag: &str) -> String {
    let index = NEXT_OBJECT.fetch_add(1, Ordering::SeqCst);
    format!("powview_test_{tag}_{}_{index}", std::process::id())
}

/// Saves a connection to the test database in the store under `settings`.
async fn create_connection(settings: &DataSettings, url: &str, read_only: bool) -> String {
    let target = support::pg_target(url);
    let input = ConnectionInput {
        name: format!("Test {}", std::process::id()),
        color: ConnectionColor::Blue,
        host: target.host,
        port: target.port,
        database: target.database,
        user: target.user,
        password: Some(target.password).filter(|password| !password.is_empty()),
        clear_password: false,
        ssl: SslMode::Disable,
        read_only,
        ai_access: Some(AiAccess::Write),
        production: None,
        ssh: SshInputUpdate::Keep,
    };
    ConnectionStore::new(settings.clone())
        .create(input)
        .await
        .expect("connection creates")
        .id
}

/// The data routes without sign-in, on a schema of the test database. The schema is dropped when
/// the value drops, even when a test fails.
struct Data {
    state: ApiState,
    pool: Pool,
    schema: String,
    /// The id of a saved connection that may write.
    writable: String,
    /// The id of a saved connection that is read-only.
    read_only: String,
    dir: TestDir,
    _schema: Cleanup,
}

impl Data {
    /// Makes the schema with its tables, or returns `None` when no URL is configured.
    async fn new(tag: &str) -> Option<Self> {
        let url = support::test_database_url()?;
        let pool = support::pool(&url);
        let schema = object_name(tag);
        let dir = TestDir::new(tag);
        let settings = DataSettings::in_dir(dir.path().to_owned());
        let writable = create_connection(&settings, &url, false).await;
        let read_only = create_connection(&settings, &url, true).await;
        let state = support::state_with(&dir, |config| config.auth_enabled = false).await;
        let cleanup = Cleanup::new(
            &url,
            vec![format!("DROP SCHEMA IF EXISTS {schema} CASCADE")],
        );
        let data = Self {
            state,
            pool,
            schema,
            writable,
            read_only,
            dir,
            _schema: cleanup,
        };
        let schema = &data.schema;
        data.run(&format!(
            "CREATE SCHEMA {schema};
             CREATE TABLE {schema}.items (
                 id serial PRIMARY KEY,
                 name text NOT NULL,
                 qty integer NOT NULL DEFAULT 0,
                 note text
             );
             INSERT INTO {schema}.items (name, qty, note) VALUES
                 ('alpha', 3, 'first'), ('beta', 1, NULL), ('gamma', 2, 'third'),
                 ('delta', 4, 'fourth'), ('epsilon', 5, NULL);
             CREATE TABLE {schema}.nopk (a text, b text);
             INSERT INTO {schema}.nopk VALUES ('x', '1'), ('y', '2'), ('z', '3');"
        ))
        .await;
        Some(data)
    }

    async fn run(&self, sql: &str) {
        support::run(&self.pool, sql).await;
    }

    /// The one value of a query, as text.
    async fn value(&self, sql: &str) -> String {
        value(&self.pool, &format!("SELECT ({sql})::text")).await
    }

    /// Sends a request to a route, for the connection that may write unless the body names one.
    async fn post(&self, path: &str, body: Value) -> Response {
        let body = self.request(body);
        let headers = [("content-type", "application/json")];
        send(&self.state, Method::POST, path, &headers, Some(body)).await
    }

    fn request(&self, body: Value) -> Vec<u8> {
        let mut request = json!({"connectionId": self.writable, "database": "shop"});
        let fields = request.as_object_mut().expect("an object");
        fields.extend(body.as_object().expect("an object").clone());
        request.to_string().into_bytes()
    }

    /// Starts a request whose statement contains `mark`, and waits until PostgreSQL runs it.
    /// Returns the request and the server process.
    async fn start(&self, path: &'static str, mark: &str, body: Value) -> (Started, i32) {
        let state = self.state.clone();
        let body = self.request(body);
        let started = tokio::spawn(async move {
            let headers = [("content-type", "application/json")];
            send(&state, Method::POST, path, &headers, Some(body)).await
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let mut connection = self.pool.get().await.expect("a connection");
            let found = connection
                .query(
                    "SELECT pid FROM pg_stat_activity
                      WHERE state = 'active' AND pid <> pg_backend_pid() AND strpos(query, $1) > 0",
                    &[(&mark, Type::TEXT)],
                )
                .await
                .expect("pg_stat_activity is readable");
            if let Some(row) = found.first() {
                let process: i32 = row.get("pid").expect("a process id");
                return (started, process);
            }
            assert!(Instant::now() < deadline, "{mark} did not start");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Waits until a server process is gone.
    async fn wait_for_end(&self, process: i32) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self
            .value(&format!(
                "SELECT count(*) FROM pg_stat_activity WHERE pid = {process}"
            ))
            .await
            != "0"
        {
            assert!(Instant::now() < deadline, "the session is still running");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// A request that runs in another task.
type Started = tokio::task::JoinHandle<Response>;

struct Response {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Response {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|error| {
            panic!(
                "body is JSON: {error}\n{}",
                String::from_utf8_lossy(&self.body)
            )
        })
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

impl From<Reply> for Response {
    fn from((status, headers, body): Reply) -> Self {
        Self {
            status,
            headers,
            body,
        }
    }
}

/// Sends one request through the router of `state` and reads the whole answer.
async fn send(
    state: &ApiState,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<Vec<u8>>,
) -> Response {
    send_bytes(state, method, path, headers, body).await.into()
}

/// Sends one request through `router`, with the middleware the router carries.
async fn send_to_router(
    router: Router,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<Vec<u8>>,
) -> Response {
    send_router(router, method, path, headers, body)
        .await
        .into()
}

fn gunzip(bytes: &[u8]) -> Vec<u8> {
    let mut decoder = flate2::read::GzDecoder::new(bytes);
    let mut out = Vec::new();
    decoder.read_to_end(&mut out).expect("gzip decompresses");
    out
}

/// A value as one path segment. A path keeps `%20` for a space, so a space is not `+` here.
fn path_segment(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}

/// A value as a query parameter, encoded the way a browser encodes a form field.
fn query_value(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}
