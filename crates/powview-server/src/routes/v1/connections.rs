//! `/api/v1/connections` and `/api/v1/connections/{id}/*`.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use powview_core::connections::pool::TestConnectionResult;
use powview_core::connections::store;
use powview_core::connections::types::{ConnectionConfig, ConnectionInput};
use powview_core::connections::url::{DEFAULT_PORT, DEFAULT_SSL, DEFAULT_USER};
use powview_core::postgres::PooledConnection;
use powview_core::query::agent::{self, AgentSchema, AgentTable, AgentTableDescription};
use serde::Deserialize;

use crate::http::error::{ApiError, ErrorBody, ErrorCode};
use crate::http::extract::{ApiJson, ApiPath, ApiQuery, empty_as_none};
use crate::http::principal::Authenticated;
use crate::http::state::ApiState;
use crate::http::util::run_to_end;
use crate::http::values::{Identifier, Reference};
use crate::routes::auth::OkResponse;
use crate::routes::v1::access::{
    AiFields, ConnectionAdmin, ConnectionView, DEFAULT_COLOR, accessible_connections,
    create_ai_fields, edit_ai_fields, find_connection, open_pool, readable_connection,
};
use crate::routes::v1::body::ConnectionBody;

/// `GET /api/v1/connections`: every visible connection with this principal's
/// access, hiding the ones with no access at all.
///
/// # Errors
/// [`ApiError`] when the store cannot be read.
#[utoipa::path(
    get,
    path = "/api/v1/connections",
    tag = "connections",
    responses(
        (status = 200, description = "The connections this principal may use, each with its access level"),
        (status = 401, description = "No principal", body = ErrorBody),
    )
)]
pub(crate) async fn list(
    State(state): State<ApiState>,
    Authenticated(principal): Authenticated,
) -> Result<Json<Vec<ConnectionView>>, ApiError> {
    let rows = accessible_connections(&state, &principal)
        .await?
        .into_iter()
        .map(|(connection, access)| ConnectionView {
            info: store::to_info(&connection),
            access: Some(access),
        })
        .collect();
    Ok(Json(rows))
}

/// `POST /api/v1/connections`. Explicit fields win over the URL. A URL that does not give a user
/// means `postgres`, and one that does not give a TLS mode means `disable`.
///
/// # Errors
/// [`ApiError`] 400 for a bad body or URL, 403 for an agent asking for AI
/// write access, 409/500 from the store.
#[utoipa::path(
    post,
    path = "/api/v1/connections",
    tag = "connections",
    request_body = ConnectionBody,
    responses(
        (status = 201, description = "The connection that was created"),
        (status = 400, description = "Invalid input", body = ErrorBody),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 403, description = "The token lacks the admin scope, or asks for AI write access", body = ErrorBody),
    )
)]
pub(crate) async fn create(
    State(state): State<ApiState>,
    ConnectionAdmin(principal): ConnectionAdmin,
    ApiJson(body): ApiJson<ConnectionBody>,
) -> Result<(StatusCode, Json<ConnectionView>), ApiError> {
    let parsed = body.validate()?;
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
    let user = parsed.user.clone().or_else(|| {
        from_url
            .as_ref()
            .map(|url| url.user.clone().unwrap_or_else(|| DEFAULT_USER.to_owned()))
    });
    let (Some(host), Some(database), Some(user)) = (host, database, user) else {
        return Err(invalid_connection(
            "Give a url, or host, database and user.",
        ));
    };
    let (ai_access, read_only) = create_ai_fields(
        &principal,
        AiFields {
            ai_access: parsed.ai_access,
            read_only: parsed.read_only,
        },
    )?;
    let password = parsed
        .password
        .clone()
        .or_else(|| from_url.as_ref().and_then(|url| url.password.clone()));
    let input = ConnectionInput {
        name: parsed.name.unwrap_or_default(),
        color: parsed.color.unwrap_or(DEFAULT_COLOR),
        host,
        port: parsed
            .port
            .or_else(|| from_url.as_ref().map(|url| url.port))
            .unwrap_or(DEFAULT_PORT),
        database,
        user,
        password,
        clear_password: false,
        ssl: parsed
            .ssl
            .or_else(|| from_url.as_ref().and_then(|url| url.ssl))
            .unwrap_or(DEFAULT_SSL),
        read_only,
        ai_access: Some(ai_access),
        production: Some(parsed.production == Some(true)),
        ssh: parsed.ssh,
    };
    let connection = state.connections().create(input).await?;
    Ok((
        StatusCode::CREATED,
        Json(ConnectionView {
            info: store::to_info(&connection),
            access: None,
        }),
    ))
}

