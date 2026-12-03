//! Grid reads: filters, sorting, one page of rows and a row count.
//!
//! Port of `buildWhere`, `buildOrder`, `buildViewQuery`, `fetchRows`,
//! `countRows` and their helpers (`usesCtid`, `checkColumns`) from
//! `src/server/data.server.ts`. The relation catalog query is the Phase 2 C
//! port in [`crate::apply`], reused so the grid and the edit path see exactly
//! the same shape.
//!
//! Filter and search values are written as dollar-quoted text literals
//! ([`crate::literal`]) instead of bind parameters, because dynamic result
//! sets go through the simple protocol (see `docs/rust-spikes.md`, "Review
//! decision"). PostgreSQL coerces an unknown-typed text literal exactly like
//! an unknown-typed text bind parameter, so comparisons, casts and errors are
//! unchanged. Identifiers always go through [`quote_ident`].
//!
//! [`build_view_query`] is the SELECT shared by the grid and the export. The
//! grid appends `LIMIT`/`OFFSET`; Phase 4's export streams the same text
//! through [`crate::cursor::read_in_batches`], so both filter and sort
//! identically.

use std::time::Instant;

use serde::{Deserialize, Serialize};
use sqlx::{AssertSqlSafe, PgConnection, PgPool, Row as _, raw_sql};

pub use crate::apply::{RelationShape, uses_ctid};
use crate::apply::{ShapeError, relation_shape};
use crate::cursor::describe_columns;
use crate::execute::{ResultField, describe_fields, elapsed_milliseconds};
use crate::literal::{
    LiteralError, escape_like, qualified_name, quote_ident, string_literal, text_array_literal,
};
use crate::pg_error::{PgErrorInfo, is_pg_error, pg_error_info, sqlstate};
use crate::rows::{Cell, RowsError, cells_of, columns_of};
use crate::text::javascript_trim;

/// A filter operator, matching `FILTER_OPERATORS` in `src/lib/types.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterOperator {
    /// Equal.
    Eq,
    /// Not equal, null-safe (`IS DISTINCT FROM`).
    Neq,
    /// Greater than.
    Gt,
    /// Greater than or equal.
    Gte,
    /// Less than.
    Lt,
    /// Less than or equal.
    Lte,
    /// Case-insensitive contains, on the text form of the column.
    Contains,
    /// Case-insensitive does-not-contain, on the text form of the column.
    NotContains,
    /// Case-insensitive prefix, on the text form of the column.
    StartsWith,
    /// Case-insensitive suffix, on the text form of the column.
    EndsWith,
    /// One of a comma-separated list.
    In,
    /// SQL NULL.
    IsNull,
    /// Not SQL NULL.
    NotNull,
}

/// One filter condition, like `Filter`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Filter {
    /// Column to filter on.
    pub column: String,
    /// Comparison to apply.
    pub op: FilterOperator,
    /// Filter value; a missing value is the empty string, like the reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

/// A sort direction, matching `Sort.direction`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortDirection {
    /// Ascending, nulls first.
    Asc,
    /// Descending, nulls last.
    Desc,
}

/// One sort column, like `Sort`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sort {
    /// Column to sort on.
    pub column: String,
    /// Direction; null placement follows the reference.
    pub direction: SortDirection,
}

/// The view state a grid or an export reads, like `TableView`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TableView {
    /// Filters, combined with `AND`.
    pub filters: Vec<Filter>,
    /// Raw SQL fragment the user typed, inserted verbatim inside parentheses.
    #[serde(rename = "where", default, skip_serializing_if = "Option::is_none")]
    pub where_clause: Option<String>,
    /// Search text matched against every column.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<String>,
    /// Sort columns; empty means the primary key (or `ctid`).
    pub sort: Vec<Sort>,
}

/// A grid page request, like `RowsRequest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RowsRequest {
    /// Schema of the relation.
    pub schema: String,
    /// Table or view name.
    pub table: String,
    /// 1-based page number.
    pub page: i64,
    /// Requested rows per page.
    pub page_size: i64,
    /// Filters, raw WHERE, search and sort.
    #[serde(flatten)]
    pub view: TableView,
}

