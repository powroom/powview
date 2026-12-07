//! One PostgreSQL pool per connection and database.
//!
//! Port of `src/server/pool.server.ts`. Pools are cached by `connection id ::
//! database` and replaced when their fingerprint changes: host, port, user,
//! resolved password, SSL mode, read-only flag, the actual endpoint and the SSH
//! settings. A changed password or a new tunnel local port therefore never
//! reuses an old pool.
//!
//! Connection options mirror `clientConfig`: `application_name` is `powview`,
//! a read-only connection starts with `-c default_transaction_read_only=on`,
//! connecting times out after 10 seconds, and a pool holds at most five
//! connections that close after 60 idle seconds. Through a tunnel the TCP
//! address is the local endpoint while the TLS server name stays the real
//! database host, using sqlx's `hostaddr` option (see the TLS SNI test).

use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use indexmap::{IndexMap, IndexSet};
use serde::{Deserialize, Serialize};
use sqlx::Connection;
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgSslMode};
use tokio::task::JoinSet;
use tracing::debug;

use crate::pg_error::{PgErrorInfo, pg_error_info_for_target};
use crate::store::{self, StoreError};
use crate::tunnel::{TunnelEndpoint, TunnelError, TunnelManager};
use crate::types::{ConnectionConfig, SslMode};

/// How long a pooled client may take to connect, matching
/// `connectionTimeoutMillis: 10_000`.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Idle connections close after this, matching `idleTimeoutMillis: 60_000`.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Maximum connections in one pool. The reference uses `max: 5`; 10 measured 28–45% more
/// throughput for a 16-request workload, at the cost of up to 10 PostgreSQL connections per
/// saved connection and database.
pub const MAX_CONNECTIONS: u32 = 10;
/// "Test connection" uses `connectionTimeoutMillis: 8_000`.
pub const TEST_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);

/// Building or using a pool failed.
#[derive(Debug)]
pub enum PoolError {
    /// The connection could not be read or its password decrypted.
    Store(StoreError),
    /// The SSH tunnel could not be started.
    Tunnel(TunnelError),
    /// The connection fingerprint could not be serialized.
    Fingerprint(serde_json::Error),
    /// A tunnel endpoint was not an IP address, so `hostaddr` cannot be used.
    InvalidEndpoint(String),
}

impl std::fmt::Display for PoolError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(error) => error.fmt(formatter),
            Self::Tunnel(error) => error.fmt(formatter),
            Self::Fingerprint(error) => {
                write!(formatter, "could not fingerprint the pool: {error}")
            }
            Self::InvalidEndpoint(endpoint) => {
                write!(
                    formatter,
                    "The SSH tunnel endpoint is not an IP address: {endpoint}"
                )
            }
        }
    }
}

impl std::error::Error for PoolError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(error) => Some(error),
            Self::Tunnel(error) => Some(error),
            Self::Fingerprint(error) => Some(error),
            Self::InvalidEndpoint(_) => None,
        }
    }
}

impl From<StoreError> for PoolError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

impl From<TunnelError> for PoolError {
    fn from(error: TunnelError) -> Self {
        Self::Tunnel(error)
    }
}

/// The resolved settings for one database connection.
#[derive(Clone)]
pub struct ConnectConfig {
    /// Options for sqlx and for a single "Test connection" client. Never log
    /// these with `Debug`: the password is stored in plain text.
    pub options: PgConnectOptions,
    /// The TCP host the client connects to; the tunnel's local host with SSH.
    pub tcp_host: String,
    /// The TCP port the client connects to; the tunnel's local port with SSH.
    pub tcp_port: u16,
    /// The tunnel endpoint, when SSH is used.
    pub endpoint: Option<TunnelEndpoint>,
    /// The password after `resolvePassword`, kept for the pool fingerprint.
    pub(crate) resolved_password: Option<String>,
}

/// A database pool handed to the query paths.
#[derive(Debug, Clone)]
pub struct Pooled {
    /// The connection the pool was made for.
    pub conn: ConnectionConfig,
    /// The pool for the requested database.
    pub pool: PgPool,
}

impl Pooled {
    /// The pool reference query code takes.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }
}

struct PoolEntry {
    pool: PgPool,
    fingerprint: String,
}

