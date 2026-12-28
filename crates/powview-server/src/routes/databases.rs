//! Database administration: `/api/databases`, the database overview, and the server reads that
//! describe the connection's server.
//!
//! The client sends the wanted state, never SQL: the body types apply the value rules, then the
//! core builders from [`powview_core::admin::databases`] read the catalog and build every
//! statement.
//!
//! Paths:
//!
//! | Operation      | Method and path                          |
//! |----------------|------------------------------------------|
//! | List           | `GET    /api/databases?scope=all` (scope optional) |
//! | Create         | `POST   /api/databases`                  |
//! | Alter          | `PUT    /api/databases/{name}`           |
//! | Drop           | `DELETE /api/databases/{name}`           |
//! | Overview       | `GET    /api/databases/{name}/overview`  |
//! | Create options | `GET    /api/database-create-options`    |
//! | Server info    | `GET    /api/server-info`                |
//!
//! No fixed word follows `/api/databases/`, so a database may be named `all`, `server-info` or any
//! other word.

use axum::extract::State;
use axum::routing::{get, put};
use axum::{Json, Router};
use powview_core::admin::databases;
use powview_core::admin::introspect::{
    self, DatabaseCreateOptions, DatabaseInfo, DatabaseOverview, ServerInfo,
};
use powview_core::admin::statements::AdminResult;

use self::body::{AlterDatabaseBody, CreateDatabaseBody, DropDatabaseBody};
use self::query::{ConnectionQuery, ListQuery, ServerInfoQuery};
use crate::http::error::{ApiError, ErrorBody};
use crate::http::extract::{ApiJson, ApiPath, ApiQuery};
use crate::http::principal::BrowserUser;
use crate::http::state::ApiState;
use crate::http::util::run_to_end;
use crate::http::values::Identifier;
use crate::routes::data_common::{run_of, session_for};

mod body;
mod query;

/// `GET /api/databases?connectionId=&scope=` → `DatabaseInfo[]`.
///
/// Without `scope` the list is the databases a user sees by default. `scope=all` adds the templates
/// and the closed databases.
#[utoipa::path(
    get,
    path = "/api/databases",
    tag = "databases",
    params(
        ("connectionId" = String, Query, description = "The connection id"),
        ("scope" = Option<String>, Query, description = "`all` for every database, including templates and closed ones"),
    ),
    responses(
        (status = 200, description = "The databases"),
        (status = 400, description = "Invalid input", body = ErrorBody),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such connection"),
    )
)]
pub(crate) async fn list(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiQuery(query): ApiQuery<ListQuery>,
) -> Result<Json<Vec<DatabaseInfo>>, ApiError> {
    let all = match query.scope {
        None => false,
        Some(query::DatabaseScope::All) => true,
    };
    let mut session = session_for(&state, &query.connection_id, None).await?;
    let databases = introspect::list_databases(&mut session, all).await?;
    Ok(Json(databases))
}

/// `GET /api/database-create-options?connectionId=` → the New database dialog choices.
#[utoipa::path(
    get,
    path = "/api/database-create-options",
    tag = "databases",
    params(("connectionId" = String, Query, description = "The connection id")),
    responses(
        (status = 200, description = "The create options"),
        (status = 400, description = "Invalid input", body = ErrorBody),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such connection"),
    )
)]
pub(crate) async fn create_options(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiQuery(query): ApiQuery<ConnectionQuery>,
) -> Result<Json<DatabaseCreateOptions>, ApiError> {
    let mut session = session_for(&state, &query.connection_id, None).await?;
    let options = introspect::database_create_options(&mut session).await?;
    Ok(Json(options))
}

/// `GET /api/server-info?connectionId=&database=` → `ServerInfo`.
#[utoipa::path(
    get,
    path = "/api/server-info",
    tag = "databases",
    params(
        ("connectionId" = String, Query, description = "The connection id"),
        ("database" = String, Query, description = "The database to connect to"),
    ),
    responses(
        (status = 200, description = "The server info"),
        (status = 400, description = "Invalid input", body = ErrorBody),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such connection"),
    )
)]
pub(crate) async fn server_info(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiQuery(query): ApiQuery<ServerInfoQuery>,
) -> Result<Json<ServerInfo>, ApiError> {
    let mut session = session_for(&state, &query.connection_id, Some(&query.database)).await?;
    let info = introspect::server_info(&mut session).await?;
    Ok(Json(info))
}

