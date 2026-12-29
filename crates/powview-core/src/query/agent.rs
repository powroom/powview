//! Queries run for AI agents (MCP, REST tokens) and for REST users.
//!
//! The SQL is checked first, then run in a transaction that the database itself enforces: `READ
//! ONLY` for reads, one normal transaction for writes. The keyword check is a fast, friendly first
//! line; the transaction mode is the real enforcement.
//!
//! The statements run one at a time on a connection of the pool, with the rules of
//! [`crate::query::execute`]. The catalog reads (schemas, relations and their description) take the
//! [`Connection`] of the request, through [`crate::admin::introspect`]. Resolving a connection id
//! and database to a pool stays with the caller.

use std::collections::HashSet;
use std::io;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::admin::error::AdminError;
use crate::admin::introspect::{
    ForeignKey, RelationKind, list_relations, list_schemas, relation_details,
};
use crate::postgres::{Answer, Cell, Connection, PgError, Pool};
use crate::query::execute::{elapsed_milliseconds, row_count};
use crate::query::pg_types::{ResultField, result_fields};
use crate::query::sql::{Statement, split_statements};
use crate::query::statement::StatementWords;

/// Default row cap when the caller does not ask for one.
pub const DEFAULT_ROWS: usize = 200;
/// Hard row cap. A larger request is clamped to this, not refused: the REST API of `/api/v1`
/// relies on the clamp, so the server must not turn it into an error.
pub const MAX_ROWS: usize = 1000;

/// Why a read was refused.
pub(crate) const READ_ONLY_REASON: &str = "Only one read-only statement (SELECT, WITH, EXPLAIN, SHOW, VALUES, TABLE) is allowed with read access.";
/// Why a write that touches the transaction was refused.
pub(crate) const TRANSACTION_STATEMENTS_MESSAGE: &str = "Transaction statements (BEGIN, COMMIT, ROLLBACK, SAVEPOINT, ...) are not allowed. pow/view wraps the request in one transaction.";
/// Why a `COPY` to or from stdio was refused.
pub(crate) const COPY_STDIO_MESSAGE: &str =
    "COPY ... FROM STDIN / TO STDOUT is not supported here.";
/// Why an empty write was refused.
pub(crate) const NO_STATEMENT_MESSAGE: &str = "No statement to run.";

/// The start of the read-only transaction of an agent read. It is sent with the statement, so the
/// statement runs in it in the same round trip. A statement may run for 15 seconds.
const READ_BEGIN: &[&str] = &["BEGIN READ ONLY", "SET LOCAL statement_timeout = '15s'"];
/// The same start in one message, for a tool that sends its own statements after it.
const READ_BEGIN_ALONE: &str = "BEGIN READ ONLY; SET LOCAL statement_timeout = '15s'";
/// The start of the transaction of an agent write. A statement may run for 15 seconds.
const WRITE_BEGIN: &str = "BEGIN; SET LOCAL statement_timeout = '15s'";

const READ_KEYWORDS: [&str; 6] = ["select", "with", "explain", "show", "values", "table"];

/// Whether to run with read or write access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentAccess {
    /// One read-only statement in a `READ ONLY` transaction.
    Read,
    /// Any statements except transaction control, in one normal transaction.
    Write,
}

/// The `EXPLAIN` form that an agent query runs in place of its statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExplainMode {
    /// `EXPLAIN`: the plan only, the statement does not run.
    Plan,
    /// `EXPLAIN (ANALYZE, BUFFERS)`: the statement runs and the plan reports what it did.
    Analyze,
}

/// The SQL that runs for an explain of `sql`: `EXPLAIN` with the options of `mode`, then the
/// statement as it was written.
pub fn explained_sql(sql: &str, mode: ExplainMode) -> String {
    match mode {
        ExplainMode::Plan => format!("EXPLAIN {sql}"),
        ExplainMode::Analyze => format!("EXPLAIN (ANALYZE, BUFFERS) {sql}"),
    }
}

/// The input of [`run_agent_query`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentQueryInput {
    /// The SQL to run.
    pub sql: String,
    /// Read or write access. An explain always runs read-only.
    pub access: AgentAccess,
    /// Row cap; default 200, clamped to 1–1000.
    pub max_rows: Option<usize>,
    /// Run an `EXPLAIN` of the statement instead of the statement itself. Only one read-only
    /// statement can be explained.
    pub explain: Option<ExplainMode>,
}

