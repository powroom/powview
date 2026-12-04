//! `/api/connections`: the connection dialog, sidebar and test button.
//!
//! Port of `src/api/connections.functions.ts`, `src/api/validators.ts` and the
//! store/draft/SSH helpers in `src/server/{store,draft-connection,ssh-settings}.server.ts`.
//! The store itself lives in [`powview_core::store`]; this module validates
//! the input exactly like `connectionValidators()`, serializes with the core
//! types (which use the reference's field order) and maps the service errors.
//!
//! Paths:
//!
//! | server function        | method and path                          |
//! |------------------------|------------------------------------------|
//! | `listConnectionsFn`    | `GET    /api/connections`                |
//! | `getConnectionFn`      | `GET    /api/connections/{id}`           |
//! | `createConnectionFn`   | `POST   /api/connections`                |
//! | `updateConnectionFn`   | `PUT    /api/connections/{id}`           |
//! | `deleteConnectionFn`   | `DELETE /api/connections/{id}`           |
//! | `connectedConnectionsFn` | `GET  /api/connections/connected`      |
//! | `disconnectConnectionFn` | `POST /api/connections/{id}/disconnect` |
//! | `touchConnectionFn`    | `POST   /api/connections/{id}/touch`     |
//! | `testConnectionFn`     | `POST   /api/connections/test`           |
//!
//! The id travels in the path, not in a body; every other field keeps the
//! reference's shape. The ids `connected` and `test` are reserved by the two
//! static routes.

use axum::Router;
use axum::body::Body;
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use axum::routing::any;
use powview_core::secret;
use powview_core::store::{self, StoreError};
use serde::Serialize;
use tokio::sync::Mutex;
use utoipa::ToSchema;

use crate::http::error::{ApiError, json_response};
use crate::http::principal::require_browser_user;
use crate::http::state::ApiState;
use crate::http::util::{empty_response, guard_mutation};
use crate::routes::input;

mod body;

pub(crate) use self::body::{ConnectionWriteRequest, TestConnectionRequest};

/// Serializes the store's read-modify-write operations, so two requests cannot
/// lose each other's connection. The reference's module cache gave the same
/// guarantee.
pub(crate) static STORE_LOCK: Mutex<()> = Mutex::const_new(());

/// The `connectionId` body shape (`{ id }`), kept for the OpenAPI document.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct ConnectionIdBody {
    /// The connection id.
    pub id: String,
}

/// The `testConnectionFn` body: an optional saved connection and the input.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct TestConnectionBody {
    /// The saved connection to merge with the input, when editing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// The connection to test.
    pub input: ConnectionInputBody,
}

/// The `connectionInput` schema as the OpenAPI document describes it.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct ConnectionInputBody {
    /// Name shown in the UI; empty falls back to `user@host` on create.
    pub name: String,
    /// Color marker.
    pub color: String,
    /// Database host.
    pub host: String,
    /// Database port.
    pub port: u16,
    /// Database name.
    pub database: String,
    /// Database user.
    pub user: String,
    /// New password; empty/absent keeps the stored one on update.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// Explicitly remove the stored password.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clear_password: Option<bool>,
    /// TLS mode.
    pub ssl: String,
    /// Whether the connection is shown read-only.
    pub read_only: bool,
    /// Production marker; absent on update keeps the stored value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub production: Option<bool>,
    /// How AI agents may use the connection.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ai_access: Option<String>,
    /// SSH tunnel settings; `null` removes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh: Option<serde_json::Value>,
}

/// One `/api/connections` request.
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
        .strip_prefix("/api/connections")
        .unwrap_or(uri.path());
    let Some(decoded) = crate::http::util::decode_path(tail) else {
        return Ok(empty_response(StatusCode::BAD_REQUEST));
    };
    let path = decoded.trim_matches('/');
    let segments: Vec<&str> = if path.is_empty() {
        Vec::new()
    } else {
        path.split('/').collect()
    };
    match (method.as_str(), segments.as_slice()) {
        ("GET", []) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            list().await
        }
        ("POST", []) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            create(headers, body).await
        }
        ("GET", ["connected"]) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            connected(state)
        }
        ("POST", ["test"]) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            test(state, headers, body).await
        }
        ("GET", [id]) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            get(id).await
        }
        ("PUT", [id]) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            update(state, id, headers, body).await
        }
        ("DELETE", [id]) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            delete(state, id).await
        }
        ("POST", [id, "disconnect"]) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            disconnect(state, id).await
        }
        ("POST", [id, "touch"]) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            touch(id).await
        }
        _ => {
            // A known shape with an unknown method is a 405; anything else is
            // the reference's unknown-endpoint 404.
            match segments.as_slice() {
                [] => Err(ApiError::method_not_allowed(&["GET", "POST"])),
                ["connected"] => Err(ApiError::method_not_allowed(&["GET"])),
                ["test"] => Err(ApiError::method_not_allowed(&["POST"])),
                [_] => Err(ApiError::method_not_allowed(&["GET", "PUT", "DELETE"])),
                [_, "disconnect" | "touch"] => Err(ApiError::method_not_allowed(&["POST"])),
                _ => Err(ApiError::not_found("No such connection endpoint.")),
            }
        }
    }
}

