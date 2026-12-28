//! CSV import: `POST /api/import/csv`.
//!
//! The body is the file. The query string says where its rows go. Only signed-in users can import,
//! and the request must come from the page itself.

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use powview_core::config::UploadLimit;
use powview_core::transfer::import_csv::{ImportError, ImportMapping, ImportRequest, import_csv};
use serde::{Deserialize, Serialize};

use crate::http::error::{ApiError, ErrorCode};
use crate::http::extract::{ApiQuery, Flag, json_param};
use crate::http::principal::{SignedInUser, UserRule};
use crate::http::state::ApiState;
use crate::http::upload;
use crate::http::util::{NoStore, no_store};
use crate::http::values::{Identifier, Reference};

/// The `POST /api/import/csv` answer: how many rows were inserted.
#[derive(Debug, Serialize)]
pub(crate) struct ImportAnswer {
    /// The number of rows inserted.
    inserted: u64,
}

/// The rule for CSV import: signed-in users only.
pub(crate) struct CsvImportRule;

impl UserRule for CsvImportRule {
    const SIGN_IN: &'static str = "Sign in, or send the local key, to import CSV.";
    const TOKENS: &'static str =
        "CSV import is for signed-in users only. API tokens cannot import.";
}

/// The query string of `POST /api/import/csv`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ImportQuery {
    /// The id of the saved connection.
    connection: Reference,
    /// The database on that connection.
    database: Identifier,
    /// The schema of the table.
    schema: Identifier,
    /// The table.
    table: Identifier,
    /// `1` when the first record has the names of the columns.
    header: Flag,
    /// `1` to import empty values as NULL.
    null_empty: Flag,
    /// The character between two values.
    delimiter: char,
    /// Which column of the file fills which column of the table, as a JSON array of
    /// `{ column, source }`.
    #[serde(deserialize_with = "json_param")]
    mapping: Vec<ImportMapping>,
}

/// Imports a CSV file into one table, in one transaction.
#[utoipa::path(
    post,
    path = "/api/import/csv",
    tag = "data",
    responses(
        (status = 200, description = "{ inserted: number }"),
        (status = 400, description = "The request or the text encoding is wrong, or PostgreSQL refuses the table or its columns"),
        (status = 413, description = "The file is larger than POWVIEW_MAX_IMPORT_MB"),
        (status = 422, description = "PostgreSQL refuses a row; the message has its line")
    )
)]
pub(crate) async fn import_csv_request(
    State(state): State<ApiState>,
    _: SignedInUser<CsvImportRule>,
    ApiQuery(query): ApiQuery<ImportQuery>,
    body: Body,
) -> Result<NoStore<ImportAnswer>, ApiError> {
    let request = ImportRequest {
        schema: query.schema.into_inner(),
        table: query.table.into_inner(),
        mapping: query.mapping,
        delimiter: delimiter(query.delimiter)?,
        header: query.header.is_on(),
        null_empty: query.null_empty.is_on(),
    };
    let connection = state.connections().get(&query.connection).await?;
    connection.require_writable()?;

    let limit = state.config().import_limit;
    let file = upload::open(body, limit)?;
    let pooled = state
        .pools()
        .pool_for_connection(&connection, Some(&*query.database))
        .await?;
    let inserted = import_csv(pooled.pool(), &request, file)
        .await
        .map_err(|error| import_error(error, limit))?;

    Ok(no_store(ImportAnswer { inserted }))
}

/// The delimiter as the byte it is in the file.
fn delimiter(character: char) -> Result<u8, ApiError> {
    match u8::try_from(character) {
        Ok(byte) if byte.is_ascii() && !matches!(byte, b'"' | b'\r' | b'\n') => Ok(byte),
        _ => Err(ApiError::bad_request(
            "`delimiter` must be one ASCII character, and not a quote or a line break.",
        )),
    }
}

/// A row that PostgreSQL refuses is 422 `import_failed`: the request is right and the file is not.
fn import_error(error: ImportError, limit: UploadLimit) -> ApiError {
    match error {
        ImportError::File(error) => upload::read_error(&error, limit),
        ImportError::Encoding { .. }
        | ImportError::NoColumns
        | ImportError::NoRows
        | ImportError::UnknownColumn { .. }
        | ImportError::FieldCount { .. } => ApiError::bad_request(error.to_string()),
        ImportError::Rows { .. } => ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            ErrorCode::ImportFailed,
            error.to_string(),
        ),
        ImportError::Postgres(error) => error.into(),
    }
}

/// The route. Its handler reads the body up to `POWVIEW_MAX_IMPORT_MB`.
pub fn router() -> Router<ApiState> {
    Router::new().route("/api/import/csv", post(import_csv_request))
}
