//! Running queries and backend listing.
//!
//! Port of the read half of `src/server/activity.server.ts`. Cancelling and
//! terminating backends belongs to another task; this module only lists.
//!
//! The reference returns `Date` values through `toISOString()`. The query
//! selects the same ISO-8601 text directly, and leaves the duration arithmetic
//! to PostgreSQL exactly as the reference does.

use serde::Serialize;
use sqlx::{PgPool, Row};

use crate::introspect::DbError;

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

/// Lists client backends, newest activity first.
///
/// With `all_databases`, every database on the server is listed; otherwise only
/// `database`. The current backend is always left out.
pub async fn list_activity(
    pool: &PgPool,
    database: &str,
    all_databases: bool,
) -> Result<Vec<ActivityRow>, DbError> {
    let scope = if all_databases {
        ""
    } else {
        "AND a.datname = $1"
    };
    let sql = format!(
        r#"SELECT a.pid,
                a.datname,
                a.usename,
                a.application_name,
                a.client_addr::text AS client_addr,
                a.state,
                a.wait_event_type,
                a.wait_event,
                to_char(a.backend_start AT TIME ZONE 'UTC',
                        'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"') AS backend_start,
                to_char(a.xact_start AT TIME ZONE 'UTC',
                        'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"') AS xact_start,
                to_char(a.query_start AT TIME ZONE 'UTC',
                        'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"') AS query_start,
                to_char(a.state_change AT TIME ZONE 'UTC',
                        'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"') AS state_change,
                a.query,
                (CASE WHEN a.state = 'active'
                      THEN extract(epoch from now() - a.query_start)
                      ELSE extract(epoch from now() - a.state_change) END * 1000)::float8 AS duration_ms,
                pg_blocking_pids(a.pid) AS blocked_by
           FROM pg_stat_activity a
          WHERE a.backend_type = 'client backend'
            AND a.pid <> pg_backend_pid()
            {scope}
          ORDER BY (a.state = 'active') DESC, duration_ms DESC NULLS LAST
          LIMIT 500"#
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()));
    if !all_databases {
        query = query.bind(database);
    }
    let rows = query.fetch_all(pool).await?;

    let mut activity = Vec::with_capacity(rows.len());
    for row in &rows {
        let application_name: Option<String> = row.try_get("application_name")?;
        activity.push(ActivityRow {
            pid: row.try_get("pid")?,
            datname: row.try_get("datname")?,
            usename: row.try_get("usename")?,
            application_name: application_name.clone(),
            client_addr: row.try_get("client_addr")?,
            state: row.try_get("state")?,
            wait_event_type: row.try_get("wait_event_type")?,
            wait_event: row.try_get("wait_event")?,
            backend_start: row.try_get("backend_start")?,
            xact_start: row.try_get("xact_start")?,
            query_start: row.try_get("query_start")?,
            state_change: row.try_get("state_change")?,
            query: row
                .try_get::<Option<String>, _>("query")?
                .unwrap_or_default(),
            duration_ms: row.try_get("duration_ms")?,
            blocked_by: row.try_get("blocked_by")?,
            is_powview: application_name.as_deref() == Some("powview"),
        });
    }
    Ok(activity)
}
