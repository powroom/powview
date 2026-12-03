//! `EXPLAIN (FORMAT JSON)` for one statement, like `explainSql`.
//!
//! Port of `src/server/execute.server.ts` (`explainSql`) and the pure helpers
//! it exports (`isMissingParameters`, `unavailableReason`, `hasParameters`,
//! `lockWaitMessage`). The plan is read through [`sqlx::raw_sql`], like every
//! dynamic result set. Every EXPLAIN runs inside its own transaction and is
//! rolled back, so `ANALYZE` measures real timings without keeping changes.

use std::time::Instant;

use serde::Serialize;
use serde_json::Value;
use sqlx::{AssertSqlSafe, PgPool, raw_sql};

use crate::execute::{
    CancelToken, ExecuteError, ExecuteResult, Notice, QueryError, elapsed_milliseconds,
    first_keyword, split_statements,
};
use crate::pg_error::{PgErrorInfo, is_pg_error, pg_error_info, sqlstate};
use crate::rows::Cell;

/// The exact JSON prefixes the reference uses.
const PLAIN_PREFIX: &str = "EXPLAIN (FORMAT JSON) ";
const ANALYZE_PREFIX: &str = "EXPLAIN (FORMAT JSON, ANALYZE true, BUFFERS true) ";
/// Plans a statement with `$1`, `$2`, ... parameters. Needs PostgreSQL 16 or newer.
const GENERIC_PREFIX: &str = "EXPLAIN (FORMAT JSON, GENERIC_PLAN) ";
/// SQLSTATE undefined_parameter: the statement has `$n` but no value for it.
const UNDEFINED_PARAMETER: &str = "42P02";
/// In the extended protocol the same mistake is a protocol error about bind values.
const MISSING_BIND: &str = "bind message supplies ";
/// `server_version_num` of PostgreSQL 16.0, the first with GENERIC_PLAN.
const GENERIC_PLAN_VERSION: i32 = 160_000;
/// SQLSTATE lock_not_available: a lock wait ran past lock_timeout.
const LOCK_NOT_AVAILABLE: &str = "55P03";
/// Plain EXPLAIN gives up on a lock after 3 seconds, so ALTER TABLE or VACUUM FULL cannot hang it.
const PLAIN_LOCK_TIMEOUT: &str = "SET LOCAL lock_timeout = '3s'";
const LOCK_WAIT_MESSAGE: &str = "A table in this query is locked by another session (for example by ALTER TABLE). Try again in a moment.";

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

/// The inputs of [`unavailable_reason`].
#[derive(Debug, Clone, Copy)]
pub struct UnavailableInput<'a> {
    /// Whether this was Explain Analyze.
    pub analyze: bool,
    /// Whether the statement has `$1`, `$2`, ... in it (see [`has_parameters`]).
    pub has_params: bool,
    /// Postgres said a parameter has no value (see [`is_missing_parameters`]).
    pub missing_values: bool,
    /// `server_version_num`, when it was read for a plain EXPLAIN.
    pub server_version_num: Option<i32>,
    /// SQLSTATE of the failure, if any.
    pub code: Option<&'a str>,
    /// Whether the user cancelled the run.
    pub cancelled: bool,
}

/// How one EXPLAIN ended.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ExplainResult {
    /// The statement result fields; `results` is always empty for EXPLAIN.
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

/// Whether an EXPLAIN failed because the statement has `$1`, `$2`, ...
/// parameters without values.
pub fn is_missing_parameters(code: Option<&str>, message: &str) -> bool {
    if code == Some(UNDEFINED_PARAMETER) {
        return true;
    }
    if code != Some("08P01") {
        return false;
    }
    // The reference searches anywhere in the message, not just at the start.
    let Some(at) = message.find(MISSING_BIND) else {
        return false;
    };
    let rest = &message[at + MISSING_BIND.len()..];
    let digits = rest
        .chars()
        .take_while(|character| character.is_ascii_digit())
        .count();
    digits > 0 && rest[digits..].starts_with(" parameters")
}

