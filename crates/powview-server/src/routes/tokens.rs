//! `/api/tokens`: the AI access page's API tokens.
//!
//! Serves the token routes, with the token half of the auth logic and the mapping of
//! connection refs to ids.
//! The auth store keeps `auth.json`; this module validates the input and maps
//! the service errors.
//!
//! Paths:
//!
//! | Operation | Method and path           |
//! |-----------|---------------------------|
//! | List      | `GET    /api/tokens`      |
//! | Create    | `POST   /api/tokens`      |
//! | Revoke    | `DELETE /api/tokens/{id}` |
//!
//! The create response is the only place the full token is shown; `auth.json`
//! stores its SHA-256 only.

use axum::extract::State;
use axum::routing::{delete, get};
use axum::{Json, Router};
use powview_core::auth::file::{ApiTokenInfo, TokenConnections};
use powview_core::auth::token::{CreateTokenOptions, CreatedToken, TokenError};
use powview_core::connections::store::match_reference;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::http::auth_store::TokenStoreError;
use crate::http::error::{ApiError, ErrorBody};
use crate::http::extract::{ApiJson, ApiPath};
use crate::http::principal::BrowserUser;
use crate::http::state::ApiState;
use crate::http::values::Reference;
use crate::routes::auth::OkResponse;

mod body;
pub(crate) use self::body::{ConnectionRefs, CreateTokenBody};

/// The create answer: the one-time secret and its public metadata.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub(crate) struct CreatedTokenBody {
    /// The full token; shown once and never stored.
    pub token: String,
    /// Everything that is stored and listed.
    #[schema(value_type = Object)]
    pub info: ApiTokenInfo,
}

/// `GET /api/tokens` → `ApiTokenInfo[]`, newest first.
#[utoipa::path(
    get,
    path = "/api/tokens",
    tag = "tokens",
    responses(
        (status = 200, description = "The tokens, newest first"),
        (status = 401, description = "No principal", body = ErrorBody),
    )
)]
pub(crate) async fn list(
    State(state): State<ApiState>,
    _: BrowserUser,
) -> Result<Json<Vec<ApiTokenInfo>>, ApiError> {
    let tokens = state.auth().list_api_tokens();
    Ok(Json(tokens))
}

/// `POST /api/tokens` `{ name, scope?, connections?, expiresInDays? }`.
#[utoipa::path(
    post,
    path = "/api/tokens",
    tag = "tokens",
    request_body = CreateTokenBody,
    responses(
        (status = 200, description = "The token and its metadata; the token is shown once", body = CreatedTokenBody),
        (status = 400, description = "Invalid input", body = ErrorBody),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 404, description = "A named connection does not exist", body = ErrorBody),
        (status = 409, description = "A connection name is ambiguous", body = ErrorBody),
    )
)]
pub(crate) async fn create(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiJson(body): ApiJson<CreateTokenBody>,
) -> Result<Json<CreatedTokenBody>, ApiError> {
    let created = issue(&state, body).await?;
    Ok(Json(created))
}

/// Validates a create body, resolves its connection refs and creates the token.
/// The browser and `/api/v1/tokens` share it; each route picks its own status.
///
/// # Errors
/// [`ApiError`] 400 for a rule the body breaks, 404/409 for a connection ref
/// that does not resolve, 500 for a store failure.
pub(crate) async fn issue(
    state: &ApiState,
    body: CreateTokenBody,
) -> Result<CreatedTokenBody, ApiError> {
    let input = body.validate()?;
    let connections = resolve_connection_refs(state, input.connections).await?;
    let mut options = CreateTokenOptions::new(input.name);
    options.scope = input.scope;
    options.connections = connections;
    options.expires_in_days = input.expires_in_days;
    let created = state
        .auth()
        .create_api_token(options)
        .await
        .map_err(create_error)?;
    Ok(created_body(created))
}

/// `DELETE /api/tokens/{id}` → `{ ok: true }`.
#[utoipa::path(
    delete,
    path = "/api/tokens/{id}",
    tag = "tokens",
    params(("id" = String, Path, description = "The token id")),
    responses(
        (status = 200, description = "The token was revoked", body = OkResponse),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 404, description = "No such token", body = ErrorBody),
    )
)]
pub(crate) async fn revoke(
    State(state): State<ApiState>,
    _: BrowserUser,
    ApiPath(id): ApiPath<Reference>,
) -> Result<Json<OkResponse>, ApiError> {
    remove(&state, &id).await?;
    Ok(Json(OkResponse { ok: true }))
}

/// Revokes one token by id.
///
/// # Errors
/// [`ApiError`] 404 for an unknown id, 500 for a store failure.
pub(crate) async fn remove(state: &ApiState, id: &str) -> Result<(), ApiError> {
    state
        .auth()
        .revoke_api_token(id)
        .await
        .map_err(revoke_error)
}

/// Maps ids or exact names to ids. `None` means all connections. An empty list is refused before
/// this is called, so it never reaches here.
pub(crate) async fn resolve_connection_refs(
    state: &ApiState,
    refs: Option<Vec<String>>,
) -> Result<TokenConnections, ApiError> {
    let Some(refs) = refs else {
        return Ok(TokenConnections::All);
    };
    let connections = state.connections().list().await?;
    let mut ids = Vec::with_capacity(refs.len());
    for connection_ref in refs {
        ids.push(match_reference(&connections, &connection_ref)?.id.clone());
    }
    Ok(TokenConnections::Ids(ids))
}

/// The public create answer.
fn created_body(created: CreatedToken) -> CreatedTokenBody {
    CreatedTokenBody {
        token: created.token,
        info: created.info,
    }
}

/// Creating a token: the service's input rules are a 400 with its message,
/// anything else is an internal error.
fn create_error(error: TokenStoreError) -> ApiError {
    match error {
        TokenStoreError::Token(
            error @ (TokenError::InvalidName
            | TokenError::InvalidConnections
            | TokenError::InvalidExpiry),
        ) => ApiError::bad_request(error.to_string()),
        TokenStoreError::Token(error) => ApiError::internal(error),
        TokenStoreError::Store(error) => ApiError::internal(error),
    }
}

/// Revoking a missing token is a 404.
fn revoke_error(error: TokenStoreError) -> ApiError {
    match error {
        TokenStoreError::Token(TokenError::NotFound) => ApiError::not_found("Token not found."),
        TokenStoreError::Token(error) => ApiError::internal(error),
        TokenStoreError::Store(error) => ApiError::internal(error),
    }
}

/// The group's routes. The method router of each path lists its methods; a
/// wrong method is answered by the router's fallback (see `lib.rs`).
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/tokens", get(list).post(create))
        .route("/api/tokens/{id}", delete(revoke))
}
