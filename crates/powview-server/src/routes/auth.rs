//! `/api/auth/*` for the CLI: the sign-in state and the local-key password
//! reset.
//!
//! The browser's sign-in, setup, sign-out and password change are served by
//! [`crate::routes::session`] under `/api/session/*`. The service methods that
//! back these flows live on [`crate::http::auth_store::AuthStore`].
//!
//! Paths:
//!
//! | Operation      | Method and path                |
//! |----------------|--------------------------------|
//! | Sign-in state  | `GET  /api/auth/state`         |
//! | Reset password | `POST /api/auth/reset-password`|
//!
//! The reset needs the local key header; the cross-site check runs before the
//! key is read and before the body is parsed.

use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use powview_core::auth::password::PasswordHashError;
use powview_core::auth::principal::LOCAL_KEY_HEADER;
use powview_core::auth::session::SESSION_COOKIE;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::http::auth_store::{AuthState, ResetPasswordError};
use crate::http::error::{ApiError, ErrorBody, ErrorCode};
use crate::http::extract::ApiJson;
use crate::http::state::ApiState;
use crate::http::util::read_cookie;

/// The message the reset answers without a valid local key.
const LOCAL_KEY_REQUIRED: &str = "The local key is required to reset the password.";

/// The `POST /api/auth/reset-password` body.
#[derive(Debug, Deserialize, Serialize, ToSchema)]
pub(crate) struct PasswordReset {
    /// The new admin password. At least 8 characters.
    pub(crate) password: String,
}

/// The success body shared by the auth and session routes.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub(crate) struct OkResponse {
    /// Always `true`.
    pub(crate) ok: bool,
}

/// The local key header as an extractor: a handler that takes `_: LocalKey`
/// answers 401 `unauthenticated` unless the header carries the local key.
#[derive(Debug)]
pub(crate) struct LocalKey;

impl FromRequestParts<ApiState> for LocalKey {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &ApiState,
    ) -> Result<Self, Self::Rejection> {
        let key = parts
            .headers
            .get(LOCAL_KEY_HEADER)
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty());
        let Some(key) = key else {
            return Err(ApiError::unauthenticated(LOCAL_KEY_REQUIRED));
        };
        if !state.auth().is_local_key(key) {
            return Err(ApiError::unauthenticated(LOCAL_KEY_REQUIRED));
        }
        Ok(Self)
    }
}

/// `GET /api/auth/state` → [`AuthState`].
#[utoipa::path(
    get,
    path = "/api/auth/state",
    tag = "auth",
    responses(
        (status = 200, description = "The sign-in state", body = AuthState),
        (status = 405, description = "Use GET for this endpoint"),
    )
)]
pub(crate) async fn auth_state(
    State(state): State<ApiState>,
    headers: HeaderMap,
) -> Result<Json<AuthState>, ApiError> {
    let session = read_cookie(&headers, SESSION_COOKIE);
    let state = state.auth().state(session);
    Ok(Json(state))
}

/// `POST /api/auth/reset-password` `{ password }`, local key only.
#[utoipa::path(
    post,
    path = "/api/auth/reset-password",
    tag = "auth",
    request_body = PasswordReset,
    responses(
        (status = 200, description = "The password was changed", body = OkResponse),
        (status = 400, description = "Invalid body or password", body = ErrorBody),
        (status = 401, description = "The local key is required", body = ErrorBody),
        (status = 403, description = "Cross-origin request", body = ErrorBody),
        (status = 500, description = "The auth file could not be written", body = ErrorBody),
    )
)]
pub(crate) async fn reset_password(
    State(state): State<ApiState>,
    _: LocalKey,
    ApiJson(body): ApiJson<PasswordReset>,
) -> Result<Json<OkResponse>, ApiError> {
    state
        .auth()
        .reset_password(&body.password)
        .await
        .map_err(reset_password_error)?;
    Ok(Json(OkResponse { ok: true }))
}

/// The answer to a failed reset: a password that is too short is the caller's mistake, 400
/// `invalid_input`. Any other failure, such as an auth file that cannot be saved, is the server's,
/// 500 `internal`.
fn reset_password_error(error: ResetPasswordError) -> ApiError {
    match error {
        error @ ResetPasswordError::Password(PasswordHashError::TooShort) => ApiError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::InvalidInput,
            error.to_string(),
        ),
        other => ApiError::internal(other),
    }
}

/// The group's routes. The method router of each path lists its methods; a
/// wrong method is answered by the router's fallback (see `lib.rs`).
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/auth/state", get(auth_state))
        .route("/api/auth/reset-password", post(reset_password))
}
