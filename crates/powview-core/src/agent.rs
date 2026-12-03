//! Queries run for AI agents (MCP, REST tokens) and for REST users.
//!
//! Port of `src/server/agent.server.ts`. The SQL is checked first, then run in
//! a transaction that the database itself enforces: `READ ONLY` for reads, one
//! normal transaction for writes. The keyword check is a fast, friendly first
//! line; the transaction mode is the real enforcement.
//!
//! Statement splitting and the first-keyword gate come from
//! [`crate::execute`], row reading from [`crate::execute::read_statement`]
//! (via `read_statement_rows`), and schema helpers from [`crate::introspect`].
//! Like [`crate::data`] and [`crate::introspect`], this module takes an
//! already-resolved [`sqlx::PgPool`]; resolving a connection id and database to
//! a pool stays with the caller (the HTTP layer uses [`crate::pool`]).

use std::time::Instant;

use serde::Serialize;
use sqlx::{AssertSqlSafe, PgPool, raw_sql};

use crate::execute::{
    QueryError, StatementRange, elapsed_milliseconds, first_keyword, read_statement,
    split_statements,
};
use crate::introspect::{
    DbError, ForeignKey, RelationKind, get_relation_details, list_all_relations, list_schemas,
};
use crate::pg_error::{is_pg_error, to_error_message};
use crate::rows::Cell;

/// Default row cap when the caller does not ask for one.
pub const DEFAULT_ROWS: i64 = 200;
/// Hard row cap; larger requests are clamped to this.
pub const MAX_ROWS: i64 = 1000;
/// Default statement timeout in milliseconds.
pub const DEFAULT_TIMEOUT_MS: i64 = 15_000;
/// Largest statement timeout in milliseconds (10 minutes).
pub const MAX_TIMEOUT_MS: i64 = 10 * 60_000;

/// Why a read was refused. The reference's `READ_ONLY_REASON`, byte for byte.
pub const READ_ONLY_REASON: &str = "Only one read-only statement (SELECT, WITH, EXPLAIN, SHOW, VALUES, TABLE) is allowed with read access.";
/// Why a write that touches the transaction was refused.
pub const TRANSACTION_STATEMENTS_MESSAGE: &str = "Transaction statements (BEGIN, COMMIT, ROLLBACK, SAVEPOINT, ...) are not allowed. pow/view wraps the request in one transaction.";
/// Why a `COPY` to or from stdio was refused.
pub const COPY_STDIO_MESSAGE: &str = "COPY ... FROM STDIN / TO STDOUT is not supported here.";
/// Why an empty write was refused.
pub const NO_STATEMENT_MESSAGE: &str = "No statement to run.";

const READ_KEYWORDS: [&str; 6] = ["select", "with", "explain", "show", "values", "table"];
const TRANSACTION_KEYWORDS: [&str; 8] = [
    "begin",
    "commit",
    "rollback",
    "abort",
    "start",
    "end",
    "savepoint",
    "release",
];

/// Whether to run with read or write access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentAccess {
    /// One read-only statement in a `READ ONLY` transaction.
    Read,
    /// Any statements except transaction control, in one normal transaction.
    Write,
}

/// The input of [`run_agent_query`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentQueryInput {
    /// The SQL to run.
    pub sql: String,
    /// Read or write access.
    pub access: AgentAccess,
    /// Row cap; default 200, clamped to 1–1000.
    pub max_rows: Option<i64>,
    /// Statement timeout; default 15000, clamped to 1–600000.
    pub timeout_ms: Option<i64>,
}

impl AgentQueryInput {
    /// A read with the reference defaults.
    pub fn read(sql: impl Into<String>) -> Self {
        Self {
            sql: sql.into(),
            access: AgentAccess::Read,
            max_rows: None,
            timeout_ms: None,
        }
    }

    /// A write with the reference defaults.
    pub fn write(sql: impl Into<String>) -> Self {
        Self {
            sql: sql.into(),
            access: AgentAccess::Write,
            max_rows: None,
            timeout_ms: None,
        }
    }
}

/// One result column of an agent query: name and type name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AgentColumn {
    /// Column name.
    pub name: String,
    /// PostgreSQL type name (`typeName` on the wire as `type`).
    #[serde(rename = "type")]
    pub type_name: String,
}

