//! Reads of a table view for the grid: one page of rows, and the row count.
//!
//! Both functions take one connection from the pool and give it back in every case. A `where`
//! condition is SQL that the user typed, and it can change the session (`set_config`). Such a
//! statement runs with [`Connection::run`] or [`Connection::run_after`], which mark the connection as used, so that
//! [`PooledConnection::release`](crate::postgres::PooledConnection::release) clears the
//! session before the next user gets it.

use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::postgres::{Answer, Cell, Column, Connection, PgError, Pool};
use crate::query::cancel::QUERY_CANCELED;
use crate::query::execute::elapsed_milliseconds;
use crate::query::literal::qualified_name;
use crate::query::pg_types::{ResultField, result_fields};
use crate::query::view::{
    ROW_ADDRESS, RowFilter, TableView, ViewError, ViewPurpose, relation_shape, view_query,
    where_clause,
};

/// The count of a table is not counted above this estimate when there is no filter.
const COUNT_ESTIMATE_LIMIT: i64 = 2_000_000;
/// The start of the transaction of a count: read-only, with a limit of 4 seconds. It is sent with the
/// count, so the count runs in it in the same round trip.
const COUNT_BEGIN: &[&str] = &["BEGIN READ ONLY", "SET LOCAL statement_timeout = '4s'"];

/// A grid page request, the client's `RowsRequest` in `src/lib/types.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RowsRequest {
    /// Schema of the relation.
    pub schema: String,
    /// Table or view name.
    pub table: String,
    /// 1-based page number.
    pub page: u64,
    /// Requested rows per page.
    pub page_size: usize,
    /// Filters, raw condition, search and sort.
    #[serde(flatten)]
    pub view: TableView,
}

/// A row count request.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CountRequest {
    /// Schema of the relation.
    pub schema: String,
    /// Table or view name.
    pub table: String,
    /// Filters, raw condition and search.
    #[serde(flatten)]
    pub rows: RowFilter,
}

/// The address of one row version in a table without a primary key: the table that holds it (a
/// parent table shows the rows of its children), its place in the file, and the transaction that
/// wrote it. An edit sends the address back as the key of the row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RowAddress {
    /// The object ID of the table that holds the row, from `tableoid`.
    pub tableoid: String,
    /// The place of the row in its table, from `ctid`, for example `(0,1)`.
    pub ctid: String,
    /// The transaction that wrote this version of the row, from `xmin`.
    pub xmin: String,
}

/// One page of a table view, the client's `RowsResult` in `src/lib/types.ts`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RowsResult {
    /// Result columns.
    pub fields: Vec<ResultField>,
    /// Result rows, values in the lossless text form PostgreSQL prints.
    pub rows: Vec<Vec<Cell>>,
    /// The address of every row when the table has no primary key, otherwise null.
    pub row_keys: Option<Vec<RowAddress>>,
    /// Whether another page exists.
    pub has_more: bool,
    /// Time spent on the query, rounded to milliseconds.
    pub duration_ms: u64,
    /// The complete statement that ran, including `LIMIT` and `OFFSET`.
    pub sql: String,
}

/// The outcome of a count, the client's `CountResult` in `src/lib/types.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CountResult {
    /// Row count, or null when a statement timeout left it unknown.
    pub count: Option<i64>,
    /// Whether `count` is exact; false for an estimate or an unknown count.
    pub exact: bool,
}

/// Reads one page of a table view.
///
/// The query asks for one row past the page, so [`RowsResult::has_more`] is exact; the extra row is
/// dropped. A table without a primary key is addressed by its row address: the address columns are
/// removed from the fields and returned in [`RowsResult::row_keys`]. The route checks that the page
/// is 1 or more and the page size is in range.
///
/// # Errors
/// [`ViewError::PageOutOfRange`] when the rows before the page do not fit an `OFFSET`, and
/// [`ViewError`] when the relation or a column does not exist, or PostgreSQL refuses the query.
pub async fn fetch_rows(pool: &Pool, request: &RowsRequest) -> Result<RowsResult, ViewError> {
    let mut connection = pool.get().await?;
    let result = page_on(&mut connection, request).await;
    connection.release();
    result
}

/// Whether the statement holds SQL that the user typed.
fn has_user_sql(rows: &RowFilter) -> bool {
    rows.where_clause
        .as_deref()
        .is_some_and(|text| !text.trim().is_empty())
}

