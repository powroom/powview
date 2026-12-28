//! `/api/roles`: role administration.
//!
//! Serves the role list and names, the create, alter and drop of a role, and the role privileges.
//! The client sends the wanted state, never SQL: the body types apply the value rules, then the
//! core builders from [`powview_core::admin::roles`] and [`powview_core::admin::privileges`] read
//! the catalog and build every statement. Passwords become SCRAM verifiers in core and never reach
//! the responses.
//!
//! Paths:
//!
//! | Operation         | Method and path                    |
//! |-------------------|------------------------------------|
//! | List              | `GET    /api/roles`                |
//! | Role names        | `GET    /api/role-names`           |
//! | Create            | `POST   /api/roles`                |
//! | Alter             | `PUT    /api/roles/{name}`         |
//! | Drop              | `DELETE /api/roles/{name}`         |
//! | Privileges        | `GET    /api/roles/{name}/privileges` |
//! | Apply privileges  | `POST   /api/roles/{name}/privileges` |
//!
//! No fixed word follows `/api/roles/`, so a role may be named `names` or any other word.

use axum::extract::State;
use axum::routing::{get, put};
use axum::{Json, Router};
use powview_core::admin::introspect;
use powview_core::admin::privileges::{self, RolePrivileges};
use powview_core::admin::roles::{self, RoleInfo};
use powview_core::admin::statements::AdminResult;

use self::body::{ApplyPrivilegesBody, DropRoleBody, RoleBody};
use self::query::{ConnectionQuery, PrivilegesQuery};
use crate::http::error::{ApiError, ErrorBody};
use crate::http::extract::{ApiJson, ApiPath, ApiQuery};
use crate::http::principal::BrowserUser;
use crate::http::state::ApiState;
use crate::http::util::run_to_end;
use crate::http::values::Identifier;
use crate::routes::data_common::{run_of, session_for};

mod body;
mod query;

/// `GET /api/roles?connectionId=` → `RoleInfo[]`.
#[utoipa::path(
    get,
    path = "/api/roles",
    tag = "roles",
    params(("connectionId" = String, Query, description = "The connection id")),
    responses(
        (status = 200, description = "The roles"),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such connection"),
    )
)]
pub(crate) async fn details(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiQuery(query): ApiQuery<ConnectionQuery>,
) -> Result<Json<Vec<RoleInfo>>, ApiError> {
    let mut session = session_for(&state, &query.connection_id, None).await?;
    let roles = roles::list_role_details(&mut session).await?;
    Ok(Json(roles))
}

/// `GET /api/role-names?connectionId=` → the role names.
#[utoipa::path(
    get,
    path = "/api/role-names",
    tag = "roles",
    params(("connectionId" = String, Query, description = "The connection id")),
    responses(
        (status = 200, description = "The role names"),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such connection"),
    )
)]
pub(crate) async fn role_names(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiQuery(query): ApiQuery<ConnectionQuery>,
) -> Result<Json<Vec<String>>, ApiError> {
    let mut session = session_for(&state, &query.connection_id, None).await?;
    let roles = introspect::list_roles(&mut session).await?;
    Ok(Json(roles))
}

/// `POST /api/roles` with the wanted state → `AdminResult`.
#[utoipa::path(
    post,
    path = "/api/roles",
    tag = "roles",
    responses(
        (status = 200, description = "The admin result"),
        (status = 400, description = "The role is refused, such as a name already in use or an empty password"),
        (status = 401, description = "No principal"),
        (status = 403, description = "The connection is read-only"),
        (status = 404, description = "No such connection"),
    )
)]
pub(crate) async fn create(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiJson(body): ApiJson<RoleBody>,
) -> Result<Json<AdminResult>, ApiError> {
    let draft = body.draft.validate()?;
    let conn = state.connections().get(&body.connection_id).await?;
    let run = run_of(body.dry_run);
    let result = run_to_end(state.tasks(), async move {
        roles::create_role(state.pools(), &conn, &draft, run).await
    })
    .await??;
    Ok(Json(result))
}

