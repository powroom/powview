//! Trying statements without keeping what they change.
//!
//! [`try_statements`] runs statements in one transaction, reports what each one did, and always
//! rolls the transaction back. After each statement it reads the locks of this session and the
//! file of each user table, so the report shows the locks that the statement would hold and the
//! tables that it would rewrite.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::pin::pin;
use std::time::Instant;

use tokio::time::{Instant as Deadline, sleep_until};

use crate::admin::introspect::{USER_SCHEMAS, not_extension_member};
use crate::postgres::{Answer, Cell, Connection, PgError, Pool, Query, ServerMessage};
use crate::query::agent::{check_write_statements, column_keys};
use crate::query::execute::{elapsed_milliseconds, row_count};
use crate::query::sql::{Statement, split_statements};
use crate::query::statement::StatementWords;
use crate::query::steps::TOTAL_LIMIT;

/// The most rows of one statement that are kept. A statement with more rows is cut.
pub const STATEMENT_ROWS: usize = 20;

/// The start of the transaction. A statement may run for 15 seconds, and a wait for a lock for 3
/// seconds: a longer wait would hold up the application behind this trial.
const BEGIN: &str = "BEGIN; SET LOCAL statement_timeout = '15s'; SET LOCAL lock_timeout = '3s'";
/// Checks the constraints that are checked at the end of the transaction.
const CHECK_CONSTRAINTS: &str = "SET CONSTRAINTS ALL IMMEDIATE";
/// Ends the transaction without keeping anything.
const ROLLBACK: &str = "ROLLBACK";
/// The commands that a production connection accepts: they change data, not the structure.
const DATA_COMMANDS: [&str; 8] = [
    "select", "with", "values", "table", "insert", "update", "delete", "merge",
];
/// The commands that change rows. PostgreSQL makes the whole change before it returns the first row,
/// so reading a `RETURNING` to its end costs little and gives the count of all rows.
const CHANGE_COMMANDS: [&str; 4] = ["insert", "update", "delete", "merge"];
/// Why `SET TRANSACTION` and `SET SESSION CHARACTERISTICS` are refused.
const TRANSACTION_MODE_MESSAGE: &str = "SET TRANSACTION and SET SESSION CHARACTERISTICS are not allowed. pow/view wraps the statements in one transaction.";

/// A table, or a materialized view, of the user.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Table {
    /// The schema of the table.
    pub schema: String,
    /// The name of the table.
    pub name: String,
}

/// A lock on a table that a statement took, or made stronger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TakenLock {
    /// The table.
    pub table: Table,
    /// The name of the mode, such as `AccessExclusiveLock`.
    pub mode: String,
}

/// What one statement of a trial did.
#[derive(Debug)]
pub struct TriedStatement {
    /// The command: PostgreSQL's command tag without its count. When the rows were cut, the tag
    /// is not known yet, so it is the first word of the statement.
    pub command: String,
    /// The rows that the statement returned or changed, or `None` when they are not known: a read
    /// stops after the rows that are kept.
    pub count: Option<u64>,
    /// The time of the statement in whole milliseconds.
    pub duration_ms: u64,
    /// The keys of the columns that it returned, unique within the result.
    pub columns: Vec<String>,
    /// The first rows that it returned, at most [`STATEMENT_ROWS`].
    pub rows: Vec<Vec<Cell>>,
    /// Whether it returned more rows than were kept.
    pub truncated: bool,
    /// The messages of the notices that PostgreSQL sent for it, in order.
    pub notices: Vec<String>,
    /// How many more notices there were.
    pub notices_left_out: usize,
    /// The tables on which this statement took a lock that is stronger than the locks before it.
    /// Tables that the transaction created are not listed.
    pub locks: Vec<TakenLock>,
    /// The tables that this statement rewrote. A `TRUNCATE` makes a new empty file and rewrites
    /// nothing, so it lists no table.
    pub rewritten: Vec<Table>,
}

/// What stopped a trial before its last statement.
#[derive(Debug)]
pub enum TrialFailure {
    /// A statement failed. `index` is its place in the text, counted from 1.
    Statement {
        /// The place of the statement, from 1.
        index: usize,
        /// What PostgreSQL said.
        error: ServerMessage,
    },
    /// The time of all statements ran out. The statement at `index` and the ones after it did not
    /// run, or were stopped while they ran.
    TimeLimit {
        /// The place of the first statement that did not finish, from 1.
        index: usize,
    },
    /// A constraint that is checked at the end of the transaction was broken. All statements ran.
    Commit(ServerMessage),
}

/// The result of a trial. Nothing of it was kept.
#[derive(Debug)]
pub struct Trial {
    /// The statements that ran without an error, in order.
    pub statements: Vec<TriedStatement>,
    /// How many statements the text has.
    pub total: usize,
    /// What stopped the trial, when something did.
    pub failure: Option<TrialFailure>,
    /// The time of the whole trial in whole milliseconds.
    pub duration_ms: u64,
}

