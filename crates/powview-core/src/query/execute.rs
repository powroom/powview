//! SQL editor execution: scripts, statements, offsets, errors and cancellation.
//!
//! Every statement goes to PostgreSQL through the extended query protocol of [`crate::postgres`],
//! one statement at a time on one connection. PostgreSQL refuses a text with more than one command,
//! and it reports the columns, the command tag and whether a transaction is open, so nothing is
//! guessed from the words of a statement.

use std::time::Instant;

use serde::Serialize;

use crate::postgres::{
    Answer, Cell, Connection, Notices, PgError, Pool, PooledConnection, ServerMessage,
    TransactionStatus,
};
use crate::query::cancel::{CancelSignal, Failure};
use crate::query::pg_error::PgErrorInfo;
use crate::query::pg_types::{ResultField, result_fields};
use crate::query::sql::{Statement, split_statements};
use crate::query::statement::StatementWords;

/// The snapshot of a read-only run. The SELECT takes the snapshot, so the script cannot switch the
/// transaction back to read-write.
const READ_ONLY_SNAPSHOT: &str = "BEGIN READ ONLY; SELECT 1";
/// Why a `COPY` is refused: it needs the copy sub-protocol, which the editor does not speak.
const COPY_MESSAGE: &str = "COPY … FROM STDIN / TO STDOUT is not supported here. Use COPY with a server-side file, or the export button on results.";
/// Why transaction control is refused on a read-only connection.
const READ_ONLY_TRANSACTION_MESSAGE: &str = "This connection is read-only, so transaction statements (BEGIN, COMMIT, ROLLBACK, SET TRANSACTION, ...) are not allowed.";
/// The warning for a script that leaves a transaction open.
const OPEN_TRANSACTION_MESSAGE: &str = "The script left a transaction open, so it was rolled back. Include COMMIT in the same run to keep the changes.";

/// A notice shown in the editor's Messages tab.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Notice {
    /// `NOTICE`, `WARNING`, `INFO`, ...
    pub severity: String,
    /// The message text, with its detail and hint.
    pub message: String,
}

impl From<&ServerMessage> for Notice {
    fn from(message: &ServerMessage) -> Self {
        Self {
            severity: message.severity.clone(),
            message: message.to_string(),
        }
    }
}

/// One successfully executed statement.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatementResult {
    /// The statement text, cut to its first 4000 characters plus an ellipsis.
    pub statement: String,
    /// 0-based start offset in the script.
    pub from: usize,
    /// 0-based end offset in the script.
    pub to: usize,
    /// PostgreSQL's command tag without its numbers, for example `INSERT`. `null` when the rows
    /// were cut off, because PostgreSQL names a command when it ends.
    pub command: Option<String>,
    /// The rows that the command changed or returned. `null` when the rows were cut off. A command
    /// without a count of its own, such as `SHOW`, counts the rows it returned.
    pub row_count: Option<u64>,
    /// Result columns.
    pub fields: Vec<ResultField>,
    /// Result rows.
    pub rows: Vec<Vec<Cell>>,
    /// Whether more rows existed than `maxRows`.
    pub truncated: bool,
    /// The time of this statement in whole milliseconds.
    pub duration_ms: u64,
}

/// A failed statement, placed in the script.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecuteError {
    /// The error fields. `position` is the offset in the script.
    #[serde(flatten)]
    pub info: PgErrorInfo,
    /// Index of the failing statement, or `null` for an error that belongs to no statement.
    pub statement_index: Option<usize>,
    /// Start offset of the statement. `0` when the error belongs to no statement.
    pub from: usize,
    /// End offset of the statement. `0` when the error belongs to no statement.
    pub to: usize,
}

impl ExecuteError {
    /// An error of the statement at `index` in the script. The position of `info` is a character
    /// offset in the statement; it becomes an offset in the script, counted in UTF-16 units like
    /// [`Statement::from`].
    pub(crate) fn at(index: usize, statement: &Statement<'_>, mut info: PgErrorInfo) -> Self {
        info.position = info.position.map(|position| {
            let units: usize = statement
                .text
                .chars()
                .take(position)
                .map(char::len_utf16)
                .sum();
            statement.from + units
        });
        Self {
            info,
            statement_index: Some(index),
            from: statement.from,
            to: statement.to,
        }
    }

