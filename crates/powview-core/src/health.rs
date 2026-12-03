//! Database health checks.
//!
//! Port of `src/server/health.server.ts`. Every query reads only PostgreSQL's
//! statistics views; none scans a user table. When `pg_stat_statements` is not
//! installed or not preloaded, the statements section reports that state and
//! the other sections still load.
//!
//! Timestamps are selected as ISO-8601 text (`to_char(... AT TIME ZONE 'UTC',
//! ...)`) because the reference converts node-postgres `Date` values with
//! `toISOString()`. The text is byte-for-byte the same shape.

use serde::Serialize;
use sqlx::{PgPool, Row};

use crate::introspect::DbError;

/// The text `pg_stat_statements` shows for a statement the current role may
/// not see.
const HIDDEN_QUERY: &str = "<insufficient privilege>";

/// The health report of one database.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseHealth {
    /// When the database statistics were last reset, as an ISO string.
    pub stats_since: Option<String>,
    /// Slow statements from `pg_stat_statements`.
    pub statements: StatementsHealth,
    /// Indexes that were never scanned.
    pub unused_indexes: Vec<UnusedIndex>,
    /// Tables with many dead rows.
    pub vacuum: Vec<VacuumRow>,
    /// Tables read mostly by sequential scans.
    pub full_reads: Vec<FullRead>,
}

/// The state of the `pg_stat_statements` section.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatementsHealth {
    /// Whether the extension is usable, missing, not loaded, or unreadable.
    pub status: StatementsStatus,
    /// The PostgreSQL message, when `status` is `error`.
    pub message: Option<String>,
    /// The slowest statements.
    pub rows: Vec<StatementRow>,
}

/// Why `pg_stat_statements` did or did not produce rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum StatementsStatus {
    /// The extension is installed and readable.
    Ok,
    /// The extension is not installed in this database.
    NotInstalled,
    /// The extension is installed but not in `shared_preload_libraries`.
    NotLoaded,
    /// Reading the extension failed for another reason.
    Error,
}

/// One row of the slow-statements table.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatementRow {
    /// The statement text, or `null` when the role may not see it.
    pub query: Option<String>,
    /// Number of calls.
    pub calls: i64,
    /// Total execution time in milliseconds.
    pub total_ms: f64,
    /// Mean execution time in milliseconds.
    pub mean_ms: f64,
    /// Rows returned or affected.
    pub rows: i64,
    /// Share of the total time of all statements in the database (0 to 1).
    pub share: f64,
}

/// One unused index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnusedIndex {
    /// Schema name.
    pub schema: String,
    /// Table name.
    pub table: String,
    /// Index name.
    pub index: String,
    /// Index size in bytes.
    pub bytes: i64,
}

/// One table with many dead rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VacuumRow {
    /// Schema name.
    pub schema: String,
    /// Table name.
    pub table: String,
    /// Dead tuples.
    pub dead_rows: i64,
    /// Live tuples.
    pub live_rows: i64,
    /// The later of the last vacuum and autovacuum, as an ISO string.
    pub last_vacuum: Option<String>,
}

/// One table read mostly by sequential scans.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FullRead {
    /// Schema name.
    pub schema: String,
    /// Table name.
    pub table: String,
    /// Sequential scans.
    pub seq_scans: i64,
    /// Index scans.
    pub index_scans: i64,
    /// Rows read by sequential scans.
    pub rows_read: i64,
    /// Live tuples.
    pub live_rows: i64,
}

/// A raw `pg_stat_statements` row, before the reference's number conversion.
#[derive(Debug, Clone, PartialEq)]
pub struct RawStatement {
    /// Statement text, or `null` when hidden.
    pub query: Option<String>,
    /// Calls.
    pub calls: i64,
    /// Total execution time.
    pub total_ms: Option<f64>,
    /// Mean execution time.
    pub mean_ms: Option<f64>,
    /// Rows.
    pub rows: i64,
    /// Share of total time.
    pub share: Option<f64>,
}

/// A raw unused-index row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawUnusedIndex {
    /// Schema name.
    pub schema: String,
    /// Table name.
    pub table: String,
    /// Index name.
    pub index: String,
    /// Size in bytes.
    pub bytes: Option<i64>,
}