/// A row count request, like the input of `countRows`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CountRequest {
    /// Schema of the relation.
    pub schema: String,
    /// Table or view name.
    pub table: String,
    /// Filters, combined with `AND`.
    pub filters: Vec<Filter>,
    /// Raw SQL fragment the user typed.
    #[serde(rename = "where", default, skip_serializing_if = "Option::is_none")]
    pub where_clause: Option<String>,
    /// Search text matched against every column.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<String>,
}

/// One page of a table view, like `RowsResult`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RowsResult {
    /// Result columns.
    pub fields: Vec<ResultField>,
    /// Result rows, values in the reference's lossless text form.
    pub rows: Vec<Vec<Cell>>,
    /// `ctid` of every row when the table has no primary key, otherwise null.
    pub ctids: Option<Vec<String>>,
    /// Whether another page exists.
    pub has_more: bool,
    /// Time spent on the query, rounded to milliseconds.
    pub duration_ms: u64,
    /// The complete statement that ran, including `LIMIT` and `OFFSET`.
    pub sql: String,
}

/// The outcome of a count, like `CountResult`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CountResult {
    /// Row count, or null when a statement timeout left it unknown.
    pub count: Option<i64>,
    /// Whether `count` is exact; false for an estimate or an unknown count.
    pub exact: bool,
}

/// A grid read failed.
#[derive(Debug)]
pub enum DataError {
    /// The relation does not exist (or is not visible to this connection).
    RelationNotFound(String),
    /// A filter or sort names a column the relation does not have.
    UnknownColumn(String),
    /// A value cannot be written as a SQL literal.
    Literal(LiteralError),
    /// A result row could not be read losslessly.
    Rows(RowsError),
    /// The extra `ctid` column of a ctid-addressed table did not arrive as
    /// text. PostgreSQL always prints a `tid` as text, so this is a broken
    /// invariant rather than a user error.
    UnexpectedCtid,
    /// The driver or PostgreSQL rejected a statement.
    Sql(sqlx::Error),
}

impl DataError {
    fn from_shape(error: ShapeError) -> Self {
        match error {
            ShapeError::NotFound(message) => Self::RelationNotFound(message),
            ShapeError::Sql(error) => Self::Sql(error),
        }
    }

    fn local_message(&self) -> String {
        match self {
            Self::RelationNotFound(message) => message.clone(),
            Self::UnknownColumn(column) => format!("Unknown column \"{column}\""),
            Self::Literal(error) => error.to_string(),
            Self::Rows(error) => error.to_string(),
            Self::UnexpectedCtid => "the ctid column did not arrive as text".to_owned(),
            Self::Sql(error) => error.to_string(),
        }
    }

    /// PostgreSQL error fields, or the message of a local error.
    pub fn info(&self) -> PgErrorInfo {
        match self {
            Self::Sql(error) => pg_error_info(error),
            other => PgErrorInfo {
                message: other.local_message(),
                ..PgErrorInfo::default()
            },
        }
    }

    /// Whether PostgreSQL reported this error.
    ///
    /// The reference releases the pooled connection as broken when this is
    /// false; [`fetch_rows`] and [`count_rows`] do the same.
    pub fn is_pg_error(&self) -> bool {
        matches!(self, Self::Sql(error) if is_pg_error(error))
    }

    /// The message the reference throws (`toError`): message, detail and hint.
    pub fn message(&self) -> String {
        match self {
            Self::Sql(error) => crate::pg_error::to_error_message(error),
            other => other.local_message(),
        }
    }
}

impl std::fmt::Display for DataError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message())
    }
}

impl std::error::Error for DataError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Literal(error) => Some(error),
            Self::Rows(error) => Some(error),
            Self::Sql(error) => Some(error),
            Self::RelationNotFound(_) | Self::UnknownColumn(_) | Self::UnexpectedCtid => None,
        }
    }
}

impl From<LiteralError> for DataError {
    fn from(error: LiteralError) -> Self {
        Self::Literal(error)
    }
}

impl From<RowsError> for DataError {
    fn from(error: RowsError) -> Self {
        Self::Rows(error)
    }
}

impl From<sqlx::Error> for DataError {
    fn from(error: sqlx::Error) -> Self {
        Self::Sql(error)
    }
}

fn text_literal(value: &str) -> Result<String, DataError> {
    string_literal(value).map_err(DataError::Literal)
}