/// The rows before a page: `(page - 1) * page_size`. PostgreSQL takes an `OFFSET` as a bigint, so
/// an offset above `i64::MAX` is refused, and so is page 0. `None` when the offset is refused.
fn page_offset(page: u64, page_size: usize) -> Option<i64> {
    let page_size = u64::try_from(page_size).ok()?;
    let rows = page.checked_sub(1)?.checked_mul(page_size)?;
    i64::try_from(rows).ok()
}

async fn page_on(
    connection: &mut Connection,
    request: &RowsRequest,
) -> Result<RowsResult, ViewError> {
    let offset = page_offset(request.page, request.page_size).ok_or(ViewError::PageOutOfRange)?;
    let shape = relation_shape(connection, &request.schema, &request.table).await?;
    let addressed = shape.has_row_addresses();
    let view_sql = view_query(
        &request.schema,
        &request.table,
        &shape,
        &request.view,
        ViewPurpose::Page,
    )?;

    let page_size = request.page_size;
    let sql = format!(
        "{view_sql} LIMIT {} OFFSET {offset}",
        page_size.saturating_add(1)
    );

    let started = Instant::now();
    let answer = if has_user_sql(&request.view.rows) {
        connection.run(sql.as_str(), usize::MAX).await?
    } else {
        connection.read(sql.as_str(), usize::MAX).await?
    };
    let duration_ms = elapsed_milliseconds(started);

    let mut columns = answer.columns.unwrap_or_default();
    let mut rows = answer.rows;
    let has_more = rows.len() > page_size;
    rows.truncate(page_size);

    let mut row_keys = None;
    if addressed {
        row_keys = Some(take_row_addresses(&mut columns, &mut rows)?);
    }

    let fields = result_fields(connection, &columns).await?;
    Ok(RowsResult {
        fields,
        rows,
        row_keys,
        has_more,
        duration_ms,
        sql,
    })
}

/// Takes the row addresses off the end of a page. The page statement selects [`ROW_ADDRESS`] last,
/// so the columns and every row end with those values, in that order.
///
/// # Errors
/// [`PgError::Value`] when the last columns are not the address columns, or a value is not text.
fn take_row_addresses(
    columns: &mut Vec<Column>,
    rows: &mut [Vec<Cell>],
) -> Result<Vec<RowAddress>, PgError> {
    for (name, _) in ROW_ADDRESS.iter().rev() {
        if columns.pop().is_none_or(|column| column.name != *name) {
            return Err(PgError::Value {
                column: (*name).to_owned(),
                source: "the page does not select the row address".into(),
            });
        }
    }
    let mut addresses = Vec::with_capacity(rows.len());
    for row in rows.iter_mut() {
        let xmin = pop_text(row, "xmin")?;
        let ctid = pop_text(row, "ctid")?;
        let tableoid = pop_text(row, "tableoid")?;
        addresses.push(RowAddress {
            tableoid,
            ctid,
            xmin,
        });
    }
    Ok(addresses)
}

/// Takes the last value of a row, which must be text.
///
/// # Errors
/// [`PgError::Value`] when the row is empty or the value is not text.
fn pop_text(row: &mut Vec<Cell>, column: &str) -> Result<String, PgError> {
    match row.pop() {
        Some(Cell::Text(text)) => Ok(text),
        _ => Err(PgError::Value {
            column: column.to_owned(),
            source: "PostgreSQL did not send the row address as text".into(),
        }),
    }
}

/// Counts the rows of a table view.
///
/// An unfiltered relation whose estimate is above 2,000,000 rows is not counted: the estimate comes
/// back with `exact: false`. Everything else counts in a read-only transaction with a 4 s
/// statement timeout. A timeout (SQLSTATE 57014) returns the estimate when there is one and no
/// filter, and otherwise `count: null`.
///
/// # Errors
/// [`ViewError`] when the relation or a column does not exist, or PostgreSQL refuses the query.
pub async fn count_rows(pool: &Pool, request: &CountRequest) -> Result<CountResult, ViewError> {
    let mut connection = pool.get().await?;
    let result = count_on(&mut connection, request).await;
    connection.release();
    result
}

