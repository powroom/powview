//! Role administration over HTTP.
//!
//! Ports the role server functions in `src/api/explorer.functions.ts`
//! (`listRoleDetailsFn`, `createRoleFn`, `alterRoleFn`, `dropRoleFn`,
//! `rolePrivilegesFn`, `applyRolePrivilegesFn`) plus `listRolesFn` to REST
//! routes. The client sends the wanted state, never SQL: the handlers validate
//! the body like the reference validators, then the core builders from
//! [`powview_core::role_admin`] and [`powview_core::role_privileges`] read the
//! catalog and build every statement. Passwords become SCRAM verifiers in
//! core and never reach the responses.

use axum::Router;
use axum::body::Body;
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use axum::routing::any;
use serde_json::{Map, Value};

use powview_core::introspect::DatabaseSetting;
use powview_core::role_admin::{self, DropRoleOptions, RoleDraft};
use powview_core::role_privileges::{
    self, DatabasePrivilegesDraft, RolePrivilegesDraft, SchemaLevel, SchemaPrivilegesDraft,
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
    let tail = uri.path().strip_prefix("/api/roles").unwrap_or(uri.path());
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
            details(&state, uri).await
        }
        ("GET", ["names"]) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            names(&state, uri).await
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
        ("GET", [name, "privileges"]) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            privileges(&state, uri, name).await
        }
        ("POST", [name, "privileges"]) => {
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            apply_privileges(&state, headers, name, body).await
        }
        _ => {
            let allowed: Option<&[&str]> = match segments.as_slice() {
                [] => Some(&["GET", "POST"]),
                ["names"] => Some(&["GET"]),
                [_] => Some(&["PUT", "DELETE"]),
                [_, "privileges"] => Some(&["GET", "POST"]),
                _ => None,
            };
            match allowed {
                Some(methods) => Err(ApiError::method_not_allowed(methods)),
                None => Err(ApiError::not_found("No such role endpoint.")),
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
pub(crate) async fn details(state: &ApiState, uri: &Uri) -> Result<Response, ApiError> {
    let object = query_object(uri, &["connectionId"]);
    let connection_id = zod::string(&object, "connectionId", "")?;
    let pooled = crate::routes::data_common::pool_for(state, connection_id, "").await?;
    let roles = role_admin::list_role_details(pooled.pool())
        .await
        .map_err(db_error)?;
    json_response(&roles, StatusCode::OK)
}

/// `GET /api/roles/names?connectionId=` → the role names.
#[utoipa::path(
    get,
    path = "/api/roles/names",
    tag = "roles",
    params(("connectionId" = String, Query, description = "The connection id")),
    responses(
        (status = 200, description = "The role names"),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such connection"),
    )
)]
pub(crate) async fn names(state: &ApiState, uri: &Uri) -> Result<Response, ApiError> {
    let object = query_object(uri, &["connectionId"]);
    let connection_id = zod::string(&object, "connectionId", "")?;
    let pooled = crate::routes::data_common::pool_for(state, connection_id, "").await?;
    let roles = powview_core::introspect::list_roles(pooled.pool())
        .await
        .map_err(db_error)?;
    json_response(&roles, StatusCode::OK)
}

