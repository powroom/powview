//! `/api/v1/connections` and `/api/v1/connections/:id/*`.

use axum::body::Body;
use axum::http::{HeaderMap, StatusCode, Uri};
use powview_core::agent;
use powview_core::store::{self, MANAGED_ERROR};
use powview_core::types::{ConnectionConfig, ConnectionInput, SslMode};
use serde::Serialize;

use crate::http::error::{ApiError, json_response};
use crate::http::state::ApiState;
use crate::http::util::{query_param, read_json};
use crate::routes::v1::access::{
    AiFields, DEFAULT_COLOR, check_ssh, connection_view, create_ai_fields, edit_ai_fields,
    find_connection, require_access, require_connection_admin, store_call, visible_connections,
};
use crate::routes::v1::body::connection_body;

/// `{ ok: true }`.
#[derive(Debug, Serialize)]
pub(crate) struct OkResponse {
    /// Always `true` on success.
    pub ok: bool,
}

/// `GET /api/v1/connections`: every visible connection with this principal's
/// access, hiding the ones with no access at all.
///
/// # Errors
/// [`ApiError`] when the store cannot be read.
pub(crate) async fn list(
    state: &ApiState,
    principal: &powview_core::token::Principal,
) -> Result<axum::response::Response, ApiError> {
    let connections = visible_connections(state, principal).await?;
    let mut rows = Vec::new();
    for connection in connections {
        let access =
            principal.effective_access(&connection.id, connection.read_only, connection.ai_access);
        if access == powview_core::token::Access::None {
            continue;
        }
        rows.push(connection_view(store::to_info(&connection), Some(access))?);
    }
    json_response(&rows, StatusCode::OK)
}

/// `POST /api/v1/connections`.
///
/// # Errors
/// [`ApiError`] 400 for a bad body or URL, 403 for an agent asking for AI
/// write access, 409/500 from the store.
pub(crate) async fn create(
    _state: &ApiState,
    principal: &powview_core::token::Principal,
    headers: &HeaderMap,
    body: Body,
) -> Result<axum::response::Response, ApiError> {
    require_connection_admin(principal)?;
    let value = read_json(headers, body).await?;
    let parsed = connection_body(&value, false)?;
    let from_url = match parsed.url.as_deref() {
        Some(url) => Some(parse_url(url)?),
        None => None,
    };
    let host = parsed
        .host
        .clone()
        .or_else(|| from_url.as_ref().map(|url| url.host.clone()));
    let database = parsed
        .database
        .clone()
        .or_else(|| from_url.as_ref().map(|url| url.database.clone()));
    let user = parsed
        .user
        .clone()
        .or_else(|| from_url.as_ref().map(|url| url.user.clone()));
    let (Some(host), Some(database), Some(user)) = (host, database, user) else {
        return Err(invalid_connection(
            "Give a url, or host, database and user.",
        ));
    };
    let (ai_access, read_only) = create_ai_fields(
        principal,
        AiFields {
            ai_access: parsed.ai_access,
            read_only: parsed.read_only,
        },
    )?;
    check_ssh(None, &parsed.ssh)?;
    let password = parsed
        .password
        .clone()
        .or_else(|| from_url.as_ref().map(|url| url.password.clone()))
        .filter(|password| !password.is_empty());
    let input = ConnectionInput {
        name: parsed.name.unwrap_or_default(),
        color: parsed.color.unwrap_or(DEFAULT_COLOR),
        host,
        port: parsed
            .port
            .or_else(|| from_url.as_ref().map(|url| url.port))
            .unwrap_or(5432),
        database,
        user,
        password,
        clear_password: false,
        ssl: parsed
            .ssl
            .or_else(|| from_url.as_ref().map(|url| url.ssl))
            .unwrap_or(SslMode::Disable),
        read_only,
        ai_access: Some(ai_access),
        production: Some(parsed.production == Some(true)),
        ssh: parsed.ssh,
    };
    let connection = store_call(move || store::create_connection(input)).await?;
    json_response(
        &connection_view(store::to_info(&connection), None)?,
        StatusCode::CREATED,
    )
}

