//! The restore route: `POST /api/import/restore`. The raw backup is the body. It is received into
//! the job's file, then the restore is queued.

use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;
use powview_core::config::UploadLimit;
use powview_core::transfer::format::BackupFormat;
use powview_core::transfer::jobs::{BegunRestore, RestoreJobInput};
use powview_core::transfer::restore::{
    PgTool, RestoreParams, predates_transaction_timeout, require_tool, tool_for,
};
use powview_core::transfer::run::LocateError;
use powview_core::transfer::upload::receive_upload;
use serde::Deserialize;
use tokio::io::AsyncRead;

use crate::http::error::{ApiError, ErrorCode};
use crate::http::extract::{ApiQuery, Flag};
use crate::http::principal::{SignedInUser, UserRule};
use crate::http::state::ApiState;
use crate::http::upload;
use crate::http::util::{NoStore, no_store, run_to_end};
use crate::http::values::{Identifier, Reference};
use crate::routes::jobs::{JOB_NOT_FOUND, JobReply};

/// The longest connection id or name, in characters.
const CONNECTION_MAX_CHARS: usize = 200;

/// The rule for the restore: signed-in users only.
pub(crate) struct RestoreRule;

impl UserRule for RestoreRule {
    const SIGN_IN: &'static str = "Sign in, or send the local key, to restore a database.";
    const TOKENS: &'static str = "Restore is for signed-in users only. API tokens cannot restore.";
}

/// The `POST /api/import/restore` query string. The raw backup is the body.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RestoreQuery {
    /// The saved connection id.
    connection: String,
    /// The database to restore into; any database on that connection.
    database: String,
    /// The file format, which must match the file's first bytes.
    format: BackupFormat,
    /// `1` runs the restore in one transaction.
    atomic: Flag,
    /// `1` runs `pg_restore --clean --if-exists` (custom files only).
    clean: Flag,
}

impl RestoreQuery {
    /// Applies the value rules: the connection id is not empty and at most 200
    /// characters, the database is a name of at most 63 bytes, and `clean` is only
    /// for custom files.
    ///
    /// # Errors
    /// [`ApiError`] 400 `invalid_request` naming the rule that failed.
    fn validate(self) -> Result<RestoreParams, ApiError> {
        let connection = Reference::parse("connection", &self.connection)?.into_inner();
        if connection.chars().count() > CONNECTION_MAX_CHARS {
            return Err(ApiError::bad_request(format!(
                "`connection` must be at most {CONNECTION_MAX_CHARS} characters."
            )));
        }
        let database = Identifier::parse("database", &self.database)?.into_inner();
        let clean = self.clean.is_on();
        if clean && self.format != BackupFormat::Custom {
            return Err(ApiError::bad_request(
                "`clean` only applies to pg_dump custom files.",
            ));
        }
        Ok(RestoreParams {
            connection,
            database,
            format: self.format,
            atomic: self.atomic.is_on(),
            clean,
        })
    }
}

/// `POST /api/import/restore` → 202 `{ job }` once the upload is queued.
pub(crate) async fn restore(
    State(state): State<ApiState>,
    _: SignedInUser<RestoreRule>,
    ApiQuery(query): ApiQuery<RestoreQuery>,
    body: Body,
) -> Result<(StatusCode, NoStore<JobReply>), ApiError> {
    let params = query.validate()?;
    let connection = state.connections().get(&params.connection).await?;
    connection.require_writable()?;
    let limit = state.config().restore_limit;
    // A declared size over the limit is refused here, before a job exists.
    let reader = upload::open(body, limit)?;
    let pooled = state
        .pools()
        .pool_for_connection(&connection, Some(&params.database))
        .await?;
    let predates_timeout = predates_transaction_timeout(pooled.pool()).await?;
    let format = params.format;
    let drop_timeout = predates_timeout && format != BackupFormat::Custom;
    let tools = &state.config().pg_tools;
    let binary = require_tool(tool_for(format), tools).map_err(tool_error)?;
    let psql = if predates_timeout && format == BackupFormat::Custom {
        Some(require_tool(PgTool::Psql, tools).map_err(tool_error)?)
    } else {
        None
    };
    let input = RestoreJobInput {
        connection,
        params,
        binary,
        psql,
    };
    // The job record and the upload run on one task of their own. A client that disconnects
    // then ends the upload with an error, and the job is marked failed instead of staying
    // uploading.
    run_to_end(state.tasks(), async move {
        let jobs = state.jobs().clone();
        let begun = jobs
            .begin_restore(input)
            .await
            .map_err(ApiError::internal)?;
        finish_upload(state, reader, begun, format, limit, drop_timeout).await
    })
    .await?
}