async fn count_on(
    connection: &mut Connection,
    request: &CountRequest,
) -> Result<CountResult, ViewError> {
    let shape = relation_shape(connection, &request.schema, &request.table).await?;
    let condition = where_clause(&shape, &request.rows)?;
    let filtered = !condition.is_empty();

    if !filtered
        && shape
            .estimated_rows
            .is_some_and(|rows| rows > COUNT_ESTIMATE_LIMIT)
    {
        return Ok(CountResult {
            count: shape.estimated_rows,
            exact: false,
        });
    }

    let sql = format!(
        "SELECT count(*) AS count FROM {}{condition}",
        qualified_name(&request.schema, &request.table)
    );
    // The count has one row, so all rows are asked for. A row limit makes PostgreSQL run the count
    // without parallel workers, and a count over a large table needs them.
    let counted = if has_user_sql(&request.rows) {
        connection
            .run_after(COUNT_BEGIN, sql.as_str(), usize::MAX)
            .await
    } else {
        connection
            .read_after(COUNT_BEGIN, sql.as_str(), usize::MAX)
            .await
    };
    match counted {
        Ok(answer) => Ok(CountResult {
            count: Some(counted_rows(&answer)?),
            exact: true,
        }),
        Err(error) if error.code() == Some(QUERY_CANCELED) => Ok(CountResult {
            count: if filtered { None } else { shape.estimated_rows },
            exact: false,
        }),
        Err(error) => Err(error.into()),
    }
}

/// The number that `count(*)` returned. PostgreSQL sends it as text, because a read takes its
/// values as text.
///
/// # Errors
/// [`PgError::NoRow`] when the answer has no row, and [`PgError::Value`] when the text is no number.
fn counted_rows(answer: &Answer) -> Result<i64, PgError> {
    match answer.rows.first().and_then(|row| row.first()) {
        Some(Cell::Text(text)) => text.parse().map_err(|source| PgError::Value {
            column: "count".to_owned(),
            source: Box::new(source),
        }),
        Some(_) => Err(PgError::Value {
            column: "count".to_owned(),
            source: "the count is not a number".into(),
        }),
        None => Err(PgError::NoRow),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::query::view::SortDirection;

    #[test]
    fn request_shapes_deserialize_with_the_client_names() {
        let request: RowsRequest = serde_json::from_value(json!({
            "schema": "public",
            "table": "orders",
            "page": 2,
            "pageSize": 50,
            "sort": [{ "column": "id", "direction": "desc" }],
            "filters": [{ "column": "name", "op": "not_contains", "value": "x" }],
            "where": "total > 10",
            "search": "ada"
        }))
        .expect("valid request");
        assert_eq!(request.page, 2);
        assert_eq!(request.page_size, 50);
        assert_eq!(request.view.sort[0].direction, SortDirection::Desc);
        assert_eq!(
            request.view.rows.where_clause.as_deref(),
            Some("total > 10")
        );
        assert_eq!(request.view.rows.search.as_deref(), Some("ada"));
    }

    #[test]
    fn the_offset_of_a_page_is_refused_when_it_is_not_a_bigint() {
        assert_eq!(page_offset(1, 50), Some(0));
        assert_eq!(page_offset(3, 50), Some(100));
        assert_eq!(page_offset(0, 50), None, "page 0 has no rows before it");
        // The largest offset is i64::MAX: the page that starts there is the last one allowed.
        let largest = u64::try_from(i64::MAX).expect("fits");
        assert_eq!(page_offset(largest + 1, 1), Some(i64::MAX));
        assert_eq!(page_offset(largest + 2, 1), None);
        // The largest page number the route lets through.
        assert_eq!(page_offset(u64::MAX, 1), None);
        assert_eq!(page_offset(u64::MAX, 5_000), None);
    }

    #[test]
    fn a_negative_page_or_page_size_is_refused_by_the_types() {
        let body = |page: i64, page_size: i64| {
            json!({
                "schema": "public",
                "table": "orders",
                "page": page,
                "pageSize": page_size,
                "sort": [],
                "filters": []
            })
        };
        assert!(serde_json::from_value::<RowsRequest>(body(-1, 50)).is_err());
        assert!(serde_json::from_value::<RowsRequest>(body(1, -50)).is_err());
    }

    #[test]
    fn a_count_request_takes_the_same_conditions_as_a_page() {
        let request: CountRequest = serde_json::from_value(json!({
            "schema": "public",
            "table": "orders",
            "filters": [{ "column": "status", "op": "in", "value": "paid" }],
            "where": "total > 10",
            "search": "ada"
        }))
        .expect("valid request");
        assert_eq!(
            request.rows.filters[0].op,
            crate::query::view::FilterOperator::In
        );
        assert_eq!(request.rows.where_clause.as_deref(), Some("total > 10"));
        assert_eq!(request.rows.search.as_deref(), Some("ada"));
    }

    #[test]
    fn only_a_condition_the_user_typed_makes_the_session_unsafe() {
        let mut rows = RowFilter::default();
        assert!(!has_user_sql(&rows));
        rows.where_clause = Some(" \u{3000} ".to_owned());
        assert!(!has_user_sql(&rows));
        rows.where_clause = Some("true".to_owned());
        assert!(has_user_sql(&rows));
    }
}
