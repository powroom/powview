//! `/api/saved`: saved queries and saved views.
//!
//! The core modules own the file format, the limits and the messages. This
//! module reads the typed request parts, checks the browser session, and maps
//! the core's input errors to 400 and its missing ids to 404.
//!
//! Paths:
//!
//! | Operation            | Method and path                     |
//! |----------------------|-------------------------------------|
//! | List queries         | `GET    /api/saved/queries?connectionId=` |
//! | Create query         | `POST   /api/saved/queries`         |
//! | Update query         | `PUT    /api/saved/queries/{id}`    |
//! | Delete query         | `DELETE /api/saved/queries/{id}`    |
//! | List views           | `GET    /api/saved/views?connectionId=&database=&schema=&table=` |
//! | List views, database | `GET    /api/saved/views/for-database?connectionId=&database=` |
//! | Create view          | `POST   /api/saved/views`           |
//! | Update view          | `PUT    /api/saved/views/{id}`      |
//! | Delete view          | `DELETE /api/saved/views/{id}`      |

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::routing::{get, put};

use powview_core::saved::queries::SavedQuery;
use powview_core::saved::views::SavedView;

use crate::http::error::ApiError;
use crate::http::extract::{ApiJson, ApiPath, ApiQuery};
use crate::http::principal::BrowserUser;
use crate::http::state::ApiState;
use crate::routes::auth::OkResponse;

mod body;

pub(crate) use self::body::{
    CreateQueryBody, CreateViewBody, ListQueriesQuery, ListViewsForDatabaseQuery, ListViewsQuery,
    UpdateQueryBody, UpdateViewBody,
};