/// The result of an agent query, shaped like `AgentQueryResult`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentQueryResult {
    /// Columns of the last statement.
    pub columns: Vec<AgentColumn>,
    /// Rows of the last statement, values as text (`bool` becomes
    /// `"true"`/`"false"`, `NULL` stays `null`). Duplicate column names keep
    /// the last value, like the reference's object assignment.
    pub rows: Vec<serde_json::Map<String, serde_json::Value>>,
    /// Total affected or returned rows, or `null` when any statement was
    /// truncated or no statement reported a count.
    pub row_count: Option<i64>,
    /// Whether the last statement's output was cut short.
    pub truncated: bool,
    /// Time spent in the database, rounded to milliseconds.
    pub duration_ms: u64,
    /// Command tag of the last statement, when known.
    pub command: Option<String>,
}

/// An agent query failed.
#[derive(Debug)]
pub enum AgentError {
    /// A read that is not exactly one read-only statement.
    ReadOnlySql,
    /// A write refused before connecting, with the reference's message.
    Rejected(&'static str),
    /// A statement or connection failed.
    Query(QueryError),
}

impl AgentError {
    /// The message the reference throws (`toError` for database errors, the
    /// refusal reason for gate rejections).
    pub fn message(&self) -> String {
        match self {
            Self::ReadOnlySql => READ_ONLY_REASON.to_owned(),
            Self::Rejected(message) => (*message).to_owned(),
            Self::Query(QueryError::Sql(error)) => to_error_message(error),
            Self::Query(error) => error.to_string(),
        }
    }

    /// Whether PostgreSQL reported this error.
    pub fn is_pg_error(&self) -> bool {
        match self {
            Self::ReadOnlySql | Self::Rejected(_) => false,
            Self::Query(QueryError::Sql(error)) => is_pg_error(error),
            Self::Query(_) => false,
        }
    }
}

impl std::fmt::Display for AgentError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message())
    }
}

impl std::error::Error for AgentError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Query(error) => Some(error),
            Self::ReadOnlySql | Self::Rejected(_) => None,
        }
    }
}

impl From<QueryError> for AgentError {
    fn from(error: QueryError) -> Self {
        Self::Query(error)
    }
}

impl From<sqlx::Error> for AgentError {
    fn from(error: sqlx::Error) -> Self {
        Self::Query(QueryError::from(error))
    }
}

/// Whether the SQL is exactly one read-only statement.
///
/// Anything whose first word cannot be read is rejected (fails closed), like
/// the reference. Note that `WITH` passes even when it wraps a write: the
/// keyword check is the friendly first line, and the `READ ONLY` transaction
/// is the enforcement.
pub fn is_read_only_sql(sql: &str) -> Result<(), AgentError> {
    let statements = split_statements(sql);
    let keyword = if statements.len() == 1 {
        first_keyword(&statements[0].text)
    } else {
        None
    };
    if keyword
        .as_deref()
        .is_some_and(|word| READ_KEYWORDS.contains(&word))
    {
        Ok(())
    } else {
        Err(AgentError::ReadOnlySql)
    }
}

/// Whether `text` mentions `stdin` or `stdout` as whole words,
/// case-insensitively: the reference's `/\b(stdin|stdout)\b/i`.
///
/// Word characters are ASCII (`[A-Za-z0-9_]`), like JavaScript's `\b`.
fn mentions_stdio(text: &str) -> bool {
    fn is_word(byte: u8) -> bool {
        byte.is_ascii_alphanumeric() || byte == b'_'
    }
    let bytes = text.as_bytes();
    for word in [b"stdin".as_slice(), b"stdout".as_slice()] {
        if bytes.len() < word.len() {
            continue;
        }
        for start in 0..=bytes.len() - word.len() {
            if !bytes[start..start + word.len()].eq_ignore_ascii_case(word) {
                continue;
            }
            let before = start.checked_sub(1).map(|index| bytes[index]);
            let after = bytes.get(start + word.len()).copied();
            if !before.is_some_and(is_word) && !after.is_some_and(is_word) {
                return true;
            }
        }
    }
    false
}

