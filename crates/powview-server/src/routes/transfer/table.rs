//! The whole-table export route: `GET /api/export/table` streams one table as a file, as the
//! grid's export and the CLI's `export` both use it.

use axum::body::Body;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::{StreamExt, TryStreamExt, stream};
use powview_core::connections::store::match_reference;
use powview_core::postgres::{PgError, Pool};
use powview_core::query::view::{Filter, RowFilter, Sort, TableView, ViewError};
use powview_core::transfer::export::{
    self, TableExportFormat, TableExportRequest, export_file_name,
};
use serde::Deserialize;

use crate::http::error::{ApiError, ErrorCode};
use crate::http::extract::{ApiQuery, empty_as_none, optional_json};
use crate::http::principal::{SignedInUser, UserRule};
use crate::http::state::ApiState;
use crate::http::values::{Identifier, Reference};

/// The longest `where` fragment of a table export, in characters.
const WHERE_MAX_CHARS: usize = 10_000;
/// The longest `q` search of a table export, in characters.
const SEARCH_MAX_CHARS: usize = 1_000;
/// The most filters a table export takes.
const FILTERS_MAX_ITEMS: usize = 100;
/// The most sort columns a table export takes.
const SORT_MAX_ITEMS: usize = 20;

/// The rule for the whole-table export: a signed-in user, and not an agent.
pub(crate) struct TableExportRule;

impl UserRule for TableExportRule {
    const SIGN_IN: &'static str = "Sign in, or send the local key.";
    const TOKENS: &'static str = "API tokens and AI agents cannot export whole tables. Sign in to pow/view, or use the local key.";
}

/// The `GET /api/export/table` query string.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TableExportQuery {
    /// The connection id or its exact name.
    connection: String,
    /// The database; omitted means the connection's own database.
    #[serde(default)]
    database: Option<Identifier>,
    /// Schema of the table.
    schema: String,
    /// Name of the table.
    table: String,
    /// `csv`, `json`, `ndjson` or `sql`.
    format: TableExportFormat,
    /// A raw SQL fragment, as the grid's WHERE box.
    #[serde(rename = "where", default, deserialize_with = "empty_as_none")]
    where_clause: Option<String>,
    /// The grid's search text.
    #[serde(rename = "q", default, deserialize_with = "empty_as_none")]
    search: Option<String>,
    /// The grid's filters, as a JSON array.
    #[serde(default, deserialize_with = "optional_json")]
    filters: Option<Vec<Filter>>,
    /// The grid's sort columns, as a JSON array.
    #[serde(default, deserialize_with = "optional_json")]
    sort: Option<Vec<Sort>>,
}

/// A table export request after its value rules.
#[derive(Debug)]
struct ValidTableExport {
    connection: String,
    database: Option<String>,
    request: TableExportRequest,
}

impl TableExportQuery {
    /// Applies the value rules: the names are not empty and are used as sent, the
    /// `where` fragment is at most 10,000 characters, `q` at most 1,000, and the
    /// filters and sorts are capped at 100 and 20.
    ///
    /// # Errors
    /// [`ApiError`] 400 `invalid_request` naming the rule that failed.
    fn validate(self) -> Result<ValidTableExport, ApiError> {
        let connection = Reference::parse("connection", &self.connection)?.into_inner();
        let schema = Identifier::parse("schema", &self.schema)?.into_inner();
        let table = Identifier::parse("table", &self.table)?.into_inner();
        if let Some(text) = &self.where_clause
            && text.chars().count() > WHERE_MAX_CHARS
        {
            return Err(ApiError::bad_request(format!(
                "`where` must be {WHERE_MAX_CHARS} characters or fewer."
            )));
        }
        if let Some(text) = &self.search
            && text.chars().count() > SEARCH_MAX_CHARS
        {
            return Err(ApiError::bad_request(format!(
                "`q` must be {SEARCH_MAX_CHARS} characters or fewer."
            )));
        }
        let filters = self.filters.unwrap_or_default();
        if filters.len() > FILTERS_MAX_ITEMS {
            return Err(ApiError::bad_request(format!(
                "`filters` can have at most {FILTERS_MAX_ITEMS} items."
            )));
        }
        let sort = self.sort.unwrap_or_default();
        if sort.len() > SORT_MAX_ITEMS {
            return Err(ApiError::bad_request(format!(
                "`sort` can have at most {SORT_MAX_ITEMS} items."
            )));
        }
        Ok(ValidTableExport {
            connection,
            database: self.database.map(Identifier::into_inner),
            request: TableExportRequest {
                schema,
                table,
                format: self.format,
                view: TableView {
                    rows: RowFilter {
                        filters,
                        where_clause: self.where_clause,
                        search: self.search,
                    },
                    sort,
                },
            },
        })
    }
}

