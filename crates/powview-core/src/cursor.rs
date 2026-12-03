//! Read-only streaming with plain SQL cursors: `DECLARE` / `FETCH` / `CLOSE`.
//!
//! Port of `src/server/cursor.server.ts`. A cursor needs a transaction, so the
//! helper opens one when the caller is not already inside one; a cursor that
//! the caller opened a transaction for joins it. Results are read through
//! [`sqlx::raw_sql`], like every dynamic result set (see `docs/rust-spikes.md`).
//!
//! `CALL` and `readOnly` need the real `readyForQuery` transaction status,
//! which sqlx does not expose; [`crate::execute`] tracks it and passes
//! `in_transaction` here.

use sqlx::{
    AssertSqlSafe, Column as _, Executor as _, PgConnection, SqlSafeStr, Statement as _, raw_sql,
};

use crate::execute::{
    QueryError, classify_sql, execute_prepared_name, first_keyword, noncursor_command_and_count,
    prepared_inner_text, returns_rows,
};
use crate::literal::quote_ident;
use crate::rows::{Cell, RowColumn, cells_of, columns_of};
use crate::text::is_javascript_space;

/// One fetched batch of a cursor.
#[derive(Debug, Clone, PartialEq)]
pub struct CursorBatch {
    /// Rows of this `FETCH`.
    pub rows: Vec<Vec<Cell>>,
    /// Column metadata of this `FETCH`. Every `FETCH` carries it.
    pub fields: Vec<RowColumn>,
}

/// The complete result of one statement read through [`read_statement_rows`].
#[derive(Debug, Clone, PartialEq)]
pub struct StatementRows {
    /// Rows, at most the requested limit.
    pub rows: Vec<Vec<Cell>>,
    /// Result columns.
    pub fields: Vec<RowColumn>,
    /// Command tag name, when the reference would have one.
    pub command: Option<String>,
    /// Rows affected or returned, when the command tag carries a count.
    pub row_count: Option<u64>,
}

const CURSOR_PREFIX: &str = "powview_cur_";
const CURSOR_LEADING_KEYWORDS: [&str; 4] = ["select", "values", "table", "with"];

/// A unique cursor name: `powview_cur_` plus 32 hex characters.
pub fn new_cursor_name() -> Result<String, getrandom::Error> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes)?;
    let mut hex = String::with_capacity(32);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(format!("{CURSOR_PREFIX}{hex}"))
}

/// A cursor name from a given hex suffix, for tests and internal callers.
///
/// Every use site quotes the name through [`cursor_identifier`] unless it is
/// a plain lower-case identifier, so a caller cannot inject SQL through it.
pub fn new_cursor_name_with(hex: &str) -> String {
    format!("{CURSOR_PREFIX}{hex}")
}

fn cursor_identifier(name: &str) -> String {
    let mut characters = name.chars();
    let plain = characters
        .next()
        .is_some_and(|character| character.is_ascii_lowercase() || character == '_')
        && characters.all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '_'
        });
    if plain {
        name.to_owned()
    } else {
        quote_ident(name)
    }
}

/// The statement text without trailing whitespace and semicolons.
fn cursor_body(text: &str) -> &str {
    let end = text
        .char_indices()
        .rev()
        .find(|(_, character)| !is_javascript_space(*character) && *character != ';')
        .map_or(0, |(index, character)| index + character.len_utf8());
    &text[..end]
}

/// `DECLARE name NO SCROLL CURSOR FOR body`.
pub fn declare_sql(name: &str, text: &str) -> String {
    format!(
        "DECLARE {} NO SCROLL CURSOR FOR {}",
        cursor_identifier(name),
        cursor_body(text)
    )
}

/// `FETCH FORWARD count FROM name`.
pub fn fetch_sql(name: &str, count: i64) -> String {
    format!("FETCH FORWARD {count} FROM {}", cursor_identifier(name))
}

/// `CLOSE name`.
pub fn close_sql(name: &str) -> String {
    format!("CLOSE {}", cursor_identifier(name))
}

/// Column metadata from the protocol's describe step.
///
/// The simple protocol yields no row and therefore no column metadata for a
/// result with zero rows. `Describe` asks the server for the same descriptor
/// without executing the statement again. The reference gets it from pg's
/// extended protocol; this is the equivalent for an empty simple-protocol
/// result. A statement that cannot be described has no result columns.
pub(crate) async fn describe_columns(
    connection: &mut PgConnection,
    text: &str,
) -> Result<Vec<RowColumn>, sqlx::Error> {
    // `Executor::describe` is behind sqlx's `offline` feature, which this
    // workspace does not enable. `prepare_with` performs the same Parse and
    // Describe round trips without executing the statement.
    let statement = connection
        .prepare_with(AssertSqlSafe(text).into_sql_str(), &[])
        .await?;
    Ok(statement
        .columns()
        .iter()
        .map(|column| RowColumn {
            name: column.name().to_owned(),
            oid: column.type_info().oid().map(|oid| oid.0),
        })
        .collect())
}