fn check_write_statements(statements: &[StatementRange]) -> Result<(), AgentError> {
    if statements.is_empty() {
        return Err(AgentError::Rejected(NO_STATEMENT_MESSAGE));
    }
    for statement in statements {
        let keyword = first_keyword(&statement.text);
        // pow/view owns the transaction, so statements that would end or nest it are refused.
        if keyword
            .as_deref()
            .is_some_and(|word| TRANSACTION_KEYWORDS.contains(&word))
        {
            return Err(AgentError::Rejected(TRANSACTION_STATEMENTS_MESSAGE));
        }
        // COPY needs the copy sub-protocol, which this query path does not speak.
        if keyword.as_deref() == Some("copy") && mentions_stdio(&statement.text) {
            return Err(AgentError::Rejected(COPY_STDIO_MESSAGE));
        }
    }
    Ok(())
}

fn resolve_max_rows(max_rows: Option<i64>) -> i64 {
    max_rows.unwrap_or(DEFAULT_ROWS).clamp(1, MAX_ROWS)
}

fn resolve_timeout_ms(timeout_ms: Option<i64>) -> i64 {
    timeout_ms
        .unwrap_or(DEFAULT_TIMEOUT_MS)
        .clamp(1, MAX_TIMEOUT_MS)
}

/// Values as text for agents. Booleans become `"true"`/`"false"`; null stays null.
fn to_text(value: &Cell) -> serde_json::Value {
    match value {
        Cell::Null => serde_json::Value::Null,
        Cell::Bool(value) => serde_json::Value::String(if *value {
            "true".to_owned()
        } else {
            "false".to_owned()
        }),
        Cell::Text(value) => serde_json::Value::String(value.clone()),
    }
}

fn to_record(
    fields: &[crate::execute::ResultField],
    row: &[Cell],
) -> serde_json::Map<String, serde_json::Value> {
    // Inserted in JSON.stringify order (integer-like names first), so the
    // serialized bytes match the reference's null-prototype object.
    let names: Vec<String> = fields.iter().map(|field| field.name.clone()).collect();
    let mut out = serde_json::Map::with_capacity(fields.len());
    for index in crate::export::json_member_order(&names) {
        let value = row
            .get(index)
            .map(to_text)
            .unwrap_or(serde_json::Value::Null);
        out.insert(names[index].clone(), value);
    }
    out
}

/// Runs one agent query: the checks, then the statements in one transaction.
///
/// Reads run in `BEGIN READ ONLY` (always rolled back); writes run in one
/// normal transaction (committed). A network error discards the pooled
/// connection, and `DISCARD ALL` keeps session settings from leaking, exactly
/// like the reference.
pub async fn run_agent_query(
    pool: &PgPool,
    input: &AgentQueryInput,
) -> Result<AgentQueryResult, AgentError> {
    let read_only = input.access == AgentAccess::Read;
    let max_rows = resolve_max_rows(input.max_rows);
    let timeout_ms = resolve_timeout_ms(input.timeout_ms);
    let statements = split_statements(&input.sql);

    if read_only {
        is_read_only_sql(&input.sql)?;
    } else {
        check_write_statements(&statements)?;
    }

    let mut connection = pool.acquire().await?;
    let started = Instant::now();
    let mut broken = false;

    let outcome: Result<Vec<crate::execute::StatementOutput>, QueryError> = async {
        raw_sql(if read_only {
            "BEGIN READ ONLY"
        } else {
            "BEGIN"
        })
        .execute(&mut *connection)
        .await?;
        // `timeout_ms` is a clamped integer, so interpolation is exact (the
        // reference interpolates the same number into the same statement).
        raw_sql(AssertSqlSafe(format!(
            "SET LOCAL statement_timeout = {timeout_ms}"
        )))
        .execute(&mut *connection)
        .await?;
        let mut outcomes = Vec::with_capacity(statements.len());
        for statement in &statements {
            outcomes.push(read_statement(&mut connection, &statement.text, max_rows, true).await?);
        }
        if !read_only {
            raw_sql("COMMIT").execute(&mut *connection).await?;
        }
        Ok(outcomes)
    }
    .await;

    match outcome {
        Ok(outcomes) => {
            // Reads always end with ROLLBACK, even on success. A failed
            // ROLLBACK or DISCARD only marks the connection broken; the result
            // still comes back, like the reference.
            if read_only && raw_sql("ROLLBACK").execute(&mut *connection).await.is_err() {
                broken = true;
            }
            if !broken
                && raw_sql("DISCARD ALL")
                    .execute(&mut *connection)
                    .await
                    .is_err()
            {
                broken = true;
            }
            if broken {
                connection.close_on_drop();
            }
            // The gates above guarantee at least one statement: reads run
            // exactly one, writes run at least one.
            let Some(last) = outcomes.last() else {
                unreachable!("the read/write gates guarantee at least one statement");
            };
            // Statements without a count (DDL) do not add to the total.
            // Truncated output has no total.
            let any_truncated = outcomes.iter().any(|output| output.truncated);
            let counted: Vec<i64> = outcomes
                .iter()
                .filter_map(|output| output.row_count)
                .collect();
            Ok(AgentQueryResult {
                columns: last
                    .fields
                    .iter()
                    .map(|field| AgentColumn {
                        name: field.name.clone(),
                        type_name: field.type_name.clone(),
                    })
                    .collect(),
                rows: last
                    .rows
                    .iter()
                    .map(|row| to_record(&last.fields, row))
                    .collect(),
                row_count: if any_truncated || counted.is_empty() {
                    None
                } else {
                    Some(counted.iter().sum())
                },
                truncated: last.truncated,
                duration_ms: elapsed_milliseconds(started),
                command: last.command.clone(),
            })
        }
        Err(failure) => {
            // Failed runs roll back too. A network error leaves the connection
            // unusable, so it is discarded.
            if raw_sql("ROLLBACK").execute(&mut *connection).await.is_err() {
                broken = true;
            }
            if !failure.is_pg() {
                broken = true;
            }
            // Session settings (search_path, SET, temp tables) must not leak
            // to the next caller.
            if !broken
                && raw_sql("DISCARD ALL")
                    .execute(&mut *connection)
                    .await
                    .is_err()
            {
                broken = true;
            }
            if broken {
                connection.close_on_drop();
            }
            Err(AgentError::Query(failure))
        }
    }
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
pub async fn agent_schemas(pool: &PgPool) -> Result<Vec<AgentSchema>, DbError> {
    Ok(list_schemas(pool)
        .await?
        .into_iter()
        .map(|schema| AgentSchema {
            name: schema.name,
            is_system: schema.is_system,
        })
        .collect())
}

/// One relation for agents.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentTable {
    /// Schema name.
    pub schema: String,
    /// Relation name.
    pub name: String,
    /// Relation kind: `r`, `p`, `v`, `m` or `f`.
    pub kind: String,
    /// Estimated row count, or `null` when unknown.
    pub estimated_rows: Option<f64>,
    /// The relation comment.
    pub comment: Option<String>,
}

