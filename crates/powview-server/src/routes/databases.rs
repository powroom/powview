//! Database administration over HTTP.
//!
//! Ports the `*Database*` server functions in `src/api/explorer.functions.ts`
//! (`listDatabasesFn`, `listAllDatabasesFn`, `databaseCreateOptionsFn`,
//! `createDatabaseFn`, `alterDatabaseFn`, `dropDatabaseFn`) and the reads
//! `databaseOverviewFn` and `serverInfoFn` to REST routes. The client sends the
//! wanted state, never SQL: the handlers validate the body like the reference
//! validators, then the core builders from [`powview_core::db_admin`] read the
//! catalog and build every statement.

use axum::Router;
use axum::body::Body;
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use axum::routing::any;
use serde_json::{Map, Value};

use powview_core::db_admin::{
    self, DatabaseCreateDraft, DatabaseDraft, DatabaseStrategy, LocaleProvider,
};
use powview_core::introspect::DatabaseSetting;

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
    let tail = uri
        .path()
        .strip_prefix("/api/databases")
        .unwrap_or(uri.path());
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
        ("GET", []) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            list(&state, uri, false).await
        }
        ("GET", ["all"]) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            list(&state, uri, true).await
        }
        ("GET", ["create-options"]) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            create_options(&state, uri).await
        }
        ("GET", ["server-info"]) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            server_info(&state, uri).await
        }
        ("GET", [name, "overview"]) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            overview(&state, uri, name).await
        }
        ("POST", []) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            create(&state, headers, body).await
        }
        ("PUT", [name]) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            alter(&state, headers, name, body).await
        }
        ("DELETE", [name]) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            drop(&state, headers, name, body).await
        }
        _ => {
            let allowed: Option<&[&str]> = match segments.as_slice() {
                [] => Some(&["GET", "POST"]),
                ["all"] | ["create-options"] | ["server-info"] | [_, "overview"] => Some(&["GET"]),
                [_] => Some(&["PUT", "DELETE"]),
                _ => None,
            };
            match allowed {
                Some(methods) => Err(ApiError::method_not_allowed(methods)),
                None => Err(ApiError::not_found("No such database endpoint.")),
            }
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

/// Builds `{ key: value }` from the query string for the required keys, so the
/// missing-key messages match the reference validators.
fn query_object(uri: &Uri, keys: &[&str]) -> Map<String, Value> {
    let mut object = Map::new();
    for key in keys {
        if let Some(value) = query_param(uri, key) {
            object.insert((*key).to_owned(), Value::String(value));
        }
    }
    object
}

/// Maps a core failure to the reference's 500 shape (the reference throws).
fn db_error(error: impl std::fmt::Display) -> ApiError {
    ApiError::Internal(error.to_string())
}

/// `GET /api/databases[?/all]` → `DatabaseInfo[]`.
#[utoipa::path(
    get,
    path = "/api/databases",
    tag = "databases",
    params(("connectionId" = String, Query, description = "The connection id")),
    responses(
        (status = 200, description = "The databases"),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such connection"),
    )
)]
pub(crate) async fn list(state: &ApiState, uri: &Uri, all: bool) -> Result<Response, ApiError> {
    let object = query_object(uri, &["connectionId"]);
    let connection_id = zod::string(&object, "connectionId", "")?;
    let pooled = crate::routes::data_common::pool_for(state, connection_id, "").await?;
    let databases = powview_core::introspect::list_databases(pooled.pool(), all)
        .await
        .map_err(db_error)?;
    json_response(&databases, StatusCode::OK)
}

/// `GET /api/databases/create-options` → the New database dialog choices.
#[utoipa::path(
    get,
    path = "/api/databases/create-options",
    tag = "databases",
    params(("connectionId" = String, Query, description = "The connection id")),
    responses(
        (status = 200, description = "The create options"),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such connection"),
    )
)]
pub(crate) async fn create_options(state: &ApiState, uri: &Uri) -> Result<Response, ApiError> {
    let object = query_object(uri, &["connectionId"]);
    let connection_id = zod::string(&object, "connectionId", "")?;
    let pooled = crate::routes::data_common::pool_for(state, connection_id, "").await?;
    let options = powview_core::introspect::get_database_create_options(pooled.pool())
        .await
        .map_err(db_error)?;
    json_response(&options, StatusCode::OK)
}

/// `GET /api/databases/server-info` → `ServerInfo`.
#[utoipa::path(
    get,
    path = "/api/databases/server-info",
    tag = "databases",
    params(
        ("connectionId" = String, Query, description = "The connection id"),
        ("database" = String, Query, description = "The database to connect to"),
    ),
    responses(
        (status = 200, description = "The server info"),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such connection"),
    )
)]
pub(crate) async fn server_info(state: &ApiState, uri: &Uri) -> Result<Response, ApiError> {
    let object = query_object(uri, &["connectionId", "database"]);
    let connection_id = zod::string(&object, "connectionId", "")?;
    let database = zod::string(&object, "database", "")?;
    let pooled = crate::routes::data_common::pool_for(state, connection_id, database).await?;
    let info = powview_core::introspect::get_server_info(pooled.pool())
        .await
        .map_err(db_error)?;
    json_response(&info, StatusCode::OK)
}

