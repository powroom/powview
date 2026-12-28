//! Helpers shared by the data route modules.

use powview_core::admin::introspect::DatabaseSetting;
use powview_core::admin::statements::Run;
use powview_core::connections::pool::Pooled;
use powview_core::postgres::PooledConnection;

use crate::http::error::ApiError;
use crate::http::extract::at_most_chars;
use crate::http::state::ApiState;

/// The largest SQL text a query, explain or export request may carry, in
/// characters.
pub(crate) const SQL_MAX_CHARS: usize = 5_000_000;

/// The pool for a database of a saved connection; the connection's own database when `database`
/// is `None`.
///
/// # Errors
/// [`ApiError`] 404 for an unknown connection, 500 `internal` when its tunnel does not work. A
/// tunnel that does not work is not a mistake of the request, so it is not a 400 here.
pub(crate) async fn pool_for(
    state: &ApiState,
    connection_id: &str,
    database: Option<&str>,
) -> Result<Pooled, ApiError> {
    Ok(state.pools().pool_for(connection_id, database).await?)
}

/// A PostgreSQL connection of the pool of a database of a saved connection, for the catalog reads
/// of one request. It goes back to the pool when it is dropped.
///
/// # Errors
/// [`ApiError`] 404 for an unknown connection, 500 `internal` when it cannot be opened.
pub(crate) async fn session_for(
    state: &ApiState,
    connection_id: &str,
    database: Option<&str>,
) -> Result<PooledConnection, ApiError> {
    let pooled = pool_for(state, connection_id, database).await?;
    Ok(pooled.pool().get().await?)
}

/// The run that the body of a database or role change asks for: `dryRun: true` only plans the change and returns the statements.
pub(crate) fn run_of(dry_run: bool) -> Run {
    if dry_run { Run::Preview } else { Run::Execute }
}

/// The settings of a database or role: each name at most 200 characters, each
/// value at most 10,000, and at most `max_items` of them.
///
/// # Errors
/// [`ApiError`] 400 `invalid_request` naming the first setting or count that is out of range.
pub(crate) fn check_settings(
    settings: &[DatabaseSetting],
    max_items: usize,
) -> Result<(), ApiError> {
    for (index, setting) in settings.iter().enumerate() {
        at_most_chars(&format!("settings[{index}].name"), &setting.name, 200)?;
        at_most_chars(&format!("settings[{index}].value"), &setting.value, 10_000)?;
    }
    if settings.len() > max_items {
        return Err(ApiError::bad_request(format!(
            "`settings` can have at most {max_items} items."
        )));
    }
    Ok(())
}
