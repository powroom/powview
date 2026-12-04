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
use serde_json::{Map, Value};

use powview_core::data::{Filter, FilterOperator, Sort, SortDirection};
use powview_core::saved_queries::{self, SavedQueryCreate, SavedQueryPatch};
use powview_core::saved_views::{
    self, SavedViewCreate, SavedViewDatabaseTarget, SavedViewPatch, SavedViewState, SavedViewTarget,
};

use crate::http::error::{ApiError, json_response};
use crate::http::principal::UNAUTHENTICATED_MESSAGE;
use crate::http::state::ApiState;
use crate::http::util::{decode_path, empty_response, guard_mutation, query_param, read_json};
use crate::routes::zod;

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
            require_auth(&state, headers).await?;
            list_queries(&state, uri).await
        }
        ("POST", ["queries"]) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            create_query(&state, headers, body).await
        }
        ("PUT", ["queries", id]) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            update_query(&state, headers, id, body).await
        }
        ("DELETE", ["queries", id]) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            delete_query(&state, id).await
        }
        ("GET", ["views"]) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            list_views(&state, uri).await
        }
        ("GET", ["views", "for-database"]) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            list_views_for_database(&state, uri).await
        }
        ("POST", ["views"]) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            create_view(&state, headers, body).await
        }
        ("PUT", ["views", id]) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            update_view(&state, headers, id, body).await
        }
        ("DELETE", ["views", id]) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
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

/// Requires a resolved user, like the other browser routes: an API token is
/// not a credential here, whatever its scope.
async fn require_auth(state: &ApiState, headers: &HeaderMap) -> Result<(), ApiError> {
    match crate::http::principal::authenticate_parts(headers, false, state).await? {
        Some(powview_core::token::Principal::User { .. }) => Ok(()),
        Some(_) | None => Err(ApiError::unauthenticated(UNAUTHENTICATED_MESSAGE)),
    }
}

/// Builds `{ key: value }` from the query string for the required keys.
fn query_object(uri: &Uri, keys: &[&str]) -> Map<String, Value> {
    let mut object = Map::new();
    for key in keys {
        if let Some(value) = query_param(uri, key) {
            object.insert((*key).to_owned(), Value::String(value));
        }
    }
    object
}

/// Maps a core failure to the reference's shape (the reference throws).
fn saved_error(error: impl std::fmt::Display) -> ApiError {
    ApiError::Internal(error.to_string())
}

