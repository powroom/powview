//! `EXPLAIN (FORMAT JSON)` for one statement.
//!
//! The statement runs in a transaction that is always rolled back, so `ANALYZE` measures real
//! timings without keeping changes. What PostgreSQL never undoes stays: a sequence keeps the
//! values that were taken from it.

use std::time::Instant;

use serde::Serialize;
use serde_json::Value;

use crate::postgres::{Answer, Cell, Connection, PgError, Pool};
use crate::query::cancel::{CancelSignal, Failure};
use crate::query::execute::{
    ExecuteError, ExecuteResult, Notice, elapsed_milliseconds, end_run, run_notices,
};
use crate::query::pg_error::PgErrorInfo;
use crate::query::sql::{Statement, has_parameters, split_statements};
use crate::query::statement::StatementWords;

/// The first version with `EXPLAIN (GENERIC_PLAN)`: PostgreSQL 16.
pub(crate) const GENERIC_PLAN_SINCE: u32 = 160_000;
/// The SQLSTATE of a lock that was not available within `lock_timeout`.
const LOCK_NOT_AVAILABLE: &str = "55P03";
/// The SQLSTATEs of a statement whose types PostgreSQL cannot work out.
const TYPE_NOT_FOUND: [&str; 6] = [
    "42P18", // the type of a parameter is not known
    "42P08", // a parameter has two types
    "42725", // several functions or operators fit
    "42883", // no function or operator fits
    "42804", // another type is needed
    "42846", // a value cannot be cast
];
const LOCK_WAIT_MESSAGE: &str = "A table in this query is locked by another session (for example by ALTER TABLE). Try again in a moment.";
const ONE_STATEMENT_MESSAGE: &str =
    "Explain works on one statement at a time. Put the cursor in a statement or select it.";
const REMOVE_EXPLAIN_MESSAGE: &str =
    "Remove EXPLAIN from the statement. The Explain button adds it.";

/// Why no plan is shown instead of an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExplainUnavailable {
    /// Postgres could not plan the `$n` parameters.
    NeedsValues,
    /// Explain Analyze needs real values.
    NeedsValuesAnalyze,
    /// A plain EXPLAIN needs PostgreSQL 16 or newer for the parameters.
    NeedsNewerPostgres,
}

/// How one EXPLAIN ended.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ExplainResult {
    /// The fields of a run; `results` is always empty for EXPLAIN.
    #[serde(flatten)]
    pub base: ExecuteResult,
    /// The JSON plan, when Postgres gave one.
    pub plan: Option<Value>,
    /// Whether this was Explain Analyze.
    pub analyzed: bool,
    /// Whether the plan was made with `EXPLAIN (GENERIC_PLAN)`.
    pub generic: bool,
    /// Why no plan is shown, when that is not an error.
    pub unavailable: Option<ExplainUnavailable>,
}

/// How a statement is explained.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// The planner's estimate.
    Plain,
    /// The statement runs, and PostgreSQL measures it.
    Analyze,
    /// The planner's estimate for a statement with `$1`, `$2`, ... parameters. It has no values
    /// for them.
    Generic,
}

impl Mode {
    /// The text in front of the statement.
    fn prefix(self) -> &'static str {
        match self {
            Self::Plain => "EXPLAIN (FORMAT JSON) ",
            Self::Analyze => "EXPLAIN (FORMAT JSON, ANALYZE, BUFFERS) ",
            Self::Generic => "EXPLAIN (FORMAT JSON, GENERIC_PLAN) ",
        }
    }

    /// The start of the transaction. Without ANALYZE the plan gives up on a lock after 3 seconds,
    /// so ALTER TABLE or VACUUM FULL cannot hang it. ANALYZE runs the statement and has no such
    /// limit.
    fn begin(self, read_only: bool) -> &'static str {
        match (self, read_only) {
            (Self::Analyze, false) => "BEGIN",
            (Self::Analyze, true) => "BEGIN READ ONLY",
            (Self::Plain | Self::Generic, false) => "BEGIN; SET LOCAL lock_timeout = '3s'",
            (Self::Plain | Self::Generic, true) => "BEGIN READ ONLY; SET LOCAL lock_timeout = '3s'",
        }
    }
}