/// `PATCH /api/v1/connections/{id}`. A URL replaces the host, port and database. It replaces the
/// user, password and TLS mode only when it gives them. Explicit fields of the body win over the
/// URL, and omitted fields keep their stored value.
///
/// # Errors
/// [`ApiError`] 400 for a bad body, 403 for agents loosening AI limits, 404
/// for an unknown id, 409 for a managed connection.
#[utoipa::path(
    patch,
    path = "/api/v1/connections/{id}",
    tag = "connections",
    params(("id" = String, Path, description = "The connection id or exact name")),
    request_body = ConnectionBody,
    responses(
        (status = 200, description = "The connection after the change"),
        (status = 400, description = "Invalid input", body = ErrorBody),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 403, description = "The token lacks the admin scope, or loosens AI access", body = ErrorBody),
        (status = 404, description = "No such connection", body = ErrorBody),
        (status = 409, description = "Managed by powview.yaml, or the name is ambiguous", body = ErrorBody),
    )
)]
pub(crate) async fn patch(
    State(state): State<ApiState>,
    ConnectionAdmin(principal): ConnectionAdmin,
    ApiPath(reference): ApiPath<Reference>,
    ApiJson(body): ApiJson<ConnectionBody>,
) -> Result<Json<ConnectionView>, ApiError> {
    let previous = manageable(&state, &principal, &reference).await?;
    let parsed = body.validate()?;
    let from_url = match parsed.url.as_deref() {
        Some(url) => Some(parse_url(url)?),
        None => None,
    };
    // The store calls this with the connection as it is saved at that moment and the lock held,
    // so the agent rules check the same values that are then written.
    let connection = run_to_end(state.tasks(), async move {
        let connection = state
            .connections()
            .update(
                &previous.id,
                move |saved| -> Result<ConnectionInput, ApiError> {
                    let (ai_access, read_only) = edit_ai_fields(
                        &principal,
                        AiFields {
                            ai_access: Some(saved.ai_access),
                            read_only: Some(saved.read_only),
                        },
                        AiFields {
                            ai_access: parsed.ai_access,
                            read_only: parsed.read_only,
                        },
                    )?;
                    let database = parsed
                        .database
                        .clone()
                        .or_else(|| from_url.as_ref().map(|url| url.database.clone()))
                        .unwrap_or_else(|| saved.database.clone());
                    let password = parsed
                        .password
                        .clone()
                        .or_else(|| from_url.as_ref().and_then(|url| url.password.clone()));
                    Ok(ConnectionInput {
                        name: parsed.name.clone().unwrap_or_else(|| saved.name.clone()),
                        color: parsed.color.unwrap_or(saved.color),
                        host: parsed
                            .host
                            .clone()
                            .or_else(|| from_url.as_ref().map(|url| url.host.clone()))
                            .unwrap_or_else(|| saved.host.clone()),
                        port: parsed
                            .port
                            .or_else(|| from_url.as_ref().map(|url| url.port))
                            .unwrap_or(saved.port),
                        database,
                        user: parsed
                            .user
                            .clone()
                            .or_else(|| from_url.as_ref().and_then(|url| url.user.clone()))
                            .unwrap_or_else(|| saved.user.clone()),
                        password,
                        clear_password: parsed.clear_password,
                        ssl: parsed
                            .ssl
                            .or_else(|| from_url.as_ref().and_then(|url| url.ssl))
                            .unwrap_or(saved.ssl),
                        read_only,
                        ai_access: Some(ai_access),
                        production: Some(parsed.production.unwrap_or(saved.production)),
                        ssh: parsed.ssh,
                    })
                },
            )
            .await?;
        state.pools().close_pools(&connection.id).await;
        Ok::<_, ApiError>(connection)
    })
    .await??;
    Ok(Json(ConnectionView {
        info: store::to_info(&connection),
        access: None,
    }))
}

