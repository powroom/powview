//! What `pg_stat_statements` counted about the statements of a database, and the sizes of its
//! tables.
//!
//! The view has one row for each role and nesting level of a statement. The statements are summed
//! over those rows by query id, so one statement is one line.

use std::cmp::Ordering;

use postgres_types::Type;

use crate::admin::error::AdminError;
use crate::admin::introspect::{extension_schema, iso_time, not_extension_member};
use crate::postgres::{Connection, PgError, Row};
use crate::query::literal::quote_ident;
use crate::query::statement::StatementWords;
use crate::time::Timestamp;

/// PostgreSQL's SQLSTATE for an object that is not in a state to be read. A view of
/// `pg_stat_statements` raises it when the library is not preloaded.
const OBJECT_NOT_IN_STATE: &str = "55000";
/// What to do when the extension is not installed in the database.
const NOT_INSTALLED_MESSAGE: &str = "pg_stat_statements is not installed in this database. An admin can add it to shared_preload_libraries, restart the server and run CREATE EXTENSION pg_stat_statements.";
/// What to do when the extension is installed, but its library is not preloaded.
const NOT_LOADED_MESSAGE: &str = "pg_stat_statements is installed in this database, but it is not in shared_preload_libraries, so it collects nothing. An admin can add it there and restart the server.";

/// The commands that are not queries of the application: `EXPLAIN` only plans a query, and the
/// rest control a session or a transaction.
const NOT_APPLICATION: [&str; 17] = [
    "explain",
    "begin",
    "start",
    "commit",
    "end",
    "rollback",
    "abort",
    "savepoint",
    "release",
    "set",
    "reset",
    "show",
    "discard",
    "deallocate",
    "close",
    "listen",
    "unlisten",
];
/// The commands of a statement that reads.
const SELECT_COMMANDS: [&str; 2] = ["select", "with"];

/// The fewest calls before a statement can be sometimes slow. Fewer calls say little about how
/// the times are spread.
const SOMETIMES_SLOW_MIN_CALLS: i64 = 20;
/// A statement is sometimes slow when the spread of its times is more than this many times its
/// mean.
const SOMETIMES_SLOW_SPREAD: f64 = 2.0;
/// The slowest call of a sometimes slow statement takes more than this many milliseconds.
const SOMETIMES_SLOW_MAX_MS: f64 = 50.0;
/// The fewest calls of a statement that is called once for each item of a list, as an application
/// does when it asks for each item on its own (N+1).
const MANY_SMALL_CALLS_MIN: i64 = 1_000;

/// One statement, summed over the roles and nesting levels that the statistics show for it.
#[derive(Debug, Clone, PartialEq)]
pub struct Statement {
    /// The query id that PostgreSQL gives to the statement.
    pub query_id: i64,
    /// The text of the statement, with its constants replaced by parameters.
    pub sql: String,
    /// The number of calls.
    pub calls: i64,
    /// The total time of all calls, in milliseconds.
    pub total_ms: f64,
    /// The mean time of one call, in milliseconds.
    pub mean_ms: f64,
    /// The time of the slowest call, in milliseconds.
    pub max_ms: f64,
    /// The standard deviation of the time of one call, in milliseconds.
    pub spread_ms: f64,
    /// The rows that the calls returned or changed.
    pub rows: i64,
    /// Whether the statement is a `SELECT` or a `WITH` query.
    pub is_select: bool,
}

impl Statement {
    /// Whether the statement is usually fast but sometimes much slower: enough calls, a spread of
    /// the times that is large next to the mean, and a slowest call above
    /// [`SOMETIMES_SLOW_MAX_MS`].
    #[must_use]
    pub fn is_sometimes_slow(&self) -> bool {
        self.calls >= SOMETIMES_SLOW_MIN_CALLS
            && self.spread_ms > SOMETIMES_SLOW_SPREAD * self.mean_ms
            && self.max_ms > SOMETIMES_SLOW_MAX_MS
    }