/// Receives the request body into the job's file, then queues the restore.
async fn finish_upload<R>(
    state: ApiState,
    reader: R,
    begun: BegunRestore,
    format: BackupFormat,
    limit: UploadLimit,
    drop_timeout: bool,
) -> Result<(StatusCode, NoStore<JobReply>), ApiError>
where
    R: AsyncRead + Unpin,
{
    let id = begun.job.id.clone();
    let received = receive_upload(reader, &begun.file, format, drop_timeout, &begun.cancel).await;
    let size = match received {
        Ok(size) => size,
        Err(error) => {
            let failure = upload::failure(error, limit);
            record_upload_failure(&state, &id, &failure.to_string()).await;
            return Err(failure);
        }
    };
    let job = match state.jobs().upload_complete(&id, size).await {
        Ok(job) => job,
        Err(error) => {
            record_upload_failure(&state, &id, &error.to_string()).await;
            return Err(ApiError::internal(error));
        }
    };
    // The record is gone when the job was removed while its upload arrived. Nothing is queued,
    // so the answer is the same not-found as the other job routes.
    let Some(job) = job else {
        return Err(ApiError::not_found(JOB_NOT_FOUND));
    };
    Ok((StatusCode::ACCEPTED, no_store(JobReply { job })))
}

/// Records a failed upload on its job. The request already fails with its own
/// error, so a store error here is logged with the job id and the error.
async fn record_upload_failure(state: &ApiState, id: &str, message: &str) {
    if let Err(error) = state.jobs().upload_failed(id, message).await {
        tracing::error!(
            "[powview] could not record the failed upload of job {id} ({message}): {error}"
        );
    }
}

fn tool_error(error: LocateError) -> ApiError {
    ApiError::new(
        StatusCode::NOT_IMPLEMENTED,
        ErrorCode::PgToolsMissing,
        error.message(),
    )
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn restore_query(value: Value) -> Result<RestoreParams, ApiError> {
        serde_json::from_value::<RestoreQuery>(value)
            .expect("the wire shape parses")
            .validate()
    }

    fn message(error: ApiError) -> String {
        error.to_string()
    }

    #[test]
    fn restore_query_checks_the_clean_flag_and_names() {
        let params = restore_query(json!({
            "connection": " c1 ", "database": "shop", "format": "custom", "atomic": "1", "clean": "1"
        }))
        .expect("valid");
        assert_eq!(params.connection, " c1 ");
        assert!(params.atomic && params.clean);
        assert_eq!(params.format, BackupFormat::Custom);

        assert_eq!(
            message(
                restore_query(json!({
                    "connection": "c1", "database": "shop", "format": "sql", "atomic": "0", "clean": "1"
                }))
                .expect_err("clean on plain sql")
            ),
            "`clean` only applies to pg_dump custom files."
        );
        assert_eq!(
            message(
                restore_query(json!({
                    "connection": "c1", "database": "", "format": "sql", "atomic": "0", "clean": "0"
                }))
                .expect_err("empty database")
            ),
            "`database` must not be empty."
        );
        assert!(
            serde_json::from_value::<RestoreQuery>(json!({
                "connection": "c1", "database": "shop", "format": "sql", "atomic": "2", "clean": "0"
            }))
            .is_err()
        );
    }
}