/// One role-level setting, like the Roles form sends it.
fn role_setting(value: &Value, path: &str) -> Result<DatabaseSetting, ApiError> {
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

fn role_settings(map: &Map<String, Value>, path: &str) -> Result<Vec<DatabaseSetting>, ApiError> {
    let list = zod::check_array(map, "settings", path, 500, None, |value, path| {
        role_setting(value, path).map(|_| ())
    })?;
    list.iter()
        .map(|value| role_setting(value, ""))
        .collect::<Result<Vec<_>, _>>()
}

/// The `RoleDraft` of the role validators, validated like the reference.
fn role_draft(value: &Value, path: &str) -> Result<RoleDraft, ApiError> {
    let map = zod::object(value, path)?;
    let name = zod::trimmed(zod::string(map, "name", path)?);
    zod::max_chars(name, 200, &zod::join(path, "name"))?;
    let password = match zod::nullable_string(map, "password", path)? {
        None => None,
        Some(text) => {
            zod::max_chars(text, 1000, &zod::join(path, "password"))?;
            Some(text.to_owned())
        }
    };
    // The validator caps the limit at the i32 range, so the cast is exact.
    let connection_limit =
        zod::nullable_int_union(map, "connectionLimit", path, -2_147_483_648, 2_147_483_647)?
            .map(|limit| limit as i32);
    let valid_until = match zod::nullable_string(map, "validUntil", path)? {
        None => None,
        Some(text) => {
            zod::max_chars(text, 64, &zod::join(path, "validUntil"))?;
            Some(text.to_owned())
        }
    };
    let member_of = zod::check_array(map, "memberOf", path, 500, None, |value, path| {
        let member = match value {
            Value::String(text) => text.as_str(),
            _ => {
                return Err(ApiError::bad_request(zod::at(
                    path,
                    format!(
                        "Invalid input: expected string, received {}",
                        zod::received(value)
                    ),
                )));
            }
        };
        zod::max_chars(member, 200, path)?;
        Ok(())
    })?;
    let member_of = member_of
        .iter()
        .filter_map(serde_json::Value::as_str)
        .map(str::to_owned)
        .collect();
    let comment = match zod::nullable_string(map, "comment", path)? {
        None => None,
        Some(text) => {
            zod::max_chars(text, 10_000, &zod::join(path, "comment"))?;
            Some(text.to_owned())
        }
    };
    Ok(RoleDraft {
        name: name.to_owned(),
        can_login: zod::boolean(map, "canLogin", path)?,
        password,
        superuser: zod::boolean(map, "superuser", path)?,
        create_db: zod::boolean(map, "createDb", path)?,
        create_role: zod::boolean(map, "createRole", path)?,
        inherit: zod::boolean(map, "inherit", path)?,
        replication: zod::boolean(map, "replication", path)?,
        bypass_rls: zod::boolean(map, "bypassRls", path)?,
        connection_limit,
        valid_until,
        member_of,
        comment,
        settings: role_settings(map, path)?,
    })
}

/// `POST /api/roles` with the wanted state → `RoleAdminResult`.
#[utoipa::path(
    post,
    path = "/api/roles",
    tag = "roles",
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
        Some(value) => role_draft(value, "draft")?,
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
    let result = role_admin::create_role(pooled.pool(), &conn, &draft)
        .await
        .map_err(db_error)?;
    json_response(&result, StatusCode::OK)
}

/// `PUT /api/roles/{name}` with the wanted state → `RoleAdminResult`.
#[utoipa::path(
    put,
    path = "/api/roles/{name}",
    tag = "roles",
    params(("name" = String, Path, description = "The role name")),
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
    let draft = match zod::get(object, "draft") {
        Some(value) => role_draft(value, "draft")?,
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
    let result = role_admin::alter_role(pooled.pool(), &conn, name, &draft)
        .await
        .map_err(db_error)?;
    json_response(&result, StatusCode::OK)
}

/// `DELETE /api/roles/{name}` → `RoleAdminResult`.
#[utoipa::path(
    delete,
    path = "/api/roles/{name}",
    tag = "roles",
    params(("name" = String, Path, description = "The role name")),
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
    let reassign_to = match zod::nullable_string(object, "reassignTo", "")? {
        None => None,
        Some(target) => {
            zod::max_chars(target, 200, "reassignTo")?;
            Some(target.to_owned())
        }
    };
    let options = DropRoleOptions {
        reassign_to,
        drop_owned: zod::boolean(object, "dropOwned", "")?,
    };
    let conn = crate::routes::data_common::connection(connection_id).await?;
    let pooled = state
        .pools()
        .pool_for(&conn.id, None)
        .await
        .map_err(|error| ApiError::Internal(error.to_string()))?;
    let result = role_admin::drop_role(pooled.pool(), &conn, name, &options)
        .await
        .map_err(db_error)?;
    json_response(&result, StatusCode::OK)
}

