//! `/api/v1/tokens`: the signed-in admin's API tokens.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use powview_core::auth::file::ApiTokenInfo;

use crate::http::error::{ApiError, ErrorBody};
use crate::http::extract::{ApiJson, ApiPath};
use crate::http::state::ApiState;
use crate::http::values::Reference;
use crate::routes::auth::OkResponse;
use crate::routes::tokens::{CreateTokenBody, CreatedTokenBody};
use crate::routes::v1::access::TokenAdmin;

/// `GET /api/v1/tokens`: every token, newest first, without hashes.
///
/// # Errors
/// [`ApiError`] 403 for API-token principals.
#[utoipa::path(
    get,
    path = "/api/v1/tokens",
    tag = "tokens",
    responses(
        (status = 200, description = "The tokens, newest first"),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 403, description = "An API token; only the signed-in admin may list tokens", body = ErrorBody),
    )
)]
pub(crate) async fn list(
    State(state): State<ApiState>,
    _: TokenAdmin,
) -> Result<Json<Vec<ApiTokenInfo>>, ApiError> {
    let tokens = state.auth().list_api_tokens();
    Ok(Json(tokens))
}

/// `POST /api/v1/tokens`: the full token is returned once, with its metadata.
///
/// # Errors
/// [`ApiError`] 400 for a bad body, 403 for API-token principals, 404/409 for
/// a connection reference that does not resolve, 500 for a token failure.
#[utoipa::path(
    post,
    path = "/api/v1/tokens",
    tag = "tokens",
    request_body = CreateTokenBody,
    responses(
        (status = 201, description = "The token and its metadata; the token is shown once", body = CreatedTokenBody),
        (status = 400, description = "Invalid input", body = ErrorBody),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 403, description = "An API token; only the signed-in admin may create tokens", body = ErrorBody),
        (status = 404, description = "A named connection does not exist", body = ErrorBody),
        (status = 409, description = "A connection name is ambiguous", body = ErrorBody),
    )
)]
pub(crate) async fn create(
    State(state): State<ApiState>,
    _: TokenAdmin,
    ApiJson(body): ApiJson<CreateTokenBody>,
) -> Result<(StatusCode, Json<CreatedTokenBody>), ApiError> {
    let created = crate::routes::tokens::issue(&state, body).await?;
    Ok((StatusCode::CREATED, Json(created)))
}

/// `DELETE /api/v1/tokens/{id}`.
///
/// # Errors
/// [`ApiError`] 403 for API-token principals, 404 for an unknown id.
#[utoipa::path(
    delete,
    path = "/api/v1/tokens/{id}",
    tag = "tokens",
    params(("id" = String, Path, description = "The token id")),
    responses(
        (status = 200, description = "The token was revoked", body = OkResponse),
        (status = 401, description = "No principal", body = ErrorBody),
        (status = 403, description = "An API token; only the signed-in admin may revoke tokens", body = ErrorBody),
        (status = 404, description = "No such token", body = ErrorBody),
    )
)]
pub(crate) async fn revoke(
    State(state): State<ApiState>,
    _: TokenAdmin,
    ApiPath(id): ApiPath<Reference>,
) -> Result<Json<OkResponse>, ApiError> {
    crate::routes::tokens::remove(&state, &id).await?;
    Ok(Json(OkResponse { ok: true }))
}