    /// An error that belongs to no statement.
    pub(crate) fn outside(message: &str) -> Self {
        Self {
            info: PgErrorInfo::message(message),
            statement_index: None,
            from: 0,
            to: 0,
        }
    }
}

/// The result of one script run, the client's `ExecuteResult` in `src/lib/types.ts`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecuteResult {
    /// Results of the statements that completed.
    pub results: Vec<StatementResult>,
    /// The first failure, if any.
    pub error: Option<ExecuteError>,
    /// The notices that PostgreSQL sent during the run, in order.
    pub notices: Vec<Notice>,
    /// The time of the whole run in whole milliseconds.
    pub duration_ms: u64,
    /// Whether an open transaction was rolled back after the script.
    pub rolled_back: bool,
    /// Whether the run ended because it was stopped.
    pub cancelled: bool,
}

impl ExecuteResult {
    /// Ends the run at the statement with this index.
    pub(crate) fn fail(&mut self, index: usize, statement: &Statement<'_>, failure: Failure) {
        self.error = Some(ExecuteError::at(index, statement, *failure.info));
        self.cancelled = failure.stopped;
    }
}

/// The whole milliseconds since `started`.
pub fn elapsed_milliseconds(started: Instant) -> u64 {
    // `u64` milliseconds cover more than 500 million years, so saturating is never observed.
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// The statement text cut to its first 4000 characters, plus `…` when cut.
fn shortened_statement(text: &str) -> String {
    match text.char_indices().nth(4000) {
        None => text.to_owned(),
        Some((index, _)) => format!("{}…", &text[..index]),
    }
}

/// Runs a SQL script.
///
/// Every statement runs on one pooled connection. A script that leaves a transaction open has it
/// rolled back at the end, with a warning. The pool's options say whether the connection is
/// read-only.
///
/// # Errors
/// [`PgError`] when there is no connection to run the script on, when PostgreSQL refuses the
/// `BEGIN READ ONLY` that a read-only pool starts with, or when the connection breaks while that
/// starts. A failed statement is in [`ExecuteResult::error`], not here.
pub async fn execute_sql(
    pool: &Pool,
    sql: &str,
    max_rows: usize,
    cancel: &CancelSignal,
) -> Result<ExecuteResult, PgError> {
    let mut out = ExecuteResult::default();
    let statements = split_statements(sql);
    let Some(first) = statements.first() else {
        return Ok(out);
    };
    let read_only = pool.options().read_only;
    if let Some((index, message)) = refusal(read_only, &statements) {
        let info = PgErrorInfo::message(message);
        out.error = Some(ExecuteError::at(index, &statements[index], info));
        return Ok(out);
    }
    let mut connection = match cancel.before(pool.get()).await {
        Ok(connection) => connection?,
        Err(stop) => {
            out.fail(0, first, stop);
            return Ok(out);
        }
    };

    let started = Instant::now();
    if read_only {
        connection.batch(READ_ONLY_SNAPSHOT).await?;
    }
    for (index, statement) in statements.iter().enumerate() {
        match run_statement(&mut connection, statement, max_rows, cancel).await {
            Ok(result) => out.results.push(result),
            Err(failure) => {
                out.fail(index, statement, failure);
                break;
            }
        }
    }
    out.duration_ms = elapsed_milliseconds(started);
    out.notices = run_notices(&mut connection);
    if out.error.is_none() && !read_only && connection.transaction() == TransactionStatus::Open {
        out.rolled_back = true;
        out.notices.push(Notice {
            severity: "WARNING".to_owned(),
            message: OPEN_TRANSACTION_MESSAGE.to_owned(),
        });
    }
    end_run(connection, cancel);
    Ok(out)
}

/// The first statement that cannot run here, and why. This is known before a connection is opened,
/// so nothing of the script runs: a `COPY` over the connection, and on a read-only connection a
/// statement that controls the transaction.
fn refusal(read_only: bool, statements: &[Statement<'_>]) -> Option<(usize, &'static str)> {
    statements
        .iter()
        .enumerate()
        .find_map(|(index, statement)| {
            let words = StatementWords::of(statement.text);
            if words.uses_copy_protocol() {
                Some((index, COPY_MESSAGE))
            } else if read_only && (words.controls_transaction() || words.sets_transaction_mode()) {
                Some((index, READ_ONLY_TRANSACTION_MESSAGE))
            } else {
                None
            }
        })
}

/// Runs one statement and reads at most `max_rows` of its rows, with the columns of its result.
async fn run_statement(
    connection: &mut Connection,
    statement: &Statement<'_>,
    max_rows: usize,
    cancel: &CancelSignal,
) -> Result<StatementResult, Failure> {
    let token = connection.cancel_token();
    let started = Instant::now();
    let answer = cancel
        .watch(&token, connection.run(statement.text, max_rows))
        .await?;
    let duration_ms = elapsed_milliseconds(started);
    let columns = answer.columns.as_deref().unwrap_or_default();
    Ok(StatementResult {
        statement: shortened_statement(statement.text),
        from: statement.from,
        to: statement.to,
        command: answer.command().map(str::to_owned),
        row_count: row_count(&answer),
        fields: result_fields(connection, columns).await?,
        truncated: answer.truncated,
        duration_ms,
        rows: answer.rows,
    })
}

/// The rows that a statement changed or returned: the count of its command tag. A command without
/// a count, such as `SHOW`, counts the rows it returned, when it has columns. `None` when the rows
/// were cut off, because the command is not known until its end.
pub(crate) fn row_count(answer: &Answer) -> Option<u64> {
    if answer.truncated {
        return None;
    }
    answer.count().or_else(|| {
        answer
            .columns
            .as_ref()
            .map(|_| u64::try_from(answer.rows.len()).expect("a row count fits in a u64"))
    })
}

/// The notices that the connection got since the run began, in order. Notices that were left out
/// are counted in one last line.
pub(crate) fn run_notices(connection: &mut Connection) -> Vec<Notice> {
    let Notices { messages, left_out } = connection.take_notices();
    let mut notices: Vec<Notice> = messages.iter().map(Notice::from).collect();
    if left_out > 0 {
        notices.push(Notice {
            severity: "INFO".to_owned(),
            message: format!("{left_out} more messages were left out."),
        });
    }
    notices
}

/// Ends the connection of a run. A run that was stopped drops it, and PostgreSQL rolls back what
/// was open: a request to stop can still be on its way, or arrive a second time, and it must not
/// reach the statement of somebody else. Any other run gives the connection back to the pool,
/// after rolling back and clearing the session.
pub(crate) fn end_run(connection: PooledConnection, cancel: &CancelSignal) {
    if cancel.is_cancelled() {
        drop(connection);
    } else {
        connection.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortens_long_statements() {
        let text = "x".repeat(4001);
        let shortened = shortened_statement(&text);
        assert_eq!(shortened.chars().count(), 4001);
        assert!(shortened.ends_with('…'));
        assert_eq!(shortened_statement("short"), "short");
    }

    #[test]
    fn positions_become_utf16_offsets_in_the_script() {
        // The statement starts at 10. Its first character is an emoji, which has two UTF-16 units.
        let statement = Statement {
            text: "'😀' x",
            from: 10,
            to: 16,
        };
        let info = |position| PgErrorInfo {
            position: Some(position),
            ..PgErrorInfo::message("boom")
        };
        // Character 4 is `x`, after `'`, the emoji (1 character, 2 units), `'` and a space.
        assert_eq!(
            ExecuteError::at(0, &statement, info(4)).info.position,
            Some(15)
        );
        assert_eq!(
            ExecuteError::at(0, &statement, info(0)).info.position,
            Some(10)
        );
        assert_eq!(
            ExecuteError::at(2, &statement, info(0)).statement_index,
            Some(2)
        );
    }

    #[test]
    fn an_error_outside_the_script_has_no_statement() {
        let error = ExecuteError::outside("boom");
        assert_eq!((error.statement_index, error.from, error.to), (None, 0, 0));
    }
}