/// `GET /api/databases/{name}/overview` → `DatabaseOverview`.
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
        (status = 401, description = "No principal"),
        (status = 404, description = "No such connection"),
    )
)]
pub(crate) async fn overview(
    state: &ApiState,
    uri: &Uri,
    name: &str,
) -> Result<Response, ApiError> {
    let object = query_object(uri, &["connectionId"]);
    let connection_id = zod::string(&object, "connectionId", "")?;
    let pooled = crate::routes::data_common::pool_for(state, connection_id, name).await?;
    let overview = powview_core::introspect::get_database_overview(pooled.pool())
        .await
        .map_err(db_error)?;
    json_response(&overview, StatusCode::OK)
}

/// One database setting, like the dialog sends it.
fn database_setting(value: &Value, path: &str) -> Result<DatabaseSetting, ApiError> {
    let map = zod::object(value, path)?;
    let name = zod::string(map, "name", path)?;
    zod::max_chars(name, 200, &zod::join(path, "name"))?;
    let value_text = zod::string(map, "value", path)?;
    zod::max_chars(value_text, 10_000, &zod::join(path, "value"))?;
    Ok(DatabaseSetting {
        name: name.to_owned(),
        value: value_text.to_owned(),
    })
}

/// The `DatabaseDraft` of `alterDatabase`, validated like the reference.
fn database_draft(value: &Value, path: &str) -> Result<DatabaseDraft, ApiError> {
    let map = zod::object(value, path)?;
    let name = zod::trimmed(zod::string(map, "name", path)?);
    zod::max_chars(name, 200, &zod::join(path, "name"))?;
    let owner = zod::trimmed(zod::string(map, "owner", path)?);
    if owner.is_empty() {
        return Err(ApiError::bad_request(zod::at(
            &zod::join(path, "owner"),
            "Owner is required.",
        )));
    }
    zod::max_chars(owner, 200, &zod::join(path, "owner"))?;
    let comment = match zod::nullable_string(map, "comment", path)? {
        None => None,
        Some(text) => {
            zod::max_chars(text, 10_000, &zod::join(path, "comment"))?;
            Some(text.to_owned())
        }
    };
    // The validator caps the limit at i32::MAX, so the cast is exact.
    let connection_limit =
        zod::nullable_int_union(map, "connectionLimit", path, -1, 2_147_483_647)?
            .map(|limit| limit as i32);
    let allow_connections = zod::boolean(map, "allowConnections", path)?;
    let settings = zod::check_array(map, "settings", path, 500, None, |value, path| {
        database_setting(value, path).map(|_| ())
    })?;
    let settings = settings
        .iter()
        .map(|value| database_setting(value, ""))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(DatabaseDraft {
        name: name.to_owned(),
        owner: owner.to_owned(),
        comment,
        connection_limit,
        allow_connections,
        settings: Some(settings),
    })
}

/// `PUT /api/databases/{name}` with the wanted state → `DatabaseAdminResult`.
#[utoipa::path(
    put,
    path = "/api/databases/{name}",
    tag = "databases",
    params(("name" = String, Path, description = "The database name")),
    responses(
        (status = 200, description = "The admin result"),
        (status = 400, description = "Invalid input"),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such connection"),
    )
)]
pub(crate) async fn alter(
    state: &ApiState,
    headers: &HeaderMap,
    name: &str,
    body: Body,
) -> Result<Response, ApiError> {
    let value = read_json(headers, body).await?;
    let object = zod::object(&value, "")?;
    let connection_id = zod::string(object, "connectionId", "")?;
    let desired = match zod::get(object, "desired") {
        Some(value) => database_draft(value, "desired")?,
        None => {
            return Err(ApiError::bad_request(
                "desired: Invalid input: expected object, received undefined",
            ));
        }
    };
    let conn = crate::routes::data_common::connection(connection_id).await?;
    let pooled = state
        .pools()
        .pool_for(&conn.id, None)
        .await
        .map_err(|error| ApiError::Internal(error.to_string()))?;
    let result = db_admin::alter_database(pooled.pool(), state.pools(), &conn, name, &desired)
        .await
        .map_err(db_error)?;
    json_response(&result, StatusCode::OK)
}

/// A nullable trimmed text field with a max length (`s.string().max(n).nullable()`).
fn nullable_text(
    map: &Map<String, Value>,
    key: &str,
    path: &str,
    max: usize,
) -> Result<Option<String>, ApiError> {
    match zod::nullable_string(map, key, path)? {
        None => Ok(None),
        Some(text) => {
            zod::max_chars(text, max, &zod::join(path, key))?;
            Ok(Some(text.to_owned()))
        }
    }
}