fn kind_name(kind: RelationKind) -> String {
    match kind {
        RelationKind::R => "r",
        RelationKind::P => "p",
        RelationKind::V => "v",
        RelationKind::M => "m",
        RelationKind::F => "f",
    }
    .to_owned()
}

/// Lists the relations for agents: all user schemas when `schema` is omitted.
pub async fn agent_tables(pool: &PgPool, schema: Option<&str>) -> Result<Vec<AgentTable>, DbError> {
    Ok(list_all_relations(pool)
        .await?
        .into_iter()
        .filter(|relation| schema.is_none_or(|name| relation.schema == name))
        .map(|relation| AgentTable {
            schema: relation.schema,
            name: relation.name,
            kind: kind_name(relation.kind),
            estimated_rows: relation.estimated_rows,
            comment: relation.comment,
        })
        .collect())
}

/// One column for agents.
#[derive(Debug, Clone, PartialEq, Serialize)]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AgentIndexDescription {
    /// Index name.
    pub name: String,
    /// Definition from `pg_get_indexdef`.
    pub definition: String,
}

/// One relation described for agents.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentTableDescription {
    /// Schema name.
    pub schema: String,
    /// Relation name.
    pub name: String,
    /// Relation kind: `r`, `p`, `v`, `m` or `f`.
    pub kind: String,
    /// The relation comment.
    pub comment: Option<String>,
    /// Columns in `attnum` order.
    pub columns: Vec<AgentColumnDescription>,
    /// Indexes.
    pub indexes: Vec<AgentIndexDescription>,
}

