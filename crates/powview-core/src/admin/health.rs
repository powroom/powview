//! Database health checks.
//!
//! Every query reads only PostgreSQL's statistics views; none scans a user table. When
//! `pg_stat_statements` is not installed or not preloaded, the statements section reports that
//! state and the other sections still load.
//!
//! Timestamps are selected as ISO-8601 text (see [`iso_time`]) in the RFC 3339 UTC shape with
//! milliseconds, `YYYY-MM-DDTHH:MM:SS.sssZ`.

use serde::Serialize;

use crate::admin::error::AdminError;
use crate::admin::introspect::iso_time;
use crate::admin::query_stats::{is_not_loaded, statements_view};
use crate::postgres::{Connection, PgError, Query, Row};

/// The most rows of each list of the report. A list with this many rows can have more.
pub const LIST_LIMIT: usize = 20;

/// The health report of one database: the statistics and the slow statements.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseHealth {
    /// The statistics, which are the same fields as in [`HealthStats`].
    #[serde(flatten)]
    pub stats: HealthStats,
    /// Slow statements from `pg_stat_statements`.
    pub statements: StatementsHealth,
}

/// The statistics of one database: the use of its indexes, its dead rows and its sequential
/// scans. Each list has at most [`LIST_LIMIT`] rows.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthStats {
    /// When the database statistics were last reset, as an ISO string.
    pub stats_since: Option<String>,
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

/// The slowest statements of the database, read from the view `view`, a schema-qualified name. The
/// statements of the other databases are left out. `EXPLAIN` is left out too: it only plans a query,
/// so it is not a slow query.
fn statements_sql(view: &str) -> String {
    format!(
        r#"SELECT nullif(query, '<insufficient privilege>') AS query, calls, total_exec_time AS total_ms, mean_exec_time AS mean_ms, rows,
       coalesce(total_exec_time / nullif(sum(total_exec_time) OVER (), 0), 0) AS share
  FROM {view}
 WHERE dbid = (SELECT oid FROM pg_database WHERE datname = current_database())
   -- EXPLAIN only plans a query, it never runs it, so it is not a slow query (pow/view runs it too)
   AND query !~* '^\s*explain\M'
 ORDER BY total_exec_time DESC
 LIMIT {LIST_LIMIT}"#
    )
}

/// The indexes that were never scanned, without the ones that enforce a constraint or belong to a
/// partition.
fn unused_indexes_sql() -> String {
    format!(
        r#"SELECT s.schemaname AS schema, s.relname AS table, s.indexrelname AS index, coalesce(pg_relation_size(s.indexrelid), 0) AS bytes
   FROM pg_stat_user_indexes s JOIN pg_index i ON i.indexrelid = s.indexrelid
  WHERE s.idx_scan = 0 AND NOT i.indisunique AND NOT i.indisprimary
    AND NOT EXISTS (SELECT 1 FROM pg_constraint c WHERE c.conindid = s.indexrelid)
    -- an index of a partition belongs to its parent's index and cannot be dropped on its own
    AND NOT EXISTS (SELECT 1 FROM pg_inherits inh WHERE inh.inhrelid = s.indexrelid)
  ORDER BY bytes DESC, 1, 2, 3 LIMIT {LIST_LIMIT}"#
    )
}

/// The fewest dead rows a table needs to be listed as bloated. Autovacuum starts at 50 dead rows
/// plus a share of the table (`autovacuum_vacuum_threshold` is 50 by default), so a table with this
/// many dead rows is one that autovacuum is not keeping up with.
const DEAD_ROWS_MIN: u32 = 1000;

/// The share of live rows that the dead rows must also exceed for a table to be listed. It is half
/// of autovacuum's default `autovacuum_vacuum_scale_factor` of 0.2, so the share is checked well
/// before autovacuum would act on its own.
const DEAD_ROWS_SHARE: f64 = 0.1;