/// The `DatabaseCreateDraft` of `createDatabase`, validated like the reference.
#[allow(clippy::too_many_lines)]
fn database_create_draft(value: &Value, path: &str) -> Result<DatabaseCreateDraft, ApiError> {
    let map = zod::object(value, path)?;
    let name = zod::string(map, "name", path)?;
    zod::max_chars(name, 200, &zod::join(path, "name"))?;
    let owner = nullable_text(map, "owner", path, 200)?;
    let template = nullable_text(map, "template", path, 200)?;
    let encoding = nullable_text(map, "encoding", path, 200)?;
    let locale_provider =
        match zod::nullable_enum_field(map, "localeProvider", &["libc", "icu", "builtin"], path)? {
            None => None,
            Some("libc") => Some(LocaleProvider::Libc),
            Some("icu") => Some(LocaleProvider::Icu),
            Some(_) => Some(LocaleProvider::Builtin),
        };
    let locale = nullable_text(map, "locale", path, 1000)?;
    let lc_collate = nullable_text(map, "lcCollate", path, 1000)?;
    let lc_ctype = nullable_text(map, "lcCtype", path, 1000)?;
    let icu_locale = nullable_text(map, "icuLocale", path, 1000)?;
    let icu_rules = nullable_text(map, "icuRules", path, 1000)?;
    let builtin_locale = nullable_text(map, "builtinLocale", path, 1000)?;
    let collation_version = nullable_text(map, "collationVersion", path, 1000)?;
    let tablespace = nullable_text(map, "tablespace", path, 200)?;
    let strategy = match zod::nullable_enum_field(map, "strategy", &["wal_log", "file_copy"], path)?
    {
        None => None,
        Some("wal_log") => Some(DatabaseStrategy::WalLog),
        Some(_) => Some(DatabaseStrategy::FileCopy),
    };
    let allow_connections = zod::boolean(map, "allowConnections", path)?;
    let connection_limit =
        zod::nullable_int_union(map, "connectionLimit", path, -2_147_483_648, 2_147_483_647)?;
    let is_template = zod::boolean(map, "isTemplate", path)?;
    let oid = zod::nullable_int_union(map, "oid", path, -2_147_483_648, 4_294_967_295)?;
    let comment = nullable_text(map, "comment", path, 10_000)?;
    let settings = zod::check_array(
        map,
        "settings",
        path,
        100,
        Some("Too many settings (max 100)."),
        |value, path| database_setting(value, path).map(|_| ()),
    )?;
    let settings = settings
        .iter()
        .map(|value| database_setting(value, ""))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(DatabaseCreateDraft {
        name: name.to_owned(),
        owner,
        template,
        encoding,
        locale_provider,
        locale,
        lc_collate,
        lc_ctype,
        icu_locale,
        icu_rules,
        builtin_locale,
        collation_version,
        tablespace,
        strategy,
        allow_connections,
        connection_limit,
        is_template,
        oid,
        comment,
        settings,
    })
}

/// `POST /api/databases` with the wanted options → `DatabaseAdminResult`.
#[utoipa::path(
    post,
    path = "/api/databases",
    tag = "databases",
    responses(
        (status = 200, description = "The admin result"),
        (status = 400, description = "Invalid input"),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such connection"),
    )
)]
pub(crate) async fn create(
    state: &ApiState,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let value = read_json(headers, body).await?;
    let object = zod::object(&value, "")?;
    let connection_id = zod::string(object, "connectionId", "")?;
    let draft = match zod::get(object, "draft") {
        Some(value) => database_create_draft(value, "draft")?,
        None => {
            return Err(ApiError::bad_request(
                "draft: Invalid input: expected object, received undefined",
            ));
        }
    };
    let conn = crate::routes::data_common::connection(connection_id).await?;
    let pooled = state
        .pools()
        .pool_for(&conn.id, None)
        .await
        .map_err(|error| ApiError::Internal(error.to_string()))?;
    let result = db_admin::create_database(pooled.pool(), state.pools(), &conn, &draft)
        .await
        .map_err(db_error)?;
    json_response(&result, StatusCode::OK)
}

/// `DELETE /api/databases/{name}` → `DatabaseAdminResult`.
#[utoipa::path(
    delete,
    path = "/api/databases/{name}",
    tag = "databases",
    params(("name" = String, Path, description = "The database name")),
    responses(
        (status = 200, description = "The admin result"),
        (status = 400, description = "Invalid input"),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such connection"),
    )
)]
pub(crate) async fn drop(
    state: &ApiState,
    headers: &HeaderMap,
    name: &str,
    body: Body,
) -> Result<Response, ApiError> {
    let value = read_json(headers, body).await?;
    let object = zod::object(&value, "")?;
    let connection_id = zod::string(object, "connectionId", "")?;
    let force = zod::boolean(object, "force", "")?;
    let conn = crate::routes::data_common::connection(connection_id).await?;
    let result = db_admin::drop_database(state.pools(), &conn, name, force)
        .await
        .map_err(db_error)?;
    json_response(&result, StatusCode::OK)
}

/// The group's routes.
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/databases", any(handle))
        .route("/api/databases/", any(handle))
        .route("/api/databases/{*splat}", any(handle))
}