/// Builds the `WHERE` clause, like `buildWhere`.
///
/// Filters, the raw fragment and the search are combined with `AND`. Every
/// value is a text literal; `in` builds a `text[]` literal, and an empty list
/// matches nothing (`false`). A raw fragment is trimmed with JavaScript's
/// `trim` and inserted verbatim inside parentheses.
fn build_where(
    filters: &[Filter],
    where_fragment: Option<&str>,
    search: Option<&str>,
    search_columns: &[String],
) -> Result<String, DataError> {
    let mut parts = Vec::new();
    for filter in filters {
        let column = quote_ident(&filter.column);
        let value = filter.value.as_deref().unwrap_or("");
        let part = match filter.op {
            FilterOperator::Eq => format!("{column} = {}", text_literal(value)?),
            FilterOperator::Neq => {
                format!("{column} IS DISTINCT FROM {}", text_literal(value)?)
            }
            FilterOperator::Gt => format!("{column} > {}", text_literal(value)?),
            FilterOperator::Gte => format!("{column} >= {}", text_literal(value)?),
            FilterOperator::Lt => format!("{column} < {}", text_literal(value)?),
            FilterOperator::Lte => format!("{column} <= {}", text_literal(value)?),
            FilterOperator::Contains => {
                let pattern = format!("%{}%", escape_like(value));
                format!("{column}::text ILIKE {}", text_literal(&pattern)?)
            }
            FilterOperator::NotContains => {
                let pattern = format!("%{}%", escape_like(value));
                format!("{column}::text NOT ILIKE {}", text_literal(&pattern)?)
            }
            FilterOperator::StartsWith => {
                let pattern = format!("{}%", escape_like(value));
                format!("{column}::text ILIKE {}", text_literal(&pattern)?)
            }
            FilterOperator::EndsWith => {
                let pattern = format!("%{}", escape_like(value));
                format!("{column}::text ILIKE {}", text_literal(&pattern)?)
            }
            FilterOperator::In => {
                let list: Vec<&str> = value
                    .split(',')
                    .map(javascript_trim)
                    .filter(|item| !item.is_empty())
                    .collect();
                if list.is_empty() {
                    "false".to_owned()
                } else {
                    format!(
                        "{column}::text = ANY({})",
                        text_array_literal(&list).map_err(DataError::Literal)?
                    )
                }
            }
            FilterOperator::IsNull => format!("{column} IS NULL"),
            FilterOperator::NotNull => format!("{column} IS NOT NULL"),
        };
        parts.push(part);
    }

    if let Some(fragment) = where_fragment {
        let fragment = javascript_trim(fragment);
        if !fragment.is_empty() {
            parts.push(format!("({fragment})"));
        }
    }

    if let Some(search) = search {
        let search = javascript_trim(search);
        if !search.is_empty() && !search_columns.is_empty() {
            let pattern = format!("%{}%", escape_like(search));
            let literal = text_literal(&pattern)?;
            let matches: Vec<String> = search_columns
                .iter()
                .map(|column| format!("{}::text ILIKE {literal}", quote_ident(column)))
                .collect();
            parts.push(format!("({})", matches.join(" OR ")));
        }
    }

    Ok(if parts.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", parts.join(" AND "))
    })
}

/// Builds the `ORDER BY` clause, like `buildOrder`.
///
/// An explicit sort wins. Otherwise a table or partitioned table with a
/// primary key is ordered by that key, an ordinary table without one by
/// `ctid`, and a view or foreign table not at all.
fn build_order(sort: &[Sort], shape: &RelationShape) -> String {
    if !sort.is_empty() {
        let parts: Vec<String> = sort
            .iter()
            .map(|sort| {
                let direction = match sort.direction {
                    SortDirection::Desc => "DESC NULLS LAST",
                    SortDirection::Asc => "ASC NULLS FIRST",
                };
                format!("{} {direction}", quote_ident(&sort.column))
            })
            .collect();
        return format!(" ORDER BY {}", parts.join(", "));
    }
    if !shape.primary_key.is_empty() && (shape.kind == "r" || shape.kind == "p") {
        let parts: Vec<String> = shape
            .primary_key
            .iter()
            .map(|column| quote_ident(column))
            .collect();
        return format!(" ORDER BY {}", parts.join(", "));
    }
    if uses_ctid(shape) {
        return " ORDER BY ctid".to_owned();
    }
    String::new()
}

fn check_column(shape: &RelationShape, name: &str) -> Result<(), DataError> {
    if shape.columns.iter().any(|column| column == name) {
        Ok(())
    } else {
        Err(DataError::UnknownColumn(name.to_owned()))
    }
}