/// `GET /api/databases/{name}/overview?connectionId=` → `DatabaseOverview`.
#[utoipa::path(
    get,
    path = "/api/databases/{name}/overview",
    tag = "databases",
    params(
        ("name" = String, Path, description = "The database name"),
        ("connectionId" = String, Query, description = "The connection id"),
    ),
    responses(
        (status = 200, description = "The database overview"),
        (status = 400, description = "Invalid input", body = ErrorBody),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such connection"),
    )
)]
pub(crate) async fn overview(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiPath(name): ApiPath<Identifier>,
    ApiQuery(query): ApiQuery<ConnectionQuery>,
) -> Result<Json<DatabaseOverview>, ApiError> {
    let mut session = session_for(&state, &query.connection_id, Some(&name)).await?;
    let overview = introspect::database_overview(&mut session).await?;
    Ok(Json(overview))
}

/// `PUT /api/databases/{name}` with the wanted state → `AdminResult`.
#[utoipa::path(
    put,
    path = "/api/databases/{name}",
    tag = "databases",
    params(("name" = String, Path, description = "The database name")),
    responses(
        (status = 200, description = "The admin result"),
        (status = 400, description = "The change is refused, such as an invalid name or a setting that is no valid list", body = ErrorBody),
        (status = 401, description = "No principal"),
        (status = 403, description = "The connection is read-only", body = ErrorBody),
        (status = 404, description = "No such connection or database", body = ErrorBody),
    )
)]
pub(crate) async fn alter(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiPath(name): ApiPath<Identifier>,
    ApiJson(body): ApiJson<AlterDatabaseBody>,
) -> Result<Json<AdminResult>, ApiError> {
    let desired = body.desired.validate()?;
    let conn = state.connections().get(&body.connection_id).await?;
    let run = run_of(body.dry_run);
    let result = run_to_end(state.tasks(), async move {
        databases::alter_database(state.pools(), &conn, &name, &desired, run).await
    })
    .await??;
    Ok(Json(result))
}

/// `POST /api/databases` with the wanted options → `AdminResult`.
#[utoipa::path(
    post,
    path = "/api/databases",
    tag = "databases",
    responses(
        (status = 200, description = "The admin result"),
        (status = 400, description = "The database is refused, such as a name already in use or an option the server cannot take", body = ErrorBody),
        (status = 401, description = "No principal"),
        (status = 403, description = "The connection is read-only", body = ErrorBody),
        (status = 404, description = "No such connection", body = ErrorBody),
    )
)]
pub(crate) async fn create(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiJson(body): ApiJson<CreateDatabaseBody>,
) -> Result<Json<AdminResult>, ApiError> {
    let draft = body.draft.validate()?;
    let conn = state.connections().get(&body.connection_id).await?;
    let run = run_of(body.dry_run);
    let result = run_to_end(state.tasks(), async move {
        databases::create_database(state.pools(), &conn, &draft, run).await
    })
    .await??;
    Ok(Json(result))
}

/// `DELETE /api/databases/{name}` with `{ connectionId, force }` → `AdminResult`.
#[utoipa::path(
    delete,
    path = "/api/databases/{name}",
    tag = "databases",
    params(("name" = String, Path, description = "The database name")),
    responses(
        (status = 200, description = "The admin result"),
        (status = 400, description = "The drop is refused, such as the connection's default database", body = ErrorBody),
        (status = 401, description = "No principal"),
        (status = 403, description = "The connection is read-only", body = ErrorBody),
        (status = 404, description = "No such connection", body = ErrorBody),
    )
)]
pub(crate) async fn delete_database(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiPath(name): ApiPath<Identifier>,
    ApiJson(body): ApiJson<DropDatabaseBody>,
) -> Result<Json<AdminResult>, ApiError> {
    let conn = state.connections().get(&body.connection_id).await?;
    let force = body.force;
    let run = run_of(body.dry_run);
    let result = run_to_end(state.tasks(), async move {
        databases::drop_database(state.pools(), &conn, &name, force, run).await
    })
    .await??;
    Ok(Json(result))
}

/// The group's routes. The method router of each path lists its methods; a
/// wrong method is answered by the router's fallback (see `lib.rs`).
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/databases", get(list).post(create))
        .route("/api/databases/{name}", put(alter).delete(delete_database))
        .route("/api/databases/{name}/overview", get(overview))
        .route("/api/database-create-options", get(create_options))
        .route("/api/server-info", get(server_info))
}
