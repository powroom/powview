//! Shared helpers for the PostgreSQL integration tests.
//!
//! The tests need a real PostgreSQL server: set `POWVIEW_TEST_DATABASE_URL`
//! (CI uses `postgres://demo:demo@127.0.0.1:5432/shop`, see
//! docs/development.md). Without the variable every test returns early, so the
//! default `cargo test` gate does not require Docker.

// Every test file has its own copy of this module and uses a part of it.
#![allow(dead_code)]

pub mod folder;
pub mod program;
pub mod proxy;
pub mod wait;

use std::future::Future;
use std::io;
use std::panic::{AssertUnwindSafe, resume_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use futures_util::future::{BoxFuture, FutureExt};
use postgres_types::Type;
use tokio::net::TcpStream;
use tokio_util::task::TaskTracker;

use powview_core::admin::introspect::DatabaseSetting;
use powview_core::config::DataSettings;
use powview_core::connections::secret::encrypt_secret;
use powview_core::connections::types::{AiAccess, ConnectionColor, ConnectionConfig, SslMode};
use powview_core::connections::url::{DEFAULT_SSL, DEFAULT_USER, parse_connection_url};
use powview_core::postgres::{Cell, ConnectOptions, Connection, Connector, Passage, Pool, Socket};
use powview_core::query::cancel::CancelSignal;
use powview_core::query::execute::execute_sql;
use powview_core::query::literal::quote_ident;

use self::proxy::Proxy;

/// A way to a server through TCP, for tests. Each stream is a new TCP connection to the address.
/// It can be limited to a number of streams; after that, opening a stream fails.
#[derive(Debug)]
pub struct TcpPassage {
    host: String,
    port: u16,
    /// The streams that may still open, when there is a limit.
    left: Option<Mutex<usize>>,
}

impl TcpPassage {
    /// A passage to `host` and `port` without a limit.
    pub fn new(host: &str, port: u16) -> Self {
        Self {
            host: host.to_owned(),
            port,
            left: None,
        }
    }

    /// A passage to `host` and `port` that opens `streams` streams and then fails.
    pub fn limited(host: &str, port: u16, streams: usize) -> Self {
        Self {
            left: Some(Mutex::new(streams)),
            ..Self::new(host, port)
        }
    }
}

impl Passage for TcpPassage {
    fn open(&self) -> BoxFuture<'_, io::Result<Box<dyn Socket>>> {
        async move {
            if let Some(left) = &self.left {
                let mut left = left.lock().unwrap_or_else(PoisonError::into_inner);
                if *left == 0 {
                    return Err(io::Error::other("the passage has no stream left"));
                }
                *left -= 1;
            }
            let socket = TcpStream::connect((self.host.as_str(), self.port)).await?;
            let socket: Box<dyn Socket> = Box::new(socket);
            Ok(socket)
        }
        .boxed()
    }
}

static NEXT_NAME: AtomicU64 = AtomicU64::new(0);

/// A name for a database or schema of one test. It carries the tag, the process id and a counter,
/// so no two tests of a run pick the same name.
pub fn unique_name(tag: &str) -> String {
    let suffix = NEXT_NAME.fetch_add(1, Ordering::SeqCst);
    format!("powview_test_{tag}_{}_{suffix}", std::process::id())
}

/// How to connect to the test database, or `None` when no URL is configured.
pub fn options() -> Option<ConnectOptions> {
    let url = std::env::var("POWVIEW_TEST_DATABASE_URL").ok()?;
    let url = parse_connection_url(&url).expect("POWVIEW_TEST_DATABASE_URL is a PostgreSQL URL");
    Some(ConnectOptions {
        host: url.host,
        port: url.port,
        tunnel: None,
        user: url.user.unwrap_or_else(|| DEFAULT_USER.to_owned()),
        password: url.password,
        database: url.database,
        ssl: url.ssl.unwrap_or(DEFAULT_SSL),
        read_only: false,
    })
}