/// Builds the SELECT behind a table view, like `buildViewQuery`.
///
/// This is the shared query of the grid and the export. The grid appends
/// `LIMIT`/`OFFSET`; Phase 4's export streams this exact text through
/// [`crate::cursor::read_in_batches`], so filters, the raw WHERE fragment,
/// search and sort are identical in both paths. Values are already encoded as
/// text literals, so the returned text is complete (there are no binds).
///
/// `with_ctid` selects `*, ctid`; the grid asks for it only when
/// [`uses_ctid`] is true, so it can address a row without a primary key.
pub fn build_view_query(
    schema: &str,
    table: &str,
    shape: &RelationShape,
    view: &TableView,
    with_ctid: bool,
) -> Result<String, DataError> {
    for sort in &view.sort {
        check_column(shape, &sort.column)?;
    }
    for filter in &view.filters {
        check_column(shape, &filter.column)?;
    }
    let where_clause = build_where(
        &view.filters,
        view.where_clause.as_deref(),
        view.search.as_deref(),
        &shape.columns,
    )?;
    let select = if with_ctid { "*, ctid" } else { "*" };
    Ok(format!(
        "SELECT {select} FROM {}{where_clause}{}",
        qualified_name(schema, table),
        build_order(&view.sort, shape)
    ))
}

/// Reads one page of a table view, like `fetchRows`.
///
/// `pageSize` is clamped to 1–5000 and `page` to at least 1, exactly like the
/// reference (the request validator already enforces those ranges). The query
/// asks for one row past the page so [`RowsResult::has_more`] is exact; the
/// extra row is dropped. A table without a primary key is addressed by `ctid`:
/// the extra column is removed from the fields and returned separately.
pub async fn fetch_rows(pool: &PgPool, request: &RowsRequest) -> Result<RowsResult, DataError> {
    let mut connection = pool.acquire().await?;
    let result = fetch_rows_on(&mut connection, request).await;
    if result.as_ref().is_err_and(|error| !error.is_pg_error()) {
        connection.close_on_drop();
    }
    result
}

async fn fetch_rows_on(
    connection: &mut PgConnection,
    request: &RowsRequest,
) -> Result<RowsResult, DataError> {
    let shape = relation_shape(connection, &request.schema, &request.table)
        .await
        .map_err(DataError::from_shape)?;
    let use_ctid = uses_ctid(&shape);
    let view_sql = build_view_query(
        &request.schema,
        &request.table,
        &shape,
        &request.view,
        use_ctid,
    )?;

    let page_size = request.page_size.clamp(1, 5000);
    let offset = request
        .page
        .saturating_sub(1)
        .max(0)
        .saturating_mul(page_size);
    let sql = format!("{view_sql} LIMIT {} OFFSET {offset}", page_size + 1);

    let started = Instant::now();
    let rows = raw_sql(AssertSqlSafe(sql.as_str()))
        .fetch_all(&mut *connection)
        .await?;
    let duration_ms = elapsed_milliseconds(started);

    let mut raw_fields = rows.first().map(columns_of).unwrap_or_default();
    if raw_fields.is_empty() {
        // The simple protocol has no field metadata for an empty result.
        raw_fields = describe_columns(connection, &sql).await.unwrap_or_default();
    }
    let mut rows = rows.iter().map(cells_of).collect::<Result<Vec<_>, _>>()?;

    let mut ctids = None;
    if use_ctid {
        raw_fields.pop();
        let mut extracted = Vec::with_capacity(rows.len());
        for row in &mut rows {
            let Some(cell) = row.pop() else {
                return Err(DataError::UnexpectedCtid);
            };
            let Cell::Text(ctid) = cell else {
                return Err(DataError::UnexpectedCtid);
            };
            extracted.push(ctid);
        }
        ctids = Some(extracted);
    }

    let keep = usize::try_from(page_size).unwrap_or(usize::MAX);
    let has_more = rows.len() > keep;
    if has_more {
        rows.truncate(keep);
        if let Some(ctids) = ctids.as_mut() {
            ctids.truncate(keep);
        }
    }

    let fields = if raw_fields.is_empty() {
        Vec::new()
    } else {
        describe_fields(connection, &raw_fields).await
    };
    Ok(RowsResult {
        fields,
        rows,
        ctids,
        has_more,
        duration_ms,
        sql,
    })
}