/// `PUT /api/roles/{name}` with the wanted state → `AdminResult`.
#[utoipa::path(
    put,
    path = "/api/roles/{name}",
    tag = "roles",
    params(("name" = String, Path, description = "The role name")),
    responses(
        (status = 200, description = "The admin result"),
        (status = 400, description = "The change is refused, such as renaming pow/view's own user"),
        (status = 401, description = "No principal"),
        (status = 403, description = "The connection is read-only"),
        (status = 404, description = "No such connection or role"),
    )
)]
pub(crate) async fn alter(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiPath(name): ApiPath<Identifier>,
    ApiJson(body): ApiJson<RoleBody>,
) -> Result<Json<AdminResult>, ApiError> {
    let draft = body.draft.validate()?;
    let conn = state.connections().get(&body.connection_id).await?;
    let run = run_of(body.dry_run);
    let result = run_to_end(state.tasks(), async move {
        roles::alter_role(state.pools(), &conn, &name, &draft, run).await
    })
    .await??;
    Ok(Json(result))
}

/// `DELETE /api/roles/{name}` with `{ connectionId, reassignTo, dropOwned }` → `AdminResult`.
#[utoipa::path(
    delete,
    path = "/api/roles/{name}",
    tag = "roles",
    params(("name" = String, Path, description = "The role name")),
    responses(
        (status = 200, description = "The admin result"),
        (status = 400, description = "The drop is refused, such as a role with sessions or an unknown take-over role"),
        (status = 401, description = "No principal"),
        (status = 403, description = "The connection is read-only"),
        (status = 404, description = "No such connection or role"),
    )
)]
pub(crate) async fn delete_role(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiPath(name): ApiPath<Identifier>,
    ApiJson(body): ApiJson<DropRoleBody>,
) -> Result<Json<AdminResult>, ApiError> {
    let conn = state.connections().get(&body.connection_id).await?;
    let run = run_of(body.dry_run);
    let options = body.options();
    let result = run_to_end(state.tasks(), async move {
        roles::drop_role(state.pools(), &conn, &name, &options, run).await
    })
    .await??;
    Ok(Json(result))
}

/// `GET /api/roles/{name}/privileges?connectionId=&database=` → `RolePrivileges`.
#[utoipa::path(
    get,
    path = "/api/roles/{name}/privileges",
    tag = "roles",
    params(
        ("name" = String, Path, description = "The role name"),
        ("connectionId" = String, Query, description = "The connection id"),
        ("database" = String, Query, description = "The open database"),
    ),
    responses(
        (status = 200, description = "The role privileges"),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such connection or role", body = ErrorBody),
    )
)]
pub(crate) async fn privileges(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiPath(name): ApiPath<Identifier>,
    ApiQuery(query): ApiQuery<PrivilegesQuery>,
) -> Result<Json<RolePrivileges>, ApiError> {
    let mut session = session_for(&state, &query.connection_id, Some(&query.database)).await?;
    let privileges = privileges::read_role_privileges(&mut session, &name).await?;
    Ok(Json(privileges))
}

/// `POST /api/roles/{name}/privileges` with the wanted privileges → `AdminResult`.
#[utoipa::path(
    post,
    path = "/api/roles/{name}/privileges",
    tag = "roles",
    params(("name" = String, Path, description = "The role name")),
    responses(
        (status = 200, description = "The admin result"),
        (status = 400, description = "The change is refused, such as pow/view's own user or a superuser"),
        (status = 401, description = "No principal"),
        (status = 403, description = "The connection is read-only"),
        (status = 404, description = "No such connection, role, database or schema"),
    )
)]
pub(crate) async fn apply_privileges(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiPath(name): ApiPath<Identifier>,
    ApiJson(body): ApiJson<ApplyPrivilegesBody>,
) -> Result<Json<AdminResult>, ApiError> {
    body.validate()?;
    let conn = state.connections().get(&body.connection_id).await?;
    let run = run_of(body.dry_run);
    let result = run_to_end(state.tasks(), async move {
        privileges::apply_role_privileges(
            state.pools(),
            &conn,
            &body.database,
            &name,
            &body.draft,
            run,
        )
        .await
    })
    .await??;
    Ok(Json(result))
}

/// The group's routes. The method router of each path lists its methods; a
/// wrong method is answered by the router's fallback (see `lib.rs`).
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/roles", get(details).post(create))
        .route("/api/role-names", get(role_names))
        .route("/api/roles/{name}", put(alter).delete(delete_role))
        .route(
            "/api/roles/{name}/privileges",
            get(privileges).post(apply_privileges),
        )
}