/// `GET /api/saved/queries?connectionId=` → `SavedQuery[]`, newest first.
#[utoipa::path(
    get,
    path = "/api/saved/queries",
    tag = "saved",
    params(("connectionId" = String, Query, description = "The connection id")),
    responses(
        (status = 200, description = "The saved queries"),
        (status = 400, description = "A parameter is blank", body = crate::http::error::ErrorBody),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn list_queries(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiQuery(query): ApiQuery<ListQueriesQuery>,
) -> Result<Json<Vec<SavedQuery>>, ApiError> {
    let connection_id = query.validate()?;
    Ok(Json(state.saved_queries().list(&connection_id).await?))
}

/// `POST /api/saved/queries` `{ name, sql, connectionId?, database? }` → the stored `SavedQuery`.
#[utoipa::path(
    post,
    path = "/api/saved/queries",
    tag = "saved",
    request_body = CreateQueryBody,
    responses(
        (status = 200, description = "The stored query"),
        (status = 400, description = "Invalid input", body = crate::http::error::ErrorBody),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn create_query(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiJson(body): ApiJson<CreateQueryBody>,
) -> Result<Json<SavedQuery>, ApiError> {
    Ok(Json(
        state.saved_queries().create(body.into_input()?).await?,
    ))
}

/// `PUT /api/saved/queries/{id}` `{ patch }` → the updated `SavedQuery`.
#[utoipa::path(
    put,
    path = "/api/saved/queries/{id}",
    tag = "saved",
    params(("id" = String, Path, description = "The query id")),
    request_body = UpdateQueryBody,
    responses(
        (status = 200, description = "The updated query"),
        (status = 400, description = "Invalid input", body = crate::http::error::ErrorBody),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
        (status = 404, description = "No such saved query", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn update_query(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiPath(id): ApiPath<String>,
    ApiJson(body): ApiJson<UpdateQueryBody>,
) -> Result<Json<SavedQuery>, ApiError> {
    Ok(Json(
        state
            .saved_queries()
            .update(&id, body.patch.into_patch()?)
            .await?,
    ))
}

/// `DELETE /api/saved/queries/{id}` → `{ ok: true }`.
#[utoipa::path(
    delete,
    path = "/api/saved/queries/{id}",
    tag = "saved",
    params(("id" = String, Path, description = "The query id")),
    responses(
        (status = 200, description = "Deleted", body = OkResponse),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
        (status = 404, description = "No such saved query", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn delete_query(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<OkResponse>, ApiError> {
    state.saved_queries().delete(&id).await?;
    Ok(Json(OkResponse { ok: true }))
}

/// `GET /api/saved/views?connectionId=&database=&schema=&table=` →
/// `SavedView[]`, sorted by name ignoring case.
#[utoipa::path(
    get,
    path = "/api/saved/views",
    tag = "saved",
    params(
        ("connectionId" = String, Query, description = "The connection id"),
        ("database" = String, Query, description = "The database name"),
        ("schema" = String, Query, description = "The schema name"),
        ("table" = String, Query, description = "The table name"),
    ),
    responses(
        (status = 200, description = "The saved views"),
        (status = 400, description = "A parameter is blank", body = crate::http::error::ErrorBody),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn list_views(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiQuery(query): ApiQuery<ListViewsQuery>,
) -> Result<Json<Vec<SavedView>>, ApiError> {
    let target = query.validate()?;
    Ok(Json(state.saved_views().list(target).await?))
}

/// `GET /api/saved/views/for-database?connectionId=&database=` → `SavedView[]`.
#[utoipa::path(
    get,
    path = "/api/saved/views/for-database",
    tag = "saved",
    params(
        ("connectionId" = String, Query, description = "The connection id"),
        ("database" = String, Query, description = "The database name"),
    ),
    responses(
        (status = 200, description = "The saved views"),
        (status = 400, description = "A parameter is blank", body = crate::http::error::ErrorBody),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn list_views_for_database(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiQuery(query): ApiQuery<ListViewsForDatabaseQuery>,
) -> Result<Json<Vec<SavedView>>, ApiError> {
    let target = query.validate()?;
    Ok(Json(state.saved_views().list_for_database(target).await?))
}

/// `POST /api/saved/views` → the stored `SavedView`.
#[utoipa::path(
    post,
    path = "/api/saved/views",
    tag = "saved",
    request_body = CreateViewBody,
    responses(
        (status = 200, description = "The stored view"),
        (status = 400, description = "Invalid input", body = crate::http::error::ErrorBody),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn create_view(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiJson(body): ApiJson<CreateViewBody>,
) -> Result<Json<SavedView>, ApiError> {
    Ok(Json(state.saved_views().create(body.into_input()?).await?))
}

/// `PUT /api/saved/views/{id}` `{ patch }` → the updated `SavedView`.
#[utoipa::path(
    put,
    path = "/api/saved/views/{id}",
    tag = "saved",
    params(("id" = String, Path, description = "The view id")),
    request_body = UpdateViewBody,
    responses(
        (status = 200, description = "The updated view"),
        (status = 400, description = "Invalid input", body = crate::http::error::ErrorBody),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
        (status = 404, description = "No such saved view", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn update_view(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiPath(id): ApiPath<String>,
    ApiJson(body): ApiJson<UpdateViewBody>,
) -> Result<Json<SavedView>, ApiError> {
    Ok(Json(
        state
            .saved_views()
            .update(&id, body.patch.into_patch()?)
            .await?,
    ))
}

/// `DELETE /api/saved/views/{id}` → `{ ok: true }`.
#[utoipa::path(
    delete,
    path = "/api/saved/views/{id}",
    tag = "saved",
    params(("id" = String, Path, description = "The view id")),
    responses(
        (status = 200, description = "Deleted", body = OkResponse),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
        (status = 404, description = "No such saved view", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn delete_view(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<OkResponse>, ApiError> {
    state.saved_views().delete(&id).await?;
    Ok(Json(OkResponse { ok: true }))
}

/// The group's routes. The method router of each path lists its methods; a
/// wrong method is answered by the router's fallback (see `lib.rs`).
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/saved/queries", get(list_queries).post(create_query))
        .route(
            "/api/saved/queries/{id}",
            put(update_query).delete(delete_query),
        )
        .route("/api/saved/views", get(list_views).post(create_view))
        .route(
            "/api/saved/views/for-database",
            get(list_views_for_database),
        )
        .route(
            "/api/saved/views/{id}",
            put(update_view).delete(delete_view),
        )
}