/// Counts the rows of a table view, like `countRows`.
///
/// An unfiltered relation whose `pg_class.reltuples` estimate is above
/// 2,000,000 is not counted at all: the rounded estimate comes back with
/// `exact: false`. Everything else runs `count(*)` in a read-only transaction
/// with a 4 s statement timeout; a timeout (SQLSTATE 57014) returns the
/// estimate when there is one and no filter, otherwise `count: null`.
pub async fn count_rows(pool: &PgPool, request: &CountRequest) -> Result<CountResult, DataError> {
    let mut connection = pool.acquire().await?;
    let result = count_rows_on(&mut connection, request).await;
    if result.as_ref().is_err_and(|error| !error.is_pg_error()) {
        connection.close_on_drop();
    }
    result
}

async fn count_rows_on(
    connection: &mut PgConnection,
    request: &CountRequest,
) -> Result<CountResult, DataError> {
    let shape = relation_shape(connection, &request.schema, &request.table)
        .await
        .map_err(DataError::from_shape)?;
    for filter in &request.filters {
        check_column(&shape, &filter.column)?;
    }

    let filtered = !request.filters.is_empty()
        || request
            .where_clause
            .as_deref()
            .is_some_and(|fragment| !javascript_trim(fragment).is_empty())
        || request
            .search
            .as_deref()
            .is_some_and(|search| !javascript_trim(search).is_empty());

    if !filtered && uses_estimate(&shape) {
        return Ok(CountResult {
            count: estimate_count(&shape),
            exact: false,
        });
    }

    let where_clause = build_where(
        &request.filters,
        request.where_clause.as_deref(),
        request.search.as_deref(),
        &shape.columns,
    )?;

    raw_sql("BEGIN READ ONLY").execute(&mut *connection).await?;
    match count_in_transaction(connection, &request.schema, &request.table, &where_clause).await {
        Ok(count) => Ok(CountResult {
            count: Some(count),
            exact: true,
        }),
        Err(error) => {
            let _ = raw_sql("ROLLBACK").execute(&mut *connection).await;
            if sqlstate(&error) == Some("57014") {
                Ok(CountResult {
                    count: if filtered {
                        None
                    } else {
                        estimate_count(&shape)
                    },
                    exact: false,
                })
            } else {
                Err(DataError::Sql(error))
            }
        }
    }
}

async fn count_in_transaction(
    connection: &mut PgConnection,
    schema: &str,
    table: &str,
    where_clause: &str,
) -> Result<i64, sqlx::Error> {
    raw_sql("SET LOCAL statement_timeout = '4s'")
        .execute(&mut *connection)
        .await?;
    let sql = format!(
        "SELECT count(*) AS count FROM {}{where_clause}",
        qualified_name(schema, table)
    );
    let row = sqlx::query(AssertSqlSafe(sql.as_str()))
        .fetch_one(&mut *connection)
        .await?;
    let count: i64 = row.try_get("count")?;
    raw_sql("COMMIT").execute(&mut *connection).await?;
    Ok(count)
}

/// Whether the count shortcut applies: no filter and an estimate above
/// 2,000,000 rows.
fn uses_estimate(shape: &RelationShape) -> bool {
    shape
        .estimated_rows
        .is_some_and(|estimated| estimated > 2_000_000.0)
}

/// The rounded estimate, or `None` for a never-analyzed relation.
fn estimate_count(shape: &RelationShape) -> Option<i64> {
    shape.estimated_rows.map(round_estimate)
}