/// True when `DECLARE` can take this text: a `SELECT`, `VALUES`, `TABLE` or
/// `WITH` statement that only reads. Other statements (DML, DDL, `EXPLAIN`,
/// `SHOW`, ...) must run as ordinary queries.
pub fn can_declare_cursor(text: &str) -> bool {
    let Some(keyword) = first_keyword(text) else {
        return false;
    };
    if !CURSOR_LEADING_KEYWORDS.contains(&keyword.as_str()) {
        return false;
    }
    // Writes (INSERT/UPDATE/DELETE/MERGE in a WITH, SELECT INTO) cannot go
    // through a cursor. classify_sql skips strings and comments.
    !classify_sql(text).changes
}

/// Runs one statement as an ordinary query (no cursor), collecting its whole
/// result, like the non-cursor branch of `readStatementRows`.
async fn read_ordinary(
    connection: &mut PgConnection,
    text: &str,
) -> Result<StatementRows, QueryError> {
    // `EXECUTE` reports the inner statement's tag, so a rowless inner
    // statement (`EXECUTE` of a `DELETE`) must take the execute path: the
    // fetch path would lose its affected-row count. Anything unresolvable
    // takes the fetch path, which surfaces the failure either way.
    let fetch = if first_keyword(text).as_deref() == Some("execute") {
        match prepared_statement_text(connection, text).await {
            Some(inner) => returns_rows(&inner),
            None => true,
        }
    } else {
        returns_rows(text)
    };
    if fetch {
        let rows = raw_sql(AssertSqlSafe(text))
            .fetch_all(&mut *connection)
            .await?;
        let mut fields = rows.first().map(columns_of).unwrap_or_default();
        if fields.is_empty() {
            fields = describe_columns(connection, text).await.unwrap_or_default();
        }
        let values = rows.iter().map(cells_of).collect::<Result<Vec<_>, _>>()?;
        let affected = u64::try_from(values.len()).unwrap_or(u64::MAX);
        let (command, row_count) = ordinary_command_and_count(connection, text, affected).await;
        return Ok(StatementRows {
            rows: values,
            fields,
            command,
            row_count: row_count.map(|count| u64::try_from(count).unwrap_or(u64::MAX)),
        });
    }

    let result = raw_sql(AssertSqlSafe(text))
        .execute(&mut *connection)
        .await?;
    let (command, row_count) =
        ordinary_command_and_count(connection, text, result.rows_affected()).await;
    Ok(StatementRows {
        rows: Vec::new(),
        fields: Vec::new(),
        command,
        row_count: row_count.map(|count| u64::try_from(count).unwrap_or(u64::MAX)),
    })
}

/// Command and count for one ordinary statement. `EXECUTE` reports the tag of
/// the prepared statement it runs (`EXECUTE` of an `INSERT` is tagged
/// `INSERT n`), so the stored statement text is read back and classified;
/// anything unresolvable falls back to the leading keyword.
async fn ordinary_command_and_count(
    connection: &mut PgConnection,
    text: &str,
    affected: u64,
) -> (Option<String>, Option<i64>) {
    if first_keyword(text).as_deref() == Some("execute")
        && let Some(inner) = prepared_statement_text(connection, text).await
    {
        return noncursor_command_and_count(&inner, affected);
    }
    noncursor_command_and_count(text, affected)
}

/// The stored text of the prepared statement an `EXECUTE` runs, or `None`
/// when it cannot be resolved (the statement then fails on its own).
async fn prepared_statement_text(connection: &mut PgConnection, text: &str) -> Option<String> {
    let name = execute_prepared_name(text)?;
    let stored: Option<String> =
        sqlx::query_scalar("SELECT statement FROM pg_prepared_statements WHERE name = $1")
            .bind(name)
            .fetch_optional(&mut *connection)
            .await
            .ok()?;
    stored.map(|stored| prepared_inner_text(&stored).to_owned())
}

/// Yields the rows of one query in batches through a cursor, like
/// `readInBatches`. The callback returns `false` to stop early; the cursor is
/// closed and an owned transaction is committed either way. An error rolls
/// back an owned transaction.
pub async fn read_in_batches<F>(
    connection: &mut PgConnection,
    text: &str,
    batch_size: i64,
    in_transaction: bool,
    mut on_batch: F,
) -> Result<(), QueryError>
where
    F: FnMut(CursorBatch) -> bool,
{
    if batch_size < 1 {
        return Err(QueryError::InvalidBatchSize(batch_size));
    }
    let name = new_cursor_name().map_err(QueryError::Random)?;
    let own_transaction = !in_transaction;

    if own_transaction {
        raw_sql("BEGIN").execute(&mut *connection).await?;
    }

    let mut declared = false;
    let result = async {
        raw_sql(AssertSqlSafe(declare_sql(&name, text)))
            .execute(&mut *connection)
            .await?;
        declared = true;
        loop {
            let rows = raw_sql(AssertSqlSafe(fetch_sql(&name, batch_size)))
                .fetch_all(&mut *connection)
                .await?;
            let mut fields = rows.first().map(columns_of).unwrap_or_default();
            if fields.is_empty() {
                fields = describe_columns(connection, text).await.unwrap_or_default();
            }
            let values = rows.iter().map(cells_of).collect::<Result<Vec<_>, _>>()?;
            let more = values.len() == usize::try_from(batch_size).unwrap_or(usize::MAX);
            let keep_going = on_batch(CursorBatch {
                rows: values,
                fields,
            });
            if !more || !keep_going {
                return Ok(());
            }
        }
    }
    .await;

    // After an error the transaction is aborted and CLOSE fails. Its rollback
    // drops the cursor anyway, so a failed CLOSE is always ignored.
    if declared {
        let _ = raw_sql(AssertSqlSafe(close_sql(&name)))
            .execute(&mut *connection)
            .await;
    }
    if own_transaction {
        if result.is_ok() {
            raw_sql("COMMIT").execute(&mut *connection).await?;
        } else {
            let _ = raw_sql("ROLLBACK").execute(&mut *connection).await;
        }
    }
    result
}