    /// Whether the statement is a read that is called very often and returns a row or less each
    /// time, which is the pattern of an application that asks for each item of a list on its own.
    #[must_use]
    pub fn is_many_small_calls(&self) -> bool {
        self.is_select && self.calls >= MANY_SMALL_CALLS_MIN && self.rows <= self.calls
    }
}

/// All statements of the current database.
#[derive(Debug, Clone, PartialEq)]
pub struct Statements {
    /// The database that the statistics are of.
    pub database: String,
    /// One entry for each statement, in no particular order.
    pub statements: Vec<Statement>,
    /// The rows of other roles that this role may not see. They are left out of `statements`.
    pub hidden: i64,
    /// When the statistics were last reset, or `None` when the view does not tell.
    pub since: Option<Timestamp>,
}

/// The order in which [`top_statements`] lists the statements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    /// The most total time first.
    TotalTime,
    /// The slowest mean first.
    MeanTime,
    /// The most calls first.
    Calls,
    /// The slowest maximum first, of the statements that are sometimes slow.
    SometimesSlow,
    /// The most calls first, of the statements that are called very often for a row or less.
    ManySmallCalls,
}

/// The statements that an order selects, with the totals that a listing needs.
#[derive(Debug, Clone, PartialEq)]
pub struct TopStatements {
    /// The first statements of the order, at most the limit.
    pub rows: Vec<Statement>,
    /// How many statements the order selects, before the limit.
    pub matching: usize,
    /// How many statements there are in all.
    pub statements: usize,
    /// The total time of all statements, in milliseconds. A share is taken of this.
    pub total_ms: f64,
    /// The rows of other roles that this role may not see.
    pub hidden: i64,
    /// When the statistics were last reset, or `None` when the view does not tell.
    pub since: Option<Timestamp>,
}

/// The size and the scans of one user table, for comparing with a baseline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableStats {
    /// The schema of the table.
    pub schema: String,
    /// The name of the table.
    pub name: String,
    /// The row count that the planner estimates, or `None` when the table was never analyzed.
    pub estimated_rows: Option<i64>,
    /// The size of the table with its indexes and TOAST data, in bytes.
    pub bytes: i64,
    /// The sequential scans since the statistics were reset.
    pub seq_scans: i64,
}

/// Reads the statements of the current database.
///
/// The view is read once, and its rows are summed by query id. The rows of other roles, which
/// PostgreSQL hides as `<insufficient privilege>`, are counted in `hidden`. The commands of
/// [`NOT_APPLICATION`] are left out, and so is a statement that was never run.
///
/// # Errors
/// [`AdminError::Refused`] when the extension is not installed or not preloaded, with what to do
/// about it, and [`AdminError::Postgres`] when the catalog cannot be read or the connection breaks.
pub async fn statement_stats(connection: &mut Connection) -> Result<Statements, AdminError> {
    let view = require_statements_view(connection).await?;
    let rows = connection
        .query(&statements_sql(&view), &[])
        .await
        .map_err(statements_error)?;
    // The query returns one row, with no statement when there are none.
    let first = rows.first().ok_or(PgError::NoRow)?;
    let mut statements = Vec::with_capacity(rows.len());
    for row in &rows {
        if let Some(query_id) = row.get::<Option<i64>>("queryid")? {
            statements.extend(statement_row(query_id, row)?);
        }
    }
    let database: String = first.get("database")?;
    let hidden: i64 = first.get("hidden")?;
    let since = read_since(connection, &view).await?;
    Ok(Statements {
        database,
        statements,
        hidden,
        since,
    })
}

/// The statements of the database in an order, and at most `limit` of them.
///
/// # Errors
/// The errors of [`statement_stats`].
pub async fn top_statements(
    connection: &mut Connection,
    order: Order,
    limit: usize,
) -> Result<TopStatements, AdminError> {
    let stats = statement_stats(connection).await?;
    let total_ms = stats
        .statements
        .iter()
        .map(|statement| statement.total_ms)
        .sum();
    let statements = stats.statements.len();
    let mut selected: Vec<Statement> = stats
        .statements
        .into_iter()
        .filter(|statement| match order {
            Order::SometimesSlow => statement.is_sometimes_slow(),
            Order::ManySmallCalls => statement.is_many_small_calls(),
            Order::TotalTime | Order::MeanTime | Order::Calls => true,
        })
        .collect();
    selected.sort_by(|left, right| {
        order_of(order, left, right).then(left.query_id.cmp(&right.query_id))
    });
    let matching = selected.len();
    selected.truncate(limit);
    Ok(TopStatements {
        rows: selected,
        matching,
        statements,
        total_ms,
        hidden: stats.hidden,
        since: stats.since,
    })
}

