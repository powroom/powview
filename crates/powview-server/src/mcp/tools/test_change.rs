//! `test_change`: tries statements and always undoes them.

use powview_core::auth::audit::AuditSource;
use powview_core::query::literal::display_name;
use powview_core::query::steps::TOTAL_LIMIT;
use powview_core::query::trial::{
    self, STATEMENT_ROWS, Table, Trial, TrialError, TrialFailure, TriedStatement,
};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::http::error::ApiError;
use crate::mcp::McpServer;
use crate::mcp::args::{ConnectionArg, DatabaseArg, MaxChars};
use crate::mcp::call::{Answer, Caller, answer};
use crate::mcp::text::{Budget, Text, counted, escape, number, row_line};
use crate::routes::v1::access::{Ran, SqlCall, query_failed, run_audited};

/// The line that follows the status: what the rollback does not undo.
const KEPT: &str = "used sequence numbers and effects outside of the database stay";
/// The most notices that one statement shows.
const NOTICES: usize = 5;

/// The arguments of `test_change`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct TestChangeArgs {
    connection: ConnectionArg,
    database: Option<DatabaseArg>,
    /// The statements to try, separated by semicolons.
    sql: String,
    max_chars: Option<MaxChars>,
}

#[tool_router(router = test_change_router, vis = "pub(super)")]
impl McpServer {
    /// Try changes to data or structure and always undo them. Shows for each statement its rows, errors, time, the locks it takes and the tables it rewrites. Needs write access. Used sequence numbers and effects outside the database are not undone.
    #[tool(annotations(
        title = "Test a change",
        read_only_hint = false,
        destructive_hint = false,
        idempotent_hint = true,
        open_world_hint = false
    ))]
    async fn test_change(
        &self,
        caller: Caller,
        Parameters(args): Parameters<TestChangeArgs>,
    ) -> Answer {
        let budget = MaxChars::budget(args.max_chars);
        answer(budget, async {
            let call = SqlCall {
                connection: args.connection.to_string(),
                database: args.database.map(|name| name.to_string()),
                write: true,
                sql: args.sql.clone(),
            };
            let sql = args.sql;
            let trial = run_audited(
                &self.state,
                &caller.0,
                AuditSource::Mcp,
                call,
                move |target| async move {
                    let only_data = target.connection.production;
                    let name = target.connection.name.clone();
                    let trial = trial::try_statements(target.pooled.pool(), &sql, only_data)
                        .await
                        .map_err(|error| trial_failed(error, &name))?;
                    Ok(Ran {
                        row_count: None,
                        duration_ms: trial.duration_ms,
                        value: trial,
                    })
                },
            )
            .await?;
            Ok(trial_text(budget, &trial))
        })
        .await
    }
}

/// The answer of a trial that is refused or cannot run.
fn trial_failed(error: TrialError, connection: &str) -> ApiError {
    match error {
        TrialError::Refused(message) => ApiError::bad_request(message),
        TrialError::StructureOnProduction => ApiError::bad_request(format!(
            "\"{connection}\" is marked as production, so test_change accepts only changes of data there. A change of the structure would lock tables that the application uses, even though it is undone."
        )),
        TrialError::Postgres(error) => query_failed(error),
    }
}

/// What the trial did: a status line, then one block for each statement, then the failure.
fn trial_text(budget: Budget, trial: &Trial) -> Text {
    let mut lines = Vec::new();
    for (position, statement) in trial.statements.iter().enumerate() {
        statement_lines(position + 1, statement, &mut lines);
    }
    if let Some(failure) = &trial.failure {
        lines.push(failure_line(failure));
    }
    let all_ran = matches!(trial.failure, None | Some(TrialFailure::Commit(_)));
    let ran = if all_ran {
        format!("{} ran", counted(trial.total, "statement", "statements"))
    } else {
        format!(
            "{} of {} ran",
            number(trial.statements.len()),
            counted(trial.total, "statement", "statements")
        )
    };
    let summary = format!(
        "{ran}, nothing was saved ({} ms)",
        number(trial.duration_ms)
    );
    let head = [KEPT.to_owned()];
    budget.block(&head, &lines, |shown| {
        format!("{summary}{}", budget.lines_note(shown, lines.len()))
    })
}