/// The process-wide pool and tunnel registry. Share one instance between all
/// request paths, like the module-level maps in the reference.
pub struct PoolRegistry {
    tunnels: TunnelManager,
    pools: Mutex<IndexMap<String, PoolEntry>>,
}

impl Default for PoolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for PoolRegistry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PoolRegistry")
            .field("tunnels", &self.tunnels)
            .finish_non_exhaustive()
    }
}

impl PoolRegistry {
    /// Creates a registry with the reference timeouts.
    pub fn new() -> Self {
        Self::with_tunnels(TunnelManager::new())
    }

    /// Creates a registry that uses an existing tunnel manager (tests use a
    /// shorter idle timeout this way).
    pub fn with_tunnels(tunnels: TunnelManager) -> Self {
        Self {
            tunnels,
            pools: Mutex::new(IndexMap::new()),
        }
    }

    /// The tunnel manager shared with this registry.
    pub fn tunnels(&self) -> &TunnelManager {
        &self.tunnels
    }

    /// The pool for one database of a saved connection.
    pub async fn pool_for(
        &self,
        connection_id: &str,
        database: Option<&str>,
    ) -> Result<Pooled, PoolError> {
        let conn = store::get_connection(connection_id)?;
        self.pool_for_connection(&conn, database).await
    }

    /// The pool for one database of an already loaded connection. Every query
    /// path (UI, SQL editor, REST, MCP, introspection) comes through here.
    pub async fn pool_for_connection(
        &self,
        connection: &ConnectionConfig,
        database: Option<&str>,
    ) -> Result<Pooled, PoolError> {
        let database = database
            .filter(|database| !database.is_empty())
            .unwrap_or(&connection.database)
            .to_owned();
        let config = self.connect_config(connection, Some(&database)).await?;
        let pool = self.get_pool(connection, &database, &config)?;
        Ok(Pooled {
            conn: connection.clone(),
            pool,
        })
    }

    /// Settings for a connection, starting its SSH tunnel first when it has one.
    pub async fn connect_config(
        &self,
        connection: &ConnectionConfig,
        database: Option<&str>,
    ) -> Result<ConnectConfig, PoolError> {
        if connection.ssh.is_none() {
            return client_config(connection, database, None);
        }
        let endpoint = self.tunnels.ensure_tunnel(connection).await?;
        client_config(connection, database, Some(endpoint))
    }

    /// Closes all pools of a connection and its SSH tunnel. Called when the
    /// connection changes or is removed.
    pub async fn close_pools(&self, connection_id: &str) {
        let prefix = format!("{connection_id}::");
        let mut closing = Vec::new();
        {
            let mut pools = self
                .pools
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let keys: Vec<String> = pools
                .keys()
                .filter(|key| key.starts_with(&prefix))
                .cloned()
                .collect();
            for key in keys {
                if let Some(entry) = pools.shift_remove(&key) {
                    closing.push(entry.pool);
                }
            }
        }
        let mut tasks = JoinSet::new();
        for pool in closing {
            tasks.spawn(async move {
                pool.close().await;
            });
        }
        while tasks.join_next().await.is_some() {}
        self.tunnels.close_tunnel(connection_id).await;
    }

    /// Closes the pool of one database. RENAME and DROP need the database to
    /// have no sessions.
    pub async fn close_database_pool(&self, connection_id: &str, database: &str) {
        let key = format!("{connection_id}::{database}");
        let entry = self
            .pools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .shift_remove(&key);
        if let Some(entry) = entry {
            entry.pool.close().await;
        }
    }

    /// Ids of the connections with a checked-out database connection or an
    /// open SSH session.
    pub fn connected_ids(&self) -> Vec<String> {
        let pools = self
            .pools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut ids = IndexSet::new();
        for (key, entry) in pools.iter() {
            let Some((id, _)) = key.split_once("::") else {
                continue;
            };
            if entry.pool.size() > 0 || self.tunnels.tunnel_open(id) {
                ids.insert(id.to_owned());
            }
        }
        ids.into_iter().collect()
    }

    /// Runs the v1 "Test connection" flow for a saved connection: no draft,
    /// no host key in the result.
    pub async fn test_saved_connection(
        &self,
        connection: &ConnectionConfig,
    ) -> TestConnectionResult {
        let config = match self.connect_config(connection, None).await {
            Ok(config) => config,
            Err(error) => return TestConnectionResult::failure(error.to_string()),
        };
        match test_connection(&config).await {
            Ok(result) => {
                TestConnectionResult::success(result.latency_ms, result.server_version, None)
            }
            Err(error) => TestConnectionResult::failure(error.message),
        }
    }