/// `GET /api/connections` → `ConnectionInfo[]`, newest use first.
#[utoipa::path(
    get,
    path = "/api/connections",
    tag = "connections",
    responses(
        (status = 200, description = "The saved connections, newest use first"),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn list() -> Result<Response, ApiError> {
    let _guard = STORE_LOCK.lock().await;
    let connections = store_task(store::list_connections).await?;
    let infos: Vec<_> = connections.iter().map(store::to_info).collect();
    json_response(&infos, StatusCode::OK)
}

/// `GET /api/connections/{id}` → `ConnectionInfo`.
#[utoipa::path(
    get,
    path = "/api/connections/{id}",
    tag = "connections",
    params(("id" = String, Path, description = "The connection id")),
    responses(
        (status = 200, description = "The connection"),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
        (status = 404, description = "No such connection", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn get(id: &str) -> Result<Response, ApiError> {
    let _guard = STORE_LOCK.lock().await;
    let id = id.to_owned();
    let connection = store_task(move || store::get_connection(&id)).await?;
    json_response(&store::to_info(&connection), StatusCode::OK)
}

/// `POST /api/connections` with the `connectionInput` body → `ConnectionInfo`.
#[utoipa::path(
    post,
    path = "/api/connections",
    tag = "connections",
    request_body = ConnectionInputBody,
    responses(
        (status = 200, description = "The created connection"),
        (status = 400, description = "Invalid input", body = crate::http::error::ErrorBody),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn create(headers: &HeaderMap, body: Body) -> Result<Response, ApiError> {
    let ConnectionWriteRequest(input) = input::read_json_body(headers, body).await?;
    let _guard = STORE_LOCK.lock().await;
    let connection = store_task(move || store::create_connection(input)).await?;
    json_response(&store::to_info(&connection), StatusCode::OK)
}

/// `PUT /api/connections/{id}` with the `connectionInput` body → `ConnectionInfo`.
///
/// The pools and SSH tunnel are closed after a successful save, like
/// `updateConnectionFn`.
#[utoipa::path(
    put,
    path = "/api/connections/{id}",
    tag = "connections",
    params(("id" = String, Path, description = "The connection id")),
    request_body = ConnectionInputBody,
    responses(
        (status = 200, description = "The updated connection"),
        (status = 400, description = "Invalid input", body = crate::http::error::ErrorBody),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
        (status = 404, description = "No such connection", body = crate::http::error::ErrorBody),
        (status = 409, description = "The connection is managed by powview.yaml", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn update(
    state: ApiState,
    id: &str,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let ConnectionWriteRequest(input) = input::read_json_body(headers, body).await?;
    let id = id.to_owned();
    let close_id = id.clone();
    let connection = {
        let _guard = STORE_LOCK.lock().await;
        store_task(move || store::update_connection(&id, input)).await?
    };
    state.pools().close_pools(&close_id).await;
    json_response(&store::to_info(&connection), StatusCode::OK)
}

/// `DELETE /api/connections/{id}` → `{ ok: true }`.
///
/// The pools and SSH tunnel close first, like `deleteConnectionFn`.
#[utoipa::path(
    delete,
    path = "/api/connections/{id}",
    tag = "connections",
    params(("id" = String, Path, description = "The connection id")),
    responses(
        (status = 200, description = "The connection was deleted", body = crate::routes::auth::OkResponse),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
        (status = 404, description = "No such connection", body = crate::http::error::ErrorBody),
        (status = 409, description = "The connection is managed by powview.yaml", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn delete(state: ApiState, id: &str) -> Result<Response, ApiError> {
    state.pools().close_pools(id).await;
    let id = id.to_owned();
    let _guard = STORE_LOCK.lock().await;
    store_task(move || store::delete_connection(&id)).await?;
    json_response(
        &crate::routes::auth::OkResponse { ok: true },
        StatusCode::OK,
    )
}

/// `GET /api/connections/connected` → the ids with a pool or tunnel.
#[utoipa::path(
    get,
    path = "/api/connections/connected",
    tag = "connections",
    responses(
        (status = 200, description = "Ids of the connections that are open now"),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) fn connected(state: ApiState) -> Result<Response, ApiError> {
    json_response(&state.pools().connected_ids(), StatusCode::OK)
}

/// `POST /api/connections/{id}/disconnect` → `{ ok: true }`.
#[utoipa::path(
    post,
    path = "/api/connections/{id}/disconnect",
    tag = "connections",
    params(("id" = String, Path, description = "The connection id")),
    responses(
        (status = 200, description = "The connections were closed", body = crate::routes::auth::OkResponse),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
        (status = 404, description = "No such connection", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn disconnect(state: ApiState, id: &str) -> Result<Response, ApiError> {
    {
        let _guard = STORE_LOCK.lock().await;
        let id = id.to_owned();
        store_task(move || store::get_connection(&id)).await?;
    }
    state.pools().close_pools(id).await;
    json_response(
        &crate::routes::auth::OkResponse { ok: true },
        StatusCode::OK,
    )
}

/// `POST /api/connections/{id}/touch` → `{ ok: true }`.
#[utoipa::path(
    post,
    path = "/api/connections/{id}/touch",
    tag = "connections",
    params(("id" = String, Path, description = "The connection id")),
    responses(
        (status = 200, description = "The last-used time was updated", body = crate::routes::auth::OkResponse),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn touch(id: &str) -> Result<Response, ApiError> {
    let _guard = STORE_LOCK.lock().await;
    let id = id.to_owned();
    store_task(move || store::touch_connection(&id)).await?;
    json_response(
        &crate::routes::auth::OkResponse { ok: true },
        StatusCode::OK,
    )
}

/// `POST /api/connections/test` `{ id?, input }` → `TestConnectionResult`.
///
/// This is the app's own test, so the SSH host key seen during the test is
/// returned too. A missing saved id is ignored (the draft has no stored
/// password), exactly like `draftFor`'s `.catch(() => null)`.
#[utoipa::path(
    post,
    path = "/api/connections/test",
    tag = "connections",
    request_body = TestConnectionBody,
    responses(
        (status = 200, description = "The test result; a failed test is still 200"),
        (status = 400, description = "Invalid input", body = crate::http::error::ErrorBody),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn test(
    state: ApiState,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let TestConnectionRequest { id, input } = input::read_json_body(headers, body).await?;
    let saved = match id {
        Some(id) => {
            let _guard = STORE_LOCK.lock().await;
            // draftFor catches every error here: the draft simply has no
            // stored secret to reuse.
            store_task(move || store::get_connection(&id)).await.ok()
        }
        None => None,
    };
    // `draftFor` sits outside the reference handler's try/catch: a missing SSH
    // secret or a failed encryption fails the whole request (500), while the
    // tunnel and the database test itself are result values.
    if let Err(error) =
        powview_core::draft::draft_connection(saved.as_ref(), &input, secret::encrypt_secret)
    {
        return Err(ApiError::Internal(error.to_string()));
    }
    let result = powview_core::draft::test_draft_connection(
        state.tunnels(),
        saved.as_ref(),
        &input,
        secret::encrypt_secret,
    )
    .await;
    json_response(&result, StatusCode::OK)
}

/// Runs one blocking store operation on the blocking pool.
pub(crate) async fn store_task<T, F>(task: F) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, StoreError> + Send + 'static,
{
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|error| ApiError::Internal(format!("connection store task failed: {error}")))?
        .map_err(store_error)
}

/// The reference's store errors: a missing connection is a 404, a managed one
/// a 409, anything else a 500.
pub(crate) fn store_error(error: StoreError) -> ApiError {
    match error {
        error @ (StoreError::ConnectionNotFound | StoreError::ConnectionMissing) => {
            ApiError::not_found(error.to_string())
        }
        StoreError::Managed => ApiError::Managed,
        other => ApiError::Internal(other.to_string()),
    }
}

/// The group's routes.
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/connections", any(handle))
        .route("/api/connections/", any(handle))
        .route("/api/connections/{id}", any(handle))
        .route("/api/connections/{id}/disconnect", any(handle))
        .route("/api/connections/{id}/touch", any(handle))
}