/// The order of two statements, the first one before the second when it is `Less`.
fn order_of(order: Order, left: &Statement, right: &Statement) -> Ordering {
    match order {
        Order::TotalTime => right.total_ms.total_cmp(&left.total_ms),
        Order::MeanTime => right.mean_ms.total_cmp(&left.mean_ms),
        Order::Calls | Order::ManySmallCalls => right.calls.cmp(&left.calls),
        Order::SometimesSlow => right.max_ms.total_cmp(&left.max_ms),
    }
}

/// The full text of a statement of the current database.
///
/// # Errors
/// [`AdminError::Refused`] when there is no statement with this id that the role may see, and the
/// errors of [`statement_stats`].
pub(crate) async fn statement_text(
    connection: &mut Connection,
    query_id: i64,
) -> Result<String, AdminError> {
    let view = require_statements_view(connection).await?;
    let sql = format!(
        "SELECT query FROM {view} WHERE queryid = $1 AND dbid = (SELECT oid FROM pg_database WHERE datname = current_database()) AND query <> '<insufficient privilege>' LIMIT 1"
    );
    let rows = connection
        .query(&sql, &[(&query_id, Type::INT8)])
        .await
        .map_err(statements_error)?;
    match rows.first() {
        Some(row) => Ok(row.get("query")?),
        None => Err(AdminError::Refused(format!(
            "No statement with query_id {query_id} in this database. top_queries lists them."
        ))),
    }
}

/// Reads the size and the scans of every user table of the current database.
///
/// # Errors
/// [`AdminError::Postgres`] when the catalog cannot be read or the connection breaks.
pub async fn table_stats(connection: &mut Connection) -> Result<Vec<TableStats>, AdminError> {
    let sql = format!(
        "SELECT n.nspname AS schema, c.relname AS name,
                CASE WHEN c.reltuples < 0 THEN NULL ELSE c.reltuples::bigint END AS estimated_rows,
                pg_total_relation_size(c.oid) AS bytes,
                coalesce(s.seq_scan, 0) AS seq_scans
           FROM pg_stat_user_tables s
           JOIN pg_class c ON c.oid = s.relid
           JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE {}
          ORDER BY n.nspname, c.relname",
        not_extension_member("c.oid", "pg_class")
    );
    let rows = connection.query(&sql, &[]).await?;
    rows.iter()
        .map(|row| {
            Ok(TableStats {
                schema: row.get("schema")?,
                name: row.get("name")?,
                estimated_rows: row.get("estimated_rows")?,
                bytes: row.get("bytes")?,
                seq_scans: row.get("seq_scans")?,
            })
        })
        .collect::<Result<Vec<_>, PgError>>()
        .map_err(AdminError::from)
}

/// The view of `pg_stat_statements`, with its schema and quoted for SQL, or `None` when the
/// extension is not installed in the database. The schema need not be on the search path.
///
/// # Errors
/// [`PgError`] when the catalog cannot be read.
pub(crate) async fn statements_view(
    connection: &mut Connection,
) -> Result<Option<String>, PgError> {
    let schema = extension_schema(connection, "pg_stat_statements").await?;
    Ok(schema.map(|schema| format!("{}.pg_stat_statements", quote_ident(&schema))))
}

/// The view of [`statements_view`], for a caller that cannot go on without it.
///
/// # Errors
/// [`AdminError::Refused`] when the extension is not installed, and [`AdminError::Postgres`] when
/// the catalog cannot be read.
async fn require_statements_view(connection: &mut Connection) -> Result<String, AdminError> {
    statements_view(connection)
        .await?
        .ok_or_else(|| AdminError::Refused(NOT_INSTALLED_MESSAGE.to_owned()))
}

