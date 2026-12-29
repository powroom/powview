//! Reading with many statements within one time limit.
//!
//! A report that reads whole tables runs one statement for each part. A part that takes too long,
//! or that the role may not read, is left out and named, and the other parts still run. So each
//! statement has its own read-only transaction and time limit, and all of them together have one
//! more.

use std::time::Duration;

use postgres_types::Type;
use tokio::time::Instant;

use crate::postgres::{Connection, PgError, Query, Row};
use crate::query::cancel::QUERY_CANCELED;

/// How long one statement may run.
const STATEMENT_LIMIT: Duration = Duration::from_secs(15);
/// How long the statements of one answer may run together. A client of the MCP server waits 60
/// seconds for an answer by default, so the statements end before that.
pub const TOTAL_LIMIT: Duration = Duration::from_secs(45);
/// The SQLSTATE of a statement that the role may not run.
const INSUFFICIENT_PRIVILEGE: &str = "42501";

/// Why a part of a report is missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skipped {
    /// It took too long, or the time of the whole report was over.
    TimeLimit,
    /// The role may not read the data.
    NotAllowed,
}

impl std::fmt::Display for Skipped {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::TimeLimit => "time limit",
            Self::NotAllowed => "permission denied",
        })
    }
}

/// The statements of one report, run one after the other on a connection.
#[derive(Debug)]
pub struct Steps<'c> {
    connection: &'c mut Connection,
    end: Instant,
}

impl<'c> Steps<'c> {
    /// Starts the time of a report. The connection must not be inside a transaction.
    pub fn new(connection: &'c mut Connection) -> Self {
        Self {
            connection,
            end: Instant::now() + TOTAL_LIMIT,
        }
    }

    /// The connection, for the catalog reads between the steps. They count for the time too.
    pub fn connection(&mut self) -> &mut Connection {
        self.connection
    }

    /// Runs one statement in a read-only transaction of its own.
    ///
    /// # Errors
    /// [`PgError`] when PostgreSQL refuses the statement for another reason than the ones of
    /// [`Skipped`], or the connection breaks.
    pub async fn read(&mut self, query: Query<'_>) -> Result<Result<Vec<Row>, Skipped>, PgError> {
        let left = self.end.saturating_duration_since(Instant::now());
        let limit = left.min(STATEMENT_LIMIT).as_millis();
        if limit == 0 {
            return Ok(Err(Skipped::TimeLimit));
        }
        self.connection.batch("BEGIN READ ONLY").await?;
        let result = self.limited(&limit.to_string(), query).await;
        self.connection.batch("ROLLBACK").await?;
        match result {
            Ok(rows) => Ok(Ok(rows)),
            Err(error) => match error.server().map(|server| server.code.as_str()) {
                Some(QUERY_CANCELED) => Ok(Err(Skipped::TimeLimit)),
                Some(INSUFFICIENT_PRIVILEGE) => Ok(Err(Skipped::NotAllowed)),
                _ => Err(error),
            },
        }
    }

    /// Runs a statement that may take `limit` milliseconds.
    async fn limited(&mut self, limit: &str, query: Query<'_>) -> Result<Vec<Row>, PgError> {
        self.connection
            .query(
                "SELECT set_config('statement_timeout', $1, true)",
                &[(&limit, Type::TEXT)],
            )
            .await?;
        self.connection.query(query.sql, query.params).await
    }
}