/// The test database as a connection from the store, or `None` when no URL is configured.
pub fn connection(settings: &DataSettings) -> Option<ConnectionConfig> {
    let options = options()?;
    let password = options.password.as_deref();
    Some(ConnectionConfig {
        id: "test".to_owned(),
        name: "Test".to_owned(),
        color: ConnectionColor::Blue,
        host: options.host,
        port: options.port,
        database: options.database,
        user: options.user,
        password: password.map(|plain| encrypt_secret(settings, plain).expect("encrypts")),
        password_env: None,
        ssl: options.ssl,
        read_only: false,
        production: false,
        ai_access: AiAccess::Read,
        ssh: None,
        managed: false,
        created_at: "2026-01-01T00:00:00.000Z".parse().expect("a time"),
        last_used_at: None,
    })
}

/// A pool of connections to the test database, or `None` when no URL is configured.
pub fn pool() -> Option<Pool> {
    Some(Pool::new(options()?).expect("test database options are valid"))
}

/// The same for a connection that is saved as read-only.
pub fn read_only_pool() -> Option<Pool> {
    let options = ConnectOptions {
        read_only: true,
        ..options()?
    };
    Some(Pool::new(options).expect("test database options are valid"))
}

/// A read-only pool for another database of the test server, or `None` when no URL is configured.
pub fn read_only_pool_for(database: &str) -> Option<Pool> {
    let options = ConnectOptions {
        database: database.to_owned(),
        read_only: true,
        ..options()?
    };
    Some(Pool::new(options).expect("test database options are valid"))
}

/// A pool and the tasks of its connections, see [`settle`].
pub fn tracked_pool(options: ConnectOptions) -> (Pool, TaskTracker) {
    let tasks = TaskTracker::new();
    let pool = Pool::with_tasks(options, tasks.clone()).expect("test database options are valid");
    (pool, tasks)
}

/// A proxy that counts the answers of the server, a pool whose connections go through it, and the
/// tasks of the pool, see [`settle`]. The proxy must live as long as the pool. `None` when no URL is
/// configured.
///
/// # Panics
/// When the URL asks for TLS, because the proxy reads the messages of the server.
pub async fn counted_pool() -> Option<(Proxy, Pool, TaskTracker)> {
    let options = options()?;
    assert!(
        matches!(options.ssl, SslMode::Disable),
        "the round trip tests need a test database without TLS"
    );
    let proxy = Proxy::start(&options.host, options.port).await;
    let options = ConnectOptions {
        host: "127.0.0.1".to_owned(),
        port: proxy.port(),
        ..options
    };
    let (pool, tasks) = tracked_pool(options);
    Some((proxy, pool, tasks))
}

/// Waits until the tasks of a pool are done. Then every connection that was released is back.
pub async fn settle(tasks: &TaskTracker) {
    tasks.close();
    tasks.wait().await;
    tasks.reopen();
}

/// A pool for another database of the test server, or `None` when no URL is configured.
pub fn pool_for(database: &str) -> Option<Pool> {
    let options = ConnectOptions {
        database: database.to_owned(),
        ..options()?
    };
    Some(Pool::new(options).expect("test database options are valid"))
}

/// A connection to the test database in autocommit mode, or `None` when no URL is configured.
pub async fn connect() -> Option<Connection> {
    let connector = Connector::new(options()?).expect("test database options are valid");
    Some(connector.connect().await.expect("test database connects"))
}

/// Runs one statement of setup or cleanup. Panics with the statement and the error when it fails.
pub async fn execute(connection: &mut Connection, sql: &str) {
    connection
        .execute(sql)
        .await
        .unwrap_or_else(|error| panic!("{sql}\n{error}"));
}

/// Runs statements of setup or cleanup on a connection, one after the other. Panics with the
/// statement and the error when one fails.
pub async fn run_all(connection: &mut Connection, statements: &[&str]) {
    for sql in statements {
        execute(connection, sql).await;
    }
}