/// Reads at most `limit` rows of one statement, like `readStatementRows`.
///
/// Pass a limit one above the row cap to learn whether the result was cut
/// short. `SELECT`-like text streams through a cursor. Any other statement
/// (DML with `RETURNING`, DDL, ...) runs as an ordinary query and its full
/// result comes back.
pub async fn read_statement_rows(
    connection: &mut PgConnection,
    text: &str,
    limit: i64,
    in_transaction: bool,
) -> Result<StatementRows, QueryError> {
    if !can_declare_cursor(text) {
        return read_ordinary(connection, text).await;
    }
    let mut rows = Vec::new();
    let mut fields = Vec::new();
    read_in_batches(connection, text, limit, in_transaction, |batch| {
        fields = batch.fields;
        rows.extend(batch.rows);
        i64::try_from(rows.len()).unwrap_or(i64::MAX) < limit
    })
    .await?;
    let count = rows.len();
    rows.truncate(usize::try_from(limit.max(0)).unwrap_or(usize::MAX));
    Ok(StatementRows {
        rows,
        fields,
        command: Some("SELECT".to_owned()),
        row_count: Some(u64::try_from(count).unwrap_or(u64::MAX)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_the_prefix_plus_32_hex_characters() {
        let name = new_cursor_name().expect("random works");
        assert_eq!(name.len(), CURSOR_PREFIX.len() + 32);
        assert!(name.starts_with(CURSOR_PREFIX));
        assert!(
            name[CURSOR_PREFIX.len()..]
                .chars()
                .all(|character| character.is_ascii_hexdigit())
        );
        assert_ne!(new_cursor_name().expect("random works"), name);
        assert_eq!(new_cursor_name_with("abc"), "powview_cur_abc");
    }

    #[test]
    fn declare_drops_the_trailing_semicolon_and_whitespace() {
        assert_eq!(
            declare_sql("c1", "SELECT 1;\n"),
            "DECLARE c1 NO SCROLL CURSOR FOR SELECT 1"
        );
        assert_eq!(
            declare_sql("c1", "SELECT $1 FROM t WHERE a = $2"),
            "DECLARE c1 NO SCROLL CURSOR FOR SELECT $1 FROM t WHERE a = $2"
        );
        assert_eq!(
            declare_sql("c1", "SELECT 1; ;  \t"),
            "DECLARE c1 NO SCROLL CURSOR FOR SELECT 1"
        );
    }

    #[test]
    fn fetches_and_closes() {
        assert_eq!(fetch_sql("c1", 500), "FETCH FORWARD 500 FROM c1");
        assert_eq!(close_sql("c1"), "CLOSE c1");
    }

    #[test]
    fn unusual_cursor_names_are_quoted() {
        assert_eq!(close_sql("c1; drop table x"), "CLOSE \"c1; drop table x\"");
    }

    #[test]
    fn accepts_only_read_only_select_like_statements() {
        for sql in [
            "SELECT 1",
            "  select * from t",
            "(SELECT 1) UNION (SELECT 2)",
            "VALUES (1), (2)",
            "TABLE accounts",
            "WITH x AS (SELECT 1) SELECT * FROM x",
            "-- note\nSELECT 1",
            "/* hi */ SELECT 1",
            "SELECT * FROM orders WHERE note LIKE '%into%'",
            "SELECT updated_at, inserted_by FROM t",
            "-- update this later\nSELECT 1",
            "-- note\rSELECT 1",
        ] {
            assert!(can_declare_cursor(sql), "{sql}");
        }
        for sql in [
            "UPDATE t SET a = 1 RETURNING a",
            "INSERT INTO t VALUES (1)",
            "DELETE FROM t RETURNING *",
            "WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d",
            "SELECT * INTO copy_t FROM t",
            "CREATE TABLE x (a int)",
            "EXPLAIN SELECT 1",
            "SHOW search_path",
            "BEGIN",
            "-- only a comment",
            "",
        ] {
            assert!(!can_declare_cursor(sql), "{sql}");
        }
    }
}