/// Whether a read of the view failed because its library is not preloaded.
pub(crate) fn is_not_loaded(error: &PgError) -> bool {
    error.code() == Some(OBJECT_NOT_IN_STATE)
}

/// The error of a read of the view. A library that is not preloaded is refused with what to do
/// about it.
fn statements_error(error: PgError) -> AdminError {
    if is_not_loaded(&error) {
        AdminError::Refused(NOT_LOADED_MESSAGE.to_owned())
    } else {
        error.into()
    }
}

/// The one query of the statements. `view` is the quoted view name from [`statements_view`].
///
/// The statements of the other databases are left out. The rows that PostgreSQL hides from this
/// role, with no query id or the text `<insufficient privilege>`, are counted in `hidden`. Each row
/// of the result has the hidden count, so the result has one row even when no statement is left.
fn statements_sql(view: &str) -> String {
    format!(
        r#"WITH raw AS (
  SELECT queryid, query, calls, total_exec_time, rows, max_exec_time, mean_exec_time, stddev_exec_time
    FROM {view}
   WHERE dbid = (SELECT oid FROM pg_database WHERE datname = current_database())
),
hidden AS (
  SELECT count(*) AS n FROM raw WHERE queryid IS NULL OR query = '<insufficient privilege>'
),
grouped AS (
  SELECT queryid,
         min(query) AS query,
         sum(calls)::bigint AS calls,
         sum(total_exec_time) AS total_ms,
         sum(rows)::bigint AS rows,
         max(max_exec_time) AS max_ms,
         sum(calls * (stddev_exec_time ^ 2 + mean_exec_time ^ 2)) AS squares
    FROM raw
   WHERE queryid IS NOT NULL AND query <> '<insufficient privilege>'
   GROUP BY queryid
  HAVING sum(calls) > 0
)
SELECT current_database()::text AS database,
       hidden.n AS hidden,
       grouped.queryid,
       grouped.query,
       grouped.calls,
       grouped.total_ms,
       grouped.rows,
       grouped.max_ms,
       grouped.total_ms / grouped.calls AS mean_ms,
       sqrt(greatest(grouped.squares / grouped.calls - (grouped.total_ms / grouped.calls) ^ 2, 0)) AS spread_ms
  FROM hidden LEFT JOIN grouped ON true"#
    )
}

/// One statement from a row of [`statements_sql`], or `None` when it is not a query of the
/// application. The command is read from the text without its comments, because many applications
/// put the name of the query in a comment before it.
fn statement_row(query_id: i64, row: &Row) -> Result<Option<Statement>, PgError> {
    let sql: String = row.get("query")?;
    let words = StatementWords::of(&sql);
    if words.command_is(&NOT_APPLICATION) {
        return Ok(None);
    }
    let is_select = words.command_is(&SELECT_COMMANDS);
    Ok(Some(Statement {
        query_id,
        sql,
        calls: row.get("calls")?,
        total_ms: row.get("total_ms")?,
        mean_ms: row.get("mean_ms")?,
        max_ms: row.get("max_ms")?,
        spread_ms: row.get("spread_ms")?,
        rows: row.get("rows")?,
        is_select,
    }))
}

/// When the statistics were last reset. `pg_stat_statements_info` is in the schema of the view and
/// exists from version 1.9 of the extension; `None` when it does not.
async fn read_since(connection: &mut Connection, view: &str) -> Result<Option<Timestamp>, PgError> {
    let info = format!("{view}_info");
    let present = connection
        .query_one(
            "SELECT to_regclass($1) IS NOT NULL AS present",
            &[(&info, Type::TEXT)],
        )
        .await?;
    if !present.get::<bool>("present")? {
        return Ok(None);
    }
    let row = connection
        .query_one(
            &format!("SELECT {} AS since FROM {info}", iso_time("stats_reset")),
            &[],
        )
        .await?;
    let text: Option<String> = row.get("since")?;
    text.map(|text| {
        text.parse::<Timestamp>().map_err(|error| PgError::Value {
            column: "since".to_owned(),
            source: Box::new(error),
        })
    })
    .transpose()
}