/// Why a failed EXPLAIN gives no plan, as a reason instead of an error, or
/// `None` when the failure stays an error.
pub fn unavailable_reason(input: UnavailableInput<'_>) -> Option<ExplainUnavailable> {
    if input.cancelled || input.code == Some(LOCK_NOT_AVAILABLE) {
        return None;
    }
    if !input.has_params {
        return None;
    }
    if input.missing_values {
        if input.analyze {
            return Some(ExplainUnavailable::NeedsValuesAnalyze);
        }
        if input
            .server_version_num
            .is_none_or(|version| version < GENERIC_PLAN_VERSION)
        {
            return Some(ExplainUnavailable::NeedsNewerPostgres);
        }
    }
    Some(ExplainUnavailable::NeedsValues)
}

/// The message for an EXPLAIN that gave up waiting for a lock, or `None`.
pub fn lock_wait_message(code: Option<&str>) -> Option<&'static str> {
    (code == Some(LOCK_NOT_AVAILABLE)).then_some(LOCK_WAIT_MESSAGE)
}

/// Whether a statement has `$1`, `$2`, ... parameters in place of values, as
/// `pg_stat_statements` stores queries. Text inside quotes and dollar-quoted
/// strings is left out.
pub fn has_parameters(sql: &str) -> bool {
    let once = replace_single_quoted(sql);
    let twice = replace_double_quoted(&once);
    let thrice = replace_dollar_quoted(&twice);
    let characters: Vec<char> = thrice.chars().collect();
    characters
        .windows(2)
        .any(|pair| pair[0] == '$' && pair[1].is_ascii_digit())
}

fn replace_single_quoted(sql: &str) -> String {
    let characters: Vec<char> = sql.chars().collect();
    let mut out = String::with_capacity(sql.len());
    let mut index = 0;
    while index < characters.len() {
        if characters[index] != '\'' {
            out.push(characters[index]);
            index += 1;
            continue;
        }
        let start = index;
        index += 1;
        let mut closed = false;
        while index < characters.len() {
            if characters[index] == '\'' {
                if characters.get(index + 1) == Some(&'\'') {
                    index += 2;
                    continue;
                }
                index += 1;
                closed = true;
                break;
            }
            index += 1;
        }
        if closed {
            out.push_str("''");
        } else {
            out.extend(&characters[start..]);
        }
    }
    out
}

fn replace_double_quoted(sql: &str) -> String {
    let characters: Vec<char> = sql.chars().collect();
    let mut out = String::with_capacity(sql.len());
    let mut index = 0;
    while index < characters.len() {
        if characters[index] != '"' {
            out.push(characters[index]);
            index += 1;
            continue;
        }
        let start = index;
        index += 1;
        let mut closed = false;
        while index < characters.len() {
            if characters[index] == '"' {
                if characters.get(index + 1) == Some(&'"') {
                    index += 2;
                    continue;
                }
                index += 1;
                closed = true;
                break;
            }
            index += 1;
        }
        if closed {
            out.push_str("\"\"");
        } else {
            out.extend(&characters[start..]);
        }
    }
    out
}

fn replace_dollar_quoted(sql: &str) -> String {
    let characters: Vec<char> = sql.chars().collect();
    let mut out = String::with_capacity(sql.len());
    let mut index = 0;
    while index < characters.len() {
        if characters[index] == '$'
            && let Some((tag, length)) = dollar_tag(&characters, index)
        {
            let tag_characters: Vec<char> = tag.chars().collect();
            if let Some(close) = find(&characters, index + length, &tag_characters) {
                out.push_str("''");
                index = close + length;
                continue;
            }
        }
        out.push(characters[index]);
        index += 1;
    }
    out
}

fn dollar_tag(characters: &[char], start: usize) -> Option<(String, usize)> {
    if characters.get(start + 1) == Some(&'$') {
        return Some(("$$".to_owned(), 2));
    }
    let first = *characters.get(start + 1)?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    let mut index = start + 2;
    while characters
        .get(index)
        .is_some_and(|character| character.is_ascii_alphanumeric() || *character == '_')
    {
        index += 1;
    }
    if characters.get(index) != Some(&'$') {
        return None;
    }
    Some((
        characters[start..=index].iter().collect(),
        index + 1 - start,
    ))
}

fn find(characters: &[char], start: usize, needle: &[char]) -> Option<usize> {
    if needle.is_empty() || needle.len() > characters.len().saturating_sub(start) {
        return None;
    }
    (start..=characters.len() - needle.len())
        .find(|&index| characters[index..index + needle.len()] == *needle)
}

