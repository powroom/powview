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
use powview_core::types::{
    AiAccess, CONNECTION_COLORS, ConnectionColor, ConnectionInput, SshAuth, SshInput,
    SshInputUpdate, SslMode,
};
use serde::Serialize;
use tokio::sync::Mutex;
use utoipa::ToSchema;

use crate::http::error::{ApiError, json_response};
use crate::http::principal::UNAUTHENTICATED_MESSAGE;
use crate::http::state::ApiState;
use crate::http::util::{empty_response, guard_mutation, read_json};
use crate::routes::zod;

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
            require_auth(&state, headers).await?;
            list().await
        }
        ("POST", []) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            create(headers, body).await
        }
        ("GET", ["connected"]) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            connected(state)
        }
        ("POST", ["test"]) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            test(state, headers, body).await
        }
        ("GET", [id]) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            get(id).await
        }
        ("PUT", [id]) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            update(state, id, headers, body).await
        }
        ("DELETE", [id]) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            delete(state, id).await
        }
        ("POST", [id, "disconnect"]) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            disconnect(state, id).await
        }
        ("POST", [id, "touch"]) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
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

/// Requires a resolved principal after the endpoint and mutation checks.
async fn require_auth(state: &ApiState, headers: &HeaderMap) -> Result<(), ApiError> {
    match crate::http::principal::authenticate_parts(headers, false, state).await? {
        // The reference's browser gate checks the session cookie only: an
        // API token is not a credential here, whatever its scope.
        Some(powview_core::token::Principal::User { .. }) => Ok(()),
        Some(_) | None => Err(ApiError::unauthenticated(UNAUTHENTICATED_MESSAGE)),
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
    let value = read_json(headers, body).await?;
    let input = connection_input_from_json(&value, "")?;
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
    let value = read_json(headers, body).await?;
    let input = connection_input_from_json(&value, "")?;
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
    let value = read_json(headers, body).await?;
    let (id, input) = test_input_from_json(&value)?;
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

/// The `testConnectionFn` envelope: an optional saved id and the input object.
pub(crate) fn test_input_from_json(
    value: &serde_json::Value,
) -> Result<(Option<String>, ConnectionInput), ApiError> {
    let object = zod::object(value, "")?;
    let id = zod::optional_string(object, "id", "")?.map(str::to_owned);
    let input_value = object.get("input").ok_or_else(|| {
        ApiError::bad_request("input: Invalid input: expected object, received undefined")
    })?;
    let input = connection_input_from_json(input_value, "input")?;
    Ok((id, input))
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

/// The `connectionInput` schema, field for field in `validators.ts` order.
pub(crate) fn connection_input_from_json(
    value: &serde_json::Value,
    path: &str,
) -> Result<ConnectionInput, ApiError> {
    let object = zod::object(value, path)?;
    let name = zod::string(object, "name", path)?;
    zod::max_chars(name, 120, &zod::join(path, "name"))?;

    let color = connection_color(
        zod::string(object, "color", path)?,
        &zod::join(path, "color"),
    )?;

    let host = zod::trimmed(zod::string(object, "host", path)?);
    zod::min_chars(host, 1, &zod::join(path, "host"), Some("Host is required"))?;

    let port = match object.get("port") {
        Some(value) => zod::int_range_api(value, &zod::join(path, "port"), 1, 65535)?,
        None => {
            return Err(ApiError::bad_request(format!(
                "{}: Invalid input: expected number, received undefined",
                zod::join(path, "port")
            )));
        }
    } as u16;

    let database = zod::trimmed(zod::string(object, "database", path)?);
    zod::min_chars(
        database,
        1,
        &zod::join(path, "database"),
        Some("Database is required"),
    )?;

    let user = zod::trimmed(zod::string(object, "user", path)?);
    zod::min_chars(user, 1, &zod::join(path, "user"), Some("User is required"))?;

    let password = zod::optional_string(object, "password", path)?.map(str::to_owned);

    let clear_password = zod::optional_boolean(object, "clearPassword", path)?.unwrap_or(false);

    let ssl = ssl_mode(zod::string(object, "ssl", path)?, &zod::join(path, "ssl"))?;

    let read_only = zod::boolean(object, "readOnly", path)?;

    let production = zod::optional_boolean(object, "production", path)?;

    let ai_access =
        match zod::optional_enum_field(object, "aiAccess", &["off", "read", "write"], path)? {
            Some("off") => Some(AiAccess::Off),
            Some("read") => Some(AiAccess::Read),
            Some("write") => Some(AiAccess::Write),
            Some(_) => None,
            None => None,
        };

    let ssh = match object.get("ssh") {
        None => SshInputUpdate::Keep,
        Some(serde_json::Value::Null) => SshInputUpdate::Remove,
        Some(value) => SshInputUpdate::Set(ssh_input_from_json(value, &zod::join(path, "ssh"))?),
    };

    Ok(ConnectionInput {
        name: name.to_owned(),
        color,
        host: host.to_owned(),
        port,
        database: database.to_owned(),
        user: user.to_owned(),
        password,
        clear_password,
        ssl,
        read_only,
        ai_access,
        production,
        ssh,
    })
}

/// The connection colors, in the reference's order.
fn connection_color(value: &str, path: &str) -> Result<ConnectionColor, ApiError> {
    let colors: Vec<&str> = CONNECTION_COLORS
        .iter()
        .map(|color| color.as_str())
        .collect();
    match zod::enum_value(value, &colors, path)? {
        "neutral" => Ok(ConnectionColor::Neutral),
        "blue" => Ok(ConnectionColor::Blue),
        "emerald" => Ok(ConnectionColor::Emerald),
        "amber" => Ok(ConnectionColor::Amber),
        "rose" => Ok(ConnectionColor::Rose),
        "violet" => Ok(ConnectionColor::Violet),
        "cyan" => Ok(ConnectionColor::Cyan),
        "orange" => Ok(ConnectionColor::Orange),
        _ => Err(ApiError::bad_request(format!(
            "{path}: Invalid option: expected one of \"neutral\"|\"blue\"|\"emerald\"|\"amber\"|\"rose\"|\"violet\"|\"cyan\"|\"orange\""
        ))),
    }
}

/// `ssl`: `disable`, `require` or `verify-full`.
fn ssl_mode(value: &str, path: &str) -> Result<SslMode, ApiError> {
    match zod::enum_value(value, &["disable", "require", "verify-full"], path)? {
        "disable" => Ok(SslMode::Disable),
        "require" => Ok(SslMode::Require),
        "verify-full" => Ok(SslMode::VerifyFull),
        _ => Err(ApiError::bad_request(format!(
            "{path}: Invalid option: expected one of \"disable\"|\"require\"|\"verify-full\""
        ))),
    }
}

/// The nested `sshInputSchema`, including its private-key `superRefine`.
pub(crate) fn ssh_input_from_json(
    value: &serde_json::Value,
    path: &str,
) -> Result<SshInput, ApiError> {
    let object = zod::object(value, path)?;

    let host = zod::trimmed(zod::string(object, "host", path)?);
    zod::min_chars(
        host,
        1,
        &zod::join(path, "host"),
        Some("SSH host is required"),
    )?;
    zod::max_chars(host, 255, &zod::join(path, "host"))?;

    let port = match object.get("port") {
        None => 22,
        Some(value) => zod::int_range_api(value, &zod::join(path, "port"), 1, 65535)? as u16,
    };

    let user = zod::trimmed(zod::string(object, "user", path)?);
    zod::min_chars(
        user,
        1,
        &zod::join(path, "user"),
        Some("SSH user is required"),
    )?;
    zod::max_chars(user, 255, &zod::join(path, "user"))?;

    let auth = match zod::enum_field(object, "auth", &["password", "key"], path)? {
        "password" => SshAuth::Password,
        "key" => SshAuth::Key,
        _ => {
            return Err(ApiError::bad_request(format!(
                "{}: Invalid option: expected one of \"password\"|\"key\"",
                zod::join(path, "auth")
            )));
        }
    };

    let password = zod::optional_string(object, "password", path)?.map(str::to_owned);
    let private_key = zod::optional_string(object, "privateKey", path)?.map(str::to_owned);
    let passphrase = zod::optional_string(object, "passphrase", path)?.map(str::to_owned);
    let clear_password = zod::optional_boolean(object, "clearPassword", path)?.unwrap_or(false);
    let clear_key = zod::optional_boolean(object, "clearKey", path)?.unwrap_or(false);

    if let Some(key) = private_key.as_deref()
        && !key.is_empty()
        && !key.contains("PRIVATE KEY")
    {
        return Err(ApiError::bad_request(format!(
            "{}: That does not look like a private key. Paste the whole key, including the BEGIN and END lines.",
            zod::join(path, "privateKey")
        )));
    }

    Ok(SshInput {
        host: host.to_owned(),
        port,
        user: user.to_owned(),
        auth,
        password,
        private_key,
        passphrase,
        clear_password,
        clear_key,
    })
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

#[cfg(test)]
mod tests {
    use powview_core::types::ConnectionColor;
    use serde_json::json;

    use super::*;

    fn base() -> serde_json::Value {
        json!({
            "name": "X",
            "color": "blue",
            "host": " h ",
            "port": 5432,
            "database": " d ",
            "user": " u ",
            "ssl": "disable",
            "readOnly": false
        })
    }

    fn message(value: serde_json::Value) -> String {
        connection_input_from_json(&value, "")
            .expect_err("invalid")
            .to_string()
    }

    /// `base()` with one key replaced.
    fn with(key: &str, value: serde_json::Value) -> serde_json::Value {
        let mut object = base().as_object().cloned().expect("object");
        object.insert(key.to_owned(), value);
        serde_json::Value::Object(object)
    }

    #[test]
    fn trims_and_defaults_like_the_reference() {
        let input = connection_input_from_json(&base(), "").expect("valid");
        assert_eq!(input.host, "h");
        assert_eq!(input.database, "d");
        assert_eq!(input.user, "u");
        assert_eq!(input.color, ConnectionColor::Blue);
        assert!(matches!(input.ssh, SshInputUpdate::Keep));

        let with_ssh = connection_input_from_json(
            &json!({
                "name": "X", "color": "blue", "host": "h", "port": 1, "database": "d", "user": "u",
                "ssl": "disable", "readOnly": false,
                "aiAccess": "write", "production": true,
                "ssh": { "host": " b ", "user": " u ", "auth": "key", "privateKey": "PRIVATE KEY" }
            }),
            "",
        )
        .expect("valid");
        assert_eq!(with_ssh.ai_access, Some(AiAccess::Write));
        assert_eq!(with_ssh.production, Some(true));
        let SshInputUpdate::Set(ssh) = with_ssh.ssh else {
            panic!("ssh set");
        };
        assert_eq!(ssh.port, 22);
        assert_eq!(ssh.host, "b");
        assert_eq!(ssh.user, "u");
    }

    #[test]
    fn messages_match_the_reference_schemas() {
        assert_eq!(
            message(json!({})),
            "name: Invalid input: expected string, received undefined"
        );
        assert_eq!(
            message(with("name", json!("x".repeat(121)))),
            "name: Too big: expected string to have <=120 characters"
        );
        assert_eq!(message(with("host", json!("  "))), "host: Host is required");
        assert_eq!(
            message(with("port", json!(5432.5))),
            "port: Invalid input: expected int, received number"
        );
        assert_eq!(
            message(with("ssl", json!("yes"))),
            "ssl: Invalid option: expected one of \"disable\"|\"require\"|\"verify-full\""
        );
        assert_eq!(
            message(with("password", serde_json::Value::Null)),
            "password: Invalid input: expected string, received null"
        );
        assert_eq!(
            message(with("ssh", json!(5))),
            "ssh: Invalid input: expected object, received number"
        );
        assert_eq!(
            message(with(
                "ssh",
                json!({ "host": "b", "user": "u", "auth": "key", "privateKey": "nope" })
            )),
            "ssh.privateKey: That does not look like a private key. Paste the whole key, including the BEGIN and END lines."
        );
        assert_eq!(
            message(with("ssh", json!({}))),
            "ssh.host: Invalid input: expected string, received undefined"
        );
    }

    /// Every message the Bun oracle printed for `validate.ts` on this schema.
    #[test]
    fn messages_match_the_bun_oracle_table() {
        let mut missing_database = base().as_object().cloned().expect("object");
        missing_database.remove("database");
        let cases = vec![
            (
                json!({}),
                "name: Invalid input: expected string, received undefined",
            ),
            (
                with("name", json!(5)),
                "name: Invalid input: expected string, received number",
            ),
            (
                with("color", json!("pink")),
                "color: Invalid option: expected one of \"neutral\"|\"blue\"|\"emerald\"|\"amber\"|\"rose\"|\"violet\"|\"cyan\"|\"orange\"",
            ),
            (with("host", json!("   ")), "host: Host is required"),
            (
                with("port", json!(5432.5)),
                "port: Invalid input: expected int, received number",
            ),
            (
                with("port", json!(0)),
                "port: Too small: expected number to be >=1",
            ),
            (
                with("port", json!(70000)),
                "port: Too big: expected number to be <=65535",
            ),
            (
                with("port", json!("5432")),
                "port: Invalid input: expected number, received string",
            ),
            (
                serde_json::Value::Object(missing_database),
                "database: Invalid input: expected string, received undefined",
            ),
            (
                with("password", serde_json::Value::Null),
                "password: Invalid input: expected string, received null",
            ),
            (
                with("ssl", json!("yes")),
                "ssl: Invalid option: expected one of \"disable\"|\"require\"|\"verify-full\"",
            ),
            (
                with(
                    "ssh",
                    json!({ "port": 22, "user": "u", "auth": "password", "password": "p" }),
                ),
                "ssh.host: Invalid input: expected string, received undefined",
            ),
            (
                with("ssh", json!({})),
                "ssh.host: Invalid input: expected string, received undefined",
            ),
            (
                with(
                    "ssh",
                    json!({ "host": "b", "port": 0, "user": "u", "auth": "password", "password": "p" }),
                ),
                "ssh.port: Too small: expected number to be >=1",
            ),
            (
                with(
                    "ssh",
                    json!({ "host": "b", "port": 22, "user": "u", "auth": "x" }),
                ),
                "ssh.auth: Invalid option: expected one of \"password\"|\"key\"",
            ),
            (
                with("ssh", json!(5)),
                "ssh: Invalid input: expected object, received number",
            ),
        ];
        for (value, expected) in cases {
            assert_eq!(message(value), expected);
        }
        // Unknown keys are dropped, like s.object (never strict).
        assert!(connection_input_from_json(&with("bogus", json!(1)), "").is_ok());
        // ssh: null removes the tunnel; the fields trim.
        let null_ssh = connection_input_from_json(&with("ssh", serde_json::Value::Null), "")
            .expect("null ssh");
        assert!(matches!(null_ssh.ssh, SshInputUpdate::Remove));
        let ssh = connection_input_from_json(
            &with(
                "ssh",
                json!({ "host": " b ", "port": 22, "user": " u ", "auth": "key", "privateKey": "PRIVATE KEY" }),
            ),
            "",
        )
        .expect("key ssh");
        let SshInputUpdate::Set(ssh) = ssh.ssh else {
            panic!("ssh set");
        };
        assert_eq!(ssh.host, "b");
        assert_eq!(ssh.user, "u");
    }

    #[test]
    fn test_envelopes_match_the_reference() {
        assert_eq!(
            test_input_from_json(&json!({}))
                .expect_err("missing input")
                .to_string(),
            "input: Invalid input: expected object, received undefined"
        );
        assert_eq!(
            test_input_from_json(&json!({ "id": null, "input": base() }))
                .expect_err("null id")
                .to_string(),
            "id: Invalid input: expected string, received null"
        );
        let (id, input) = test_input_from_json(&json!({ "input": base() })).expect("valid");
        assert!(id.is_none());
        assert_eq!(input.host, "h");
    }

    #[test]
    fn nested_validation_uses_the_input_path_for_tests() {
        let error = connection_input_from_json(&json!({ "name": "X" }), "input")
            .expect_err("invalid")
            .to_string();
        assert_eq!(
            error,
            "input.color: Invalid input: expected string, received undefined"
        );
        let error = connection_input_from_json(&json!(1), "").expect_err("object");
        assert_eq!(
            error.to_string(),
            "Invalid input: expected object, received number"
        );
    }
}
