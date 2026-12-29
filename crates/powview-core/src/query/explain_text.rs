//! Plans for `explain` with a `query_id` from `pg_stat_statements`, and with an index that does not
//! exist yet, which HypoPG tries out.
//!
//! Both run on one connection in a read-only transaction. The hypothetical index lives in that
//! session only, and giving the connection back clears it.

use std::io;

use postgres_types::{ToSql, Type};

use crate::admin::error::AdminError;
use crate::admin::introspect::extension_schema;
use crate::admin::query_stats::statement_text;
use crate::postgres::{Cell, Connection, PgError, Pool};
use crate::query::agent::{READ_ONLY_REASON, begin_read, check_read_only_sql};
use crate::query::explain::GENERIC_PLAN_SINCE;
use crate::query::literal::quote_ident;
use crate::query::sql::{has_parameters, split_statements};
use crate::query::statement::StatementWords;

/// The longest a plan waits for a lock. `query::explain` plans a statement with the same limit.
const LOCK_TIMEOUT: &str = "SET LOCAL lock_timeout = '3s'";
/// Why a statement with parameters has no plan before PostgreSQL 16.
const GENERIC_PLAN_MESSAGE: &str = "A statement with $1 parameters needs PostgreSQL 16 or newer to get a plan without their values.";
/// Why a `try_index` is refused without HypoPG.
const HYPOPG_MISSING_MESSAGE: &str = "try_index needs the HypoPG extension, which is not installed in this database. An admin can install it with CREATE EXTENSION hypopg.";
/// Why a `try_index` is refused when it is not one `CREATE INDEX` statement.
const INDEX_STATEMENT_MESSAGE: &str = "try_index takes one CREATE INDEX or CREATE UNIQUE INDEX statement, such as CREATE INDEX ON orders (customer_id).";
/// Why a `query_id` is refused when it is not a number.
const QUERY_ID_NUMBER_MESSAGE: &str =
    "query_id must be a number, such as 123. top_queries lists them.";

/// What `explain_text` explains.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExplainTarget {
    /// One read-only statement, as the agent wrote it.
    Sql(String),
    /// The query_id of a statement in `pg_stat_statements`, as the agent wrote it.
    QueryId(String),
}

/// A request to explain a statement with an index that is tried out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplainTextRequest {
    /// The statement to explain.
    pub target: ExplainTarget,
    /// One `CREATE INDEX` or `CREATE UNIQUE INDEX` statement. It is tried out with HypoPG and not
    /// created.
    pub try_index: Option<String>,
}

/// The plan of a statement, and of the same statement with an index that is tried out.
#[derive(Debug, Clone, PartialEq)]
pub struct ExplainText {
    /// The query_id of the statement, when it came from `pg_stat_statements`.
    pub query_id: Option<i64>,
    /// The full text of the statement of a query_id.
    pub statement: Option<String>,
    /// Whether the statement has parameters, so the plan is a generic plan: it holds for any
    /// values of the parameters.
    pub generic: bool,
    /// What PostgreSQL said about the statement.
    pub outcome: Outcome,
}

/// What PostgreSQL said about a statement.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// The plan, one string for each line of PostgreSQL's text plan.
    Plan(Vec<String>),
    /// PostgreSQL has no plan for the statement. The reason is its message, or the version that
    /// the statement needs.
    NoPlan(String),
    /// The plans without and with the index that was tried out.
    Index(IndexTrial),
}

/// The effect of an index that was tried out. It is an estimate: nothing was created.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexTrial {
    /// Whether the plan with the index uses it.
    pub used: bool,
    /// The total cost of the plan without the index.
    pub cost_without: f64,
    /// The total cost of the plan with the index.
    pub cost_with: f64,
    /// The plan without the index, one string for each line.
    pub without: Vec<String>,
    /// The plan with the index, one string for each line.
    pub with: Vec<String>,
}

/// A target after its checks.
enum Target {
    /// The text of the one statement.
    Sql(String),
    /// The query_id as a number.
    QueryId(i64),
}

/// The result of one plan: the lines, or why there are none.
enum Planned {
    /// The lines of the text plan.
    Lines(Vec<String>),
    /// No plan, with the reason.
    Unplannable(String),
}

/// Explains a statement, and with `try_index` also the same statement with that index.
///
/// The checks of the request run first, so a refused request does not connect. The statements run
/// in one read-only transaction on one connection, which is given back at the end, also after an
/// error.
///
/// # Errors
/// [`AdminError::Refused`] when the request is not allowed or the extension it needs is not
/// installed, and [`AdminError::Postgres`] when PostgreSQL refuses a statement, or the connection
/// breaks.
pub async fn explain_text(
    pool: &Pool,
    request: &ExplainTextRequest,
) -> Result<ExplainText, AdminError> {
    let target = check_target(&request.target)?;
    let index = request
        .try_index
        .as_deref()
        .map(index_statement)
        .transpose()?;
    let mut connection = pool.get().await?;
    let result = match start(&mut connection).await {
        Ok(()) => explain_in(&mut connection, target, index).await,
        Err(error) => Err(error.into()),
    };
    connection.release();
    result
}

/// Starts the read-only transaction and sets the lock limit of a plan.
async fn start(connection: &mut Connection) -> Result<(), PgError> {
    begin_read(connection).await?;
    connection.batch(LOCK_TIMEOUT).await
}

/// Checks the target: one read-only statement, or a number.
fn check_target(target: &ExplainTarget) -> Result<Target, AdminError> {
    match target {
        ExplainTarget::Sql(sql) => {
            check_read_only_sql(sql).map_err(|error| AdminError::Refused(error.to_string()))?;
            match split_statements(sql).as_slice() {
                [statement] => Ok(Target::Sql(statement.text.to_owned())),
                _ => Err(AdminError::Refused(READ_ONLY_REASON.to_owned())),
            }
        }
        ExplainTarget::QueryId(id) => id
            .parse()
            .map(Target::QueryId)
            .map_err(|_| AdminError::Refused(QUERY_ID_NUMBER_MESSAGE.to_owned())),
    }
}