/// Runs one EXPLAIN and returns its plan (or `None` when the result is empty).
async fn explain_once(
    connection: &mut sqlx::PgConnection,
    prefix: &str,
    text: &str,
) -> Result<Option<Value>, QueryError> {
    let sql = format!("{prefix}{text}");
    let rows = raw_sql(AssertSqlSafe(sql))
        .fetch_all(&mut *connection)
        .await?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let cells = crate::rows::cells_of(row)?;
    let Some(Cell::Text(plan)) = cells.first() else {
        return Ok(None);
    };
    Ok(serde_json::from_str::<Value>(plan)
        .ok()
        .and_then(|document| match document {
            Value::Array(items) => items.into_iter().next(),
            _ => None,
        }))
}

async fn server_version_num(connection: &mut sqlx::PgConnection) -> Result<i32, QueryError> {
    Ok(
        sqlx::query_scalar("SELECT current_setting('server_version_num')::int AS v")
            .fetch_one(&mut *connection)
            .await?,
    )
}

fn place_outer_error(out: &mut ExplainResult, error: &sqlx::Error) {
    if out.base.error.is_none() {
        out.base.error = Some(ExecuteError {
            info: pg_error_info(error),
            position: None,
            statement_index: -1,
            from: 0,
            to: 0,
        });
    }
}

async fn begin_explain_transaction(
    connection: &mut sqlx::PgConnection,
    read_only: bool,
) -> Result<(), sqlx::Error> {
    if read_only {
        raw_sql("BEGIN READ ONLY").execute(&mut *connection).await?;
    } else {
        raw_sql("BEGIN").execute(&mut *connection).await?;
    }
    Ok(())
}

async fn rollback_explain_transaction(
    connection: &mut sqlx::PgConnection,
) -> Result<(), sqlx::Error> {
    raw_sql("ROLLBACK").execute(&mut *connection).await?;
    Ok(())
}

