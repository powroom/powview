//! Saved queries and views over HTTP.
//!
//! Ports the server functions in `src/api/saved-queries.functions.ts` and
//! `src/api/saved-views.functions.ts` to REST routes. Reads validate like the
//! reference validators; the core modules own the file format, the limits and
//! the messages, so a hand-checked value that passes validation behaves
//! exactly as the reference's server would treat it.

use axum::Router;
use axum::body::Body;
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use axum::routing::any;

use powview_core::saved_queries;
use powview_core::saved_views::{self, SavedViewCreate, SavedViewDatabaseTarget, SavedViewTarget};

use crate::http::error::{ApiError, json_response};
use crate::http::principal::require_browser_user;
use crate::http::state::ApiState;
use crate::http::util::{decode_path, empty_response, guard_mutation};
use crate::routes::input;

mod body;

use self::body::{CreateQueryRequest, CreateViewRequest, UpdateQueryRequest, UpdateViewRequest};

/// One request.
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

#[allow(clippy::too_many_lines)]
async fn route(
    state: ApiState,
    uri: &Uri,
    method: &Method,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let tail = uri.path().strip_prefix("/api/saved").unwrap_or(uri.path());
    let Some(decoded) = decode_path(tail) else {
        return Ok(empty_response(StatusCode::BAD_REQUEST));
    };
    let path = decoded.trim_matches('/');
    let segments: Vec<&str> = if path.is_empty() {
        Vec::new()
    } else {
        path.split('/').collect()
    };
    match (method.as_str(), segments.as_slice()) {
        ("GET", ["queries"]) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            list_queries(&state, uri).await
        }
        ("POST", ["queries"]) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            create_query(&state, headers, body).await
        }
        ("PUT", ["queries", id]) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            update_query(&state, headers, id, body).await
        }
        ("DELETE", ["queries", id]) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            delete_query(&state, id).await
        }
        ("GET", ["views"]) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            list_views(&state, uri).await
        }
        ("GET", ["views", "for-database"]) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            list_views_for_database(&state, uri).await
        }
        ("POST", ["views"]) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            create_view(&state, headers, body).await
        }
        ("PUT", ["views", id]) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            update_view(&state, headers, id, body).await
        }
        ("DELETE", ["views", id]) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            delete_view(&state, id).await
        }
        _ => {
            let known = matches!(
                segments.as_slice(),
                ["queries"] | ["queries", _] | ["views"] | ["views", "for-database"] | ["views", _]
            );
            if known {
                let allowed: &[&str] = match segments.as_slice() {
                    ["queries"] | ["views"] => &["GET", "POST"],
                    ["views", "for-database"] => &["GET"],
                    _ => &["PUT", "DELETE"],
                };
                return Err(ApiError::method_not_allowed(allowed));
            }
            Err(ApiError::not_found("No such saved endpoint."))
        }
    }
}

/// Maps a core failure to the reference's shape (the reference throws).
fn saved_error(error: impl std::fmt::Display) -> ApiError {
    ApiError::Internal(error.to_string())
}

/// `GET /api/saved/queries?connectionId=` → `SavedQuery[]`, newest first.
#[utoipa::path(
    get,
    path = "/api/saved/queries",
    tag = "saved",
    params(("connectionId" = String, Query, description = "The connection id")),
    responses(
        (status = 200, description = "The saved queries"),
        (status = 401, description = "No principal"),
    )
)]
pub(crate) async fn list_queries(state: &ApiState, uri: &Uri) -> Result<Response, ApiError> {
    let connection_id = input::string(uri, "connectionId")?;
    let queries = saved_queries::list_saved_queries_in(&state.config().data_dir, &connection_id)
        .map_err(saved_error)?;
    json_response(&queries, StatusCode::OK)
}

/// `POST /api/saved/queries` → the stored `SavedQuery`.
#[utoipa::path(
    post,
    path = "/api/saved/queries",
    tag = "saved",
    responses(
        (status = 200, description = "The stored query"),
        (status = 400, description = "Invalid input"),
        (status = 401, description = "No principal"),
    )
)]
pub(crate) async fn create_query(
    state: &ApiState,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let CreateQueryRequest(input) = input::read_json_body(headers, body).await?;
    let query = saved_queries::create_saved_query_in(&state.config().data_dir, input)
        .map_err(saved_error)?;
    json_response(&query, StatusCode::OK)
}

/// `PUT /api/saved/queries/{id}` → the updated `SavedQuery`.
#[utoipa::path(
    put,
    path = "/api/saved/queries/{id}",
    tag = "saved",
    params(("id" = String, Path, description = "The query id")),
    responses(
        (status = 200, description = "The updated query"),
        (status = 400, description = "Invalid input"),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such saved query"),
    )
)]
pub(crate) async fn update_query(
    state: &ApiState,
    headers: &HeaderMap,
    id: &str,
    body: Body,
) -> Result<Response, ApiError> {
    let UpdateQueryRequest { patch } = input::read_json_body(headers, body).await?;
    let query = saved_queries::update_saved_query_in(&state.config().data_dir, id, patch).map_err(
        |error| match error {
            saved_queries::SavedQueryError::NotFound => {
                ApiError::not_found("Saved query not found.")
            }
            other => saved_error(other),
        },
    )?;
    json_response(&query, StatusCode::OK)
}