/// The one statement of a `try_index`, when it is a `CREATE INDEX` or `CREATE UNIQUE INDEX`.
fn index_statement(text: &str) -> Result<&str, AdminError> {
    match split_statements(text).as_slice() {
        [statement] if StatementWords::of(statement.text).creates_index() => Ok(statement.text),
        _ => Err(AdminError::Refused(INDEX_STATEMENT_MESSAGE.to_owned())),
    }
}

/// Does the work on the connection of the read-only transaction.
async fn explain_in(
    connection: &mut Connection,
    target: Target,
    index: Option<&str>,
) -> Result<ExplainText, AdminError> {
    let (query_id, text) = match target {
        Target::Sql(text) => (None, text),
        Target::QueryId(id) => (Some(id), statement_text(connection, id).await?),
    };
    let generic = has_parameters(&text);
    let outcome = match index {
        None => match planned(connection, &text, generic, query_id.is_some()).await? {
            Planned::Lines(lines) => Outcome::Plan(lines),
            Planned::Unplannable(reason) => Outcome::NoPlan(reason),
        },
        Some(index) => {
            // The extension is checked before anything else, so a missing one is named first.
            let schema = extension_schema(connection, "hypopg")
                .await?
                .ok_or_else(|| AdminError::Refused(HYPOPG_MISSING_MESSAGE.to_owned()))?;
            match planned(connection, &text, generic, query_id.is_some()).await? {
                Planned::Lines(without) => Outcome::Index(
                    index_trial(connection, &text, generic, &schema, index, without).await?,
                ),
                Planned::Unplannable(reason) => Outcome::NoPlan(reason),
            }
        }
    };
    Ok(ExplainText {
        query_id,
        statement: query_id.map(|_| text),
        generic,
        outcome,
    })
}

/// The plan of a statement, or why there is none. A server that cannot plan the statement is not
/// an error for a `query_id`, which is a statement of the application that may not be plannable
/// (a command without a plan, or parameters without types). For plain SQL it is an error.
async fn planned(
    connection: &mut Connection,
    text: &str,
    generic: bool,
    from_query_id: bool,
) -> Result<Planned, AdminError> {
    if generic && connection.server_version() < GENERIC_PLAN_SINCE {
        return Ok(Planned::Unplannable(GENERIC_PLAN_MESSAGE.to_owned()));
    }
    match plan_lines(connection, text, generic).await {
        Ok(lines) => Ok(Planned::Lines(lines)),
        Err(error) => {
            let reason = error.server().map(|server| server.message.clone());
            match (from_query_id, reason) {
                (true, Some(reason)) => Ok(Planned::Unplannable(reason)),
                _ => Err(error.into()),
            }
        }
    }
}

/// The lines of the text plan of a statement. It runs nothing: `EXPLAIN` without `ANALYZE` only
/// plans. A statement with parameters gets `EXPLAIN (GENERIC_PLAN)`, sent as a simple query, which
/// has no values for the parameters.
async fn plan_lines(
    connection: &mut Connection,
    text: &str,
    generic: bool,
) -> Result<Vec<String>, PgError> {
    let answer = if generic {
        connection
            .run_unbound(&format!("EXPLAIN (GENERIC_PLAN) {text}"))
            .await?
    } else {
        let sql = format!("EXPLAIN {text}");
        connection.run(&sql, usize::MAX).await?
    };
    answer
        .rows
        .iter()
        .map(|row| match row.as_slice() {
            [Cell::Text(line)] => Ok(line.clone()),
            _ => Err(PgError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "the server sent a plan line that is not text",
            ))),
        })
        .collect()
}

/// Creates the hypothetical index, plans the statement again and compares the two plans.
async fn index_trial(
    connection: &mut Connection,
    text: &str,
    generic: bool,
    schema: &str,
    index: &str,
    without: Vec<String>,
) -> Result<IndexTrial, AdminError> {
    let name = hypothetical_index(connection, schema, index).await?;
    let with = plan_lines(connection, text, generic).await?;
    let cost_without = total_cost(&without)?;
    let cost_with = total_cost(&with)?;
    // The index name starts with the oid of the index, so it is unique in the plan.
    let used = with.iter().any(|line| line.contains(&name));
    Ok(IndexTrial {
        used,
        cost_without,
        cost_with,
        without,
        with,
    })
}

/// The name that HypoPG gives to a hypothetical index. The index lives in this session only.
async fn hypothetical_index(
    connection: &mut Connection,
    schema: &str,
    index: &str,
) -> Result<String, PgError> {
    let sql = format!(
        "SELECT indexname FROM {}.hypopg_create_index($1)",
        quote_ident(schema)
    );
    let row = connection
        .query_one(&sql, &[(&index as &(dyn ToSql + Sync), Type::TEXT)])
        .await?;
    row.get("indexname")
}

/// The total cost of a plan: the second number of `cost=0.00..433.00` in its first line.
fn total_cost(plan: &[String]) -> Result<f64, PgError> {
    let cost = plan.first().and_then(|line| {
        let (_, rest) = line.split_once("cost=")?;
        let (_, rest) = rest.split_once("..")?;
        let digits: String = rest
            .chars()
            .take_while(|character| character.is_ascii_digit() || *character == '.')
            .collect();
        digits.parse().ok()
    });
    cost.ok_or_else(|| {
        PgError::Io(io::Error::new(
            io::ErrorKind::InvalidData,
            "the plan has no total cost in its first line",
        ))
    })
}
