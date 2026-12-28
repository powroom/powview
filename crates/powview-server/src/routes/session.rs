//! `/api/session/*`: the browser's sign-in state, sign-in, first-time setup,
//! sign-out and password change.
//!
//! Each route is public or private, and this module decides which of them need a
//! signed-in user. The auth logic lives in [`crate::http::auth_store::AuthStore`];
//! this module only maps errors and sets the cookie.
//!
//! Paths:
//!
//! | Operation        | Method and path              |
//! |------------------|------------------------------|
//! | Auth state       | `GET  /api/session`          |
//! | Sign in          | `POST /api/session/login`    |
//! | Complete setup   | `POST /api/session/setup`    |
//! | Sign out         | `POST /api/session/logout`   |
//! | Change password  | `POST /api/session/password` |
//!
//! `GET`, `login` and `setup` are public; `logout` and `password` need a principal, like
//! every other private route. The principal check is the [`BrowserUser`] extractor, which
//! runs before the body is read.

use std::net::SocketAddr;

use axum::Json;
use axum::Router;
use axum::extract::{ConnectInfo, OriginalUri, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::routing::{get, post};
use powview_core::auth::password::{ChangePasswordError, PasswordHashError, SetupError};
use powview_core::auth::session::SESSION_COOKIE;

use crate::http::auth_store::{AuthState, OwnPasswordError, SetupFlowError, SignInError};
use crate::http::error::{ApiError, ErrorBody, ErrorCode};
use crate::http::extract::ApiJson;
use crate::http::principal::BrowserUser;
use crate::http::state::ApiState;
use crate::http::util::{client_ip_from, read_cookie, session_cookie_header};
use crate::http::values::label;
use crate::routes::auth::OkResponse;

mod body;

/// The longest sign-in name, in characters after trimming.
const USERNAME_MAX_CHARS: usize = 64;

pub(crate) use self::body::{Credentials, PasswordChange};

/// `GET /api/session` → [`AuthState`].
#[utoipa::path(
    get,
    path = "/api/session",
    tag = "session",
    responses(
        (status = 200, description = "The sign-in state", body = AuthState),
        (status = 405, description = "Use GET for this endpoint"),
    )
)]
pub(crate) async fn session_state(
    State(state): State<ApiState>,
    headers: HeaderMap,
) -> Result<Json<AuthState>, ApiError> {
    let session = read_cookie(&headers, SESSION_COOKIE);
    let state = state.auth().state(session);
    Ok(Json(state))
}

/// `POST /api/session/login` `{ username, password }`.
#[utoipa::path(
    post,
    path = "/api/session/login",
    tag = "session",
    request_body = Credentials,
    responses(
        (status = 200, description = "Signed in; the session cookie is set", body = OkResponse),
        (status = 400, description = "Sign-in is turned off", body = ErrorBody),
        (status = 401, description = "Wrong username or password", body = ErrorBody),
        (status = 429, description = "Too many failed attempts", body = ErrorBody),
    )
)]
pub(crate) async fn login(
    State(state): State<ApiState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    ConnectInfo(socket): ConnectInfo<SocketAddr>,
    ApiJson(credentials): ApiJson<Credentials>,
) -> Result<(HeaderMap, Json<OkResponse>), ApiError> {
    let username = label("username", &credentials.username, USERNAME_MAX_CHARS)?;
    let address = client_ip_from(&headers, socket, state.config().trust_proxy);
    let session = state
        .auth()
        .sign_in(&username, &credentials.password, address)
        .await
        .map_err(sign_in_error)?;
    session_response(
        &state,
        &headers,
        &uri,
        &session,
        state.config().session_max_age_secs(),
    )
}

/// `POST /api/session/setup` `{ username, password }`, first admin only.
#[utoipa::path(
    post,
    path = "/api/session/setup",
    tag = "session",
    request_body = Credentials,
    responses(
        (status = 200, description = "The first admin exists; the session cookie is set", body = OkResponse),
        (status = 400, description = "Invalid input, or an admin already exists", body = ErrorBody),
    )
)]
pub(crate) async fn setup(
    State(state): State<ApiState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    ApiJson(credentials): ApiJson<Credentials>,
) -> Result<(HeaderMap, Json<OkResponse>), ApiError> {
    let username = label("username", &credentials.username, USERNAME_MAX_CHARS)?;
    let session = state
        .auth()
        .set_up_first_admin(&username, &credentials.password)
        .await
        .map_err(setup_error)?;
    session_response(
        &state,
        &headers,
        &uri,
        &session,
        state.config().session_max_age_secs(),
    )
}

/// `POST /api/session/logout` clears the session cookie.
#[utoipa::path(
    post,
    path = "/api/session/logout",
    tag = "session",
    responses(
        (status = 200, description = "Signed out; the cookie is cleared", body = OkResponse),
        (status = 401, description = "No principal", body = ErrorBody),
    )
)]
pub(crate) async fn logout(
    State(state): State<ApiState>,
    _: BrowserUser,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
) -> Result<(HeaderMap, Json<OkResponse>), ApiError> {
    session_response(&state, &headers, &uri, "", 0)
}

