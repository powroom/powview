//! `/api/v1/tokens`: the signed-in admin's API tokens.

use axum::body::Body;
use axum::http::{HeaderMap, StatusCode};
use powview_core::auth_file::{ApiTokenInfo, TokenScope};
use powview_core::token::{CreateTokenOptions, TokenExpiry};
use serde::Serialize;

use crate::http::error::{ApiError, json_response};
use crate::http::state::ApiState;
use crate::http::util::read_json;
use crate::routes::v1::access::{require_admin_user, token_connection_ids};
use crate::routes::v1::body::token_body;
use crate::routes::v1::connections::OkResponse;

/// `POST /api/v1/tokens` returns the full token once, plus its public info.
#[derive(Debug, Serialize)]
pub(crate) struct CreatedTokenBody {
    /// The complete token; shown only in this response.
    pub token: String,
    /// The metadata that is stored and listed.
    pub info: ApiTokenInfo,
}

/// `GET /api/v1/tokens`: every token, newest first, without hashes.
///
/// # Errors
/// [`ApiError`] 403 for API-token principals.
pub(crate) async fn list(
    state: &ApiState,
    principal: &powview_core::token::Principal,
) -> Result<axum::response::Response, ApiError> {
    require_admin_user(principal)?;
    let tokens = state.auth().list_api_tokens().await;
    json_response(&tokens, StatusCode::OK)
}

/// `POST /api/v1/tokens`.
///
/// # Errors
/// [`ApiError`] 400 for a bad body, 403 for API-token principals, 404/409 for
/// a connection reference that does not resolve, 500 for a token failure.
pub(crate) async fn create(
    state: &ApiState,
    principal: &powview_core::token::Principal,
    headers: &HeaderMap,
    body: Body,
) -> Result<axum::response::Response, ApiError> {
    require_admin_user(principal)?;
    let parsed = token_body(&read_json(headers, body).await?)?;
    let connections = token_connection_ids(state, parsed.connections.as_ref()).await?;
    let options = CreateTokenOptions {
        name: parsed.name,
        scope: parsed.scope.unwrap_or(TokenScope::Read),
        connections,
        expires_in_days: parsed.expires_in_days.unwrap_or(TokenExpiry::Default),
    };
    let created = state
        .auth()
        .create_api_token(options)
        .await
        .map_err(|error| ApiError::Internal(error.to_string()))?;
    json_response(
        &CreatedTokenBody {
            token: created.token,
            info: created.info,
        },
        StatusCode::CREATED,
    )
}

/// `DELETE /api/v1/tokens/:id`.
///
/// # Errors
/// [`ApiError`] 403 for API-token principals, 404 for an unknown id.
pub(crate) async fn revoke(
    state: &ApiState,
    principal: &powview_core::token::Principal,
    id: &str,
) -> Result<axum::response::Response, ApiError> {
    require_admin_user(principal)?;
    if !state
        .auth()
        .list_api_tokens()
        .await
        .iter()
        .any(|token| token.id == id)
    {
        return Err(ApiError::not_found("Token not found."));
    }
    state
        .auth()
        .revoke_api_token(id)
        .await
        .map_err(|error| ApiError::Internal(error.to_string()))?;
    json_response(&OkResponse { ok: true }, StatusCode::OK)
}