/// `DELETE /api/v1/connections/{id}`.
///
/// # Errors
/// [`ApiError`] 403, 404 or 409 (managed).
#[utoipa::path(
    delete,
    path = "/api/v1/connections/{id}",
    tag = "connections",
    params(("id" = String, Path, description = "The connection id or exact name")),
    responses(
        (status = 200, description = "The connection was deleted", body = OkResponse),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 403, description = "The token lacks the admin scope", body = ErrorBody),
        (status = 404, description = "No such connection", body = ErrorBody),
        (status = 409, description = "Managed by powview.yaml, or the name is ambiguous", body = ErrorBody),
    )
)]
pub(crate) async fn delete(
    State(state): State<ApiState>,
    ConnectionAdmin(principal): ConnectionAdmin,
    ApiPath(reference): ApiPath<Reference>,
) -> Result<Json<OkResponse>, ApiError> {
    let previous = manageable(&state, &principal, &reference).await?;
    run_to_end(state.tasks(), async move {
        state.connections().delete(&previous.id).await?;
        state.pools().close_pools(&previous.id).await;
        Ok::<_, ApiError>(())
    })
    .await??;
    Ok(Json(OkResponse { ok: true }))
}

/// `POST /api/v1/connections/{id}/test`: a short connect and `SELECT
/// version`. Failures are a normal answer with `ok: false`, not an error.
///
/// # Errors
/// [`ApiError`] 403/404 from the connection lookup.
#[utoipa::path(
    post,
    path = "/api/v1/connections/{id}/test",
    tag = "connections",
    params(("id" = String, Path, description = "The connection id or exact name")),
    responses(
        (status = 200, description = "The test result; a failed connect is ok: false, not an error"),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 403, description = "No access to this connection", body = ErrorBody),
        (status = 404, description = "No such connection", body = ErrorBody),
    )
)]
pub(crate) async fn test(
    State(state): State<ApiState>,
    Authenticated(principal): Authenticated,
    ApiPath(reference): ApiPath<Reference>,
) -> Result<Json<TestConnectionResult>, ApiError> {
    let connection = readable_connection(&state, &principal, &reference).await?;
    let result = state.pools().test_saved_connection(&connection).await;
    Ok(Json(result))
}

/// The optional `database` query value of the schema, table and describe reads.
/// An absent or empty value means the connection's own database.
#[derive(Debug, Deserialize)]
pub(crate) struct DatabaseQuery {
    /// Database on the connection.
    #[serde(default, deserialize_with = "empty_as_none")]
    database: Option<Identifier>,
}

/// The `schema` and `database` query values of the table list.
#[derive(Debug, Deserialize)]
pub(crate) struct TablesQuery {
    /// Schema to list; absent or empty lists every user schema.
    #[serde(default, deserialize_with = "empty_as_none")]
    schema: Option<Identifier>,
    /// Database on the connection; absent or empty means the connection's own database.
    #[serde(default, deserialize_with = "empty_as_none")]
    database: Option<Identifier>,
}

/// `GET /api/v1/connections/{id}/schemas`.
///
/// # Errors
/// [`ApiError`] 400 `database_error`, or 403/404 from the lookup.
#[utoipa::path(
    get,
    path = "/api/v1/connections/{id}/schemas",
    tag = "connections",
    params(
        ("id" = String, Path, description = "The connection id or exact name"),
        ("database" = Option<String>, Query, description = "Database on the connection"),
    ),
    responses(
        (status = 200, description = "The schemas, each with whether it is a system schema"),
        (status = 400, description = "The database could not be reached", body = ErrorBody),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 403, description = "No access to this connection", body = ErrorBody),
        (status = 404, description = "No such connection", body = ErrorBody),
    )
)]
pub(crate) async fn schemas(
    State(state): State<ApiState>,
    Authenticated(principal): Authenticated,
    ApiPath(reference): ApiPath<Reference>,
    ApiQuery(query): ApiQuery<DatabaseQuery>,
) -> Result<Json<Vec<AgentSchema>>, ApiError> {
    let mut session =
        catalog_session(&state, &principal, &reference, query.database.as_deref()).await?;
    let schemas = agent::agent_schemas(&mut session)
        .await
        .map_err(database_error)?;
    Ok(Json(schemas))
}

/// `GET /api/v1/connections/{id}/tables`.
///
/// # Errors
/// [`ApiError`] 400 `database_error`, or 403/404 from the lookup.
#[utoipa::path(
    get,
    path = "/api/v1/connections/{id}/tables",
    tag = "connections",
    params(
        ("id" = String, Path, description = "The connection id or exact name"),
        ("schema" = Option<String>, Query, description = "Schema to list; all user schemas when omitted"),
        ("database" = Option<String>, Query, description = "Database on the connection"),
    ),
    responses(
        (status = 200, description = "The tables and views, with estimated row counts and comments"),
        (status = 400, description = "The database could not be reached", body = ErrorBody),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 403, description = "No access to this connection", body = ErrorBody),
        (status = 404, description = "No such connection", body = ErrorBody),
    )
)]
pub(crate) async fn tables(
    State(state): State<ApiState>,
    Authenticated(principal): Authenticated,
    ApiPath(reference): ApiPath<Reference>,
    ApiQuery(query): ApiQuery<TablesQuery>,
) -> Result<Json<Vec<AgentTable>>, ApiError> {
    let mut session =
        catalog_session(&state, &principal, &reference, query.database.as_deref()).await?;
    let tables = agent::agent_tables(&mut session, query.schema.as_deref())
        .await
        .map_err(database_error)?;
    Ok(Json(tables))
}