/// A trimmed, length-checked name, like the reference's name schemas.
fn clean_name(value: &str, path: &str, max: usize, message: &str) -> Result<String, ApiError> {
    let trimmed = powview_core::text::javascript_trim(value);
    if trimmed.is_empty() {
        return Err(ApiError::bad_request(zod::at(path, "Name is required.")));
    }
    if trimmed.chars().count() > max {
        return Err(ApiError::bad_request(zod::at(path, message)));
    }
    Ok(trimmed.to_owned())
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
    let object = query_object(uri, &["connectionId"]);
    let connection_id = zod::string(&object, "connectionId", "")?;
    let queries = saved_queries::list_saved_queries_in(&state.config().data_dir, connection_id)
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
    let value = read_json(headers, body).await?;
    let object = zod::object(&value, "")?;
    let name = zod::string(object, "name", "")?;
    let name = clean_name(name, "name", 120, "Name must be 120 characters or fewer.")?;
    let sql = zod::string(object, "sql", "")?;
    if sql.chars().count() > 1_000_000 {
        return Err(ApiError::bad_request("sql: SQL is too long (max 1 MB)."));
    }
    let connection_id = zod::nullable_string(object, "connectionId", "")?.map(str::to_owned);
    let database = zod::nullable_string(object, "database", "")?.map(str::to_owned);
    let input = SavedQueryCreate {
        name,
        sql: sql.to_owned(),
        connection_id,
        database,
    };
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
    let value = read_json(headers, body).await?;
    let object = zod::object(&value, "")?;
    let patch = match zod::get(object, "patch") {
        Some(value) => query_patch(value, "patch")?,
        None => {
            return Err(ApiError::bad_request(
                "patch: Invalid input: expected object, received undefined",
            ));
        }
    };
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

/// The `SavedQueryPatch`, validated like the reference validators.
fn query_patch(value: &Value, path: &str) -> Result<SavedQueryPatch, ApiError> {
    let map = zod::object(value, path)?;
    let name = match zod::optional_string(map, "name", path)? {
        None => None,
        Some(text) => Some(clean_name(
            text,
            &zod::join(path, "name"),
            120,
            "Name must be 120 characters or fewer.",
        )?),
    };
    let sql = match zod::optional_string(map, "sql", path)? {
        None => None,
        Some(text) => {
            if text.chars().count() > 1_000_000 {
                return Err(ApiError::bad_request(zod::at(
                    &zod::join(path, "sql"),
                    "SQL is too long (max 1 MB).",
                )));
            }
            Some(text.to_owned())
        }
    };
    let connection_id = zod::patch_string(map, "connectionId", path)?;
    let database = zod::patch_string(map, "database", path)?;
    Ok(SavedQueryPatch {
        name,
        sql,
        connection_id,
        database,
    })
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
    json_response(&serde_json::json!({ "ok": true }), StatusCode::OK)
}

/// A sort column, validated like the reference.
fn view_sort(value: &Value, path: &str) -> Result<Sort, ApiError> {
    let map = zod::object(value, path)?;
    let column = zod::string(map, "column", path)?.to_owned();
    let direction = match zod::enum_field(map, "direction", &["asc", "desc"], path)? {
        "asc" => SortDirection::Asc,
        _ => SortDirection::Desc,
    };
    Ok(Sort { column, direction })
}

/// A filter, validated like the reference.
fn view_filter(value: &Value, path: &str) -> Result<Filter, ApiError> {
    use FilterOperator as Op;
    let map = zod::object(value, path)?;
    let column = zod::string(map, "column", path)?.to_owned();
    let op = match zod::enum_field(
        map,
        "op",
        &[
            "eq",
            "neq",
            "gt",
            "gte",
            "lt",
            "lte",
            "contains",
            "not_contains",
            "starts_with",
            "ends_with",
            "in",
            "is_null",
            "not_null",
        ],
        path,
    )? {
        "eq" => Op::Eq,
        "neq" => Op::Neq,
        "gt" => Op::Gt,
        "gte" => Op::Gte,
        "lt" => Op::Lt,
        "lte" => Op::Lte,
        "contains" => Op::Contains,
        "not_contains" => Op::NotContains,
        "starts_with" => Op::StartsWith,
        "ends_with" => Op::EndsWith,
        "in" => Op::In,
        "is_null" => Op::IsNull,
        _ => Op::NotNull,
    };
    let filter_value = zod::optional_string(map, "value", path)?.map(str::to_owned);
    Ok(Filter {
        column,
        op,
        value: filter_value,
    })
}

/// A view state, validated like the reference (limits included).
fn view_state(value: &Value, path: &str) -> Result<SavedViewState, ApiError> {
    let map = zod::object(value, path)?;
    let sort = zod::check_array(
        map,
        "sort",
        path,
        20,
        Some("Too many sort columns (max 20)."),
        |value, path| view_sort(value, path).map(|_| ()),
    )?;
    let sort = sort
        .iter()
        .map(|value| view_sort(value, ""))
        .collect::<Result<Vec<_>, _>>()?;
    let filters = zod::check_array(
        map,
        "filters",
        path,
        50,
        Some("Too many filters (max 50)."),
        |value, path| view_filter(value, path).map(|_| ()),
    )?;
    let filters = filters
        .iter()
        .map(|value| view_filter(value, ""))
        .collect::<Result<Vec<_>, _>>()?;
    for key in ["where", "q"] {
        if let Some(text) = zod::nullable_string(map, key, path)?
            && text.chars().count() > 10_000
        {
            return Err(ApiError::bad_request(zod::at(
                &zod::join(path, key),
                "The text is too long (max 10,000 characters).",
            )));
        }
    }
    let hidden = zod::check_array(
        map,
        "hiddenColumns",
        path,
        2000,
        Some("Too many hidden columns (max 2000)."),
        |value, path| match value {
            Value::String(_) => Ok(()),
            other => Err(ApiError::bad_request(zod::at(
                path,
                format!(
                    "Invalid input: expected string, received {}",
                    zod::received(other)
                ),
            ))),
        },
    )?;
    let hidden_columns = hidden
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let get_text = |key: &str| match zod::get(map, key) {
        Some(Value::String(text)) => Some(text.clone()),
        _ => None,
    };
    Ok(SavedViewState {
        sort,
        filters,
        where_clause: get_text("where"),
        q: get_text("q"),
        hidden_columns,
    })
}

/// The `SavedViewTarget` of the reference validators.
fn view_target(value: &Value, path: &str) -> Result<SavedViewTarget, ApiError> {
    let map = zod::object(value, path)?;
    Ok(SavedViewTarget {
        connection_id: zod::string(map, "connectionId", path)?.to_owned(),
        database: zod::string(map, "database", path)?.to_owned(),
        schema: zod::string(map, "schema", path)?.to_owned(),
        table: zod::string(map, "table", path)?.to_owned(),
    })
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
    let object = {
        let mut object = Map::new();
        for key in ["connectionId", "database", "schema", "table"] {
            if let Some(value) = query_param(uri, key) {
                object.insert((*key).to_owned(), Value::String(value));
            }
        }
        object
    };
    let target = view_target(&Value::Object(object), "")?;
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
    let object = {
        let mut object = Map::new();
        for key in ["connectionId", "database"] {
            if let Some(value) = query_param(uri, key) {
                object.insert((*key).to_owned(), Value::String(value));
            }
        }
        object
    };
    let target = SavedViewDatabaseTarget {
        connection_id: zod::string(&object, "connectionId", "")?.to_owned(),
        database: zod::string(&object, "database", "")?.to_owned(),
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
    let value = read_json(headers, body).await?;
    let object = zod::object(&value, "")?;
    let target = view_target(&Value::Object(object.clone()), "")?;
    let name = zod::string(object, "name", "")?;
    let name = clean_name(name, "name", 80, "Name must be 80 characters or fewer.")?;
    let state_value = zod::get(object, "state").ok_or_else(|| {
        ApiError::bad_request("state: Invalid input: expected object, received undefined")
    })?;
    let view_state = view_state(state_value, "state")?;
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
    let value = read_json(headers, body).await?;
    let object = zod::object(&value, "")?;
    let patch = match zod::get(object, "patch") {
        Some(value) => view_patch(value, "patch")?,
        None => {
            return Err(ApiError::bad_request(
                "patch: Invalid input: expected object, received undefined",
            ));
        }
    };
    let view = saved_views::update_saved_view_in(&state.config().data_dir, id, patch).map_err(
        |error| match error {
            saved_views::SavedViewError::NotFound => ApiError::not_found("Saved view not found."),
            other => saved_error(other),
        },
    )?;
    json_response(&view, StatusCode::OK)
}

/// The `SavedViewPatch`, validated like the reference validators.
fn view_patch(value: &Value, path: &str) -> Result<SavedViewPatch, ApiError> {
    let map = zod::object(value, path)?;
    let name = match zod::optional_string(map, "name", path)? {
        None => None,
        Some(text) => Some(clean_name(
            text,
            &zod::join(path, "name"),
            80,
            "Name must be 80 characters or fewer.",
        )?),
    };
    let view_state = match zod::get(map, "state") {
        None => None,
        Some(Value::Null) => {
            return Err(ApiError::bad_request(zod::at(
                &zod::join(path, "state"),
                "Invalid input: expected object, received null",
            )));
        }
        Some(state) => Some(view_state(state, &zod::join(path, "state"))?),
    };
    Ok(SavedViewPatch {
        name,
        state: view_state,
    })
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
    json_response(&serde_json::json!({ "ok": true }), StatusCode::OK)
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