/// One result column of an agent query: name and type name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentColumn {
    /// Column name.
    pub name: String,
    /// PostgreSQL type name (`typeName` on the wire as `type`).
    #[serde(rename = "type")]
    pub type_name: String,
}

/// The rows of an agent query. Each row is written as an object when the result is serialized. The
/// keys of the objects are the column names, kept once, not once per row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRows {
    /// The key of each column, in column order. The keys are unique: see [`column_keys`].
    keys: Vec<String>,
    /// The cells of every row, in column order.
    cells: Vec<Vec<Cell>>,
}

impl AgentRows {
    /// The rows of a result with these columns. Each row must have one cell for each column.
    ///
    /// # Errors
    /// [`PgError::Io`] when a row does not have one cell for each column.
    fn new(fields: &[ResultField], cells: Vec<Vec<Cell>>) -> Result<Self, PgError> {
        if cells.iter().any(|row| row.len() != fields.len()) {
            return Err(PgError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "the server sent a row that does not match the {} columns of the result",
                    fields.len()
                ),
            )));
        }
        let names: Vec<&str> = fields.iter().map(|field| field.name.as_str()).collect();
        Ok(Self {
            keys: column_keys(&names),
            cells,
        })
    }

    /// The key of each column, in column order. These are the names in `columns`.
    pub fn keys(&self) -> &[String] {
        &self.keys
    }

    /// The cells of every row, in column order.
    pub fn cells(&self) -> &[Vec<Cell>] {
        &self.cells
    }

    /// The number of rows.
    pub fn len(&self) -> usize {
        self.cells.len()
    }

    /// Whether there are no rows.
    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }
}

/// The key of each column of an agent row, in column order. A name that the result has once keeps
/// its name. The next column with the same name gets `name_2`, then `name_3`, and so on. A number
/// that another column of the result already has as its name is skipped, so the keys never repeat.
pub(crate) fn column_keys(names: &[&str]) -> Vec<String> {
    let taken: HashSet<&str> = names.iter().copied().collect();
    let mut used: HashSet<String> = HashSet::with_capacity(names.len());
    let mut keys = Vec::with_capacity(names.len());
    for name in names {
        let mut key = (*name).to_owned();
        let mut number = 2_usize;
        while used.contains(&key) {
            let candidate = format!("{name}_{number}");
            if !taken.contains(candidate.as_str()) {
                key = candidate;
            }
            number += 1;
        }
        used.insert(key.clone());
        keys.push(key);
    }
    keys
}

impl Serialize for AgentRows {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.cells.iter().map(|row| AgentRecord {
            keys: &self.keys,
            row,
        }))
    }
}

/// One row of an agent query, written as an object. Only for serialization.
struct AgentRecord<'a> {
    keys: &'a [String],
    row: &'a [Cell],
}

impl Serialize for AgentRecord<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Every row has one cell for each key: `AgentRows::new` checked the lengths.
        serializer.collect_map(
            self.keys
                .iter()
                .zip(self.row)
                .map(|(name, cell)| (name.as_str(), AgentValue(cell))),
        )
    }
}

/// A value of an agent query: `NULL` as `null`, a boolean as the text `"true"` or `"false"`, and
/// any other value as its text.
struct AgentValue<'a>(&'a Cell);

impl Serialize for AgentValue<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Cell::Null => serializer.serialize_none(),
            Cell::Bool(true) => serializer.serialize_str("true"),
            Cell::Bool(false) => serializer.serialize_str("false"),
            Cell::Text(text) => serializer.serialize_str(text),
        }
    }
}

/// The result of an agent query, shaped like `AgentQueryResult`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentQueryResult {
    /// Columns of the last statement. Each name is the key of that column in `rows`.
    pub columns: Vec<AgentColumn>,
    /// Rows of the last statement, values as text (`bool` becomes
    /// `"true"`/`"false"`, `NULL` stays `null`). A repeated column name gets a
    /// number, as `id`, `id_2`, so every value is kept.
    pub rows: AgentRows,
    /// Total affected or returned rows, or `null` when any statement was
    /// truncated or no statement reported a count.
    pub row_count: Option<u64>,
    /// Whether the last statement's output was cut short.
    pub truncated: bool,
    /// The time of the statements in whole milliseconds.
    pub duration_ms: u64,
    /// The command of the last statement: PostgreSQL's command tag without its numbers. `null` when
    /// the output was cut short, because PostgreSQL names a command when it ends.
    pub command: Option<String>,
}

