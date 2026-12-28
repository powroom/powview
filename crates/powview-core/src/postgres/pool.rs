//! A pool of connections to one database.

use std::ops::{Deref, DerefMut};
use std::time::Duration;

use deadpool::Runtime;
use deadpool::managed::{self, Metrics, Object, QueueMode, RecycleError, RecycleResult, WeakPool};
use futures_util::future::join_all;
use tokio_util::task::TaskTracker;
use tracing::warn;

use super::connect::{CONNECT_TIMEOUT, ConnectOptions, Connector};
use super::connection::Connection;
use super::error::PgError;
use super::row::{Cell, Column};

/// How many connections one pool may open. 10 measured 28 to 45% more throughput than 5 for 16
/// requests at a time.
pub const MAX_CONNECTIONS: usize = 10;
/// A connection that nobody used for this long is closed.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// How often the idle connections are looked at.
const IDLE_CHECK: Duration = Duration::from_secs(30);

impl managed::Manager for Connector {
    type Type = Connection;
    type Error = PgError;

    async fn create(&self) -> Result<Connection, PgError> {
        // Opening a connection has a much larger state than handing out an idle one. In a box it
        // does not add to the size of every request that takes a connection.
        Box::pin(self.connect()).await
    }

    async fn recycle(&self, connection: &mut Connection, _: &Metrics) -> RecycleResult<PgError> {
        if connection.is_alive() {
            Ok(())
        } else {
            Err(RecycleError::message("the server ended the session"))
        }
    }
}

/// Connections to one database, opened when they are needed. A clone is the same pool.
#[derive(Debug, Clone)]
pub struct Pool(managed::Pool<Connector, PooledConnection>);

impl Pool {
    /// Makes an empty pool. Call it inside a Tokio runtime: a task closes idle connections.
    ///
    /// # Errors
    /// [`PgError::Connect`] when the system's certificates could not be loaded.
    pub fn new(options: ConnectOptions) -> Result<Self, PgError> {
        Self::with_tasks(options, TaskTracker::new())
    }

    /// Like [`Self::new`], with the tasks of the pool's connections on `tasks`, see
    /// [`Connector::with_tasks`].
    ///
    /// # Errors
    /// [`PgError::Connect`] when the system's certificates could not be loaded.
    pub fn with_tasks(options: ConnectOptions, tasks: TaskTracker) -> Result<Self, PgError> {
        let pool = managed::Pool::builder(Connector::with_tasks(options, tasks)?)
            .max_size(MAX_CONNECTIONS)
            .wait_timeout(Some(CONNECT_TIMEOUT))
            .runtime(Runtime::Tokio1)
            // The most recently used connection first, so the others get idle and close.
            .queue_mode(QueueMode::Lifo)
            .build()
            .expect("the pool has the runtime that its timeout needs");
        tokio::spawn(close_idle_connections(pool.weak()));
        Ok(Self(pool))
    }

    /// The options of the connections.
    pub fn options(&self) -> &ConnectOptions {
        self.0.manager().options()
    }

    /// Takes a connection out of the pool, or opens one.
    ///
    /// # Errors
    /// [`PgError::Connect`], [`PgError::Busy`] or [`PgError::PoolClosed`].
    pub async fn get(&self) -> Result<PooledConnection, PgError> {
        let mut connection = self.0.get().await.map_err(|error| match error {
            managed::PoolError::Backend(error) => error,
            managed::PoolError::Timeout(_) => PgError::Busy,
            managed::PoolError::Closed => PgError::PoolClosed,
            managed::PoolError::NoRuntimeSpecified | managed::PoolError::PostCreateHook(_) => {
                unreachable!("the pool has a runtime and no hooks")
            }
        })?;
        // What PostgreSQL said at the sign-in or to the last user is not for this one.
        connection.take_notices();
        Ok(connection)
    }

    /// The number of open connections, in use or idle.
    pub fn size(&self) -> usize {
        self.0.status().size
    }

