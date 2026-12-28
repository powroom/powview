//! `/api/connections`: the connection dialog, sidebar and test button.
//!
//! Serves the connection routes, plus the store helpers the other route groups
//! share. The store itself lives in [`powview_core::connections::store`]; this
//! module runs the store operations, takes the validated input from the body
//! types and maps the service errors.
//!
//! Paths:
//!
//! | Operation            | Method and path                           |
//! |----------------------|-------------------------------------------|
//! | List                 | `GET    /api/connections`                 |
//! | Get                  | `GET    /api/connections/{id}`            |
//! | Create               | `POST   /api/connections`                 |
//! | Update               | `PUT    /api/connections/{id}`            |
//! | Delete               | `DELETE /api/connections/{id}`            |
//! | List connected       | `GET    /api/connections/connected`       |
//! | Disconnect           | `POST   /api/connections/{id}/disconnect` |
//! | Touch                | `POST   /api/connections/{id}/touch`      |
//! | Test                 | `POST   /api/connections/test`            |
//!
//! The id travels in the path, not in a body; every other field keeps the
//! shape the browser client sends. The ids `connected` and `test` are reserved by the two
//! static routes.

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use powview_core::connections::draft::{draft_connection, test_draft_connection};
use powview_core::connections::pool::TestConnectionResult;
use powview_core::connections::secret;
use powview_core::connections::store::{self, StoreError};
use powview_core::connections::types::ConnectionInfo;

use self::body::ValidTestConnection;
use crate::http::error::{ApiError, ErrorBody};
use crate::http::extract::{ApiJson, ApiPath};
use crate::http::principal::BrowserUser;
use crate::http::state::ApiState;
use crate::http::util::run_to_end;
use crate::http::values::Reference;
use crate::routes::auth::OkResponse;

pub(crate) mod body;
pub(crate) use self::body::{ConnectionInputBody, SshInputBody, TestConnectionBody};

/// `GET /api/connections` → `ConnectionInfo[]`, newest use first.
#[utoipa::path(
    get,
    path = "/api/connections",
    tag = "connections",
    responses(
        (status = 200, description = "The saved connections, newest use first"),
        (status = 401, description = "No principal", body = ErrorBody),
    )
)]
pub(crate) async fn list(
    State(state): State<ApiState>,
    _: BrowserUser,
) -> Result<Json<Vec<ConnectionInfo>>, ApiError> {
    let connections = state.connections().list().await?;
    let infos: Vec<_> = connections.iter().map(store::to_info).collect();
    Ok(Json(infos))
}

/// `GET /api/connections/{id}` → `ConnectionInfo`.
#[utoipa::path(
    get,
    path = "/api/connections/{id}",
    tag = "connections",
    params(("id" = String, Path, description = "The connection id")),
    responses(
        (status = 200, description = "The connection"),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 404, description = "No such connection", body = ErrorBody),
    )
)]
pub(crate) async fn show(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiPath(id): ApiPath<Reference>,
) -> Result<Json<ConnectionInfo>, ApiError> {
    let connection = state.connections().get(&id).await?;
    Ok(Json(store::to_info(&connection)))
}

/// `POST /api/connections` with the connection input body → `ConnectionInfo`.
#[utoipa::path(
    post,
    path = "/api/connections",
    tag = "connections",
    request_body = ConnectionInputBody,
    responses(
        (status = 200, description = "The created connection"),
        (status = 400, description = "Invalid input", body = ErrorBody),
        (status = 401, description = "No principal", body = ErrorBody),
    )
)]
pub(crate) async fn create(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiJson(body): ApiJson<ConnectionInputBody>,
) -> Result<Json<ConnectionInfo>, ApiError> {
    let input = body.validate()?;
    let connection = state.connections().create(input).await?;
    Ok(Json(store::to_info(&connection)))
}

/// `PUT /api/connections/{id}` with the connection input body → `ConnectionInfo`.
///
/// The pools and SSH tunnel are closed after a successful save.
#[utoipa::path(
    put,
    path = "/api/connections/{id}",
    tag = "connections",
    params(("id" = String, Path, description = "The connection id")),
    request_body = ConnectionInputBody,
    responses(
        (status = 200, description = "The updated connection"),
        (status = 400, description = "Invalid input", body = ErrorBody),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 404, description = "No such connection", body = ErrorBody),
        (status = 409, description = "The connection is managed by powview.yaml", body = ErrorBody),
    )
)]
pub(crate) async fn update(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiPath(id): ApiPath<Reference>,
    ApiJson(body): ApiJson<ConnectionInputBody>,
) -> Result<Json<ConnectionInfo>, ApiError> {
    let input = body.validate()?;
    let connection = run_to_end(state.tasks(), async move {
        let connection = state
            .connections()
            .update(&id, move |_| Ok::<_, ApiError>(input))
            .await?;
        state.pools().close_pools(&id).await;
        Ok::<_, ApiError>(connection)
    })
    .await??;
    Ok(Json(store::to_info(&connection)))
}