/// An agent query failed.
#[derive(Debug)]
pub enum AgentError {
    /// A read that is not exactly one read-only statement.
    ReadOnlySql,
    /// A write refused before connecting, with the refusal message.
    Rejected(&'static str),
    /// PostgreSQL refused a statement, or the connection failed.
    Postgres(PgError),
}

impl std::fmt::Display for AgentError {
    /// The message for the caller: the refusal reason, or the PostgreSQL message.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ReadOnlySql => formatter.write_str(READ_ONLY_REASON),
            Self::Rejected(message) => formatter.write_str(message),
            Self::Postgres(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for AgentError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Postgres(error) => Some(error),
            Self::ReadOnlySql | Self::Rejected(_) => None,
        }
    }
}

impl From<PgError> for AgentError {
    fn from(error: PgError) -> Self {
        Self::Postgres(error)
    }
}

/// Checks that the SQL is exactly one statement whose command reads.
///
/// `WITH` passes even when it wraps a write. This check is the friendly first line; the
/// `READ ONLY` transaction is the enforcement.
///
/// # Errors
/// [`AgentError::ReadOnlySql`] for anything else.
pub fn check_read_only_sql(sql: &str) -> Result<(), AgentError> {
    read_statement(&split_statements(sql)).map(|_| ())
}

/// The one statement of a read, when its command reads.
fn read_statement<'s, 'a>(
    statements: &'s [Statement<'a>],
) -> Result<&'s Statement<'a>, AgentError> {
    match statements {
        [statement] if StatementWords::of(statement.text).command_is(&READ_KEYWORDS) => {
            Ok(statement)
        }
        _ => Err(AgentError::ReadOnlySql),
    }
}

pub(crate) fn check_write_statements(statements: &[Statement<'_>]) -> Result<(), AgentError> {
    if statements.is_empty() {
        return Err(AgentError::Rejected(NO_STATEMENT_MESSAGE));
    }
    for statement in statements {
        let words = StatementWords::of(statement.text);
        // pow/view owns the transaction, so statements that would end or nest it are refused.
        if words.controls_transaction() {
            return Err(AgentError::Rejected(TRANSACTION_STATEMENTS_MESSAGE));
        }
        // COPY needs the copy sub-protocol, which this query path does not speak.
        if words.uses_copy_protocol() {
            return Err(AgentError::Rejected(COPY_STDIO_MESSAGE));
        }
    }
    Ok(())
}

/// Starts the read-only transaction of an agent on a connection, for a tool that reads with several
/// statements of its own. Each of them may run for 15 seconds. Giving the connection back rolls the
/// transaction back.
///
/// # Errors
/// [`PgError`] when PostgreSQL refuses it or the connection breaks.
pub async fn begin_read(connection: &mut Connection) -> Result<(), PgError> {
    connection.batch(READ_BEGIN_ALONE).await
}

fn resolve_max_rows(max_rows: Option<usize>) -> usize {
    max_rows.unwrap_or(DEFAULT_ROWS).clamp(1, MAX_ROWS)
}

/// What an agent query runs, after its checks.
enum Plan<'s, 'a> {
    /// The one read-only statement. It runs in a read-only transaction together with the start of
    /// that transaction.
    Read(&'s Statement<'a>),
    /// The statements of a write. They run in one transaction, which is committed at the end.
    Write(&'s [Statement<'a>]),
}