/// Runs `test`, then `cleanup`. `cleanup` runs also when `test` panics, and the panic is raised
/// again after it, so a failed test leaves nothing behind and still reports its failure.
pub async fn with_cleanup<T>(
    test: impl Future<Output = T>,
    cleanup: impl Future<Output = ()>,
) -> T {
    let outcome = AssertUnwindSafe(test).catch_unwind().await;
    cleanup.await;
    match outcome {
        Ok(value) => value,
        Err(panic) => resume_unwind(panic),
    }
}

/// Whether a text is an ISO 8601 UTC time with milliseconds, such as `2026-12-23T10:00:00.000Z`.
pub fn is_iso_utc(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 24
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            4 | 7 => *byte == b'-',
            10 => *byte == b'T',
            13 | 16 => *byte == b':',
            19 => *byte == b'.',
            23 => *byte == b'Z',
            _ => byte.is_ascii_digit(),
        })
}

/// A setting of a database or a role, as a draft writes it.
pub fn setting(name: &str, value: &str) -> DatabaseSetting {
    DatabaseSetting {
        name: name.to_owned(),
        value: value.to_owned(),
    }
}

/// Whether a database exists under exactly this name.
pub async fn database_exists(connection: &mut Connection, database: &str) -> bool {
    connection
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1) AS found",
            &[(&database, Type::TEXT)],
        )
        .await
        .expect("pg_database is readable")
        .get("found")
        .expect("the flag is a boolean")
}

/// Whether a role exists under exactly this name.
pub async fn role_exists(connection: &mut Connection, role: &str) -> bool {
    connection
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = $1) AS found",
            &[(&role, Type::TEXT)],
        )
        .await
        .expect("pg_roles is readable")
        .get("found")
        .expect("the flag is a boolean")
}

/// Drops a test role after its objects go to the connected user and its privileges are removed.
/// Does nothing when the role does not exist, so cleanup works after a test that failed early.
pub async fn drop_role(name: &str) {
    let mut connection = connect().await.expect("the test database is configured");
    if !role_exists(&mut connection, name).await {
        return;
    }
    let role = quote_ident(name);
    let reassign = format!("REASSIGN OWNED BY {role} TO CURRENT_USER");
    let drop_owned = format!("DROP OWNED BY {role}");
    let drop = format!("DROP ROLE {role}");
    run_all(
        &mut connection,
        &[reassign.as_str(), drop_owned.as_str(), drop.as_str()],
    )
    .await;
}

/// A connection with the given options.
pub async fn connect_with(options: ConnectOptions) -> Option<Connection> {
    let connector = Connector::new(options).expect("the options are valid");
    Some(connector.connect().await.expect("test database connects"))
}

/// A connection to another database of the test server, or `None` when no URL is configured.
pub async fn connect_to(database: &str) -> Option<Connection> {
    let mut options = options()?;
    options.database = database.to_owned();
    let connector = Connector::new(options).expect("test database options are valid");
    Some(connector.connect().await.expect("test database connects"))
}

/// Creates an empty database and returns its name, or `None` when no URL is configured.
///
/// It is a copy of `template0`. A test with a session in `template1` would have to wait for every
/// copy of that database, and the copies for the session.
pub async fn database(tag: &str) -> Option<String> {
    let mut connection = connect().await?;
    let name = unique_name(tag);
    let sql = format!("CREATE DATABASE {} TEMPLATE template0", quote_ident(&name));
    connection
        .execute(sql.as_str())
        .await
        .expect("the test database is created");
    Some(name)
}

/// Whether a server can read `\` in a string as an escape. PostgreSQL 19 always reads strings as the
/// SQL standard says.
pub fn has_backslash_escapes(server_version: u32) -> bool {
    server_version < 190_000
}