/// `DELETE /api/saved/queries/{id}` → `{ ok: true }`.
#[utoipa::path(
    delete,
    path = "/api/saved/queries/{id}",
    tag = "saved",
    params(("id" = String, Path, description = "The query id")),
    responses(
        (status = 200, description = "Deleted"),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such saved query"),
    )
)]
pub(crate) async fn delete_query(state: &ApiState, id: &str) -> Result<Response, ApiError> {
    saved_queries::delete_saved_query_in(&state.config().data_dir, id).map_err(
        |error| match error {
            saved_queries::SavedQueryError::NotFound => {
                ApiError::not_found("Saved query not found.")
            }
            other => saved_error(other),
        },
    )?;
    json_response(
        &crate::routes::auth::OkResponse { ok: true },
        StatusCode::OK,
    )
}

/// `GET /api/saved/views?connectionId=&database=&schema=&table=` →
/// `SavedView[]`, sorted by name ignoring case.
#[utoipa::path(
    get,
    path = "/api/saved/views",
    tag = "saved",
    responses(
        (status = 200, description = "The saved views"),
        (status = 401, description = "No principal"),
    )
)]
pub(crate) async fn list_views(state: &ApiState, uri: &Uri) -> Result<Response, ApiError> {
    let target = SavedViewTarget {
        connection_id: input::string(uri, "connectionId")?,
        database: input::string(uri, "database")?,
        schema: input::string(uri, "schema")?,
        table: input::string(uri, "table")?,
    };
    let views =
        saved_views::list_saved_views_in(&state.config().data_dir, &target).map_err(saved_error)?;
    json_response(&views, StatusCode::OK)
}

/// `GET /api/saved/views/for-database?connectionId=&database=` → `SavedView[]`.
#[utoipa::path(
    get,
    path = "/api/saved/views/for-database",
    tag = "saved",
    responses(
        (status = 200, description = "The saved views"),
        (status = 401, description = "No principal"),
    )
)]
pub(crate) async fn list_views_for_database(
    state: &ApiState,
    uri: &Uri,
) -> Result<Response, ApiError> {
    let target = SavedViewDatabaseTarget {
        connection_id: input::string(uri, "connectionId")?,
        database: input::string(uri, "database")?,
    };
    let views = saved_views::list_saved_views_for_database_in(&state.config().data_dir, &target)
        .map_err(saved_error)?;
    json_response(&views, StatusCode::OK)
}

/// `POST /api/saved/views` → the stored `SavedView`.
#[utoipa::path(
    post,
    path = "/api/saved/views",
    tag = "saved",
    responses(
        (status = 200, description = "The stored view"),
        (status = 400, description = "Invalid input"),
        (status = 401, description = "No principal"),
    )
)]
pub(crate) async fn create_view(
    state: &ApiState,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let CreateViewRequest {
        target,
        name,
        state: view_state,
    } = input::read_json_body(headers, body).await?;
    let input = SavedViewCreate {
        target,
        name,
        state: view_state,
    };
    let view =
        saved_views::create_saved_view_in(&state.config().data_dir, input).map_err(saved_error)?;
    json_response(&view, StatusCode::OK)
}

/// `PUT /api/saved/views/{id}` → the updated `SavedView`.
#[utoipa::path(
    put,
    path = "/api/saved/views/{id}",
    tag = "saved",
    params(("id" = String, Path, description = "The view id")),
    responses(
        (status = 200, description = "The updated view"),
        (status = 400, description = "Invalid input"),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such saved view"),
    )
)]
pub(crate) async fn update_view(
    state: &ApiState,
    headers: &HeaderMap,
    id: &str,
    body: Body,
) -> Result<Response, ApiError> {
    let UpdateViewRequest { patch } = input::read_json_body(headers, body).await?;
    let view = saved_views::update_saved_view_in(&state.config().data_dir, id, patch).map_err(
        |error| match error {
            saved_views::SavedViewError::NotFound => ApiError::not_found("Saved view not found."),
            other => saved_error(other),
        },
    )?;
    json_response(&view, StatusCode::OK)
}

/// `DELETE /api/saved/views/{id}` → `{ ok: true }`.
#[utoipa::path(
    delete,
    path = "/api/saved/views/{id}",
    tag = "saved",
    params(("id" = String, Path, description = "The view id")),
    responses(
        (status = 200, description = "Deleted"),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such saved view"),
    )
)]
pub(crate) async fn delete_view(state: &ApiState, id: &str) -> Result<Response, ApiError> {
    saved_views::delete_saved_view_in(&state.config().data_dir, id).map_err(
        |error| match error {
            saved_views::SavedViewError::NotFound => ApiError::not_found("Saved view not found."),
            other => saved_error(other),
        },
    )?;
    json_response(
        &crate::routes::auth::OkResponse { ok: true },
        StatusCode::OK,
    )
}

/// The group's routes.
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/saved/queries", any(handle))
        .route("/api/saved/queries/", any(handle))
        .route("/api/saved/queries/{*splat}", any(handle))
        .route("/api/saved/views", any(handle))
        .route("/api/saved/views/", any(handle))
        .route("/api/saved/views/{*splat}", any(handle))
}