/// Runs one agent query: the checks, then the statements in one transaction.
///
/// Reads run in `BEGIN READ ONLY` and are rolled back; writes run in one normal transaction and are
/// committed.
///
/// # Errors
/// [`AgentError`] when the SQL is refused, PostgreSQL refuses a statement, or no connection could be
/// opened.
pub async fn run_agent_query(
    pool: &Pool,
    input: &AgentQueryInput,
) -> Result<AgentQueryResult, AgentError> {
    let explained;
    let (sql, access) = match input.explain {
        None => (input.sql.as_str(), input.access),
        Some(mode) => {
            read_statement(&split_statements(&input.sql))?;
            explained = explained_sql(&input.sql, mode);
            (explained.as_str(), AgentAccess::Read)
        }
    };
    let statements = split_statements(sql);
    let plan = match access {
        AgentAccess::Read => Plan::Read(read_statement(&statements)?),
        AgentAccess::Write => {
            check_write_statements(&statements)?;
            Plan::Write(&statements)
        }
    };
    let max_rows = resolve_max_rows(input.max_rows);
    let mut connection = pool.get().await?;
    let result = run_transaction(&mut connection, plan, max_rows).await;
    connection.release();
    Ok(result?)
}

/// Runs the statements of a plan in their transaction. After a read or an error the transaction is
/// still open: the caller rolls it back when it releases the connection.
async fn run_transaction(
    connection: &mut Connection,
    plan: Plan<'_, '_>,
    max_rows: usize,
) -> Result<AgentQueryResult, PgError> {
    let started = Instant::now();
    let commits = matches!(plan, Plan::Write(_));
    let (last, total, any_truncated) = match plan {
        Plan::Read(statement) => {
            let answer = connection
                .run_after(READ_BEGIN, statement.text, max_rows)
                .await?;
            let total = row_count(&answer);
            let truncated = answer.truncated;
            (answer, total, truncated)
        }
        Plan::Write(statements) => {
            connection.batch(WRITE_BEGIN).await?;
            let mut last = Answer::default();
            let mut rows_of_all = None;
            let mut any_truncated = false;
            for statement in statements {
                last = connection.run(statement.text, max_rows).await?;
                any_truncated |= last.truncated;
                if let Some(rows) = row_count(&last) {
                    *rows_of_all.get_or_insert(0) += rows;
                }
            }
            (last, rows_of_all, any_truncated)
        }
    };
    let columns = last.columns.as_deref().unwrap_or_default();
    let fields = result_fields(connection, columns).await?;
    let command = last.command().map(str::to_owned);
    let truncated = last.truncated;
    let rows = AgentRows::new(&fields, last.rows)?;
    let columns: Vec<AgentColumn> = fields
        .into_iter()
        .zip(rows.keys())
        .map(|(field, key)| AgentColumn {
            name: key.clone(),
            type_name: field.type_name,
        })
        .collect();
    if commits {
        connection.batch("COMMIT").await?;
    }
    let duration_ms = elapsed_milliseconds(started);
    Ok(AgentQueryResult {
        command,
        truncated,
        rows,
        columns,
        row_count: total.filter(|_| !any_truncated),
        duration_ms,
    })
}

/// One schema for agents: name and whether it is a system schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSchema {
    /// Schema name.
    pub name: String,
    /// Whether this is `pg_catalog` or `information_schema`.
    pub is_system: bool,
}

/// Lists the schemas for agents.
///
/// # Errors
/// [`AdminError`] when PostgreSQL refuses the catalog query.
pub async fn agent_schemas(connection: &mut Connection) -> Result<Vec<AgentSchema>, AdminError> {
    Ok(list_schemas(connection)
        .await?
        .into_iter()
        .map(|schema| AgentSchema {
            name: schema.name,
            is_system: schema.is_system,
        })
        .collect())
}

/// One relation for agents.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentTable {
    /// Schema name.
    pub schema: String,
    /// Relation name.
    pub name: String,
    /// Relation kind: `r`, `p`, `v`, `m` or `f`.
    pub kind: RelationKind,
    /// Estimated row count, or `null` when unknown.
    pub estimated_rows: Option<i64>,
    /// The relation comment.
    pub comment: Option<String>,
}

/// Lists the relations for agents: all user schemas when `schema` is omitted, otherwise only that
/// schema.
///
/// # Errors
/// [`AdminError`] when PostgreSQL refuses the catalog query.
pub async fn agent_tables(
    connection: &mut Connection,
    schema: Option<&str>,
) -> Result<Vec<AgentTable>, AdminError> {
    Ok(list_relations(connection, schema)
        .await?
        .into_iter()
        .map(|relation| AgentTable {
            schema: relation.schema,
            name: relation.name,
            kind: relation.kind,
            estimated_rows: relation.estimated_rows,
            comment: relation.comment,
        })
        .collect())
}

