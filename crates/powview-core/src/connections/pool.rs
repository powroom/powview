//! One PostgreSQL pool per saved connection and database.
//!
//! A pool is replaced when the options of its connections change, such as the password or the SSH
//! tunnel. A new tunnel is a new passage, so its connections never meet the ones of the old
//! tunnel.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use tokio_util::task::TaskTracker;

use crate::config::DataSettings;
use crate::connections::store::{self, ConnectionStore, StoreError};
use crate::connections::tunnel::{TunnelError, TunnelManager};
use crate::connections::types::ConnectionConfig;
use crate::postgres::{ConnectOptions, Connector, Passage, PgError, Pool, PooledConnection};

/// A pool could not be made.
#[derive(Debug)]
pub enum PoolError {
    /// The connection could not be read or its password decrypted.
    Store(StoreError),
    /// The SSH tunnel could not be started.
    Tunnel(TunnelError),
    /// A database request failed while the pool was made or used.
    Postgres(PgError),
}

impl std::fmt::Display for PoolError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(error) => error.fmt(formatter),
            Self::Tunnel(error) => error.fmt(formatter),
            Self::Postgres(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for PoolError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(error) => Some(error),
            Self::Tunnel(error) => Some(error),
            Self::Postgres(error) => Some(error),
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

impl From<PgError> for PoolError {
    fn from(error: PgError) -> Self {
        Self::Postgres(error)
    }
}

/// A pool together with the connection it belongs to.
#[derive(Debug, Clone)]
pub struct Pooled {
    /// The saved connection.
    pub conn: ConnectionConfig,
    pool: Pool,
}

impl Pooled {
    /// The pool for the requested database.
    pub fn pool(&self) -> &Pool {
        &self.pool
    }
}

/// All pools and SSH tunnels of the process. Every request path shares one.
pub struct PoolRegistry {
    store: ConnectionStore,
    tunnels: Arc<TunnelManager>,
    /// By connection id, then by database.
    pools: Mutex<BTreeMap<String, BTreeMap<String, Pool>>>,
    /// The tasks of the pools: the clearing of a released connection, the requests that stop an
    /// abandoned statement and the closing of a replaced pool. [`Self::close`] waits for them.
    tasks: TaskTracker,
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
    /// A registry without pools. Connections are read from `store`.
    pub fn new(store: ConnectionStore) -> Self {
        Self {
            store,
            tunnels: Arc::default(),
            pools: Mutex::default(),
            tasks: TaskTracker::new(),
        }
    }

    /// The connection store this registry reads from. Jobs share it, so their changes and the
    /// registry's lock on the same file.
    pub fn store(&self) -> &ConnectionStore {
        &self.store
    }

    /// The pool for a database of a saved connection; its own database when `database` is `None`.
    ///
    /// # Errors
    /// [`PoolError`] when the connection does not exist or its tunnel cannot be started. The
    /// database itself is not contacted yet.
    pub async fn pool_for(
        &self,
        connection_id: &str,
        database: Option<&str>,
    ) -> Result<Pooled, PoolError> {
        let connection = self.store.get(connection_id).await?;
        self.pool_for_connection(&connection, database).await
    }

    /// The pool for a database of a connection that was already read.
    ///
    /// # Errors
    /// [`PoolError`] when the SSH tunnel cannot be started.
    pub async fn pool_for_connection(
        &self,
        connection: &ConnectionConfig,
        database: Option<&str>,
    ) -> Result<Pooled, PoolError> {
        let options = self.options_for(connection, database).await?;
        let pool = self.pool(&connection.id, options)?;
        Ok(Pooled {
            conn: connection.clone(),
            pool,
        })
    }

    /// A PostgreSQL connection to a database of a saved connection; its own database when `database`
    /// is `None`. It goes back to the pool when it is dropped.
    ///
    /// # Errors
    /// [`PoolError`] when the SSH tunnel cannot be started, or no connection can be opened.
    pub async fn session(
        &self,
        connection: &ConnectionConfig,
        database: Option<&str>,
    ) -> Result<PooledConnection, PoolError> {
        Ok(self
            .pool_for_connection(connection, database)
            .await?
            .pool()
            .get()
            .await?)
    }

    /// The pool with exactly these options. One with other options for the same database is closed.
    fn pool(&self, connection_id: &str, options: ConnectOptions) -> Result<Pool, PgError> {
        let mut pools = self.lock();
        let databases = pools.entry(connection_id.to_owned()).or_default();
        if let Some(pool) = databases.get(&options.database)
            && *pool.options() == options
        {
            return Ok(pool.clone());
        }
        let database = options.database.clone();
        let pool = Pool::with_tasks(options, self.tasks.clone())?;
        if let Some(replaced) = databases.insert(database, pool.clone()) {
            self.tasks.spawn(async move { replaced.close().await });
        }
        Ok(pool)
    }

    /// The options for a database of a connection; its own database when `database` is `None`.
    /// Starts the SSH tunnel when the connection has one, and the options then go through
    /// it. Client programs such as `pg_dump` connect with these options too, through
    /// [`crate::transfer::pg_target::Target`].
    ///
    /// # Errors
    /// [`PoolError`] when the SSH tunnel cannot be started, or the saved password cannot be read.
    pub async fn options_for(
        &self,
        connection: &ConnectionConfig,
        database: Option<&str>,
    ) -> Result<ConnectOptions, PoolError> {
        let tunnel = self.tunnels.ensure_tunnel(&self.store, connection).await?;
        let passage = tunnel.map(|tunnel| tunnel as Arc<dyn Passage>);
        Ok(connect_options(
            self.store.settings(),
            connection,
            database,
            passage,
        )?)
    }

    /// Closes every pool, then waits for the tasks of the pools. An idle connection says goodbye to
    /// PostgreSQL, and an abandoned statement is asked to stop before this returns.
    ///
    /// Call it when no request runs any more. A request that is still running would start tasks
    /// after the wait.
    pub async fn close(&self) {
        let pools = std::mem::take(&mut *self.lock());
        join_all(
            pools
                .values()
                .flat_map(|databases| databases.values())
                .map(Pool::close),
        )
        .await;
        self.tasks.close();
        self.tasks.wait().await;
    }

    /// Closes all pools of a connection and its SSH tunnel, because the connection was changed or
    /// removed.
    pub async fn close_pools(&self, connection_id: &str) {
        let databases = self.lock().remove(connection_id).unwrap_or_default();
        join_all(databases.values().map(Pool::close)).await;
        self.tunnels.close_tunnel(connection_id);
    }

    /// Closes the pool of one database. PostgreSQL renames and drops a database only when it has no
    /// sessions.
    pub async fn close_database_pool(&self, connection_id: &str, database: &str) {
        let pool = self
            .lock()
            .get_mut(connection_id)
            .and_then(|databases| databases.remove(database));
        if let Some(pool) = pool {
            pool.close().await;
        }
    }

    /// The connections with an open session, in PostgreSQL or in their SSH tunnel.
    pub fn connected_ids(&self) -> Vec<String> {
        self.lock()
            .iter()
            .filter(|(id, databases)| {
                databases.values().any(|pool| pool.size() > 0) || self.tunnels.tunnel_open(id)
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Tests a saved connection. A failure is part of the answer.
    pub async fn test_saved_connection(
        &self,
        connection: &ConnectionConfig,
    ) -> TestConnectionResult {
        match self.options_for(connection, None).await {
            Ok(options) => test_connection(options, None).await,
            Err(error) => TestConnectionResult::failure(error.to_string()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, BTreeMap<String, Pool>>> {
        self.pools.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The options for a database of a connection; its own database when `database` is `None`. A name
/// is used as it is, so an empty name is not a way to ask for the connection's database: pass
/// `None`. `tunnel` is the way through the connection's SSH tunnel, if it has one.
///
/// # Errors
/// [`StoreError`] when the saved password cannot be read.
pub fn connect_options(
    settings: &DataSettings,
    connection: &ConnectionConfig,
    database: Option<&str>,
    tunnel: Option<Arc<dyn Passage>>,
) -> Result<ConnectOptions, StoreError> {
    Ok(ConnectOptions {
        host: connection.host.clone(),
        port: connection.port,
        tunnel,
        user: connection.user.clone(),
        password: store::resolve_password(settings, connection)?,
        database: database.unwrap_or(&connection.database).to_owned(),
        ssl: connection.ssl,
        read_only: connection.read_only,
    })
}

/// The answer to "Test connection".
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

    /// A failed answer. The error is returned as a value, not as an `Err`.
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

/// Opens one connection with `options` and reports the server version that it sent at sign-in.
/// `host_key` is the key of the SSH server the connection went through, for the answer. A failure
/// is part of the answer.
pub(crate) async fn test_connection(
    options: ConnectOptions,
    host_key: Option<String>,
) -> TestConnectionResult {
    let started = Instant::now();
    match server_version(options).await {
        Ok(version) => {
            let latency_ms = crate::query::execute::elapsed_milliseconds(started);
            TestConnectionResult::success(latency_ms, version, host_key)
        }
        Err(error) => TestConnectionResult::failure(error.to_string()),
    }
}

async fn server_version(options: ConnectOptions) -> Result<String, PgError> {
    let connection = Connector::new(options)?.connect().await?;
    let version = connection.server_version_text().to_owned();
    connection.close().await;
    Ok(version)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connections::types::{AiAccess, ConnectionColor, SslMode};
    use crate::postgres::NoPassage;

    fn settings() -> DataSettings {
        DataSettings::in_dir(std::env::temp_dir().join("powview-pool-tests"))
    }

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
            managed: false,
            created_at: "2026-01-01T00:00:00.000Z".parse().expect("a time"),
            last_used_at: None,
        }
    }

    /// Whether both came from the registry as the same pool.
    fn same(left: &Pooled, right: &Pooled) -> bool {
        std::ptr::eq(left.pool.options(), right.pool.options())
    }

    #[test]
    fn the_options_come_from_the_connection_and_its_tunnel() {
        let connection = ConnectionConfig {
            read_only: true,
            ssl: SslMode::VerifyFull,
            ..connection()
        };
        let tunnel = Arc::new(NoPassage) as Arc<dyn Passage>;
        let options = connect_options(
            &settings(),
            &connection,
            Some("other"),
            Some(Arc::clone(&tunnel)),
        );
        let expected = ConnectOptions {
            host: "db.internal".to_owned(),
            port: 5432,
            tunnel: Some(tunnel),
            user: "ann".to_owned(),
            password: None,
            database: "other".to_owned(),
            ssl: SslMode::VerifyFull,
            read_only: true,
        };
        assert_eq!(options.expect("options"), expected);
        let options = connect_options(&settings(), &connection, None, None).expect("options");
        assert_eq!(
            (options.database.as_str(), options.tunnel.is_none()),
            ("app", true)
        );
    }

    #[tokio::test]
    async fn a_pool_lives_until_its_options_change() {
        let registry = PoolRegistry::new(ConnectionStore::new(settings()));
        let first = registry.pool_for_connection(&connection(), None).await;
        let first = first.expect("a pool");
        let again = registry
            .pool_for_connection(&connection(), Some("app"))
            .await;
        assert!(same(&first, &again.expect("a pool")));
        let other = registry
            .pool_for_connection(&connection(), Some("other"))
            .await;
        assert!(!same(&first, &other.expect("a pool")));

        let changed = ConnectionConfig {
            user: "bob".to_owned(),
            ..connection()
        };
        let changed = registry.pool_for_connection(&changed, None).await;
        let changed = changed.expect("a pool");
        assert!(!same(&first, &changed));
        assert_eq!(changed.pool().options().user, "bob");

        registry.close_database_pool("c1", "app").await;
        let closed = changed.pool().get().await.expect_err("the pool is closed");
        assert!(matches!(closed, PgError::PoolClosed), "{closed}");
        // Nothing was ever connected.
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