/// `POST /api/session/password` `{ current, next }`.
#[utoipa::path(
    post,
    path = "/api/session/password",
    tag = "session",
    request_body = PasswordChange,
    responses(
        (status = 200, description = "The password changed; the session cookie is replaced", body = OkResponse),
        (status = 400, description = "A wrong current password or a new one that is too short", body = ErrorBody),
        (status = 401, description = "No session", body = ErrorBody),
    )
)]
pub(crate) async fn change_password(
    State(state): State<ApiState>,
    _: BrowserUser,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    ApiJson(change): ApiJson<PasswordChange>,
) -> Result<(HeaderMap, Json<OkResponse>), ApiError> {
    let session = read_cookie(&headers, SESSION_COOKIE);
    let issued = state
        .auth()
        .change_own_password(session, &change.current, &change.next)
        .await
        .map_err(own_password_error)?;
    session_response(
        &state,
        &headers,
        &uri,
        &issued,
        state.config().session_max_age_secs(),
    )
}

/// `{ ok: true }` plus the session cookie.
///
/// # Errors
/// Internal when the cookie text cannot be sent as a header value.
fn session_response(
    state: &ApiState,
    headers: &HeaderMap,
    uri: &Uri,
    token: &str,
    max_age_sec: u64,
) -> Result<(HeaderMap, Json<OkResponse>), ApiError> {
    let cookie = session_cookie_header(
        headers,
        uri,
        state.config().secure_cookies,
        token,
        max_age_sec,
    );
    let value = HeaderValue::try_from(cookie).map_err(|error| {
        ApiError::internal(format!("could not make the session cookie header: {error}"))
    })?;
    let response_headers = HeaderMap::from_iter([(header::SET_COOKIE, value)]);
    Ok((response_headers, Json(OkResponse { ok: true })))
}

/// The status and error text for each sign-in failure.
fn sign_in_error(error: SignInError) -> ApiError {
    match error {
        error @ SignInError::Disabled => ApiError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::InvalidInput,
            error.to_string(),
        ),
        SignInError::RateLimited(error) => ApiError::RateLimited(error),
        SignInError::WrongCredentials => ApiError::unauthenticated("Wrong username or password."),
        other => ApiError::internal(other),
    }
}

/// The status and error text for each setup failure. A name or a password that breaks a rule is the
/// caller's mistake; a password that could not be hashed is the server's.
fn setup_error(error: SetupFlowError) -> ApiError {
    match error {
        error @ (SetupFlowError::Disabled
        | SetupFlowError::AlreadySetUp
        | SetupFlowError::Setup(
            SetupError::Username
            | SetupError::Password(PasswordHashError::TooShort)
            | SetupError::AlreadyExists,
        )) => ApiError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::InvalidInput,
            error.to_string(),
        ),
        other => ApiError::internal(other),
    }
}

/// The status and error text for each password-change failure. A wrong current password and a new
/// one that is too short are the caller's mistakes; a stored hash that cannot be read is the
/// server's.
fn own_password_error(error: OwnPasswordError) -> ApiError {
    match error {
        error @ (OwnPasswordError::Disabled
        | OwnPasswordError::Change(
            ChangePasswordError::NoAdmin
            | ChangePasswordError::CurrentPasswordWrong
            | ChangePasswordError::Password(PasswordHashError::TooShort),
        )) => ApiError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::InvalidInput,
            error.to_string(),
        ),
        OwnPasswordError::NotSignedIn => {
            ApiError::unauthenticated("Sign in to change the password.")
        }
        other => ApiError::internal(other),
    }
}

/// The group's routes. The method router of each path lists its methods; a
/// wrong method is answered by the router's fallback (see `lib.rs`).
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/session", get(session_state))
        .route("/api/session/login", post(login))
        .route("/api/session/setup", post(setup))
        .route("/api/session/logout", post(logout))
        .route("/api/session/password", post(change_password))
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;

    use super::*;

    #[test]
    fn disabled_sign_in_is_a_400_and_wrong_credentials_are_a_401() {
        let error = sign_in_error(SignInError::Disabled);
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            error.to_string(),
            "Sign-in is turned off (POWVIEW_AUTH=off)."
        );
        let error = sign_in_error(SignInError::WrongCredentials);
        assert_eq!(error.status(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn a_password_that_breaks_a_rule_is_a_400_and_a_failure_of_the_server_a_500() {
        let short = own_password_error(OwnPasswordError::Change(ChangePasswordError::Password(
            PasswordHashError::TooShort,
        )));
        assert_eq!(short.status(), StatusCode::BAD_REQUEST);
        let wrong = own_password_error(OwnPasswordError::Change(
            ChangePasswordError::CurrentPasswordWrong,
        ));
        assert_eq!(wrong.status(), StatusCode::BAD_REQUEST);
        let server = own_password_error(OwnPasswordError::Change(
            ChangePasswordError::SessionVersionOverflow,
        ));
        assert_eq!(server.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}
