//! `/api/tokens`: the AI access page's API tokens.
//!
//! Port of `src/api/tokens.functions.ts` (`listTokensFn`, `createTokenFn`,
//! `revokeTokenFn`) and the token half of `src/server/auth.server.ts`, with the
//! connection-id mapping from `tokenConnectionIds` in `src/server/http/core.server.ts`.
//! The auth store keeps `auth.json`; this module validates the input and maps
//! the service errors.
//!
//! Paths:
//!
//! | server function | method and path        |
//! |-----------------|------------------------|
//! | `listTokensFn`  | `GET    /api/tokens`   |
//! | `createTokenFn` | `POST   /api/tokens`   |
//! | `revokeTokenFn` | `DELETE /api/tokens/{id}` |
//!
//! The create response is the only place the full token is shown; `auth.json`
//! stores its SHA-256 only, exactly like the reference.

use axum::Router;
use axum::body::Body;
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use axum::routing::any;
use powview_core::auth_file::{ApiTokenInfo, TokenConnections};
use powview_core::store::{self, StoreError};
use powview_core::token::{CreateTokenOptions, CreatedToken, TokenError};
use serde::Serialize;
use utoipa::ToSchema;

use crate::http::auth_store::TokenStoreError;
use crate::http::error::{ApiError, json_response};
use crate::http::principal::require_browser_user;
use crate::http::state::ApiState;
use crate::http::util::{empty_response, guard_mutation};
use crate::routes::input;

mod body;

use self::body::CreateTokenInput;

/// The `createTokenFn` body, before defaults.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct CreateTokenBody {
    /// The label; trimmed, 1-80 characters.
    pub name: String,
    /// `read`, `write` or `admin`; defaults to `read`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// `all`, or at least one connection id or exact name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connections: Option<serde_json::Value>,
    /// Whole days, or `null` for a token that never expires; omitted = 90.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_in_days: Option<serde_json::Value>,
}

/// The `createTokenFn` answer: the one-time secret and its public metadata.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct CreatedTokenBody {
    /// The full token; shown once and never stored.
    pub token: String,
    /// Everything that is stored and listed.
    #[schema(value_type = Object)]
    pub info: ApiTokenInfo,
}

/// One `/api/tokens` request.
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

async fn route(
    state: ApiState,
    uri: &axum::http::Uri,
    method: &Method,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let tail = uri.path().strip_prefix("/api/tokens").unwrap_or(uri.path());
    let Some(decoded) = crate::http::util::decode_path(tail) else {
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
            require_browser_user(&state, headers).await?;
            list(state).await
        }
        ("POST", []) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            create(state, headers, body).await
        }
        ("DELETE", [id]) => {
            guard_mutation(method, headers, uri)?;
            require_browser_user(&state, headers).await?;
            revoke(state, id).await
        }
        _ => match segments.as_slice() {
            [] => Err(ApiError::method_not_allowed(&["GET", "POST"])),
            [_] => Err(ApiError::method_not_allowed(&["DELETE"])),
            _ => Err(ApiError::not_found("No such token endpoint.")),
        },
    }
}