/// A raw vacuum row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawVacuum {
    /// Schema name.
    pub schema: String,
    /// Table name.
    pub table: String,
    /// Dead tuples.
    pub dead_rows: i64,
    /// Live tuples.
    pub live_rows: i64,
    /// The later of the last vacuum and autovacuum.
    pub last_vacuum: Option<String>,
}

/// A raw full-read row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawFullRead {
    /// Schema name.
    pub schema: String,
    /// Table name.
    pub table: String,
    /// Sequential scans.
    pub seq_scan: i64,
    /// Index scans.
    pub idx_scan: i64,
    /// Rows read by sequential scans.
    pub rows_read: i64,
    /// Live tuples.
    pub live_rows: i64,
}

/// Converts statement rows to the shape the client shows.
///
/// Counts come back from PostgreSQL as 64-bit integers; the reference converts
/// them with `Number`. A hidden statement text becomes `null`, and a share
/// PostgreSQL could not compute becomes 0.
pub fn map_statement_rows(rows: &[RawStatement]) -> Vec<StatementRow> {
    rows.iter()
        .map(|row| StatementRow {
            query: match row.query.as_deref() {
                None | Some(HIDDEN_QUERY) => None,
                Some(query) => Some(query.to_owned()),
            },
            calls: row.calls,
            total_ms: row.total_ms.unwrap_or(0.0),
            mean_ms: row.mean_ms.unwrap_or(0.0),
            rows: row.rows,
            share: row.share.unwrap_or(0.0),
        })
        .collect()
}

/// Turns an error from reading `pg_stat_statements` into a status.
///
/// Without `shared_preload_libraries` PostgreSQL refuses to read the view, and
/// its message names that setting.
pub fn statements_failure(message: &str) -> StatementsHealth {
    if message.contains("shared_preload_libraries") {
        StatementsHealth {
            status: StatementsStatus::NotLoaded,
            message: None,
            rows: Vec::new(),
        }
    } else {
        StatementsHealth {
            status: StatementsStatus::Error,
            message: Some(message.to_owned()),
            rows: Vec::new(),
        }
    }
}

/// Converts unused-index rows to the shape the client shows.
pub fn map_unused_indexes(rows: &[RawUnusedIndex]) -> Vec<UnusedIndex> {
    rows.iter()
        .map(|row| UnusedIndex {
            schema: row.schema.clone(),
            table: row.table.clone(),
            index: row.index.clone(),
            bytes: row.bytes.unwrap_or(0),
        })
        .collect()
}

/// Converts vacuum rows to the shape the client shows.
pub fn map_vacuum(rows: &[RawVacuum]) -> Vec<VacuumRow> {
    rows.iter()
        .map(|row| VacuumRow {
            schema: row.schema.clone(),
            table: row.table.clone(),
            dead_rows: row.dead_rows,
            live_rows: row.live_rows,
            last_vacuum: row.last_vacuum.clone(),
        })
        .collect()
}

/// Converts full-read rows to the shape the client shows.
pub fn map_full_reads(rows: &[RawFullRead]) -> Vec<FullRead> {
    rows.iter()
        .map(|row| FullRead {
            schema: row.schema.clone(),
            table: row.table.clone(),
            seq_scans: row.seq_scan,
            index_scans: row.idx_scan,
            rows_read: row.rows_read,
            live_rows: row.live_rows,
        })
        .collect()
}

const STATEMENTS_SQL: &str = r#"SELECT query, calls, total_exec_time AS total_ms, mean_exec_time AS mean_ms, rows,
       total_exec_time / nullif(sum(total_exec_time) OVER (), 0) AS share
  FROM pg_stat_statements
 WHERE dbid = (SELECT oid FROM pg_database WHERE datname = current_database())
   -- EXPLAIN only plans a query, it never runs it, so it is not a slow query (pow/view runs it too)
   AND query !~* '^\s*explain\M'
 ORDER BY total_exec_time DESC
 LIMIT 20"#;

const UNUSED_INDEXES_SQL: &str = r#"SELECT s.schemaname AS schema, s.relname AS table, s.indexrelname AS index, pg_relation_size(s.indexrelid) AS bytes
   FROM pg_stat_user_indexes s JOIN pg_index i ON i.indexrelid = s.indexrelid
  WHERE s.idx_scan = 0 AND NOT i.indisunique AND NOT i.indisprimary
    AND NOT EXISTS (SELECT 1 FROM pg_constraint c WHERE c.conindid = s.indexrelid)
    -- an index of a partition belongs to its parent's index and cannot be dropped on its own
    AND NOT EXISTS (SELECT 1 FROM pg_inherits inh WHERE inh.inhrelid = s.indexrelid)
  ORDER BY 4 DESC LIMIT 20"#;