/// A pool for a new database that reads `\` in a string as an escape, or `None` when no URL is
/// configured or the server has no such databases. The database is in the options of the pool.
pub async fn pool_with_backslash_escapes(tag: &str) -> Option<Pool> {
    if !has_backslash_escapes(connect().await?.server_version()) {
        return None;
    }
    let database = database(tag).await?;
    let mut connection = connect_to(&database).await?;
    let sql = format!(
        "ALTER DATABASE {} SET standard_conforming_strings = off",
        quote_ident(&database)
    );
    connection
        .execute(sql.as_str())
        .await
        .expect("the setting is saved");
    pool_for(&database)
}

/// The table that [`SMUGGLED`] makes when PostgreSQL runs more than the one statement.
pub const SMUGGLED_TABLE: &str = "public.powview_smuggled";

/// A text that is two strings for a reader who follows the SQL standard. PostgreSQL with
/// `standard_conforming_strings = off` reads one string, a COMMIT, a CREATE TABLE and a comment.
pub const SMUGGLED: &str = r"'\' ';COMMIT;CREATE TABLE public.powview_smuggled();--'";

/// Whether a table exists in the database of a pool.
pub async fn table_exists(pool: &Pool, table: &str) -> bool {
    let mut connection = connect_to(&pool.options().database)
        .await
        .expect("the test database is configured");
    connection
        .query_one(
            "SELECT to_regclass($1) IS NOT NULL AS found",
            &[(&table, Type::TEXT)],
        )
        .await
        .expect("the catalog is read")
        .get("found")
        .expect("a boolean")
}

/// The server process of a connection.
pub async fn process_id(connection: &mut Connection) -> i32 {
    connection
        .query_one("SELECT pg_backend_pid() AS pid", &[])
        .await
        .expect("the process id is read")
        .get("pid")
        .expect("an integer")
}

/// The server process that the next user of the pool gets, when nobody else uses the pool.
pub async fn next_process(pool: &Pool) -> i32 {
    let mut connection = pool.get().await.expect("a connection");
    connection
        .query_one("SELECT pg_backend_pid() AS pid", &[])
        .await
        .expect("the process id is read")
        .get("pid")
        .expect("a number")
}

/// Drops a test database and ends the sessions that still use it. Does nothing when the database
/// does not exist, so cleanup works after a test that failed before it created the database.
pub async fn drop_database(name: &str) {
    let mut connection = connect().await.expect("the test database is configured");
    let sql = format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", quote_ident(name));
    connection
        .execute(sql.as_str())
        .await
        .expect("the test database is dropped");
}

/// A connection inside an open transaction, or `None` when no URL is configured. What a test
/// creates in it is seen by nobody else and is gone when the connection closes.
pub async fn transaction() -> Option<Connection> {
    let mut connection = connect().await?;
    connection
        .batch("BEGIN")
        .await
        .expect("the test transaction opens");
    Some(connection)
}

/// Creates a fresh schema and returns its name.
pub async fn schema(pool: &Pool, tag: &str) -> String {
    let name = unique_name(tag);
    let sql = format!("CREATE SCHEMA {}", quote_ident(&name));
    let mut connection = pool.get().await.expect("a connection");
    connection
        .execute(sql.as_str())
        .await
        .expect("test schema is created");
    name
}

/// Drops a test schema and everything in it.
pub async fn drop_schema(pool: &Pool, schema: &str) {
    let sql = format!("DROP SCHEMA IF EXISTS {} CASCADE", quote_ident(schema));
    let mut connection = pool.get().await.expect("a connection");
    connection
        .execute(sql.as_str())
        .await
        .expect("test schema is dropped");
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

/// A value of a test row, as text.
pub fn text(value: &str) -> Cell {
    Cell::Text(value.to_owned())
}

/// The number of rows of a test relation.
pub async fn count(pool: &Pool, schema: &str, table: &str) -> i64 {
    let sql = format!(
        "SELECT count(*)::int8 AS n FROM {}.{}",
        quote_ident(schema),
        quote_ident(table)
    );
    let mut connection = pool.get().await.expect("a connection");
    connection
        .query_one(&sql, &[])
        .await
        .expect("count query works")
        .get("n")
        .expect("a number")
}