/// `DELETE /api/connections/{id}` → `{ ok: true }`.
///
/// The pools and SSH tunnel close after the connection is deleted, so a request in between cannot
/// open a pool for a connection that no longer exists.
#[utoipa::path(
    delete,
    path = "/api/connections/{id}",
    tag = "connections",
    params(("id" = String, Path, description = "The connection id")),
    responses(
        (status = 200, description = "The connection was deleted", body = OkResponse),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 409, description = "The connection is managed by powview.yaml", body = ErrorBody),
    )
)]
pub(crate) async fn remove(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiPath(id): ApiPath<Reference>,
) -> Result<Json<OkResponse>, ApiError> {
    run_to_end(state.tasks(), async move {
        state.connections().delete(&id).await?;
        state.pools().close_pools(&id).await;
        Ok::<_, ApiError>(())
    })
    .await??;
    Ok(Json(OkResponse { ok: true }))
}

/// `GET /api/connections/connected` → the ids with a pool or tunnel.
#[utoipa::path(
    get,
    path = "/api/connections/connected",
    tag = "connections",
    responses(
        (status = 200, description = "Ids of the connections that are open now"),
        (status = 401, description = "No principal", body = ErrorBody),
    )
)]
pub(crate) async fn connected(
    State(state): State<ApiState>,
    _: BrowserUser,
) -> Result<Json<Vec<String>>, ApiError> {
    Ok(Json(state.pools().connected_ids()))
}

/// `POST /api/connections/{id}/disconnect` → `{ ok: true }`.
#[utoipa::path(
    post,
    path = "/api/connections/{id}/disconnect",
    tag = "connections",
    params(("id" = String, Path, description = "The connection id")),
    responses(
        (status = 200, description = "The connections were closed", body = OkResponse),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 404, description = "No such connection", body = ErrorBody),
    )
)]
pub(crate) async fn disconnect(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiPath(id): ApiPath<Reference>,
) -> Result<Json<OkResponse>, ApiError> {
    state.connections().get(&id).await?;
    state.pools().close_pools(&id).await;
    Ok(Json(OkResponse { ok: true }))
}

/// `POST /api/connections/{id}/touch` → `{ ok: true }`.
#[utoipa::path(
    post,
    path = "/api/connections/{id}/touch",
    tag = "connections",
    params(("id" = String, Path, description = "The connection id")),
    responses(
        (status = 200, description = "The last-used time was updated", body = OkResponse),
        (status = 401, description = "No principal", body = ErrorBody),
    )
)]
pub(crate) async fn touch(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiPath(id): ApiPath<Reference>,
) -> Result<Json<OkResponse>, ApiError> {
    state.connections().touch(&id).await?;
    Ok(Json(OkResponse { ok: true }))
}

/// `POST /api/connections/test` `{ id?, input }` → `TestConnectionResult`.
///
/// The answer has the host key of the SSH server too, so the user can check it. With `id` the
/// secrets that the input leaves out come from the saved connection.
#[utoipa::path(
    post,
    path = "/api/connections/test",
    tag = "connections",
    request_body = TestConnectionBody,
    responses(
        (status = 200, description = "The test result; a failed test is still 200"),
        (status = 400, description = "Invalid input", body = ErrorBody),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 404, description = "No connection has the id", body = ErrorBody),
    )
)]
pub(crate) async fn test(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiJson(body): ApiJson<TestConnectionBody>,
) -> Result<Json<TestConnectionResult>, ApiError> {
    let ValidTestConnection { id, input } = body.validate()?;
    let saved = match id {
        Some(id) => Some(state.connections().get(&id).await?),
        None => None,
    };
    let settings = state.connections().settings();
    let draft = draft_connection(saved.as_ref(), &input, |plain| {
        secret::encrypt_secret(settings, plain)
    })
    .map_err(StoreError::from)?;
    let result = test_draft_connection(settings, &draft).await;
    Ok(Json(result))
}

/// The group's routes. The method router of each path lists its methods. The cross-site check and
/// the answer to any other method come from the group in `lib.rs`.
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/connections", get(list).post(create))
        .route("/api/connections/connected", get(connected))
        .route("/api/connections/test", post(test))
        .route(
            "/api/connections/{id}",
            get(show).put(update).delete(remove),
        )
        .route("/api/connections/{id}/disconnect", post(disconnect))
        .route("/api/connections/{id}/touch", post(touch))
}