const VACUUM_SQL: &str = r#"SELECT schemaname AS schema, relname AS table, n_dead_tup AS dead_rows, n_live_tup AS live_rows,
        to_char(greatest(last_vacuum, last_autovacuum) AT TIME ZONE 'UTC',
                'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"') AS last_vacuum
   FROM pg_stat_user_tables
  WHERE n_dead_tup >= 1000 AND n_dead_tup > 0.1 * greatest(n_live_tup, 1)
  ORDER BY n_dead_tup DESC LIMIT 20"#;

const FULL_READS_SQL: &str = r#"SELECT schemaname AS schema, relname AS table, seq_scan, coalesce(idx_scan, 0) AS idx_scan,
        seq_tup_read AS rows_read, n_live_tup AS live_rows
   FROM pg_stat_user_tables
  WHERE n_live_tup >= 10000 AND seq_scan > coalesce(idx_scan, 0) AND seq_scan >= 50
  ORDER BY seq_tup_read DESC LIMIT 20"#;

/// Reads `pg_stat_database.stats_reset` as an ISO string.
///
/// Errors are ignored, like the reference's `.catch(() => [])`.
async fn read_stats_since(pool: &PgPool) -> Option<String> {
    let rows = sqlx::query(
        r#"SELECT to_char(stats_reset AT TIME ZONE 'UTC',
                        'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"') AS stats_reset
           FROM pg_stat_database WHERE datname = current_database()"#,
    )
    .fetch_all(pool)
    .await
    .ok()?;
    rows.first()
        .and_then(|row| row.try_get::<Option<String>, _>("stats_reset").ok())
        .flatten()
}