/// The lines of one statement: its status, its notices and its rows.
fn statement_lines(index: usize, statement: &TriedStatement, lines: &mut Vec<String>) {
    let first = number(STATEMENT_ROWS);
    let rows = match (statement.count, statement.truncated) {
        (Some(count), true) => format!(": {} rows, first {first} shown", number(count)),
        (Some(count), false) => format!(": {}", counted(count, "row", "rows")),
        (None, true) => format!(": more than {first} rows, first {first} shown"),
        (None, false) => String::new(),
    };
    let mut line = format!(
        "{index}. {}{rows} ({} ms)",
        statement.command,
        number(statement.duration_ms)
    );
    for taken in &statement.locks {
        if let Some(phrase) = lock_phrase(&taken.mode, &table_text(&taken.table)) {
            line.push_str("; ");
            line.push_str(&phrase);
        }
    }
    for table in &statement.rewritten {
        line.push_str("; rewrites ");
        line.push_str(&table_text(table));
    }
    lines.push(line);
    let shown = NOTICES.min(statement.notices.len());
    for notice in &statement.notices[..shown] {
        lines.push(format!("notice: {}", escape(notice)));
    }
    let more = statement.notices.len() - shown + statement.notices_left_out;
    if more > 0 {
        lines.push(format!("and {} more not shown", number(more)));
    }
    if !statement.columns.is_empty() {
        let names: Vec<String> = statement
            .columns
            .iter()
            .map(|name| escape(name).into_owned())
            .collect();
        lines.push(names.join("\t"));
        lines.extend(statement.rows.iter().map(|row| row_line(row)));
    }
}

/// The part of a statement's line about a lock on `table`, or nothing for a mode that blocks no
/// one. The lock is held until the transaction ends.
fn lock_phrase(mode: &str, table: &str) -> Option<String> {
    let blocks = match mode {
        "AccessExclusiveLock" => "blocks reads and writes on",
        "ExclusiveLock" | "ShareRowExclusiveLock" | "ShareLock" => "blocks writes on",
        "ShareUpdateExclusiveLock" => "blocks other changes of the structure and vacuum on",
        _ => return None,
    };
    Some(format!(
        "{blocks} {table} until the transaction ends ({mode})"
    ))
}

/// A table as the text shows it: `schema.name`, quoted where needed.
fn table_text(table: &Table) -> String {
    escape(&display_name(&table.schema, &table.name)).into_owned()
}

/// The line of a failure: the statement that failed, or the constraint that broke at the end.
fn failure_line(failure: &TrialFailure) -> String {
    match failure {
        TrialFailure::Statement { index, error } => format!("{index}. {}", error_text(error)),
        TrialFailure::TimeLimit { index } => format!(
            "{index}. stopped: the time limit of {} seconds for all statements was reached",
            number(TOTAL_LIMIT.as_secs())
        ),
        TrialFailure::Commit(error) => format!("at commit: {}", error_text(error)),
    }
}

/// A PostgreSQL error in one line, with what the agent can do about it.
fn error_text(error: &powview_core::postgres::ServerMessage) -> String {
    let mut text = format!("error {}: {}", error.code, escape(&error.message));
    if let Some(detail) = &error.detail {
        text.push_str("; detail: ");
        text.push_str(&escape(detail));
    }
    if let Some(hint) = &error.hint {
        text.push_str("; hint: ");
        text.push_str(&escape(hint));
    }
    match error.code.as_str() {
        "25001" => text.push_str("; test_change cannot try this command"),
        "55P03" => text.push_str(
            "; another session holds a lock on the table, so the application would have to wait too",
        ),
        _ => {}
    }
    text
}