/// One column for agents.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentColumnDescription {
    /// Column name.
    pub name: String,
    /// Formatted type, such as `character varying(255)`.
    #[serde(rename = "type")]
    pub type_name: String,
    /// Whether the column accepts NULL.
    pub nullable: bool,
    /// Default expression.
    #[serde(rename = "default")]
    pub default_value: Option<String>,
    /// Whether the column is part of the primary key.
    pub primary_key: bool,
    /// The single-column foreign key from this column, when there is one.
    pub references: Option<ForeignKey>,
}

/// One index for agents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentIndexDescription {
    /// Index name.
    pub name: String,
    /// Definition from `pg_get_indexdef`.
    pub definition: String,
}

/// One relation described for agents.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentTableDescription {
    /// Schema name.
    pub schema: String,
    /// Relation name.
    pub name: String,
    /// Relation kind: `r`, `p`, `v`, `m` or `f`.
    pub kind: RelationKind,
    /// The relation comment.
    pub comment: Option<String>,
    /// Columns in `attnum` order.
    pub columns: Vec<AgentColumnDescription>,
    /// Indexes.
    pub indexes: Vec<AgentIndexDescription>,
}

/// Describes one relation for agents.
///
/// # Errors
/// [`AdminError::NotFound`] when the relation does not exist, and [`AdminError::Postgres`] when PostgreSQL
/// refuses a catalog query.
pub async fn agent_describe(
    connection: &mut Connection,
    schema: &str,
    table: &str,
) -> Result<AgentTableDescription, AdminError> {
    let details = relation_details(connection, schema, table).await?;
    Ok(AgentTableDescription {
        schema: details.schema,
        name: details.name,
        kind: details.kind,
        comment: details.comment,
        columns: details
            .columns
            .into_iter()
            .map(|column| AgentColumnDescription {
                name: column.name,
                type_name: column.type_name,
                nullable: column.nullable,
                default_value: column.default_value,
                primary_key: column.is_primary_key,
                references: column.foreign_key,
            })
            .collect(),
        indexes: details
            .indexes
            .into_iter()
            .map(|index| AgentIndexDescription {
                name: index.name,
                definition: index.definition,
            })
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::pg_types::ValueKind;

    #[test]
    fn explain_puts_its_options_before_the_statement() {
        assert_eq!(
            explained_sql("SELECT 1", ExplainMode::Plan),
            "EXPLAIN SELECT 1"
        );
        assert_eq!(
            explained_sql("SELECT 1", ExplainMode::Analyze),
            "EXPLAIN (ANALYZE, BUFFERS) SELECT 1"
        );
    }

    fn refused(sql: &str) {
        let error = check_read_only_sql(sql).expect_err("read gate rejects");
        assert_eq!(error.to_string(), READ_ONLY_REASON);
    }

    #[test]
    fn read_gate_accepts_read_statements() {
        for sql in [
            "select 1",
            "  -- c\n WITH x AS (select 1) select * from x",
            "(select 1)",
            "((select 1))",
            "/* note */ select 1",
            "explain select 1",
            "show search_path",
            "values (1)",
            "table t",
            "select 1;",
            "SeLeCt 1",
            "WITH x AS (SELECT 1) SELECT * FROM x",
            "EXPLAIN (ANALYZE, BUFFERS) SELECT 1",
            "SHOW ALL",
            "VALUES (1), (2)",
            "TABLE ONLY t",
            "select 1; -- a trailing comment is not a statement",
            "select 1;;",
            // WITH passes the keyword gate even when it wraps a write; the
            // READ ONLY transaction is what refuses it. The gate only looks at
            // the first keyword.
            "with d as (delete from t returning *) select * from d",
        ] {
            assert!(check_read_only_sql(sql).is_ok(), "{sql}");
        }
    }

    #[test]
    fn read_gate_rejects_everything_else() {
        for sql in [
            "delete from t",
            "select 1; select 2",
            "(select 1); (select 2)",
            "select 1; -- comment\nselect 2",
            // PostgreSQL reads this as three statements: a SELECT, a COMMIT and a DROP.
            "SELECT E'a'\n'\\' , '; COMMIT; DROP TABLE t; --'",
            // PostgreSQL reads a no-break space before $$ as part of a name, so
            // these are four statements, not one SELECT.
            "SELECT 1 \u{a0}$$;COMMIT;DROP TABLE t;SELECT 2 \u{a0}$$",
            "set transaction_read_only = off",
            "commit",
            "begin",
            "do $$ begin end $$",
            "copy t to stdout",
            "insert into t values (1)",
            "update t set a = 1",
            "create table t (a int)",
            "call p()",
            "",
            "   -- only a comment",
            "/* only a block comment */",
            ";;;",
        ] {
            refused(sql);
        }
    }

    #[test]
    fn write_gate_refuses_transaction_statements() {
        for sql in [
            "commit",
            "BEGIN",
            "rollback",
            "abort",
            "start transaction",
            "END",
            "savepoint x",
            "RELEASE x",
            "/* leading comment */ commit",
            "-- leading comment\nbegin",
            "(commit)",
            "select 1; commit",
        ] {
            let statements = split_statements(sql);
            let error = check_write_statements(&statements).expect_err("write gate rejects");
            assert_eq!(error.to_string(), TRANSACTION_STATEMENTS_MESSAGE, "{sql}");
        }
    }

    #[test]
    fn write_gate_refuses_copy_stdio() {
        for sql in [
            "copy t to stdout",
            "COPY t FROM STDIN",
            "copy (select 1) to stdout",
            "/* c */ copy t from stdin",
            "COPY t TO STDOUT WITH (FORMAT csv)",
        ] {
            let statements = split_statements(sql);
            let error = check_write_statements(&statements).expect_err("write gate rejects");
            assert_eq!(error.to_string(), COPY_STDIO_MESSAGE, "{sql}");
        }
    }

    #[test]
    fn write_gate_accepts_plain_writes_and_server_side_copy() {
        for sql in [
            "insert into t values (1)",
            "update t set a = 1; delete from t",
            "create table t (a int)",
            "select 1",
            "copy t to '/tmp/out.csv'",
            "copy t from program 'echo hi'",
            // A longer word that merely contains it is not stdio.
            "copy t to '/tmp/stdout2.csv'",
            "copy t to '/tmp/mystdout.csv'",
            // A file path that mentions stdout is an ordinary server-side copy.
            "copy t to '/tmp/stdout.csv'",
            "COPY t FROM '/tmp/stdin'",
        ] {
            let statements = split_statements(sql);
            assert!(check_write_statements(&statements).is_ok(), "{sql}");
        }
    }

    #[test]
    fn write_gate_refuses_empty_input() {
        for sql in ["", "   ", "-- nothing", "/* nothing */", ";;;"] {
            let statements = split_statements(sql);
            let error = check_write_statements(&statements).expect_err("write gate rejects");
            assert_eq!(error.to_string(), NO_STATEMENT_MESSAGE, "{sql:?}");
        }
    }

    #[test]
    fn limits_default_and_clamp() {
        assert_eq!(resolve_max_rows(None), 200);
        assert_eq!(resolve_max_rows(Some(1)), 1);
        assert_eq!(resolve_max_rows(Some(0)), 1);
        assert_eq!(resolve_max_rows(Some(1000)), 1000);
        assert_eq!(resolve_max_rows(Some(5000)), 1000);
    }

    #[test]
    fn values_become_text_for_agents() {
        let rows = AgentRows::new(
            &[field("a"), field("b"), field("c"), field("d")],
            vec![vec![
                Cell::Null,
                Cell::Bool(true),
                Cell::Bool(false),
                Cell::Text("42".to_owned()),
            ]],
        )
        .expect("one row for four columns");
        assert_eq!(
            serde_json::to_string(&rows).expect("serializes"),
            r#"[{"a":null,"b":"true","c":"false","d":"42"}]"#
        );
    }

    fn field(name: &str) -> ResultField {
        ResultField {
            name: name.to_owned(),
            type_oid: 25,
            type_name: "text".to_owned(),
            kind: ValueKind::Text,
        }
    }

    fn text_rows(names: &[&str], rows: Vec<Vec<Cell>>) -> AgentRows {
        let fields: Vec<ResultField> = names.iter().map(|name| field(name)).collect();
        AgentRows::new(&fields, rows).expect("every row has one cell for each column")
    }

    #[test]
    fn repeated_names_get_numbers_and_keep_column_order() {
        let rows = text_rows(
            &["b", "a", "b"],
            vec![vec![
                Cell::Text("1".to_owned()),
                Cell::Null,
                Cell::Text("2".to_owned()),
            ]],
        );
        let text = serde_json::to_string(&rows).expect("serializes");
        assert_eq!(text, r#"[{"b":"1","a":null,"b_2":"2"}]"#);
        assert_eq!(rows.keys(), ["b", "a", "b_2"]);
    }

    #[test]
    fn column_keys_number_repeats_and_skip_names_that_are_taken() {
        assert_eq!(
            column_keys(&["id", "id", "id_2", "id"]),
            ["id", "id_3", "id_2", "id_4"]
        );
        assert_eq!(column_keys(&["a", "a", "a_2"]), ["a", "a_3", "a_2"]);
        assert_eq!(column_keys(&["x_2", "x_2"]), ["x_2", "x_2_2"]);
        assert_eq!(
            column_keys(&["a", "a", "a", "a"]),
            ["a", "a_2", "a_3", "a_4"]
        );
        assert_eq!(column_keys(&["a", "b", ""]), ["a", "b", ""]);
        assert!(column_keys(&[]).is_empty());
    }

    #[test]
    fn the_names_of_all_rows_are_written_from_one_list() {
        let rows = text_rows(
            &["id", "name"],
            vec![
                vec![Cell::Text("1".to_owned()), Cell::Null],
                vec![Cell::Text("2".to_owned()), Cell::Text("x".to_owned())],
            ],
        );
        assert_eq!(rows.len(), 2);
        assert!(!rows.is_empty());
        assert_eq!(
            serde_json::to_string(&rows).expect("serializes"),
            r#"[{"id":"1","name":null},{"id":"2","name":"x"}]"#
        );
    }

    #[test]
    fn a_result_without_rows_or_columns_serializes_as_it_is() {
        let no_rows = text_rows(&["a"], Vec::new());
        assert!(no_rows.is_empty());
        assert_eq!(serde_json::to_string(&no_rows).expect("serializes"), "[]");
        // A statement such as `SELECT FROM t` has rows without any column.
        let no_columns = text_rows(&[], vec![Vec::new(), Vec::new()]);
        assert_eq!(
            serde_json::to_string(&no_columns).expect("serializes"),
            "[{},{}]"
        );
        let none = text_rows(&[], Vec::new());
        assert_eq!(serde_json::to_string(&none).expect("serializes"), "[]");
    }

    #[test]
    fn names_are_written_as_json_strings() {
        let rows = text_rows(
            &["a\"b", "x\\y", "tab\tnew\nline", "é ü"],
            vec![vec![
                Cell::Text("1".to_owned()),
                Cell::Text("2".to_owned()),
                Cell::Text("3".to_owned()),
                Cell::Text("4".to_owned()),
            ]],
        );
        assert_eq!(
            serde_json::to_string(&rows).expect("serializes"),
            r#"[{"a\"b":"1","x\\y":"2","tab\tnew\nline":"3","é ü":"4"}]"#
        );
    }

    #[test]
    fn a_row_with_the_wrong_number_of_cells_is_refused() {
        let fields = [field("a"), field("b")];
        let error = AgentRows::new(&fields, vec![vec![Cell::Null]])
            .expect_err("one cell for two columns is refused");
        assert_eq!(
            error.to_string(),
            "The connection to PostgreSQL broke: the server sent a row that does not match the 2 columns of the result"
        );
    }

    #[test]
    fn estimated_rows_serialize_as_whole_numbers() {
        let table = AgentTable {
            schema: "public".to_owned(),
            name: "orders".to_owned(),
            kind: RelationKind::Table,
            estimated_rows: Some(1235),
            comment: None,
        };
        let value = serde_json::to_value(&table).expect("serializes");
        assert_eq!(value["estimatedRows"], serde_json::json!(1235));
        assert_eq!(value["estimatedRows"].to_string(), "1235");
    }
}