/// JavaScript's `Math.round` for the non-negative estimates PostgreSQL
/// reports (`reltuples` is `real`, so fractional values are possible).
fn round_estimate(value: f64) -> i64 {
    value.round() as i64
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn orders() -> RelationShape {
        RelationShape {
            kind: "r".to_owned(),
            columns: ["id", "status", "name", "created", "total"]
                .map(str::to_owned)
                .to_vec(),
            primary_key: vec!["id".to_owned()],
            estimated_rows: Some(10.0),
        }
    }

    fn no_view() -> TableView {
        TableView::default()
    }

    #[test]
    fn no_view_uses_the_primary_key_order() {
        assert_eq!(
            build_view_query("public", "orders", &orders(), &no_view(), false).expect("built"),
            "SELECT * FROM \"public\".\"orders\" ORDER BY \"id\""
        );
    }

    #[test]
    fn filters_use_text_literals_and_null_safe_comparisons() {
        let view = TableView {
            filters: vec![
                Filter {
                    column: "status".to_owned(),
                    op: FilterOperator::Eq,
                    value: Some("paid".to_owned()),
                },
                Filter {
                    column: "name".to_owned(),
                    op: FilterOperator::Neq,
                    value: Some("Ada".to_owned()),
                },
                Filter {
                    column: "total".to_owned(),
                    op: FilterOperator::IsNull,
                    value: None,
                },
            ],
            ..no_view()
        };
        assert_eq!(
            build_view_query("public", "orders", &orders(), &view, false).expect("built"),
            "SELECT * FROM \"public\".\"orders\" WHERE \"status\" = $pv$paid$pv$ AND \"name\" IS DISTINCT FROM $pv$Ada$pv$ AND \"total\" IS NULL ORDER BY \"id\""
        );
    }

    #[test]
    fn every_comparison_operator_is_emitted() {
        let filters = [
            (FilterOperator::Gt, ">"),
            (FilterOperator::Gte, ">="),
            (FilterOperator::Lt, "<"),
            (FilterOperator::Lte, "<="),
            (FilterOperator::NotNull, "IS NOT NULL"),
        ];
        for (op, sql) in filters {
            let view = TableView {
                filters: vec![Filter {
                    column: "total".to_owned(),
                    op,
                    value: Some("10".to_owned()),
                }],
                ..no_view()
            };
            let text =
                build_view_query("public", "orders", &orders(), &view, false).expect("built");
            if op == FilterOperator::NotNull {
                assert!(text.contains("\"total\" IS NOT NULL"), "{text}");
            } else {
                assert!(
                    text.contains(&format!("\"total\" {sql} $pv$10$pv$")),
                    "{text}"
                );
            }
        }
    }

    #[test]
    fn contains_escapes_like_wildcards_in_the_value() {
        let view = TableView {
            filters: vec![Filter {
                column: "name".to_owned(),
                op: FilterOperator::Contains,
                value: Some("50%_off\\x".to_owned()),
            }],
            ..no_view()
        };
        let text = build_view_query("public", "orders", &orders(), &view, false).expect("built");
        assert!(
            text.contains("\"name\"::text ILIKE $pv$%50\\%\\_off\\\\x%$pv$"),
            "{text}"
        );
    }

    #[test]
    fn not_contains_and_the_prefix_and_suffix_operators_place_wildcards() {
        let view = TableView {
            filters: vec![
                Filter {
                    column: "name".to_owned(),
                    op: FilterOperator::NotContains,
                    value: Some("Ad".to_owned()),
                },
                Filter {
                    column: "name".to_owned(),
                    op: FilterOperator::StartsWith,
                    value: Some("Ad".to_owned()),
                },
                Filter {
                    column: "name".to_owned(),
                    op: FilterOperator::EndsWith,
                    value: Some("a".to_owned()),
                },
            ],
            ..no_view()
        };
        let text = build_view_query("public", "orders", &orders(), &view, false).expect("built");
        assert!(
            text.contains("\"name\"::text NOT ILIKE $pv$%Ad%$pv$"),
            "{text}"
        );
        assert!(text.contains("\"name\"::text ILIKE $pv$Ad%$pv$"), "{text}");
        assert!(text.contains("\"name\"::text ILIKE $pv$%a$pv$"), "{text}");
    }

    #[test]
    fn in_splits_on_commas_trims_and_drops_empties() {
        let view = TableView {
            filters: vec![Filter {
                column: "status".to_owned(),
                op: FilterOperator::In,
                value: Some(" paid, shipped,, ".to_owned()),
            }],
            ..no_view()
        };
        let text = build_view_query("public", "orders", &orders(), &view, false).expect("built");
        assert!(
            text.contains("\"status\"::text = ANY($pv${\"paid\",\"shipped\"}$pv$::text[])"),
            "{text}"
        );
    }

    #[test]
    fn an_empty_in_list_matches_nothing() {
        let view = TableView {
            filters: vec![Filter {
                column: "status".to_owned(),
                op: FilterOperator::In,
                value: Some(" , ".to_owned()),
            }],
            ..no_view()
        };
        let text = build_view_query("public", "orders", &orders(), &view, false).expect("built");
        assert!(text.contains("WHERE false"), "{text}");
        assert!(!text.contains("ANY"), "{text}");
    }

    #[test]
    fn a_raw_where_fragment_is_trimmed_and_parenthesised() {
        let view = TableView {
            filters: vec![Filter {
                column: "status".to_owned(),
                op: FilterOperator::Eq,
                value: Some("paid".to_owned()),
            }],
            where_clause: Some("  total > 10 OR total IS NULL \u{00A0}".to_owned()),
            ..no_view()
        };
        let text = build_view_query("public", "orders", &orders(), &view, false).expect("built");
        assert!(
            text.contains("WHERE \"status\" = $pv$paid$pv$ AND (total > 10 OR total IS NULL)"),
            "{text}"
        );
    }

    #[test]
    fn a_whitespace_only_where_fragment_is_dropped() {
        for fragment in ["", "   ", "\u{FEFF}\u{3000}"] {
            let view = TableView {
                where_clause: Some(fragment.to_owned()),
                ..no_view()
            };
            let text =
                build_view_query("public", "orders", &orders(), &view, false).expect("built");
            assert_eq!(text, "SELECT * FROM \"public\".\"orders\" ORDER BY \"id\"");
        }
    }

    #[test]
    fn search_matches_every_column_with_one_escaped_pattern() {
        let view = TableView {
            search: Some(" ada ".to_owned()),
            ..no_view()
        };
        let text = build_view_query("public", "orders", &orders(), &view, false).expect("built");
        assert!(
            text.contains(
                "(\"id\"::text ILIKE $pv$%ada%$pv$ OR \"status\"::text ILIKE $pv$%ada%$pv$ OR \"name\"::text ILIKE $pv$%ada%$pv$ OR \"created\"::text ILIKE $pv$%ada%$pv$ OR \"total\"::text ILIKE $pv$%ada%$pv$)"
            ),
            "{text}"
        );
    }

    #[test]
    fn search_escapes_wildcards_and_ignores_javascript_whitespace() {
        let view = TableView {
            search: Some("\u{FEFF}50%_\u{FEFF}".to_owned()),
            ..no_view()
        };
        let text = build_view_query("public", "orders", &orders(), &view, false).expect("built");
        assert!(text.contains("$pv$%50\\%\\_%$pv$"), "{text}");
    }

    #[test]
    fn an_explicit_sort_replaces_the_primary_key_order() {
        let view = TableView {
            sort: vec![
                Sort {
                    column: "created".to_owned(),
                    direction: SortDirection::Desc,
                },
                Sort {
                    column: "id".to_owned(),
                    direction: SortDirection::Asc,
                },
            ],
            ..no_view()
        };
        assert_eq!(
            build_view_query("public", "orders", &orders(), &view, false).expect("built"),
            "SELECT * FROM \"public\".\"orders\" ORDER BY \"created\" DESC NULLS LAST, \"id\" ASC NULLS FIRST"
        );
    }

    #[test]
    fn a_table_without_a_primary_key_uses_ctid_and_can_select_it() {
        let heap = RelationShape {
            primary_key: Vec::new(),
            ..orders()
        };
        assert!(uses_ctid(&heap));
        assert_eq!(
            build_view_query("public", "orders", &heap, &no_view(), false).expect("built"),
            "SELECT * FROM \"public\".\"orders\" ORDER BY ctid"
        );
        assert_eq!(
            build_view_query("public", "orders", &heap, &no_view(), true).expect("built"),
            "SELECT *, ctid FROM \"public\".\"orders\" ORDER BY ctid"
        );
    }

    #[test]
    fn a_view_is_not_ordered_unless_asked() {
        let view_shape = RelationShape {
            kind: "v".to_owned(),
            primary_key: Vec::new(),
            ..orders()
        };
        assert!(!uses_ctid(&view_shape));
        assert_eq!(
            build_view_query("public", "v_orders", &view_shape, &no_view(), false).expect("built"),
            "SELECT * FROM \"public\".\"v_orders\""
        );
    }

    #[test]
    fn an_unknown_filter_or_sort_column_is_rejected_before_sql_is_built() {
        let filter_view = TableView {
            filters: vec![Filter {
                column: "nope".to_owned(),
                op: FilterOperator::Eq,
                value: Some("x".to_owned()),
            }],
            ..no_view()
        };
        let error =
            build_view_query("public", "orders", &orders(), &filter_view, false).expect_err("bad");
        assert_eq!(error.message(), "Unknown column \"nope\"");

        let sort_view = TableView {
            sort: vec![Sort {
                column: "nope".to_owned(),
                direction: SortDirection::Asc,
            }],
            ..no_view()
        };
        let error =
            build_view_query("public", "orders", &orders(), &sort_view, false).expect_err("bad");
        assert_eq!(error.message(), "Unknown column \"nope\"");
    }

    #[test]
    fn identifiers_are_quoted_so_a_quote_cannot_break_out() {
        let odd = RelationShape {
            kind: "r".to_owned(),
            columns: vec!["a\"b".to_owned()],
            primary_key: vec!["a\"b".to_owned()],
            estimated_rows: None,
        };
        let view = TableView {
            filters: vec![Filter {
                column: "a\"b".to_owned(),
                op: FilterOperator::Eq,
                value: Some("x".to_owned()),
            }],
            ..no_view()
        };
        assert_eq!(
            build_view_query("public", "odd", &odd, &view, false).expect("built"),
            "SELECT * FROM \"public\".\"odd\" WHERE \"a\"\"b\" = $pv$x$pv$ ORDER BY \"a\"\"b\""
        );
    }

    #[test]
    fn a_value_containing_the_literal_tag_gets_a_longer_tag() {
        let view = TableView {
            filters: vec![Filter {
                column: "name".to_owned(),
                op: FilterOperator::Eq,
                value: Some("a $pv$ b".to_owned()),
            }],
            ..no_view()
        };
        let text = build_view_query("public", "orders", &orders(), &view, false).expect("built");
        assert!(text.contains("= $pv1$a $pv$ b$pv1$"), "{text}");
    }

    #[test]
    fn a_nul_value_is_a_literal_error_and_not_a_database_error() {
        let view = TableView {
            filters: vec![Filter {
                column: "name".to_owned(),
                op: FilterOperator::Eq,
                value: Some("a\0b".to_owned()),
            }],
            ..no_view()
        };
        let error = build_view_query("public", "orders", &orders(), &view, false).expect_err("bad");
        assert!(matches!(error, DataError::Literal(LiteralError::NulByte)));
        assert_eq!(error.message(), "a SQL literal cannot contain a NUL byte");
        assert!(!error.is_pg_error());
    }

    #[test]
    fn request_shapes_deserialize_with_the_reference_names() {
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
        assert_eq!(request.view.filters[0].op, FilterOperator::NotContains);
        assert_eq!(request.view.where_clause.as_deref(), Some("total > 10"));
        assert_eq!(request.view.search.as_deref(), Some("ada"));
    }

    #[test]
    fn an_unknown_filter_operator_or_sort_direction_is_rejected() {
        assert!(serde_json::from_value::<Filter>(json!({ "column": "a", "op": "like" })).is_err());
        assert!(
            serde_json::from_value::<Sort>(json!({ "column": "a", "direction": "up" })).is_err()
        );
        assert!(
            serde_json::from_value::<Sort>(json!({ "column": "a", "direction": "asc" })).is_ok()
        );
    }

    #[test]
    fn the_estimate_shortcut_needs_no_filter_and_more_than_two_million_rows() {
        let mut shape = orders();
        shape.estimated_rows = Some(2_000_000.0);
        assert!(!uses_estimate(&shape));
        shape.estimated_rows = Some(2_000_001.0);
        assert!(uses_estimate(&shape));
        shape.estimated_rows = None;
        assert!(!uses_estimate(&shape));
        shape.estimated_rows = Some(3_000_000.0);
        assert!(uses_estimate(&shape));
    }

    #[test]
    fn estimates_round_like_javascript_math_round() {
        assert_eq!(round_estimate(0.0), 0);
        assert_eq!(round_estimate(0.4), 0);
        assert_eq!(round_estimate(0.5), 1);
        assert_eq!(round_estimate(2_500_000.5), 2_500_001);
        assert_eq!(round_estimate(2_500_000.49), 2_500_000);
    }

    #[test]
    fn a_timeout_returns_the_estimate_only_without_a_filter() {
        let mut shape = orders();
        shape.estimated_rows = Some(3_000_000.0);
        assert_eq!(estimate_count(&shape), Some(3_000_000));
        assert_eq!(estimate_count(&orders()), Some(10));
        shape.estimated_rows = None;
        assert_eq!(estimate_count(&shape), None);
    }
}