/// `GET /api/export/table` streams one table as a file. A `HEAD` request gets the same headers, and
/// axum sends it without a body.
pub(crate) async fn export_table(
    State(state): State<ApiState>,
    _: SignedInUser<TableExportRule>,
    ApiQuery(query): ApiQuery<TableExportQuery>,
) -> Result<Response, ApiError> {
    let query = query.validate()?;
    let connections = state.connections().list().await?;
    let connection = match_reference(&connections, &query.connection)?.clone();
    let database = query
        .database
        .clone()
        .unwrap_or_else(|| connection.database.clone());
    let pooled = state
        .pools()
        .pool_for_connection(&connection, Some(&database))
        .await?;
    stream_table(pooled.pool(), query.request).await
}

/// Streams a table export as a file. The first piece is read before the answer is sent, so a query
/// that PostgreSQL refuses is an error answer and not a broken file. A failure after that ends the
/// body early, which the browser reports as a broken download.
async fn stream_table(pool: &Pool, request: TableExportRequest) -> Result<Response, ApiError> {
    let mut export = export::export_table(pool, &request)
        .await
        .map_err(export_failure)?;
    let first = export.next_chunk().await.map_err(query_failed)?;
    let rest = stream::try_unfold(export, |mut export| async move {
        Ok::<_, PgError>(export.next_chunk().await?.map(|chunk| (chunk, export)))
    });
    let name = export_file_name(&request.table, request.format.ext());
    let headers = [
        (
            header::CONTENT_TYPE,
            request.format.content_type().to_owned(),
        ),
        (
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{name}\""),
        ),
        (header::CACHE_CONTROL, "no-store".to_owned()),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
    ];
    let pieces = stream::iter(first.map(Ok))
        .chain(rest)
        .inspect_err(move |error| {
            tracing::error!("[powview] the export of {} failed: {error}", request.table);
        });
    Ok((headers, Body::from_stream(pieces)).into_response())
}

/// A failure before the answer. A refusal by PostgreSQL is 400 `query_failed`, as the export
/// documents it; every other failure maps as the error type maps it.
fn export_failure(error: ViewError) -> ApiError {
    match error {
        ViewError::Postgres(error) => query_failed(error),
        error => error.into(),
    }
}

/// A refusal by PostgreSQL is 400 `query_failed`; any other failure maps as [`PgError`] maps it.
fn query_failed(error: PgError) -> ApiError {
    if error.server().is_some() {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::QueryFailed,
            error.to_string(),
        )
    } else {
        error.into()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn table_query_treats_empty_free_text_as_absent_and_keeps_spaces() {
        let query: TableExportQuery = serde_json::from_value(json!({
            "connection": "c1", "schema": "public", "table": "orders", "format": "csv",
            "where": "  ", "q": "", "database": " ", "filters": "", "sort": "[]"
        }))
        .expect("parses");
        let valid = query.validate().expect("valid");
        assert_eq!(valid.database.as_deref(), Some(" "));
        assert_eq!(valid.request.view.rows.where_clause.as_deref(), Some("  "));
        assert_eq!(valid.request.view.rows.search, None);
        assert!(valid.request.view.rows.filters.is_empty());
        assert!(valid.request.view.sort.is_empty());
    }
}
