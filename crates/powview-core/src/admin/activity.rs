//! Running queries: the client backends of the server and the cancelling or terminating of one.
//!
//! Timestamps are selected as UTC ISO-8601 text with milliseconds (RFC 3339 shape, see
//! [`crate::admin::introspect::iso_time`]), and the duration arithmetic is left to PostgreSQL.

use postgres_types::Type;
use serde::Serialize;

use crate::admin::error::AdminError;
use crate::admin::introspect::iso_time;
use crate::connections::pool::PoolRegistry;
use crate::connections::types::ConnectionConfig;
use crate::postgres::{APPLICATION_NAME, Connection, PgError, Row};

/// The most backends that [`list_activity`] lists.
pub const ACTIVITY_LIMIT: usize = 500;

/// One backend in `pg_stat_activity`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityRow {
    /// Backend process ID.
    pub pid: i32,
    /// Database name.
    pub datname: Option<String>,
    /// Role name.
    pub usename: Option<String>,
    /// `application_name`.
    pub application_name: Option<String>,
    /// Client address as text.
    pub client_addr: Option<String>,
    /// Backend state.
    pub state: Option<String>,
    /// Wait event type.
    pub wait_event_type: Option<String>,
    /// Wait event.
    pub wait_event: Option<String>,
    /// Backend start, as an ISO string.
    pub backend_start: Option<String>,
    /// Transaction start, as an ISO string.
    pub xact_start: Option<String>,
    /// Query start, as an ISO string.
    pub query_start: Option<String>,
    /// State change, as an ISO string.
    pub state_change: Option<String>,
    /// Current query text; empty when PostgreSQL reports NULL.
    pub query: String,
    /// Milliseconds since `query_start` for active sessions, otherwise since
    /// `state_change`.
    pub duration_ms: Option<f64>,
    /// PIDs this backend is blocked by.
    pub blocked_by: Vec<i32>,
    /// Whether the backend belongs to pow/view's own pool.
    pub is_powview: bool,
}

/// The client backends of the server, the running ones first. The statement is fixed; the database
/// and the choice of every database are parameters.
fn activity_sql() -> String {
    format!(
        r#"SELECT a.pid,
       a.datname,
       a.usename,
       a.application_name,
       a.client_addr::text AS client_addr,
       a.state,
       a.wait_event_type,
       a.wait_event,
       {backend_start} AS backend_start,
       {xact_start} AS xact_start,
       {query_start} AS query_start,
       {state_change} AS state_change,
       a.query,
       (extract(epoch FROM clock_timestamp() - CASE WHEN a.state = 'active' THEN a.query_start ELSE a.state_change END) * 1000)::float8 AS duration_ms,
       pg_blocking_pids(a.pid) AS blocked_by
  FROM pg_stat_activity a
 WHERE a.backend_type = 'client backend'
   AND a.pid <> pg_backend_pid()
   AND ($1::text IS NULL OR a.datname = $1)
 ORDER BY (a.state = 'active') DESC, duration_ms DESC NULLS LAST, a.pid
 LIMIT {ACTIVITY_LIMIT}"#,
        backend_start = iso_time("a.backend_start"),
        xact_start = iso_time("a.xact_start"),
        query_start = iso_time("a.query_start"),
        state_change = iso_time("a.state_change"),
    )
}

/// Lists client backends, at most [`ACTIVITY_LIMIT`]: the running statements first, and of those the
/// longest running first.
///
/// Only the backends of `database` are listed, or those of every database on the server when it is
/// `None`. The current backend is always left out.
///
/// # Errors
/// [`AdminError::Postgres`] when PostgreSQL refuses the query.
pub async fn list_activity(
    connection: &mut Connection,
    database: Option<&str>,
) -> Result<Vec<ActivityRow>, AdminError> {
    let sql = activity_sql();
    let rows = connection.query(&sql, &[(&database, Type::TEXT)]).await?;
    let activity = rows
        .iter()
        .map(activity_row)
        .collect::<Result<Vec<_>, PgError>>()?;
    Ok(activity)
}

/// Reads one row of [`list_activity`].
fn activity_row(row: &Row) -> Result<ActivityRow, PgError> {
    let application_name: Option<String> = row.get("application_name")?;
    Ok(ActivityRow {
        pid: row.get("pid")?,
        datname: row.get("datname")?,
        usename: row.get("usename")?,
        client_addr: row.get("client_addr")?,
        state: row.get("state")?,
        wait_event_type: row.get("wait_event_type")?,
        wait_event: row.get("wait_event")?,
        backend_start: row.get("backend_start")?,
        xact_start: row.get("xact_start")?,
        query_start: row.get("query_start")?,
        state_change: row.get("state_change")?,
        query: row.get::<Option<String>>("query")?.unwrap_or_default(),
        duration_ms: row.get("duration_ms")?,
        blocked_by: row.get("blocked_by")?,
        is_powview: application_name.as_deref() == Some(APPLICATION_NAME),
        application_name,
    })
}

/// How a server process is stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// Cancels the running statement and keeps the session.
    Cancel,
    /// Ends the session.
    Terminate,
}

/// Stops the statement or the session of a server process, through a connection to `database`.
///
/// # Errors
/// [`AdminError`] when the connection is read-only, the connection cannot be opened, or PostgreSQL
/// refuses the call. A process that has already ended, or that the role may not stop, is
/// [`AdminError::Refused`].
pub async fn signal_backend(
    registry: &PoolRegistry,
    conn: &ConnectionConfig,
    database: &str,
    pid: i32,
    signal: Signal,
) -> Result<(), AdminError> {
    conn.require_writable()?;
    let function = match signal {
        Signal::Cancel => "pg_cancel_backend",
        Signal::Terminate => "pg_terminate_backend",
    };
    let mut connection = registry.session(conn, Some(database)).await?;
    let sent = connection
        .query_one(
            &format!("SELECT {function}($1) AS sent"),
            &[(&pid, Type::INT4)],
        )
        .await?
        .get::<bool>("sent")?;
    if sent {
        Ok(())
    } else {
        Err(AdminError::Refused(
            "The query had already finished, or you are not allowed to stop it.".to_owned(),
        ))
    }
}