/// `GET /api/v1/connections/{id}/tables/{schema}/{table}`.
///
/// # Errors
/// [`ApiError`] 400 `database_error`, or 403/404 from the lookup.
#[utoipa::path(
    get,
    path = "/api/v1/connections/{id}/tables/{schema}/{table}",
    tag = "connections",
    params(
        ("id" = String, Path, description = "The connection id or exact name"),
        ("schema" = String, Path, description = "Schema of the table"),
        ("table" = String, Path, description = "Table or view name"),
        ("database" = Option<String>, Query, description = "Database on the connection"),
    ),
    responses(
        (status = 200, description = "The columns, types, keys and indexes of the table"),
        (status = 400, description = "The database could not be reached", body = ErrorBody),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 403, description = "No access to this connection", body = ErrorBody),
        (status = 404, description = "No such connection", body = ErrorBody),
    )
)]
pub(crate) async fn describe(
    State(state): State<ApiState>,
    Authenticated(principal): Authenticated,
    ApiPath((reference, schema, table)): ApiPath<(Reference, Identifier, Identifier)>,
    ApiQuery(query): ApiQuery<DatabaseQuery>,
) -> Result<Json<AgentTableDescription>, ApiError> {
    let mut session =
        catalog_session(&state, &principal, &reference, query.database.as_deref()).await?;
    let description = agent::agent_describe(&mut session, &schema, &table)
        .await
        .map_err(database_error)?;
    Ok(Json(description))
}

/// A connection of the pool of the database on a connection the principal may read, for the
/// catalog reads of one request. Every failure to open it is a 400 `database_error`, as the
/// public contract says.
async fn catalog_session(
    state: &ApiState,
    principal: &powview_core::auth::principal::Principal,
    reference: &str,
    database: Option<&str>,
) -> Result<PooledConnection, ApiError> {
    let pooled = open_pool(state, principal, reference, database, database_error).await?;
    pooled.pool().get().await.map_err(database_error)
}

/// The connection to change or delete. One from `powview.yaml` is refused: the file manages it.
async fn manageable(
    state: &ApiState,
    principal: &powview_core::auth::principal::Principal,
    reference: &str,
) -> Result<ConnectionConfig, ApiError> {
    let connection = find_connection(state, principal, reference).await?;
    if connection.managed {
        return Err(ApiError::Managed);
    }
    Ok(connection)
}

fn parse_url(url: &str) -> Result<powview_core::connections::url::ParsedConnectionUrl, ApiError> {
    powview_core::connections::url::parse_connection_url(url).ok_or_else(|| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::InvalidUrl,
            "That is not a valid PostgreSQL connection URL. A valid one looks like postgres://user:password@host:5432/database?sslmode=require.",
        )
    })
}

fn invalid_connection(message: &str) -> ApiError {
    ApiError::new(
        StatusCode::BAD_REQUEST,
        ErrorCode::InvalidConnection,
        message,
    )
}

/// A failure of PostgreSQL or of opening the database, as 400 `database_error`. This is the
/// `/api/v1` contract for every failure of a catalog read, a tunnel that does not work included.
fn database_error(error: impl std::fmt::Display) -> ApiError {
    ApiError::new(
        StatusCode::BAD_REQUEST,
        ErrorCode::DatabaseError,
        error.to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use powview_core::connections::types::SslMode;

    #[test]
    fn urls_are_parsed_with_the_core_url_parser() {
        let parsed = parse_url("postgres://u:p@h:5433/d?sslmode=require").expect("parses");
        assert_eq!(parsed.host, "h");
        assert_eq!(parsed.port, 5433);
        assert_eq!(parsed.database, "d");
        assert_eq!(parsed.user.as_deref(), Some("u"));
        assert_eq!(parsed.password.as_deref(), Some("p"));
        assert_eq!(parsed.ssl, Some(SslMode::Require));
        let error = parse_url("mysql://h/d").expect_err("refuses");
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            error.to_string(),
            "That is not a valid PostgreSQL connection URL. A valid one looks like postgres://user:password@host:5432/database?sslmode=require."
        );
    }
}