/// `GET /api/roles/{name}/privileges` → `RolePrivileges`.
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
        (status = 404, description = "No such connection"),
    )
)]
pub(crate) async fn privileges(
    state: &ApiState,
    uri: &Uri,
    name: &str,
) -> Result<Response, ApiError> {
    let mut object = Map::new();
    for key in ["connectionId", "database"] {
        if let Some(value) = query_param(uri, key) {
            object.insert(key.to_owned(), Value::String(value));
        }
    }
    let connection_id = zod::string(&object, "connectionId", "")?;
    let database = zod::string(&object, "database", "")?;
    let pooled = crate::routes::data_common::pool_for(state, connection_id, database).await?;
    let privileges = role_privileges::read_role_privileges(pooled.pool(), name)
        .await
        .map_err(db_error)?;
    json_response(&privileges, StatusCode::OK)
}

/// One database switch of a privilege draft.
fn privilege_database(value: &Value, path: &str) -> Result<DatabasePrivilegesDraft, ApiError> {
    let map = zod::object(value, path)?;
    let name = zod::string(map, "name", path)?;
    zod::max_chars(name, 200, &zod::join(path, "name"))?;
    Ok(DatabasePrivilegesDraft {
        name: name.to_owned(),
        connect: zod::boolean(map, "connect", path)?,
        create: zod::boolean(map, "create", path)?,
        temporary: zod::boolean(map, "temporary", path)?,
    })
}

/// One schema level of a privilege draft.
fn privilege_schema(value: &Value, path: &str) -> Result<SchemaPrivilegesDraft, ApiError> {
    let map = zod::object(value, path)?;
    let name = zod::string(map, "name", path)?;
    zod::max_chars(name, 200, &zod::join(path, "name"))?;
    let level = match zod::enum_field(map, "level", &["none", "read", "write"], path)? {
        "none" => SchemaLevel::None,
        "read" => SchemaLevel::Read,
        _ => SchemaLevel::Write,
    };
    Ok(SchemaPrivilegesDraft {
        name: name.to_owned(),
        level,
    })
}

/// The `RolePrivilegesDraft`, validated like the reference.
fn privileges_draft(value: &Value, path: &str) -> Result<RolePrivilegesDraft, ApiError> {
    let map = zod::object(value, path)?;
    let databases = zod::check_array(map, "databases", path, 500, None, |value, path| {
        privilege_database(value, path).map(|_| ())
    })?;
    let databases = databases
        .iter()
        .map(|value| privilege_database(value, ""))
        .collect::<Result<Vec<_>, _>>()?;
    let schemas = zod::check_array(map, "schemas", path, 1000, None, |value, path| {
        privilege_schema(value, path).map(|_| ())
    })?;
    let schemas = schemas
        .iter()
        .map(|value| privilege_schema(value, ""))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(RolePrivilegesDraft { databases, schemas })
}

/// `POST /api/roles/{name}/privileges` → `DatabaseAdminResult`.
#[utoipa::path(
    post,
    path = "/api/roles/{name}/privileges",
    tag = "roles",
    params(("name" = String, Path, description = "The role name")),
    responses(
        (status = 200, description = "The admin result"),
        (status = 400, description = "Invalid input"),
        (status = 401, description = "No principal"),
        (status = 404, description = "No such connection"),
    )
)]
pub(crate) async fn apply_privileges(
    state: &ApiState,
    headers: &HeaderMap,
    name: &str,
    body: Body,
) -> Result<Response, ApiError> {
    let value = read_json(headers, body).await?;
    let object = zod::object(&value, "")?;
    let connection_id = zod::string(object, "connectionId", "")?;
    let database = zod::string(object, "database", "")?;
    let draft = match zod::get(object, "draft") {
        Some(value) => privileges_draft(value, "draft")?,
        None => {
            return Err(ApiError::bad_request(
                "draft: Invalid input: expected object, received undefined",
            ));
        }
    };
    let conn = crate::routes::data_common::connection(connection_id).await?;
    let pooled = crate::routes::data_common::pool_for(state, &conn.id, database).await?;
    let result = role_privileges::apply_role_privileges(pooled.pool(), &conn, name, &draft)
        .await
        .map_err(db_error)?;
    json_response(&result, StatusCode::OK)
}

/// The group's routes.
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/roles", any(handle))
        .route("/api/roles/", any(handle))
        .route("/api/roles/{*splat}", any(handle))
}
