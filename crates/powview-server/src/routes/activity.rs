//! `/api/activity`: the running-queries panel.
//!
//! Port of `src/api/activity.functions.ts` (`listActivityFn`, `signalBackendFn`)
//! and `src/server/activity.server.ts`. Listing is in
//! [`powview_core::activity`]; cancelling or terminating a backend runs one
//! PostgreSQL call here because the core module only covers the read half.
//!
//! Paths:
//!
//! | server function    | method and path                         |
//! |--------------------|-----------------------------------------|
//! | `listActivityFn`   | `GET  /api/activity?connectionId=&database=&allDatabases=` |
//! | `signalBackendFn`  | `POST /api/activity/signal`             |
//!
//! The GET input is the server function's data object, one query parameter per
//! field; `allDatabases` is the literal `true` or `false`.

use axum::Router;
use axum::body::Body;
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use axum::routing::any;
use powview_core::activity;
use powview_core::store::{self, StoreError};
use serde::Serialize;
use utoipa::ToSchema;

use crate::http::error::{ApiError, json_response};
use crate::http::principal::UNAUTHENTICATED_MESSAGE;
use crate::http::state::ApiState;
use crate::http::util::{empty_response, guard_mutation, query_param, read_json};
use crate::routes::zod;

/// The `listActivityFn` input.
#[derive(Debug)]
struct ListActivityInput {
    connection_id: String,
    database: String,
    all_databases: bool,
}

/// The `signalBackendFn` body.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SignalBackendBody {
    /// The connection id.
    pub connection_id: String,
    /// The database whose `pg_stat_activity` the pid belongs to.
    pub database: String,
    /// The backend process id.
    pub pid: i64,
    /// `cancel` or `terminate`.
    pub action: String,
}