/// The fewest live rows a table needs to be listed as read by sequential scans. A sequential scan
/// of a smaller table is cheap, so it is not worth a report.
const FULL_READS_LIVE_ROWS_MIN: u32 = 10_000;

/// The fewest sequential scans a table needs to be listed as read by sequential scans. Fewer scans
/// are not a pattern: a single batch job would make a table look read this way.
const FULL_READS_SEQ_SCANS_MIN: u32 = 50;

/// The tables with many dead rows, with the later of their last vacuum and autovacuum.
fn vacuum_sql() -> String {
    format!(
        r#"SELECT schemaname AS schema, relname AS table, n_dead_tup AS dead_rows, n_live_tup AS live_rows,
        {last_vacuum} AS last_vacuum
   FROM pg_stat_user_tables
  WHERE n_dead_tup >= {DEAD_ROWS_MIN} AND n_dead_tup > {DEAD_ROWS_SHARE} * greatest(n_live_tup, 1)
  ORDER BY n_dead_tup DESC, 1, 2 LIMIT {LIST_LIMIT}"#,
        last_vacuum = iso_time("greatest(last_vacuum, last_autovacuum)"),
    )
}

/// The tables that are read mostly by sequential scans.
fn full_reads_sql() -> String {
    format!(
        r#"SELECT schemaname AS schema, relname AS table, seq_scan AS seq_scans, coalesce(idx_scan, 0) AS index_scans,
        seq_tup_read AS rows_read, n_live_tup AS live_rows
   FROM pg_stat_user_tables
  WHERE n_live_tup >= {FULL_READS_LIVE_ROWS_MIN} AND seq_scan > coalesce(idx_scan, 0) AND seq_scan >= {FULL_READS_SEQ_SCANS_MIN}
  ORDER BY seq_tup_read DESC, 1, 2 LIMIT {LIST_LIMIT}"#
    )
}

/// Reads the statistics of the connection's database: the statistics, the indexes, the tables with
/// dead rows and the tables read by sequential scans. It does not read the slow statements, see
/// [`database_health`].
///
/// The four queries are read in one round trip.
///
/// # Errors
/// [`AdminError::Postgres`] when PostgreSQL refuses one of the statistics queries.
pub async fn health_stats(connection: &mut Connection) -> Result<HealthStats, AdminError> {
    let stats_sql = format!(
        "SELECT {} AS stats_reset FROM pg_stat_database WHERE datname = current_database()",
        iso_time("stats_reset")
    );
    let unused_query = unused_indexes_sql();
    let vacuum_query = vacuum_sql();
    let full_reads_query = full_reads_sql();
    let [stats, unused, vacuum, full_reads] = connection
        .query_all([
            Query {
                sql: &stats_sql,
                params: &[],
            },
            Query {
                sql: &unused_query,
                params: &[],
            },
            Query {
                sql: &vacuum_query,
                params: &[],
            },
            Query {
                sql: &full_reads_query,
                params: &[],
            },
        ])
        .await?;
    let stats_since = match stats.first() {
        Some(row) => row.get::<Option<String>>("stats_reset")?,
        None => None,
    };
    let unused_indexes = unused
        .iter()
        .map(unused_index)
        .collect::<Result<Vec<_>, PgError>>()?;
    let vacuum = vacuum
        .iter()
        .map(vacuum_row)
        .collect::<Result<Vec<_>, PgError>>()?;
    let full_reads = full_reads
        .iter()
        .map(full_read)
        .collect::<Result<Vec<_>, PgError>>()?;

    Ok(HealthStats {
        stats_since,
        unused_indexes,
        vacuum,
        full_reads,
    })
}

/// Reads the health report of the connection's database: the statistics of [`health_stats`] and
/// the slow statements.
///
/// The slow-statements section is read after the statistics: a missing extension, a missing
/// preload or an error of the view becomes its status, and any other failure is an error of the
/// request.
///
/// # Errors
/// [`AdminError::Postgres`] when PostgreSQL refuses one of the statistics queries or the connection
/// breaks.
pub async fn database_health(connection: &mut Connection) -> Result<DatabaseHealth, AdminError> {
    let stats = health_stats(connection).await?;
    Ok(DatabaseHealth {
        stats,
        statements: read_statements(connection).await?,
    })
}