    /// Closes the pool: idle connections now, the others when they come back.
    pub async fn close(&self) {
        let idle = self.0.retain(|_, _| false).removed;
        self.0.close();
        join_all(idle.into_iter().map(Connection::close)).await;
    }
}

/// Closes connections that nobody used for a while, until the pool is gone.
async fn close_idle_connections(pool: WeakPool<Connector>) {
    let mut interval = tokio::time::interval(IDLE_CHECK);
    loop {
        interval.tick().await;
        let Some(pool) = pool.upgrade() else { return };
        let idle = pool
            .retain(|_, metrics| metrics.last_used() < IDLE_TIMEOUT)
            .removed;
        drop(pool);
        join_all(idle.into_iter().map(Connection::close)).await;
    }
}

/// A connection that goes back to its pool when it is dropped.
///
/// One that is not as the pool handed it out is closed instead: a transaction is open, statements
/// of the user ran since the last [`Connection::reset`], or a request was given up before its end.
#[derive(Debug)]
pub struct PooledConnection(Option<Object<Connector>>);

impl PooledConnection {
    /// Gives the connection back. After statements of the user, or with an open transaction, it is
    /// cleared first; one that cannot be cleared is closed.
    ///
    /// A task clears the connection, so the answer of a request does not wait for one more message
    /// to PostgreSQL and back. Until then the connection is not in the pool.
    pub fn release(mut self) {
        if self.is_running() || self.is_reusable() {
            return;
        }
        let tasks = self.tasks().clone();
        tasks.spawn(async move {
            // After a failure the connection is still not reusable, and the drop closes it.
            let _ = self.reset().await;
        });
    }

    /// Runs a statement of the user and hands out its rows one by one, as text. PostgreSQL waits
    /// while no row is taken, so the result can be larger than the memory.
    ///
    /// # Errors
    /// [`PgError`] when PostgreSQL refuses the statement or the connection breaks.
    pub async fn stream(mut self, statement: &str) -> Result<Rows, PgError> {
        match self.start(statement).await {
            Ok(columns) => Ok(Rows {
                connection: self,
                columns,
            }),
            Err(error) => {
                self.release();
                Err(error)
            }
        }
    }
}

/// The rows of a statement, read one by one. They keep the connection for themselves.
#[derive(Debug)]
pub struct Rows {
    connection: PooledConnection,
    columns: Vec<Column>,
}

impl Rows {
    /// The columns, empty when the statement returns no rows.
    pub fn columns(&self) -> &[Column] {
        &self.columns
    }

    /// The next row, or `None` after the last one.
    ///
    /// # Errors
    /// [`PgError`] when the statement fails after its first rows or the connection breaks.
    pub async fn next(&mut self) -> Result<Option<Vec<Cell>>, PgError> {
        self.connection.next_row(&self.columns).await
    }

    /// Gives the connection back, see [`PooledConnection::release`].
    pub fn release(self) {
        self.connection.release();
    }
}

impl From<Object<Connector>> for PooledConnection {
    fn from(object: Object<Connector>) -> Self {
        Self(Some(object))
    }
}

impl Deref for PooledConnection {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.0
            .as_ref()
            .expect("the connection is there until the drop")
    }
}

impl DerefMut for PooledConnection {
    fn deref_mut(&mut self) -> &mut Connection {
        self.0
            .as_mut()
            .expect("the connection is there until the drop")
    }
}

impl Drop for PooledConnection {
    fn drop(&mut self) {
        let Some(object) = self.0.take() else { return };
        if object.is_reusable() {
            return;
        }
        let connection = Object::take(object);
        if connection.is_running() {
            // Somebody stopped waiting for the answer, for example because the browser went away.
            // PostgreSQL would run the statement to its end, so tell it to stop.
            let cancel = connection.cancel_token();
            connection.tasks().spawn(async move {
                if let Err(error) = cancel.cancel().await {
                    warn!("[powview] could not stop an abandoned statement: {error}");
                }
            });
        }
    }
}