/// A trial that could not run.
#[derive(Debug)]
pub enum TrialError {
    /// The text was refused before anything ran. The message says why.
    Refused(String),
    /// The connection is marked as production, and the text changes the structure.
    StructureOnProduction,
    /// PostgreSQL refused a request for the connection, or the connection broke.
    Postgres(PgError),
}

impl fmt::Display for TrialError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(message) => formatter.write_str(message),
            Self::StructureOnProduction => formatter.write_str(
                "the connection is marked as production and the text changes its structure",
            ),
            Self::Postgres(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for TrialError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Postgres(error) => Some(error),
            Self::Refused(_) | Self::StructureOnProduction => None,
        }
    }
}

impl From<PgError> for TrialError {
    fn from(error: PgError) -> Self {
        Self::Postgres(error)
    }
}

/// Runs the statements of `sql` in one transaction and always rolls it back.
///
/// With `only_data` (a production connection) only statements that change data are accepted,
/// because a change of the structure takes locks that the application would wait for.
///
/// # Errors
/// [`TrialError::Refused`] or [`TrialError::StructureOnProduction`] when the text is refused before
/// anything runs, and [`TrialError::Postgres`] when no connection can be used. A statement that
/// fails is not an error: it is the [`TrialFailure`] of the result.
pub async fn try_statements(pool: &Pool, sql: &str, only_data: bool) -> Result<Trial, TrialError> {
    let statements = split_statements(sql);
    check(&statements, only_data)?;
    let started = Instant::now();
    let mut connection = pool.get().await?;
    let outcome = run(&mut connection, &statements).await;
    // The rollback is answered before the connection is given back, so no lock outlives the call.
    let rollback = connection.batch(ROLLBACK).await;
    connection.release();
    let (done, failure) = outcome?;
    rollback?;
    Ok(Trial {
        statements: done,
        total: statements.len(),
        failure,
        duration_ms: elapsed_milliseconds(started),
    })
}