/// Reads the slow-statement section. This never fails: a missing extension, a
/// missing preload or another error becomes a status.
async fn read_statements(pool: &PgPool) -> StatementsHealth {
    let read = async {
        let installed =
            sqlx::query("SELECT 1 FROM pg_extension WHERE extname = 'pg_stat_statements'")
                .fetch_all(pool)
                .await?;
        if installed.is_empty() {
            return Ok::<_, sqlx::Error>(StatementsHealth {
                status: StatementsStatus::NotInstalled,
                message: None,
                rows: Vec::new(),
            });
        }
        let rows = sqlx::query(STATEMENTS_SQL).fetch_all(pool).await?;
        let raw = rows
            .iter()
            .map(|row| {
                Ok::<_, sqlx::Error>(RawStatement {
                    query: row.try_get("query")?,
                    calls: row.try_get("calls")?,
                    total_ms: row.try_get("total_ms")?,
                    mean_ms: row.try_get("mean_ms")?,
                    rows: row.try_get("rows")?,
                    share: row.try_get("share")?,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(StatementsHealth {
            status: StatementsStatus::Ok,
            message: None,
            rows: map_statement_rows(&raw),
        })
    };
    match read.await {
        Ok(health) => health,
        Err(error) => statements_failure(&DbError::from(error).primary_message()),
    }
}

/// Reads the health report of the current database.
pub async fn get_database_health(pool: &PgPool) -> Result<DatabaseHealth, DbError> {
    let (stats_since, statements, unused_index_rows, vacuum_rows, full_read_rows) = tokio::try_join!(
        async { Ok::<_, sqlx::Error>(read_stats_since(pool).await) },
        async { Ok::<_, sqlx::Error>(read_statements(pool).await) },
        sqlx::query(UNUSED_INDEXES_SQL).fetch_all(pool),
        sqlx::query(VACUUM_SQL).fetch_all(pool),
        sqlx::query(FULL_READS_SQL).fetch_all(pool),
    )?;

    let mut unused_indexes = Vec::with_capacity(unused_index_rows.len());
    for row in &unused_index_rows {
        unused_indexes.push(RawUnusedIndex {
            schema: row.try_get("schema")?,
            table: row.try_get("table")?,
            index: row.try_get("index")?,
            bytes: row.try_get("bytes")?,
        });
    }

    let mut vacuum = Vec::with_capacity(vacuum_rows.len());
    for row in &vacuum_rows {
        vacuum.push(RawVacuum {
            schema: row.try_get("schema")?,
            table: row.try_get("table")?,
            dead_rows: row.try_get("dead_rows")?,
            live_rows: row.try_get("live_rows")?,
            last_vacuum: row.try_get("last_vacuum")?,
        });
    }

    let mut full_reads = Vec::with_capacity(full_read_rows.len());
    for row in &full_read_rows {
        full_reads.push(RawFullRead {
            schema: row.try_get("schema")?,
            table: row.try_get("table")?,
            seq_scan: row.try_get("seq_scan")?,
            idx_scan: row.try_get("idx_scan")?,
            rows_read: row.try_get("rows_read")?,
            live_rows: row.try_get("live_rows")?,
        });
    }

    Ok(DatabaseHealth {
        stats_since,
        statements,
        unused_indexes: map_unused_indexes(&unused_indexes),
        vacuum: map_vacuum(&vacuum),
        full_reads: map_full_reads(&full_reads),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_statement_counts_and_hides_protected_text() {
        let rows = map_statement_rows(&[
            RawStatement {
                query: Some("SELECT 1".to_owned()),
                calls: 42,
                total_ms: Some(1200.5),
                mean_ms: Some(28.6),
                rows: 420,
                share: Some(0.25),
            },
            RawStatement {
                query: Some(HIDDEN_QUERY.to_owned()),
                calls: 1,
                total_ms: Some(1.0),
                mean_ms: Some(1.0),
                rows: 0,
                share: Some(0.1),
            },
            RawStatement {
                query: Some("SELECT 2".to_owned()),
                calls: 1,
                total_ms: Some(0.0),
                mean_ms: Some(0.0),
                rows: 0,
                share: None,
            },
        ]);
        assert_eq!(rows[0].calls, 42);
        assert_eq!(rows[0].rows, 420);
        assert_eq!(rows[0].share, 0.25);
        assert_eq!(rows[1].query, None);
        assert_eq!(rows[2].share, 0.0);
    }

    #[test]
    fn classifies_statements_failures() {
        let not_loaded = statements_failure(
            "pg_stat_statements must be loaded via \"shared_preload_libraries\".",
        );
        assert_eq!(not_loaded.status, StatementsStatus::NotLoaded);
        assert_eq!(not_loaded.message, None);
        assert!(not_loaded.rows.is_empty());

        let error = statements_failure("permission denied for view pg_stat_statements");
        assert_eq!(error.status, StatementsStatus::Error);
        assert_eq!(
            error.message.as_deref(),
            Some("permission denied for view pg_stat_statements")
        );
    }

    #[test]
    fn maps_health_rows_and_counts_nulls_as_zero() {
        let indexes = map_unused_indexes(&[RawUnusedIndex {
            schema: "public".to_owned(),
            table: "orders".to_owned(),
            index: "orders_note_idx".to_owned(),
            bytes: Some(8192),
        }]);
        assert_eq!(indexes[0].bytes, 8192);

        let vacuum = map_vacuum(&[
            RawVacuum {
                schema: "public".to_owned(),
                table: "events".to_owned(),
                dead_rows: 5000,
                live_rows: 900,
                last_vacuum: Some("2026-11-01T10:00:00.000Z".to_owned()),
            },
            RawVacuum {
                schema: "public".to_owned(),
                table: "events".to_owned(),
                dead_rows: 5000,
                live_rows: 900,
                last_vacuum: None,
            },
        ]);
        assert_eq!(vacuum[0].dead_rows, 5000);
        assert_eq!(
            vacuum[0].last_vacuum.as_deref(),
            Some("2026-11-01T10:00:00.000Z")
        );
        assert_eq!(vacuum[1].last_vacuum, None);

        let reads = map_full_reads(&[RawFullRead {
            schema: "public".to_owned(),
            table: "logs".to_owned(),
            seq_scan: 120,
            idx_scan: 3,
            rows_read: 9_000_000,
            live_rows: 50_000,
        }]);
        assert_eq!(reads[0].seq_scans, 120);
        assert_eq!(reads[0].index_scans, 3);
        assert_eq!(reads[0].rows_read, 9_000_000);
    }
}