/// One `/api/activity` request.
pub(crate) async fn handle(
    State(state): State<ApiState>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Response {
    match route(state, &uri, &method, &headers, body).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn route(
    state: ApiState,
    uri: &axum::http::Uri,
    method: &Method,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let tail = uri
        .path()
        .strip_prefix("/api/activity")
        .unwrap_or(uri.path());
    let Some(decoded) = crate::http::util::decode_path(tail) else {
        return Ok(empty_response(StatusCode::BAD_REQUEST));
    };
    match decoded.trim_matches('/') {
        "" => {
            if *method != Method::GET {
                return Err(ApiError::method_not_allowed(&["GET"]));
            }
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            list(state, uri).await
        }
        "signal" => {
            if *method != Method::POST {
                return Err(ApiError::method_not_allowed(&["POST"]));
            }
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            signal(state, headers, body).await
        }
        _ => Err(ApiError::not_found("No such activity endpoint.")),
    }
}

/// Requires a resolved principal after the endpoint and mutation checks.
async fn require_auth(state: &ApiState, headers: &HeaderMap) -> Result<(), ApiError> {
    match crate::http::principal::authenticate_parts(headers, false, state).await? {
        // The reference's browser gate checks the session cookie only: an
        // API token is not a credential here, whatever its scope.
        Some(powview_core::token::Principal::User { .. }) => Ok(()),
        Some(_) | None => Err(ApiError::unauthenticated(UNAUTHENTICATED_MESSAGE)),
    }
}

/// `GET /api/activity` → `ActivityRow[]`.
#[utoipa::path(
    get,
    path = "/api/activity",
    tag = "activity",
    params(
        ("connectionId" = String, Query, description = "The connection id"),
        ("database" = String, Query, description = "The database to scope to"),
        ("allDatabases" = bool, Query, description = "List every database instead of one"),
    ),
    responses(
        (status = 200, description = "The client backends, active ones first"),
        (status = 400, description = "Invalid query parameters", body = crate::http::error::ErrorBody),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
        (status = 404, description = "No such connection", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn list(state: ApiState, uri: &axum::http::Uri) -> Result<Response, ApiError> {
    let input = list_input_from_query(uri)?;
    let pooled = state
        .pools()
        .pool_for(&input.connection_id, Some(&input.database))
        .await
        .map_err(pool_error)?;
    let rows = activity::list_activity(pooled.pool(), &input.database, input.all_databases)
        .await
        .map_err(|error| ApiError::Internal(error.to_string()))?;
    json_response(&rows, StatusCode::OK)
}

/// `POST /api/activity/signal` `{ connectionId, database, pid, action }`.
#[utoipa::path(
    post,
    path = "/api/activity/signal",
    tag = "activity",
    request_body = SignalBackendBody,
    responses(
        (status = 204, description = "The backend was cancelled or terminated"),
        (status = 400, description = "Invalid input", body = crate::http::error::ErrorBody),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
        (status = 404, description = "No such connection", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn signal(
    state: ApiState,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let value = read_json(headers, body).await?;
    let signal = signal_from_json(&value)?;
    let connection = {
        let id = signal.connection_id.clone();
        tokio::task::spawn_blocking(move || store::get_connection(&id))
            .await
            .map_err(|error| ApiError::Internal(format!("connection store task failed: {error}")))?
            .map_err(store_error)?
    };
    if connection.read_only {
        return Err(ApiError::Internal(
            "This connection is read-only.".to_owned(),
        ));
    }
    let pooled = state
        .pools()
        .pool_for(&signal.connection_id, Some(&signal.database))
        .await
        .map_err(pool_error)?;
    let function = if signal.action == "cancel" {
        "pg_cancel_backend"
    } else {
        "pg_terminate_backend"
    };
    let sql = format!("SELECT {function}($1::int) AS ok");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(signal.pid)
        .fetch_one(pooled.pool())
        .await
        .map_err(|error| ApiError::Internal(powview_core::pg_error::to_error_message(&error)))?;
    use sqlx::Row;
    let ok: Option<bool> = row.try_get("ok").map_err(|error| {
        ApiError::Internal(format!("could not read the backend signal result: {error}"))
    })?;
    if ok != Some(true) {
        return Err(ApiError::Internal(
            "The query had already finished, or you are not allowed to stop it.".to_owned(),
        ));
    }
    Ok(empty_response(StatusCode::NO_CONTENT))
}

/// The `listActivity` schema from the query string.
fn list_input_from_query(uri: &axum::http::Uri) -> Result<ListActivityInput, ApiError> {
    let mut object = serde_json::Map::new();
    if let Some(value) = query_param(uri, "connectionId") {
        object.insert("connectionId".to_owned(), serde_json::Value::String(value));
    }
    if let Some(value) = query_param(uri, "database") {
        object.insert("database".to_owned(), serde_json::Value::String(value));
    }
    if let Some(value) = query_param(uri, "allDatabases") {
        let value = match value.as_str() {
            "true" => serde_json::Value::Bool(true),
            "false" => serde_json::Value::Bool(false),
            other => serde_json::Value::String(other.to_owned()),
        };
        object.insert("allDatabases".to_owned(), value);
    }
    let value = serde_json::Value::Object(object);
    let object = zod::object(&value, "")?;
    Ok(ListActivityInput {
        connection_id: zod::string(object, "connectionId", "")?.to_owned(),
        database: zod::string(object, "database", "")?.to_owned(),
        all_databases: zod::boolean(object, "allDatabases", "")?,
    })
}

/// The `signalBackend` schema.
fn signal_from_json(value: &serde_json::Value) -> Result<SignalBackendInput, ApiError> {
    let object = zod::object(value, "")?;
    let connection_id = zod::string(object, "connectionId", "")?.to_owned();
    let database = zod::string(object, "database", "")?.to_owned();
    let pid = match object.get("pid") {
        Some(value) => zod::positive_integer(value, "pid")?,
        None => {
            return Err(ApiError::bad_request(
                "pid: Invalid input: expected number, received undefined",
            ));
        }
    };
    let action = zod::enum_field(object, "action", &["cancel", "terminate"], "")?.to_owned();
    Ok(SignalBackendInput {
        connection_id,
        database,
        pid,
        action,
    })
}

/// The validated `signalBackend` input.
#[derive(Debug)]
struct SignalBackendInput {
    connection_id: String,
    database: String,
    pid: i64,
    action: String,
}

/// The reference's store errors: a missing connection is a 404.
fn store_error(error: StoreError) -> ApiError {
    match error {
        error @ (StoreError::ConnectionNotFound | StoreError::ConnectionMissing) => {
            ApiError::not_found(error.to_string())
        }
        StoreError::Managed => ApiError::Managed,
        other => ApiError::Internal(other.to_string()),
    }
}

/// Pool failures keep the reference's message; a missing connection is a 404.
pub(crate) fn pool_error(error: powview_core::pool::PoolError) -> ApiError {
    match error {
        powview_core::pool::PoolError::Store(error) => store_error(error),
        other => ApiError::Internal(other.to_string()),
    }
}

/// The group's routes. The splat keeps the JSON 404 for unknown actions.
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/activity", any(handle))
        .route("/api/activity/", any(handle))
        .route("/api/activity/{*splat}", any(handle))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn uri(query: &str) -> axum::http::Uri {
        format!("http://localhost/api/activity?{query}")
            .parse()
            .expect("uri")
    }

    #[test]
    fn query_values_are_typed_like_the_server_function_data() {
        let input = list_input_from_query(&uri("connectionId=c&database=d&allDatabases=true"))
            .expect("valid");
        assert_eq!(input.connection_id, "c");
        assert!(input.all_databases);

        assert_eq!(
            list_input_from_query(&uri("connectionId=c&database=d"))
                .expect_err("missing")
                .to_string(),
            "allDatabases: Invalid input: expected boolean, received undefined"
        );
        assert_eq!(
            list_input_from_query(&uri("connectionId=c&database=d&allDatabases=1"))
                .expect_err("string")
                .to_string(),
            "allDatabases: Invalid input: expected boolean, received string"
        );
    }

    #[test]
    fn signal_messages_match_the_reference() {
        assert_eq!(
            signal_from_json(
                &json!({ "connectionId": "c", "database": "d", "pid": 0, "action": "cancel" })
            )
            .expect_err("zero")
            .to_string(),
            "pid: Too small: expected number to be >0"
        );
        assert_eq!(
            signal_from_json(
                &json!({ "connectionId": "c", "database": "d", "pid": 1, "action": "kill" })
            )
            .expect_err("action")
            .to_string(),
            "action: Invalid option: expected one of \"cancel\"|\"terminate\""
        );
    }
}