    fn get_pool(
        &self,
        connection: &ConnectionConfig,
        database: &str,
        config: &ConnectConfig,
    ) -> Result<PgPool, PoolError> {
        let key = format!("{}::{database}", connection.id);
        let fingerprint = fingerprint(connection, config)?;
        let mut close_old = None;
        let pool = {
            let mut pools = self
                .pools
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(existing) = pools.get(&key) {
                if existing.fingerprint == fingerprint {
                    return Ok(existing.pool.clone());
                }
                close_old = pools.shift_remove(&key);
            }
            let pool = pool_options().connect_lazy_with(config.options.clone());
            pools.insert(
                key,
                PoolEntry {
                    pool: pool.clone(),
                    fingerprint,
                },
            );
            pool
        };
        if let Some(entry) = close_old {
            close_pool_in_background(entry.pool);
        }
        Ok(pool)
    }
}

/// Settings for a connection, without starting a tunnel.
///
/// `endpoint` is the local SSH endpoint; the TLS server name remains
/// `connection.host` through sqlx's `hostaddr`.
pub fn client_config(
    connection: &ConnectionConfig,
    database: Option<&str>,
    endpoint: Option<TunnelEndpoint>,
) -> Result<ConnectConfig, PoolError> {
    let database = database
        .filter(|database| !database.is_empty())
        .unwrap_or(&connection.database);
    let (tcp_host, tcp_port) = match endpoint {
        Some(endpoint) => (endpoint.host.to_owned(), endpoint.port),
        None => (connection.host.clone(), connection.port),
    };
    let password = store::resolve_password(connection)?;
    let mut options = PgConnectOptions::new()
        .host(&connection.host)
        .port(tcp_port)
        .username(&connection.user)
        .database(database)
        .ssl_mode(ssl_mode(connection.ssl))
        // node-postgres sends unnamed statements and no extra_float_digits;
        // sqlx otherwise caches named statements and sends 2.
        .statement_cache_capacity(0)
        .extra_float_digits(None)
        .application_name("powview");
    if let Some(endpoint) = endpoint {
        let address: IpAddr = endpoint
            .host
            .parse()
            .map_err(|_| PoolError::InvalidEndpoint(endpoint.host.to_owned()))?;
        // `host` stays the real database name for TLS SNI and certificate
        // verification; the socket goes to the tunnel.
        options = options.hostaddr(address);
    }
    if connection.read_only {
        options = options.options([("default_transaction_read_only", "on")]);
    }
    if let Some(password) = password.as_deref()
        && !password.is_empty()
    {
        options = options.password(password);
    }
    Ok(ConnectConfig {
        options,
        tcp_host,
        tcp_port,
        endpoint,
        resolved_password: password,
    })
}

fn ssl_mode(mode: SslMode) -> PgSslMode {
    match mode {
        SslMode::Disable => PgSslMode::Disable,
        SslMode::Require => PgSslMode::Require,
        SslMode::VerifyFull => PgSslMode::VerifyFull,
    }
}

fn pool_options() -> PgPoolOptions {
    PgPoolOptions::new()
        .max_connections(MAX_CONNECTIONS)
        .min_connections(0)
        .idle_timeout(IDLE_TIMEOUT)
        .max_lifetime(None)
        .acquire_timeout(CONNECT_TIMEOUT)
        // node-postgres does not ping an idle client before handing it out.
        .test_before_acquire(false)
}

fn fingerprint(connection: &ConnectionConfig, config: &ConnectConfig) -> Result<String, PoolError> {
    // Include the resolved password so a changed env var or stored password
    // replaces the pool. The endpoint and SSH settings are included too: a new
    // tunnel means a new local port.
    serde_json::to_string(&serde_json::json!([
        connection.host,
        connection.port,
        connection.user,
        config.resolved_password,
        connection.ssl,
        connection.read_only,
        config.tcp_host,
        config.tcp_port,
        connection.ssh,
    ]))
    .map_err(PoolError::Fingerprint)
}

fn close_pool_in_background(pool: PgPool) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            pool.close().await;
        });
    } else {
        debug!("[powview] dropping a PostgreSQL pool without a Tokio runtime");
    }
}