/// Runs `EXPLAIN (FORMAT JSON)` for one statement and returns the plan, like
/// `explainSql`.
///
/// The EXPLAIN runs inside a transaction that is always rolled back, so
/// `ANALYZE` measures real timings without keeping changes. A statement with
/// `$1`, `$2`, ... parameters gets `EXPLAIN (GENERIC_PLAN)` on PostgreSQL 16
/// or newer; that plan is an estimate, because the parameters have no values.
pub async fn explain_sql(
    pool: &PgPool,
    read_only: bool,
    sql: &str,
    analyze: bool,
    cancel: &CancelToken,
) -> Result<ExplainResult, sqlx::Error> {
    let mut out = ExplainResult {
        analyzed: analyze,
        ..ExplainResult::default()
    };
    let statements = split_statements(sql);
    if statements.is_empty() {
        return Ok(out);
    }
    if statements.len() > 1 {
        out.base.error = Some(ExecuteError {
            info: PgErrorInfo {
                message: "Explain works on one statement at a time. Put the cursor in a statement or select it.".to_owned(),
                ..PgErrorInfo::default()
            },
            position: None,
            statement_index: -1,
            from: 0,
            to: 0,
        });
        return Ok(out);
    }
    let statement = &statements[0];
    if first_keyword(&statement.text).as_deref() == Some("explain") {
        out.base.error = Some(ExecuteError {
            info: PgErrorInfo {
                message: "Remove EXPLAIN from the statement. The Explain button adds it."
                    .to_owned(),
                ..PgErrorInfo::default()
            },
            position: None,
            statement_index: 0,
            from: statement.from,
            to: statement.to,
        });
        return Ok(out);
    }

    let prefix = if analyze {
        ANALYZE_PREFIX
    } else {
        PLAIN_PREFIX
    };
    let mut connection = pool.acquire().await?;
    let started = Instant::now();
    let mut broken = false;
    let mut in_transaction = false;

    match begin_explain_transaction(&mut connection, read_only).await {
        Ok(()) => in_transaction = true,
        Err(error) => {
            place_outer_error(&mut out, &error);
            broken = true;
        }
    }
    if !broken
        && !analyze
        && let Err(error) = raw_sql(PLAIN_LOCK_TIMEOUT).execute(&mut *connection).await
    {
        place_outer_error(&mut out, &error);
        broken = true;
    }

    let mut used_prefix = prefix;
    let mut version = None;
    let mut attempt = if broken {
        None
    } else {
        Some(explain_once(&mut connection, used_prefix, &statement.text).await)
    };

    if let Some(Err(QueryError::Sql(error))) = &attempt {
        let retry = !analyze
            && is_pg_error(error)
            && is_missing_parameters(sqlstate(error), &pg_error_info(error).message);
        if retry {
            // The failed EXPLAIN aborted the transaction, so it starts over before the version check.
            match rollback_explain_transaction(&mut connection).await {
                Ok(()) => in_transaction = false,
                Err(error) => {
                    place_outer_error(&mut out, &error);
                    broken = true;
                }
            }
            if !broken {
                match begin_explain_transaction(&mut connection, read_only).await {
                    Ok(()) => in_transaction = true,
                    Err(error) => {
                        place_outer_error(&mut out, &error);
                        broken = true;
                    }
                }
            }
            if !broken
                && let Err(error) = raw_sql(PLAIN_LOCK_TIMEOUT).execute(&mut *connection).await
            {
                place_outer_error(&mut out, &error);
                broken = true;
            }
            if !broken {
                match server_version_num(&mut connection).await {
                    Ok(observed) => {
                        version = Some(observed);
                        if observed >= GENERIC_PLAN_VERSION {
                            used_prefix = GENERIC_PREFIX;
                            attempt = Some(
                                explain_once(&mut connection, GENERIC_PREFIX, &statement.text)
                                    .await,
                            );
                        }
                    }
                    // Any failure here aborts the run, like the reference's outer catch.
                    Err(error) => {
                        if out.base.error.is_none() {
                            out.base.error = Some(ExecuteError {
                                info: error.info(),
                                position: None,
                                statement_index: -1,
                                from: 0,
                                to: 0,
                            });
                        }
                        broken = true;
                    }
                }
            }
        }
    }

    if !broken {
        match attempt {
            Some(Ok(plan)) => {
                out.plan = plan;
                out.generic = used_prefix == GENERIC_PREFIX;
            }
            Some(Err(error)) => {
                let mut info = error.info();
                if info.code.as_deref() == Some("57014") && cancel.is_cancelled() {
                    out.base.cancelled = true;
                }
                let pg_failure = error.is_pg();
                let reason = if pg_failure {
                    unavailable_reason(UnavailableInput {
                        analyze,
                        has_params: has_parameters(&statement.text),
                        missing_values: is_missing_parameters(info.code.as_deref(), &info.message),
                        server_version_num: version,
                        code: info.code.as_deref(),
                        cancelled: out.base.cancelled,
                    })
                } else {
                    None
                };
                if let Some(reason) = reason {
                    out.unavailable = Some(reason);
                    if reason == ExplainUnavailable::NeedsValues {
                        // The detail stays in the Messages tab, where the note does not show it.
                        out.base.notices.push(Notice {
                            severity: "INFO".to_owned(),
                            message: format!("Postgres could not plan the query: {}", info.message),
                        });
                    }
                } else {
                    let prefix_units = used_prefix.chars().map(char::len_utf16).sum::<usize>();
                    let position = info.position.and_then(|position| {
                        (position >= prefix_units)
                            .then_some(statement.from + position - prefix_units)
                    });
                    if out.base.cancelled {
                        info.message = "Query cancelled".to_owned();
                    } else if let Some(message) = lock_wait_message(info.code.as_deref()) {
                        info.message = message.to_owned();
                    }
                    out.base.error = Some(ExecuteError {
                        info,
                        position,
                        statement_index: 0,
                        from: statement.from,
                        to: statement.to,
                    });
                }
                if !pg_failure {
                    broken = true;
                }
            }
            None => {}
        }
    }

    // Our own wrapper transaction is always dropped, and the session state is
    // reset after it.
    if !broken {
        if in_transaction {
            match rollback_explain_transaction(&mut connection).await {
                Ok(()) => {}
                Err(error) => {
                    place_outer_error(&mut out, &error);
                    broken = true;
                }
            }
        }
        if !broken && let Err(error) = raw_sql("DISCARD ALL").execute(&mut *connection).await {
            place_outer_error(&mut out, &error);
            broken = true;
        }
    }

    out.base.duration_ms = elapsed_milliseconds(started);
    if broken {
        connection.close_on_drop();
    }
    Ok(out)
}
#[cfg(test)]
mod tests {
    use super::*;