/// `PATCH /api/v1/connections/:id`: a URL replaces the location, explicit
/// fields win over it, and omitted fields keep their stored value.
///
/// # Errors
/// [`ApiError`] 400 for a bad body, 403 for agents loosening AI limits, 404
/// for an unknown id, 409 for a managed connection.
pub(crate) async fn patch(
    state: &ApiState,
    principal: &powview_core::token::Principal,
    headers: &HeaderMap,
    body: Body,
    reference: &str,
) -> Result<axum::response::Response, ApiError> {
    require_connection_admin(principal)?;
    let previous = manageable(state, principal, reference).await?;
    let value = read_json(headers, body).await?;
    let parsed = connection_body(&value, true)?;
    let from_url = match parsed.url.as_deref() {
        Some(url) => Some(parse_url(url)?),
        None => None,
    };
    let (ai_access, read_only) = edit_ai_fields(
        principal,
        AiFields {
            ai_access: Some(previous.ai_access),
            read_only: Some(previous.read_only),
        },
        AiFields {
            ai_access: parsed.ai_access,
            read_only: parsed.read_only,
        },
    )?;
    check_ssh(previous.ssh.as_ref(), &parsed.ssh)?;
    let database = parsed
        .database
        .clone()
        .or_else(|| from_url.as_ref().map(|url| url.database.clone()))
        .unwrap_or_else(|| previous.database.clone());
    let password = match parsed.password.clone() {
        Some(password) => Some(password),
        None => from_url
            .as_ref()
            .map(|url| url.password.clone())
            .filter(|password| !password.is_empty()),
    };
    let input = ConnectionInput {
        name: parsed.name.clone().unwrap_or_else(|| previous.name.clone()),
        color: parsed.color.unwrap_or(previous.color),
        host: parsed
            .host
            .clone()
            .or_else(|| from_url.as_ref().map(|url| url.host.clone()))
            .unwrap_or_else(|| previous.host.clone()),
        port: parsed
            .port
            .or_else(|| from_url.as_ref().map(|url| url.port))
            .unwrap_or(previous.port),
        database,
        user: parsed
            .user
            .clone()
            .or_else(|| from_url.as_ref().map(|url| url.user.clone()))
            .unwrap_or_else(|| previous.user.clone()),
        password,
        clear_password: parsed.clear_password,
        ssl: parsed
            .ssl
            .or_else(|| from_url.as_ref().map(|url| url.ssl))
            .unwrap_or(previous.ssl),
        read_only,
        ai_access: Some(ai_access),
        production: Some(parsed.production.unwrap_or(previous.production)),
        ssh: parsed.ssh,
    };
    let connection = store_call(move || store::update_connection(&previous.id, input)).await?;
    state.pools().close_pools(&connection.id).await;
    json_response(
        &connection_view(store::to_info(&connection), None)?,
        StatusCode::OK,
    )
}

/// `DELETE /api/v1/connections/:id`.
///
/// # Errors
/// [`ApiError`] 403, 404 or 409 (managed).
pub(crate) async fn delete(
    state: &ApiState,
    principal: &powview_core::token::Principal,
    reference: &str,
) -> Result<axum::response::Response, ApiError> {
    require_connection_admin(principal)?;
    let previous = manageable(state, principal, reference).await?;
    state.pools().close_pools(&previous.id).await;
    let id = previous.id.clone();
    store_call(move || store::delete_connection(&id)).await?;
    json_response(&OkResponse { ok: true }, StatusCode::OK)
}

/// `POST /api/v1/connections/:id/test`: a short connect and `SELECT
/// version`. Failures are a normal answer with `ok: false`, not an error.
///
/// # Errors
/// [`ApiError`] 403/404 from the connection lookup.
pub(crate) async fn test(
    state: &ApiState,
    principal: &powview_core::token::Principal,
    reference: &str,
) -> Result<axum::response::Response, ApiError> {
    let connection = find_connection(state, principal, reference).await?;
    require_access(principal, &connection)?;
    let result = state.pools().test_saved_connection(&connection).await;
    json_response(&result, StatusCode::OK)
}