/// Reads the slow-statements section.
///
/// # Errors
/// [`AdminError::Postgres`] when the connection breaks or PostgreSQL refuses the catalog query. A
/// missing extension, a missing preload or an error of the view are statuses, not errors.
async fn read_statements(connection: &mut Connection) -> Result<StatementsHealth, AdminError> {
    let Some(view) = statements_view(connection).await? else {
        return Ok(StatementsHealth {
            status: StatementsStatus::NotInstalled,
            message: None,
            rows: Vec::new(),
        });
    };
    let sql = statements_sql(&view);
    match connection.query(&sql, &[]).await {
        Ok(rows) => Ok(StatementsHealth {
            status: StatementsStatus::Ok,
            message: None,
            rows: rows
                .iter()
                .map(statement_row)
                .collect::<Result<Vec<_>, PgError>>()?,
        }),
        Err(error) if is_not_loaded(&error) => Ok(StatementsHealth {
            status: StatementsStatus::NotLoaded,
            message: None,
            rows: Vec::new(),
        }),
        Err(error) => match error.server() {
            Some(server) => Ok(StatementsHealth {
                status: StatementsStatus::Error,
                message: Some(server.message.clone()),
                rows: Vec::new(),
            }),
            None => Err(error.into()),
        },
    }
}

/// Reads one row of the slow-statements query.
fn statement_row(row: &Row) -> Result<StatementRow, PgError> {
    Ok(StatementRow {
        query: row.get("query")?,
        calls: row.get("calls")?,
        total_ms: row.get("total_ms")?,
        mean_ms: row.get("mean_ms")?,
        rows: row.get("rows")?,
        share: row.get("share")?,
    })
}

/// Reads one row of the unused-index query.
fn unused_index(row: &Row) -> Result<UnusedIndex, PgError> {
    Ok(UnusedIndex {
        schema: row.get("schema")?,
        table: row.get("table")?,
        index: row.get("index")?,
        bytes: row.get("bytes")?,
    })
}

/// Reads one row of the vacuum query.
fn vacuum_row(row: &Row) -> Result<VacuumRow, PgError> {
    Ok(VacuumRow {
        schema: row.get("schema")?,
        table: row.get("table")?,
        dead_rows: row.get("dead_rows")?,
        live_rows: row.get("live_rows")?,
        last_vacuum: row.get("last_vacuum")?,
    })
}

/// Reads one row of the full-read query.
fn full_read(row: &Row) -> Result<FullRead, PgError> {
    Ok(FullRead {
        schema: row.get("schema")?,
        table: row.get("table")?,
        seq_scans: row.get("seq_scans")?,
        index_scans: row.get("index_scans")?,
        rows_read: row.get("rows_read")?,
        live_rows: row.get("live_rows")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The browser reads these names. Splitting the statistics out of the report must not rename
    /// or move any of them.
    #[test]
    fn the_report_keeps_the_json_names_of_the_browser() {
        let report = DatabaseHealth {
            stats: HealthStats {
                stats_since: None,
                unused_indexes: Vec::new(),
                vacuum: Vec::new(),
                full_reads: Vec::new(),
            },
            statements: StatementsHealth {
                status: StatementsStatus::NotInstalled,
                message: None,
                rows: Vec::new(),
            },
        };
        let value = serde_json::to_value(&report).expect("the report serializes");
        let mut names: Vec<&str> = value
            .as_object()
            .expect("the report is an object")
            .keys()
            .map(String::as_str)
            .collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "fullReads",
                "statements",
                "statsSince",
                "unusedIndexes",
                "vacuum"
            ]
        );
    }
}