/// Refuses a text that cannot be tried, before anything runs.
fn check(statements: &[Statement<'_>], only_data: bool) -> Result<(), TrialError> {
    check_write_statements(statements).map_err(|error| TrialError::Refused(error.to_string()))?;
    for statement in statements {
        let words = StatementWords::of(statement.text);
        if words.sets_transaction_mode() {
            return Err(TrialError::Refused(TRANSACTION_MODE_MESSAGE.to_owned()));
        }
        if only_data && !words.command_is(&DATA_COMMANDS) {
            return Err(TrialError::StructureOnProduction);
        }
    }
    Ok(())
}

/// Runs the statements in their transaction. The transaction is left open: the caller rolls it
/// back. Returns the statements that ran, and what stopped the run.
async fn run(
    connection: &mut Connection,
    statements: &[Statement<'_>],
) -> Result<(Vec<TriedStatement>, Option<TrialFailure>), PgError> {
    let deadline = Deadline::now() + TOTAL_LIMIT;
    connection.batch(BEGIN).await?;
    let relations = relations_sql();
    let mut before = observe(connection, &relations).await?;
    // The tables that exist before the first statement. A table that a statement creates is not
    // one of them, so its locks and rewrites are not reported.
    let known = std::mem::take(&mut before.tables);
    let cancel = connection.cancel_token();
    let mut done = Vec::with_capacity(statements.len());
    for (position, statement) in statements.iter().enumerate() {
        let index = position + 1;
        if Deadline::now() >= deadline {
            return Ok((done, Some(TrialFailure::TimeLimit { index })));
        }
        let words = StatementWords::of(statement.text);
        let began = Instant::now();
        let mut stopped = false;
        let result = {
            let mut running = pin!(async {
                if words.command_is(&CHANGE_COMMANDS) {
                    connection.run_to_end(statement.text, STATEMENT_ROWS).await
                } else {
                    connection.run(statement.text, STATEMENT_ROWS).await
                }
            });
            tokio::select! {
                biased;
                result = running.as_mut() => result,
                () = sleep_until(deadline) => {
                    // The statement is stopped; PostgreSQL then answers with an error, which
                    // ends the trial.
                    stopped = true;
                    cancel.cancel().await?;
                    running.as_mut().await
                }
            }
        };
        let answer = match result {
            Ok(answer) if !stopped => answer,
            // A statement that ends at the moment it is stopped counts as stopped too: the request
            // to stop it can still reach the next statement, so nothing more may run.
            Ok(_) => return Ok((done, Some(TrialFailure::TimeLimit { index }))),
            Err(error) => {
                let Some(server) = error.server().cloned() else {
                    return Err(error);
                };
                let failure = if stopped {
                    TrialFailure::TimeLimit { index }
                } else {
                    TrialFailure::Statement {
                        index,
                        error: server,
                    }
                };
                return Ok((done, Some(failure)));
            }
        };
        let duration_ms = elapsed_milliseconds(began);
        let notices = connection.take_notices();
        let after = observe(connection, &relations).await?;
        let command = command_of(statement.text, &answer);
        let names: Vec<&str> = answer
            .columns
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|column| column.name.as_str())
            .collect();
        let columns = column_keys(&names);
        let truncate = words.command_is(&["truncate"]);
        done.push(TriedStatement {
            command,
            count: row_count(&answer),
            duration_ms,
            columns,
            truncated: answer.truncated,
            rows: answer.rows,
            notices: notices
                .messages
                .into_iter()
                .map(|notice| notice.message)
                .collect(),
            notices_left_out: notices.left_out,
            locks: taken_locks(&known, &before.locks, &after.locks),
            rewritten: if truncate {
                Vec::new()
            } else {
                rewritten(&known, &before.files, &after.files)
            },
        });
        before = after;
    }
    // The constraints that are checked at the end of a transaction are checked now.
    let failure = match connection.batch(CHECK_CONSTRAINTS).await {
        Ok(()) => None,
        Err(error) => match error.server().cloned() {
            Some(server) => Some(TrialFailure::Commit(server)),
            None => return Err(error),
        },
    };
    Ok((done, failure))
}

/// The locks of this session on relations of this database that are granted.
const LOCKS: &str = "SELECT l.relation, l.mode FROM pg_locks l
    WHERE l.pid = pg_backend_pid() AND l.locktype = 'relation' AND l.granted
      AND l.database = (SELECT d.oid FROM pg_database d WHERE d.datname = current_database())";

/// The ordinary tables, partitioned tables and materialized views of the user, with the file that
/// stores each one.
fn relations_sql() -> String {
    format!(
        "SELECT c.oid, n.nspname::text AS schema, c.relname::text AS name,
                pg_relation_filenode(c.oid) AS node
           FROM pg_class c
           JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE c.relkind IN ('r', 'p', 'm') AND {USER_SCHEMAS} AND {}",
        not_extension_member("c.oid", "pg_class")
    )
}

/// What PostgreSQL says about the locks and files of the user's tables at one moment.
struct Observed {
    /// The strongest lock of this session on each relation: its level and its mode name.
    locks: HashMap<u32, (u8, String)>,
    /// The file of each user table, or `None` for a relation that has no file.
    files: HashMap<u32, Option<u32>>,
    /// The name of each user table.
    tables: HashMap<u32, Table>,
}

/// Reads the locks and the tables of the session in one round trip.
async fn observe(connection: &mut Connection, relations: &str) -> Result<Observed, PgError> {
    let [locks, tables] = connection
        .query_all([Query::from(LOCKS), Query::from(relations)])
        .await?;
    let mut strongest: HashMap<u32, (u8, String)> = HashMap::new();
    for row in &locks {
        let relation: u32 = row.get("relation")?;
        let mode: String = row.get("mode")?;
        let level = lock_level(&mode)?;
        if strongest
            .get(&relation)
            .is_none_or(|(known, _)| *known < level)
        {
            strongest.insert(relation, (level, mode));
        }
    }
    let mut files = HashMap::with_capacity(tables.len());
    let mut names = HashMap::with_capacity(tables.len());
    for row in &tables {
        let oid: u32 = row.get("oid")?;
        files.insert(oid, row.get::<Option<u32>>("node")?);
        names.insert(
            oid,
            Table {
                schema: row.get("schema")?,
                name: row.get("name")?,
            },
        );
    }
    Ok(Observed {
        locks: strongest,
        files,
        tables: names,
    })
}

/// The strength of a table lock. PostgreSQL's modes in their order, from `AccessShareLock` (1) to
/// `AccessExclusiveLock` (8).
fn lock_level(mode: &str) -> Result<u8, PgError> {
    Ok(match mode {
        "AccessShareLock" => 1,
        "RowShareLock" => 2,
        "RowExclusiveLock" => 3,
        "ShareUpdateExclusiveLock" => 4,
        "ShareLock" => 5,
        "ShareRowExclusiveLock" => 6,
        "ExclusiveLock" => 7,
        "AccessExclusiveLock" => 8,
        _ => {
            return Err(PgError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the server sent the lock mode {mode}, which this version does not know"),
            )));
        }
    })
}