/// `GET /api/v1/connections/:id/schemas`.
///
/// # Errors
/// [`ApiError`] 400 `database_error`, or 403/404 from the lookup.
pub(crate) async fn schemas(
    state: &ApiState,
    principal: &powview_core::token::Principal,
    uri: &Uri,
    reference: &str,
) -> Result<axum::response::Response, ApiError> {
    let connection = readable(state, principal, reference).await?;
    let database = query_param(uri, "database");
    let pooled = state
        .pools()
        .pool_for_connection(&connection, database.as_deref())
        .await
        .map_err(database_error)?;
    let schemas = agent::agent_schemas(pooled.pool())
        .await
        .map_err(database_error)?;
    json_response(&schemas, StatusCode::OK)
}

/// `GET /api/v1/connections/:id/tables`.
///
/// # Errors
/// [`ApiError`] 400 `database_error`, or 403/404 from the lookup.
pub(crate) async fn tables(
    state: &ApiState,
    principal: &powview_core::token::Principal,
    uri: &Uri,
    reference: &str,
) -> Result<axum::response::Response, ApiError> {
    let connection = readable(state, principal, reference).await?;
    let database = query_param(uri, "database");
    let schema = query_param(uri, "schema");
    let pooled = state
        .pools()
        .pool_for_connection(&connection, database.as_deref())
        .await
        .map_err(database_error)?;
    let tables = agent::agent_tables(pooled.pool(), schema.as_deref())
        .await
        .map_err(database_error)?;
    json_response(&tables, StatusCode::OK)
}

/// `GET /api/v1/connections/:id/tables/:schema/:table`.
///
/// # Errors
/// [`ApiError`] 400 `database_error`, or 403/404 from the lookup.
pub(crate) async fn describe(
    state: &ApiState,
    principal: &powview_core::token::Principal,
    uri: &Uri,
    reference: &str,
    schema: &str,
    table: &str,
) -> Result<axum::response::Response, ApiError> {
    let connection = readable(state, principal, reference).await?;
    let database = query_param(uri, "database");
    let pooled = state
        .pools()
        .pool_for_connection(&connection, database.as_deref())
        .await
        .map_err(database_error)?;
    let description = agent::agent_describe(pooled.pool(), schema, table)
        .await
        .map_err(database_error)?;
    json_response(&description, StatusCode::OK)
}

async fn readable(
    state: &ApiState,
    principal: &powview_core::token::Principal,
    reference: &str,
) -> Result<ConnectionConfig, ApiError> {
    let connection = find_connection(state, principal, reference).await?;
    require_access(principal, &connection)?;
    Ok(connection)
}

/// Managed connections come from `powview.yaml` and are refused before
/// anything else is read.
async fn manageable(
    state: &ApiState,
    principal: &powview_core::token::Principal,
    reference: &str,
) -> Result<ConnectionConfig, ApiError> {
    let connection = find_connection(state, principal, reference).await?;
    if connection.managed == Some(true) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "managed",
            MANAGED_ERROR,
        ));
    }
    Ok(connection)
}

fn parse_url(url: &str) -> Result<powview_core::store::ParsedConnectionUrl, ApiError> {
    powview_core::store::parse_connection_url(url).ok_or_else(|| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_url",
            "That is not a postgres:// connection URL.",
        )
    })
}

fn invalid_connection(message: &str) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_connection", message)
}

fn database_error(error: impl std::fmt::Display) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "database_error", error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_are_parsed_with_the_reference_helper() {
        let parsed = parse_url("postgres://u:p@h:5433/d?sslmode=require").expect("parses");
        assert_eq!(parsed.host, "h");
        assert_eq!(parsed.port, 5433);
        assert_eq!(parsed.database, "d");
        assert_eq!(parsed.user, "u");
        assert_eq!(parsed.password, "p");
        assert_eq!(parsed.ssl, SslMode::Require);
        let error = parse_url("mysql://h/d").expect_err("refuses");
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            error.to_string(),
            "That is not a postgres:// connection URL."
        );
    }

    #[test]
    fn the_default_color_is_blue() {
        assert_eq!(DEFAULT_COLOR, powview_core::types::ConnectionColor::Blue);
    }
}