/// `GET /api/tokens` → `ApiTokenInfo[]`, newest first.
#[utoipa::path(
    get,
    path = "/api/tokens",
    tag = "tokens",
    responses(
        (status = 200, description = "The tokens, newest first"),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn list(state: ApiState) -> Result<Response, ApiError> {
    let tokens = state.auth().list_api_tokens().await;
    json_response(&tokens, StatusCode::OK)
}

/// `POST /api/tokens` `{ name, scope?, connections?, expiresInDays? }`.
#[utoipa::path(
    post,
    path = "/api/tokens",
    tag = "tokens",
    request_body = CreateTokenBody,
    responses(
        (status = 200, description = "The token and its metadata; the token is shown once", body = CreatedTokenBody),
        (status = 400, description = "Invalid input", body = crate::http::error::ErrorBody),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
        (status = 404, description = "A named connection does not exist", body = crate::http::error::ErrorBody),
        (status = 409, description = "A connection name is ambiguous", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn create(
    state: ApiState,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let input: CreateTokenInput = input::read_json_body(headers, body).await?;
    let connections = resolve_connection_refs(input.connections).await?;
    let mut options = CreateTokenOptions::new(input.name);
    options.scope = input.scope;
    options.connections = connections;
    options.expires_in_days = input.expires_in_days;
    let created = state
        .auth()
        .create_api_token(options)
        .await
        .map_err(create_error)?;
    json_response(&created_body(created), StatusCode::OK)
}

/// `DELETE /api/tokens/{id}` → `{ ok: true }`.
#[utoipa::path(
    delete,
    path = "/api/tokens/{id}",
    tag = "tokens",
    params(("id" = String, Path, description = "The token id")),
    responses(
        (status = 200, description = "The token was revoked", body = crate::routes::auth::OkResponse),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
        (status = 404, description = "No such token", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn revoke(state: ApiState, id: &str) -> Result<Response, ApiError> {
    state
        .auth()
        .revoke_api_token(id)
        .await
        .map_err(revoke_error)?;
    json_response(
        &crate::routes::auth::OkResponse { ok: true },
        StatusCode::OK,
    )
}

/// Maps ids or exact names to ids, like `tokenConnectionIds`. `None` and an
/// empty list both mean "all", which the caller's defaults already express.
async fn resolve_connection_refs(refs: Option<Vec<String>>) -> Result<TokenConnections, ApiError> {
    let Some(refs) = refs else {
        return Ok(TokenConnections::All);
    };
    if refs.is_empty() {
        return Ok(TokenConnections::All);
    }
    let connections = tokio::task::spawn_blocking(store::list_connections)
        .await
        .map_err(|error| ApiError::Internal(format!("could not load the connections: {error}")))?
        .map_err(store_error)?;
    let mut ids = Vec::with_capacity(refs.len());
    for reference in refs {
        let id = match_connection(&connections, &reference)?;
        ids.push(id);
    }
    Ok(TokenConnections::Ids(ids))
}

/// The reference's `matchConnection`: id first, then one exact name.
fn match_connection(
    connections: &[powview_core::types::ConnectionConfig],
    reference: &str,
) -> Result<String, ApiError> {
    if let Some(connection) = connections.iter().find(|c| c.id == reference) {
        return Ok(connection.id.clone());
    }
    let named: Vec<&powview_core::types::ConnectionConfig> = connections
        .iter()
        .filter(|connection| connection.name == reference)
        .collect();
    match named.as_slice() {
        [connection] => Ok(connection.id.clone()),
        [] => Err(ApiError::not_found(format!(
            "No connection matches \"{reference}\"."
        ))),
        _ => Err(ApiError::new(
            StatusCode::CONFLICT,
            "ambiguous_connection",
            format!("More than one connection is named \"{reference}\". Use its id instead."),
        )),
    }
}

/// The public create answer.
fn created_body(created: CreatedToken) -> CreatedTokenBody {
    CreatedTokenBody {
        token: created.token,
        info: created.info,
    }
}

/// The reference's store errors for token connection lookups.
fn store_error(error: StoreError) -> ApiError {
    match error {
        error @ (StoreError::ConnectionNotFound | StoreError::ConnectionMissing) => {
            ApiError::not_found(error.to_string())
        }
        StoreError::Managed => ApiError::Managed,
        other => ApiError::Internal(other.to_string()),
    }
}

/// Creating a token: service errors keep their message, as `withClientErrors`.
fn create_error(error: TokenStoreError) -> ApiError {
    match error {
        TokenStoreError::Token(error) => ApiError::Internal(error.to_string()),
        TokenStoreError::Store(error) => ApiError::Internal(error.to_string()),
    }
}

/// Revoking a missing token is a 404 in REST; the reference RPC throws.
fn revoke_error(error: TokenStoreError) -> ApiError {
    match error {
        TokenStoreError::Token(TokenError::NotFound) => ApiError::not_found("Token not found."),
        TokenStoreError::Token(error) => ApiError::Internal(error.to_string()),
        TokenStoreError::Store(error) => ApiError::Internal(error.to_string()),
    }
}

/// The group's routes.
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/tokens", any(handle))
        .route("/api/tokens/", any(handle))
        .route("/api/tokens/{id}", any(handle))
}