/// The tables whose strongest lock became stronger during a statement, sorted by name.
fn taken_locks(
    known: &HashMap<u32, Table>,
    before: &HashMap<u32, (u8, String)>,
    after: &HashMap<u32, (u8, String)>,
) -> Vec<TakenLock> {
    let mut taken: Vec<TakenLock> = after
        .iter()
        .filter_map(|(oid, (level, mode))| {
            let table = known.get(oid)?;
            let was = before.get(oid).map_or(0, |(level, _)| *level);
            (*level > was).then(|| TakenLock {
                table: table.clone(),
                mode: mode.clone(),
            })
        })
        .collect();
    taken.sort_by(|left, right| left.table.cmp(&right.table));
    taken
}

/// The tables whose file changed during a statement, sorted by name. A table without a file before
/// or after the statement is not listed.
fn rewritten(
    known: &HashMap<u32, Table>,
    before: &HashMap<u32, Option<u32>>,
    after: &HashMap<u32, Option<u32>>,
) -> Vec<Table> {
    let mut changed: Vec<Table> = after
        .iter()
        .filter_map(|(oid, file)| {
            let table = known.get(oid)?;
            let previous = before.get(oid).copied().flatten()?;
            let now = (*file)?;
            (now != previous).then(|| table.clone())
        })
        .collect();
    changed.sort();
    changed
}

/// The command of a statement: the tag of PostgreSQL, or the first word when the tag is not known.
fn command_of(text: &str, answer: &Answer) -> String {
    match answer.command() {
        Some(command) => command.to_owned(),
        None => StatementWords::of(text)
            .command()
            .map_or_else(|| "statement".to_owned(), str::to_ascii_uppercase),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(name: &str) -> Table {
        Table {
            schema: "public".to_owned(),
            name: name.to_owned(),
        }
    }

    #[test]
    fn lock_modes_are_ordered_by_strength() {
        let order = [
            "AccessShareLock",
            "RowShareLock",
            "RowExclusiveLock",
            "ShareUpdateExclusiveLock",
            "ShareLock",
            "ShareRowExclusiveLock",
            "ExclusiveLock",
            "AccessExclusiveLock",
        ];
        let levels: Vec<u8> = order
            .iter()
            .map(|mode| lock_level(mode).expect("a known mode"))
            .collect();
        assert_eq!(levels, (1..=8).collect::<Vec<u8>>());
        assert!(lock_level("NoSuchLock").is_err());
    }

    #[test]
    fn only_locks_that_got_stronger_are_taken() {
        let known = HashMap::from([(1, table("a")), (2, table("b"))]);
        let before = HashMap::from([(1, (3, "RowExclusiveLock".to_owned()))]);
        let after = HashMap::from([
            (1, (8, "AccessExclusiveLock".to_owned())),
            (2, (3, "RowExclusiveLock".to_owned())),
            // Not a table of the start: created by the transaction.
            (9, (8, "AccessExclusiveLock".to_owned())),
        ]);
        let taken = taken_locks(&known, &before, &after);
        assert_eq!(
            taken,
            vec![
                TakenLock {
                    table: table("a"),
                    mode: "AccessExclusiveLock".to_owned(),
                },
                TakenLock {
                    table: table("b"),
                    mode: "RowExclusiveLock".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn a_changed_file_is_a_rewrite_of_a_known_table() {
        let known = HashMap::from([(1, table("a")), (2, table("b"))]);
        let before = HashMap::from([(1, Some(10)), (2, None), (3, Some(5))]);
        let after = HashMap::from([(1, Some(11)), (2, Some(12)), (3, Some(6))]);
        assert_eq!(rewritten(&known, &before, &after), vec![table("a")]);
    }

    #[test]
    fn the_command_is_the_tag_or_the_first_word() {
        let answer = Answer::default();
        assert_eq!(command_of("(select 1)", &answer), "SELECT");
        let tagged = Answer {
            tag: Some("INSERT 0 3".to_owned()),
            ..Answer::default()
        };
        assert_eq!(command_of("insert into t values (1)", &tagged), "INSERT");
    }

    #[test]
    fn a_production_connection_takes_only_data_commands() {
        for sql in [
            "select 1",
            "insert into t values (1)",
            "update t set a = 1",
            "with x as (delete from t returning *) select * from x",
        ] {
            assert!(check(&split_statements(sql), true).is_ok(), "{sql}");
        }
        for sql in [
            "create table t (a int)",
            "do $$ begin end $$",
            "alter table t add b int",
        ] {
            assert!(
                matches!(
                    check(&split_statements(sql), true),
                    Err(TrialError::StructureOnProduction)
                ),
                "{sql}"
            );
        }
        assert!(check(&split_statements("create table t (a int)"), false).is_ok());
    }

    #[test]
    fn transaction_mode_and_control_are_refused() {
        for sql in [
            "set transaction read only",
            "commit",
            "prepare transaction 'x'",
            "copy t from stdin",
            "",
        ] {
            assert!(
                matches!(
                    check(&split_statements(sql), false),
                    Err(TrialError::Refused(_))
                ),
                "{sql}"
            );
        }
    }
}
