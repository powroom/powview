//! Helpers shared by the data route modules.

use powview_core::pool::Pooled;
use powview_core::store;
use powview_core::types::ConnectionConfig;

use crate::http::error::ApiError;
use crate::http::state::ApiState;

/// Resolves the pool for a saved connection and database, like `poolFor`.
///
/// The reference's server modules throw the `getConnection` message when the
/// id is unknown; that becomes the usual 500 `internal` error here because a
/// server function has no HTTP status of its own.
pub async fn pool_for(
    state: &ApiState,
    connection_id: &str,
    database: &str,
) -> Result<Pooled, ApiError> {
    state
        .pools()
        .pool_for(connection_id, Some(database))
        .await
        .map_err(|error| ApiError::Internal(error.to_string()))
}

/// Loads the saved connection `connection_id` names, like `getConnection`.
/// Unknown ids are 404, like the reference's throw surfaced through the REST
/// shape.
pub async fn connection(connection_id: &str) -> Result<ConnectionConfig, ApiError> {
    let _guard = crate::routes::connections::STORE_LOCK.lock().await;
    let id = connection_id.to_owned();
    crate::routes::connections::store_task(move || store::get_connection(&id)).await
}