/// Runs `EXPLAIN (FORMAT JSON)` for one statement and returns the plan.
///
/// The EXPLAIN runs inside a transaction that is always rolled back, so `ANALYZE` measures real
/// timings without keeping changes. A statement with `$1`, `$2`, ... parameters gets
/// `EXPLAIN (GENERIC_PLAN)` on PostgreSQL 16 or newer; that plan is an estimate, because the
/// parameters have no values. The pool's options say whether the connection is read-only.
///
/// # Errors
/// [`PgError`] when there is no connection to run the EXPLAIN on, when PostgreSQL refuses the
/// transaction start (`BEGIN`) that the EXPLAIN runs in, or when the connection breaks while that
/// starts. A failed EXPLAIN is in [`ExplainResult::base`], not here.
pub async fn explain_sql(
    pool: &Pool,
    sql: &str,
    analyze: bool,
    cancel: &CancelSignal,
) -> Result<ExplainResult, PgError> {
    let mut out = ExplainResult {
        analyzed: analyze,
        ..ExplainResult::default()
    };
    let statements = split_statements(sql);
    let statement = match statements.as_slice() {
        [] => return Ok(out),
        [statement] => statement,
        _ => {
            out.base.error = Some(ExecuteError::outside(ONE_STATEMENT_MESSAGE));
            return Ok(out);
        }
    };
    if StatementWords::of(statement.text).command_is(&["explain"]) {
        let info = PgErrorInfo::message(REMOVE_EXPLAIN_MESSAGE);
        out.base.error = Some(ExecuteError::at(0, statement, info));
        return Ok(out);
    }
    let mode = match (has_parameters(statement.text), analyze) {
        (false, false) => Mode::Plain,
        (false, true) => Mode::Analyze,
        (true, false) => Mode::Generic,
        (true, true) => {
            out.unavailable = Some(ExplainUnavailable::NeedsValuesAnalyze);
            return Ok(out);
        }
    };
    let mut connection = match cancel.before(pool.get()).await {
        Ok(connection) => connection?,
        Err(stop) => {
            out.base.fail(0, statement, stop);
            return Ok(out);
        }
    };
    if mode == Mode::Generic && connection.server_version() < GENERIC_PLAN_SINCE {
        out.unavailable = Some(ExplainUnavailable::NeedsNewerPostgres);
        return Ok(out);
    }

    let started = Instant::now();
    connection
        .batch(mode.begin(pool.options().read_only))
        .await?;
    let plan = plan_of(&mut connection, statement, mode, cancel).await;
    out.base.duration_ms = elapsed_milliseconds(started);
    out.base.notices = run_notices(&mut connection);
    match plan {
        Ok(plan) => {
            out.plan = plan;
            out.generic = mode == Mode::Generic;
        }
        Err(failure) if mode == Mode::Generic && is_about_types(&failure) => {
            out.unavailable = Some(ExplainUnavailable::NeedsValues);
            out.base.notices.push(Notice {
                severity: "INFO".to_owned(),
                message: format!(
                    "Postgres could not plan the query: {}",
                    failure.info.message
                ),
            });
        }
        Err(failure) => out.base.fail(0, statement, without_prefix(failure, mode)),
    }
    end_run(connection, cancel);
    Ok(out)
}

/// Asks PostgreSQL for the plan of a statement. `None` when it has none, as for a rule that does
/// nothing.
async fn plan_of(
    connection: &mut Connection,
    statement: &Statement<'_>,
    mode: Mode,
    cancel: &CancelSignal,
) -> Result<Option<Value>, Failure> {
    let token = connection.cancel_token();
    let sql = format!("{}{}", mode.prefix(), statement.text);
    let answer = match mode {
        // The extended protocol would ask for the values of the parameters.
        Mode::Generic => cancel.watch(&token, connection.run_unbound(&sql)).await?,
        Mode::Plain | Mode::Analyze => cancel.watch(&token, connection.run(&sql, 1)).await?,
    };
    first_plan(&answer).map_err(|error| Failure {
        info: Box::new(PgErrorInfo::message(format!(
            "The plan is not valid JSON: {error}"
        ))),
        stopped: false,
    })
}

/// The first plan of the JSON array that EXPLAIN writes into one row. A rule can turn a statement
/// into several, and each one has its plan there, or into none.
fn first_plan(answer: &Answer) -> serde_json::Result<Option<Value>> {
    match answer.rows.first().and_then(|row| row.first()) {
        Some(Cell::Text(json)) => {
            let plans: Vec<Value> = serde_json::from_str(json)?;
            Ok(plans.into_iter().next())
        }
        _ => Ok(None),
    }
}

/// Whether PostgreSQL could not work out the types of the statement. A parameter without a value
/// has no type of its own, so `$1 + $2` or `abs($1)` cannot be planned.
fn is_about_types(failure: &Failure) -> bool {
    let code = failure.info.code.as_deref();
    code.is_some_and(|code| TYPE_NOT_FOUND.contains(&code))
}

/// The failure as if the statement had run without the text in front of it. A position inside
/// that text has no place in the statement.
fn without_prefix(mut failure: Failure, mode: Mode) -> Failure {
    failure.info.position = failure
        .info
        .position
        .and_then(|position| position.checked_sub(mode.prefix().len()));
    if failure.info.code.as_deref() == Some(LOCK_NOT_AVAILABLE) {
        failure.info.message = LOCK_WAIT_MESSAGE.to_owned();
    }
    failure
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_plan_is_the_first_item_of_the_array() {
        let plan = |json: &str| {
            first_plan(&Answer {
                rows: vec![vec![Cell::Text(json.to_owned())]],
                ..Answer::default()
            })
        };
        assert_eq!(
            plan(r#"[{"Plan": 1}, {"Plan": 2}]"#).expect("JSON"),
            Some(serde_json::json!({"Plan": 1}))
        );
        assert_eq!(plan("[]").expect("JSON"), None);
        assert_eq!(first_plan(&Answer::default()).expect("no rows"), None);
        assert!(plan("not json").is_err());
    }

    #[test]
    fn a_position_inside_the_prefix_has_no_place_in_the_statement() {
        let moved = |position| {
            let failure = Failure {
                info: Box::new(PgErrorInfo {
                    position: Some(position),
                    ..PgErrorInfo::message("syntax error")
                }),
                stopped: false,
            };
            without_prefix(failure, Mode::Plain).info.position
        };
        let prefix = Mode::Plain.prefix().len();
        assert_eq!(moved(prefix - 1), None);
        assert_eq!(moved(prefix), Some(0));
        assert_eq!(moved(prefix + 7), Some(7));
    }
}