/// Describes one relation for agents.
pub async fn agent_describe(
    pool: &PgPool,
    schema: &str,
    table: &str,
) -> Result<AgentTableDescription, DbError> {
    let details = get_relation_details(pool, schema, table).await?;
    Ok(AgentTableDescription {
        schema: details.schema,
        name: details.name,
        kind: kind_name(details.kind),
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
    use crate::execute::ResultField;
    use crate::pg_types::ValueKind;

    fn refused(sql: &str) {
        let error = is_read_only_sql(sql).expect_err("read gate rejects");
        assert_eq!(error.message(), READ_ONLY_REASON);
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
            // READ ONLY transaction is what refuses it. This matches the
            // reference, whose gate only looks at the first keyword.
            "with d as (delete from t returning *) select * from d",
        ] {
            assert!(is_read_only_sql(sql).is_ok(), "{sql}");
        }
    }

    #[test]
    fn read_gate_rejects_everything_else() {
        for sql in [
            "delete from t",
            "select 1; select 2",
            "(select 1); (select 2)",
            "select 1; -- comment\nselect 2",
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
            assert_eq!(error.message(), TRANSACTION_STATEMENTS_MESSAGE, "{sql}");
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
            // The reference tests the whole statement text, so even a path
            // that mentions stdout is refused (verified against it).
            "copy t to '/tmp/stdout.csv'",
        ] {
            let statements = split_statements(sql);
            let error = check_write_statements(&statements).expect_err("write gate rejects");
            assert_eq!(error.message(), COPY_STDIO_MESSAGE, "{sql}");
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
            assert_eq!(error.message(), NO_STATEMENT_MESSAGE, "{sql:?}");
        }
    }

    #[test]
    fn stdio_mentions_need_word_boundaries() {
        assert!(mentions_stdio("COPY t TO STDOUT"));
        assert!(mentions_stdio("from stdin"));
        assert!(mentions_stdio("(stdin)"));
        assert!(mentions_stdio("COPY t TO '/tmp/stdout.csv'"));
        assert!(!mentions_stdio("COPY t TO '/tmp/stdout2.csv'"));
        assert!(!mentions_stdio("stdinprefix"));
        assert!(!mentions_stdio("prefixstdout"));
        assert!(!mentions_stdio("no match here"));
        assert!(!mentions_stdio(""));
    }

    #[test]
    fn limits_default_and_clamp() {
        assert_eq!(resolve_max_rows(None), 200);
        assert_eq!(resolve_max_rows(Some(1)), 1);
        assert_eq!(resolve_max_rows(Some(0)), 1);
        assert_eq!(resolve_max_rows(Some(-5)), 1);
        assert_eq!(resolve_max_rows(Some(1000)), 1000);
        assert_eq!(resolve_max_rows(Some(5000)), 1000);
        assert_eq!(resolve_timeout_ms(None), 15_000);
        assert_eq!(resolve_timeout_ms(Some(1)), 1);
        assert_eq!(resolve_timeout_ms(Some(0)), 1);
        assert_eq!(resolve_timeout_ms(Some(600_000)), 600_000);
        assert_eq!(resolve_timeout_ms(Some(3_600_000)), 600_000);
    }

    #[test]
    fn values_become_text_for_agents() {
        assert_eq!(to_text(&Cell::Null), serde_json::Value::Null);
        assert_eq!(
            to_text(&Cell::Bool(true)),
            serde_json::Value::String("true".to_owned())
        );
        assert_eq!(
            to_text(&Cell::Bool(false)),
            serde_json::Value::String("false".to_owned())
        );
        assert_eq!(
            to_text(&Cell::Text("42".to_owned())),
            serde_json::Value::String("42".to_owned())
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

    #[test]
    fn records_keep_column_order_and_let_duplicates_win() {
        let fields = [field("b"), field("a"), field("b")];
        let row = [
            Cell::Text("1".to_owned()),
            Cell::Null,
            Cell::Text("2".to_owned()),
        ];
        let record = to_record(&fields, &row);
        let text = serde_json::to_string(&record).expect("serializes");
        assert_eq!(text, r#"{"b":"2","a":null}"#);
    }

    #[test]
    fn proto_columns_are_ordinary_keys() {
        let fields = [field("__proto__")];
        let row = [Cell::Text("x".to_owned())];
        let record = to_record(&fields, &row);
        assert_eq!(
            serde_json::to_string(&record).expect("serializes"),
            r#"{"__proto__":"x"}"#
        );
    }

    #[test]
    fn short_rows_read_missing_cells_as_null() {
        let fields = [field("a"), field("b")];
        let row = [Cell::Text("x".to_owned())];
        let record = to_record(&fields, &row);
        assert_eq!(
            serde_json::to_string(&record).expect("serializes"),
            r#"{"a":"x","b":null}"#
        );
    }
}