    fn base<'a>() -> UnavailableInput<'a> {
        UnavailableInput {
            analyze: false,
            has_params: true,
            missing_values: false,
            server_version_num: None,
            code: None,
            cancelled: false,
        }
    }

    #[test]
    fn explain_analyze_without_values_needs_values_analyze() {
        assert_eq!(
            unavailable_reason(UnavailableInput {
                analyze: true,
                missing_values: true,
                code: Some("42P02"),
                ..base()
            }),
            Some(ExplainUnavailable::NeedsValuesAnalyze)
        );
    }

    #[test]
    fn plain_explain_without_values_needs_postgres_16() {
        for version in [Some(150_007), Some(159_999), None] {
            assert_eq!(
                unavailable_reason(UnavailableInput {
                    missing_values: true,
                    code: Some("42P02"),
                    server_version_num: version,
                    ..base()
                }),
                Some(ExplainUnavailable::NeedsNewerPostgres)
            );
        }
        assert_eq!(
            unavailable_reason(UnavailableInput {
                missing_values: true,
                code: Some("42P02"),
                server_version_num: Some(160_000),
                ..base()
            }),
            Some(ExplainUnavailable::NeedsValues)
        );
    }

    #[test]
    fn extended_protocol_bind_error_counts_as_missing_values() {
        assert_eq!(
            unavailable_reason(UnavailableInput {
                analyze: true,
                missing_values: is_missing_parameters(
                    Some("08P01"),
                    "bind message supplies 0 parameters, but prepared statement \"\" requires 10"
                ),
                ..base()
            }),
            Some(ExplainUnavailable::NeedsValuesAnalyze)
        );
    }

    #[test]
    fn any_other_failure_of_a_parameterized_statement_needs_values() {
        assert_eq!(
            unavailable_reason(UnavailableInput {
                code: Some("42P18"),
                ..base()
            }),
            Some(ExplainUnavailable::NeedsValues)
        );
        assert_eq!(
            unavailable_reason(UnavailableInput {
                analyze: true,
                code: Some("42P18"),
                ..base()
            }),
            Some(ExplainUnavailable::NeedsValues)
        );
    }

    #[test]
    fn cancels_locks_and_statements_without_parameters_stay_errors() {
        assert_eq!(
            unavailable_reason(UnavailableInput {
                cancelled: true,
                code: Some("57014"),
                ..base()
            }),
            None
        );
        assert_eq!(
            unavailable_reason(UnavailableInput {
                code: Some(LOCK_NOT_AVAILABLE),
                ..base()
            }),
            None
        );
        assert_eq!(
            unavailable_reason(UnavailableInput {
                has_params: false,
                missing_values: true,
                code: Some("42P02"),
                ..base()
            }),
            None
        );
    }

    #[test]
    fn lock_messages_are_exact() {
        assert_eq!(
            lock_wait_message(Some(LOCK_NOT_AVAILABLE)),
            Some(LOCK_WAIT_MESSAGE)
        );
        assert_eq!(lock_wait_message(Some("42601")), None);
        assert_eq!(lock_wait_message(None), None);
    }

    #[test]
    fn missing_parameter_errors_are_recognized() {
        assert!(is_missing_parameters(
            Some("42P02"),
            "there is no parameter $1"
        ));
        assert!(is_missing_parameters(
            Some("08P01"),
            "bind message supplies 0 parameters, but prepared statement \"\" requires 10"
        ));
        assert!(!is_missing_parameters(
            Some("08P01"),
            "some other protocol error"
        ));
        assert!(is_missing_parameters(
            Some("08P01"),
            "prefix: bind message supplies 2 parameters, suffix"
        ));
        assert!(!is_missing_parameters(
            Some("42601"),
            "syntax error at or near \"selec\""
        ));
        assert!(!is_missing_parameters(
            None,
            "bind message supplies 0 parameters"
        ));
    }

    #[test]
    fn finds_parameters_outside_quotes() {
        assert!(has_parameters("select * from t where id = $1"));
        assert!(has_parameters("select generate_series($3, $4)"));
        assert!(!has_parameters("select '$1' as price"));
        assert!(!has_parameters("select 1 as \"$2\""));
        assert!(!has_parameters("select $$costs $5$$"));
        assert!(!has_parameters("select $tag$ $1 $tag$"));
        assert!(!has_parameters("select * from orders where id = 1"));
        assert!(has_parameters("select $1, '$2'"));
    }
}