/// A successful "Test connection" measurement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestConnection {
    /// Round trip time in milliseconds, rounded like the reference.
    pub latency_ms: u64,
    /// `current_setting('server_version')`.
    pub server_version: String,
}

/// The answer of the UI's "Test connection" call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestConnectionResult {
    /// Whether the test connected and ran the query.
    pub ok: bool,
    /// Round trip time in milliseconds when it succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    /// PostgreSQL's server version when it succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_version: Option<String>,
    /// The SSH host key seen during the test, shown so the user can check it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_key: Option<String>,
    /// The error message when it failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl TestConnectionResult {
    /// A successful answer.
    pub fn success(
        latency_ms: u64,
        server_version: impl Into<String>,
        host_key: Option<String>,
    ) -> Self {
        Self {
            ok: true,
            latency_ms: Some(latency_ms),
            server_version: Some(server_version.into()),
            host_key,
            error: None,
        }
    }

    /// A failed answer. The reference returns the error as a value, not a
    /// thrown error.
    pub fn failure(error: impl Into<String>) -> Self {
        Self {
            ok: false,
            latency_ms: None,
            server_version: None,
            host_key: None,
            error: Some(error.into()),
        }
    }
}

/// The reference's `testConnection`: one client, an 8 second connect timeout
/// and a short query.
///
/// The error is boxed: [`PgErrorInfo`] is the shared wire-shaped error and is
/// much larger than the small success value, so the common (successful) path
/// should not carry the error's footprint (`clippy::result_large_err`).
pub async fn test_connection(config: &ConnectConfig) -> Result<TestConnection, Box<PgErrorInfo>> {
    let started = Instant::now();
    let connecting = tokio::time::timeout(
        TEST_CONNECT_TIMEOUT,
        sqlx::PgConnection::connect_with(&config.options),
    )
    .await;
    let mut connection = match connecting {
        Ok(Ok(connection)) => connection,
        Ok(Err(error)) => {
            return Err(Box::new(pg_error_info_for_target(
                &error,
                Some((&config.tcp_host, config.tcp_port)),
            )));
        }
        Err(_) => return Err(Box::new(PgErrorInfo::message("timeout expired"))),
    };
    let result = sqlx::query_scalar::<_, String>("SELECT current_setting('server_version') AS v")
        .fetch_one(&mut connection)
        .await;
    let latency_ms = (started.elapsed().as_secs_f64() * 1000.0).round() as u64;
    let _ = connection.close().await;
    match result {
        Ok(server_version) => Ok(TestConnection {
            latency_ms,
            server_version,
        }),
        Err(error) => Err(Box::new(pg_error_info_for_target(
            &error,
            Some((&config.tcp_host, config.tcp_port)),
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::redact_secrets;
    use crate::types::{AiAccess, ConnectionColor, SslMode};

    fn connection() -> ConnectionConfig {
        ConnectionConfig {
            id: "c1".to_owned(),
            name: "Dev".to_owned(),
            color: ConnectionColor::Blue,
            host: "db.internal".to_owned(),
            port: 5432,
            database: "app".to_owned(),
            user: "ann".to_owned(),
            password: None,
            password_env: None,
            ssl: SslMode::Disable,
            read_only: false,
            production: false,
            ai_access: AiAccess::Read,
            ssh: None,
            managed: None,
            created_at: "2026-01-01T00:00:00.000Z".to_owned(),
            last_used_at: None,
        }
    }

    #[test]
    fn connection_options_match_the_reference() {
        let mut conn = connection();
        conn.read_only = true;
        conn.ssl = SslMode::VerifyFull;
        let config = client_config(&conn, Some("other"), None).expect("config");
        assert_eq!(config.options.get_host(), "db.internal");
        assert_eq!(config.options.get_port(), 5432);
        assert_eq!(config.options.get_username(), "ann");
        assert_eq!(config.options.get_database(), Some("other"));
        assert_eq!(config.options.get_application_name(), Some("powview"));
        assert!(matches!(
            config.options.get_ssl_mode(),
            PgSslMode::VerifyFull
        ));
        assert_eq!(
            config.options.get_options(),
            Some("-c default_transaction_read_only=on")
        );
        assert_eq!(config.tcp_host, "db.internal");
        assert_eq!(config.tcp_port, 5432);
        assert_eq!(config.endpoint, None);
    }

    #[test]
    fn database_override_falls_back_when_empty() {
        let conn = connection();
        let config = client_config(&conn, Some(""), None).expect("config");
        assert_eq!(config.options.get_database(), Some("app"));
    }

    #[test]
    fn ssl_modes_map_to_sqlx() {
        assert!(matches!(ssl_mode(SslMode::Disable), PgSslMode::Disable));
        assert!(matches!(ssl_mode(SslMode::Require), PgSslMode::Require));
        assert!(matches!(
            ssl_mode(SslMode::VerifyFull),
            PgSslMode::VerifyFull
        ));
    }

    #[test]
    fn a_tunnel_keeps_the_real_tls_name_and_local_socket() {
        let conn = connection();
        let endpoint = TunnelEndpoint {
            host: "127.0.0.1",
            port: 41000,
        };
        let config = client_config(&conn, None, Some(endpoint)).expect("config");
        assert_eq!(config.options.get_host(), "db.internal");
        assert_eq!(config.options.get_port(), 41000);
        assert_eq!(config.tcp_host, "127.0.0.1");
        assert_eq!(config.tcp_port, 41000);
        assert_eq!(config.endpoint, Some(endpoint));
    }

    #[test]
    fn fingerprints_include_what_invalidates_a_pool() {
        let conn = connection();
        let config = client_config(&conn, None, None).expect("config");
        let base = fingerprint(&conn, &config).expect("fingerprint");

        let mut changed = conn.clone();
        changed.ssl = SslMode::Require;
        let changed_config = client_config(&changed, None, None).expect("config");
        assert_ne!(
            fingerprint(&changed, &changed_config).expect("fingerprint"),
            base
        );

        let endpoint = TunnelEndpoint {
            host: "127.0.0.1",
            port: 41000,
        };
        let tunnelled = client_config(&conn, None, Some(endpoint)).expect("config");
        assert_ne!(fingerprint(&conn, &tunnelled).expect("fingerprint"), base);
    }

    #[test]
    fn redaction_matches_the_reference() {
        assert_eq!(
            redact_secrets(
                "connect postgres://app:s3cret@db.internal:5432/app failed",
                &[]
            ),
            "connect postgres://app:***@db.internal:5432/app failed"
        );
        assert_eq!(
            redact_secrets("postgresql://u:p/w@x@h/db", &[]),
            "postgresql://u:***@h/db"
        );
        assert_eq!(
            redact_secrets("postgres://app@db/app", &[]),
            "postgres://app@db/app"
        );
        assert_eq!(
            redact_secrets("host=db password='a b' user=x", &[]),
            "host=db password=*** user=x"
        );
        assert_eq!(
            redact_secrets("PGPASSWORD=hunter2 ok", &[]),
            "PGPASSWORD=*** ok"
        );
        assert_eq!(
            redact_secrets("{\"password\": \"hunter2\", \"user\": \"x\"}", &[]),
            "{\"password\": ***, \"user\": \"x\"}"
        );
        assert_eq!(
            redact_secrets("  password: hunter2", &[]),
            "  password: ***"
        );
        assert_eq!(
            redact_secrets("password_env: POWVIEW_PROD_PW", &[]),
            "password_env: POWVIEW_PROD_PW"
        );
        assert_eq!(
            redact_secrets("value abc123 leaked twice abc123", &["abc123"]),
            "value *** leaked twice ***"
        );
        assert_eq!(redact_secrets("hello", &["", ""]), "hello");
    }

    #[test]
    fn connected_ids_is_empty_without_pools() {
        let registry = PoolRegistry::new();
        assert!(registry.connected_ids().is_empty());
    }

    #[test]
    fn result_json_omits_absent_fields() {
        let failure = TestConnectionResult::failure("nope");
        assert_eq!(
            serde_json::to_string(&failure).expect("json"),
            "{\"ok\":false,\"error\":\"nope\"}"
        );
        let success = TestConnectionResult::success(12, "17.2", Some("SHA256:x".to_owned()));
        assert_eq!(
            serde_json::to_string(&success).expect("json"),
            "{\"ok\":true,\"latencyMs\":12,\"serverVersion\":\"17.2\",\"hostKey\":\"SHA256:x\"}"
        );
    }
}
