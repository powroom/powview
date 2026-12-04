//! `/api/session/*`: the browser's sign-in state, sign-in, first-time setup,
//! sign-out and password change.
//!
//! Port of the public server functions in `src/api/session.functions.ts`
//! (`authStateFn`, `signInFn`, `completeSetupFn`) and the private ones in
//! `src/api/account.functions.ts` (`signOutFn`, `changePasswordFn`), plus the
//! public/private split from `session-gate.ts` and `public-functions.ts`. The
//! auth logic lives in [`crate::http::auth_store::AuthStore`]; this module only
//! validates, maps errors and sets the cookie.
//!
//! Paths:
//!
//! | server function     | method and path              |
//! |---------------------|------------------------------|
//! | `authStateFn`       | `GET  /api/session`          |
//! | `signInFn`          | `POST /api/session/login`    |
//! | `completeSetupFn`   | `POST /api/session/setup`    |
//! | `signOutFn`         | `POST /api/session/logout`   |
//! | `changePasswordFn`  | `POST /api/session/password` |
//!
//! `GET`, `login` and `setup` are public, like the three functions listed in
//! `public-functions.ts`; `logout` and `password` need a principal, exactly
//! like every other function through `src/start.ts`.

use std::net::SocketAddr;

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Extension, OriginalUri, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::Response;
use axum::routing::any;
use powview_core::session::SESSION_COOKIE;
use serde::Serialize;
use utoipa::ToSchema;

use crate::routes::auth::OkResponse;

use crate::http::auth_store::{AuthState, OwnPasswordError, SetupFlowError, SignInError};
use crate::http::error::{ApiError, json_response, json_response_with};
use crate::http::principal::{UNAUTHENTICATED_MESSAGE, authenticate_parts};
use crate::http::state::ApiState;
use crate::http::util::{
    client_ip_from, empty_response, guard_mutation, read_cookie, read_json, session_cookie_header,
};
use crate::routes::zod;

/// The `signInFn` / `completeSetupFn` body.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct Credentials {
    /// The admin username; the server trims it.
    pub username: String,
    /// The password.
    pub password: String,
}

/// The `changePasswordFn` body.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct PasswordChange {
    /// The current password.
    pub current: String,
    /// The new password; at least 8 characters.
    pub next: String,
}

/// One `/api/session/*` request.
pub(crate) async fn handle(
    State(state): State<ApiState>,
    OriginalUri(uri): OriginalUri,
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Response {
    match route(state, &uri, &method, &headers, body, connect).await {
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
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> Result<Response, ApiError> {
    let tail = uri
        .path()
        .strip_prefix("/api/session")
        .unwrap_or(uri.path());
    let Some(decoded) = crate::http::util::decode_path(tail) else {
        return Ok(empty_response(StatusCode::BAD_REQUEST));
    };
    let name = decoded.trim_matches('/');
    match name {
        "" => {
            if *method != Method::GET {
                return Err(ApiError::method_not_allowed(&["GET"]));
            }
            guard_mutation(method, headers, uri)?;
            session_state(state, headers).await
        }
        "login" => {
            if *method != Method::POST {
                return Err(ApiError::method_not_allowed(&["POST"]));
            }
            guard_mutation(method, headers, uri)?;
            login(state, headers, uri, body, connect).await
        }
        "setup" => {
            if *method != Method::POST {
                return Err(ApiError::method_not_allowed(&["POST"]));
            }
            guard_mutation(method, headers, uri)?;
            setup(state, headers, uri, body).await
        }
        "logout" => {
            if *method != Method::POST {
                return Err(ApiError::method_not_allowed(&["POST"]));
            }
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            logout(state, headers, uri)
        }
        "password" => {
            if *method != Method::POST {
                return Err(ApiError::method_not_allowed(&["POST"]));
            }
            guard_mutation(method, headers, uri)?;
            require_auth(&state, headers).await?;
            change_password(state, headers, uri, body).await
        }
        _ => Err(ApiError::not_found("No such session endpoint.")),
    }
}

/// `GET /api/session` → [`AuthState`], the reference's `authStateFn`.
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
    state: ApiState,
    headers: &HeaderMap,
) -> Result<Response, ApiError> {
    let session = read_cookie(headers, SESSION_COOKIE);
    let state = state.auth().state(session.as_deref()).await;
    json_response(&state, StatusCode::OK)
}

/// `POST /api/session/login` `{ username, password }`.
#[utoipa::path(
    post,
    path = "/api/session/login",
    tag = "session",
    request_body = Credentials,
    responses(
        (status = 200, description = "Signed in; the session cookie is set", body = OkResponse),
        (status = 400, description = "Sign-in is turned off", body = crate::http::error::ErrorBody),
        (status = 401, description = "Wrong username or password", body = crate::http::error::ErrorBody),
        (status = 429, description = "Too many failed attempts", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn login(
    state: ApiState,
    headers: &HeaderMap,
    uri: &axum::http::Uri,
    body: Body,
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> Result<Response, ApiError> {
    let value = read_json(headers, body).await?;
    let credentials = credentials_from_json(&value)?;
    let socket = connect.map(|Extension(ConnectInfo(address))| address);
    let ip = client_ip_from(headers, socket, state.config().trust_proxy);
    let username = zod::trimmed(&credentials.username);
    let session = state
        .auth()
        .sign_in(username, &credentials.password, &ip)
        .await
        .map_err(sign_in_error)?;
    session_response(&state, headers, uri, &session.token, session.max_age_sec)
}

/// `POST /api/session/setup` `{ username, password }`, first admin only.
#[utoipa::path(
    post,
    path = "/api/session/setup",
    tag = "session",
    request_body = Credentials,
    responses(
        (status = 200, description = "The first admin exists; the session cookie is set", body = OkResponse),
        (status = 400, description = "Invalid input, or an admin already exists", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn setup(
    state: ApiState,
    headers: &HeaderMap,
    uri: &axum::http::Uri,
    body: Body,
) -> Result<Response, ApiError> {
    let value = read_json(headers, body).await?;
    let credentials = credentials_from_json(&value)?;
    let username = zod::trimmed(&credentials.username);
    let session = state
        .auth()
        .set_up_first_admin(username, &credentials.password)
        .await
        .map_err(setup_error)?;
    session_response(&state, headers, uri, &session.token, session.max_age_sec)
}

/// `POST /api/session/logout` clears the session cookie.
#[utoipa::path(
    post,
    path = "/api/session/logout",
    tag = "session",
    responses(
        (status = 200, description = "Signed out; the cookie is cleared", body = OkResponse),
        (status = 401, description = "No principal", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) fn logout(
    state: ApiState,
    headers: &HeaderMap,
    uri: &axum::http::Uri,
) -> Result<Response, ApiError> {
    session_response(&state, headers, uri, "", 0.0)
}

/// `POST /api/session/password` `{ current, next }`.
#[utoipa::path(
    post,
    path = "/api/session/password",
    tag = "session",
    request_body = PasswordChange,
    responses(
        (status = 200, description = "The password changed; the session cookie is replaced", body = OkResponse),
        (status = 400, description = "A wrong current password or a new one that is too short", body = crate::http::error::ErrorBody),
        (status = 401, description = "No session", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn change_password(
    state: ApiState,
    headers: &HeaderMap,
    uri: &axum::http::Uri,
    body: Body,
) -> Result<Response, ApiError> {
    let value = read_json(headers, body).await?;
    let change = password_change_from_json(&value)?;
    let session = read_cookie(headers, SESSION_COOKIE);
    let issued = state
        .auth()
        .change_own_password(session.as_deref(), &change.current, &change.next)
        .await
        .map_err(own_password_error)?;
    session_response(&state, headers, uri, &issued.token, issued.max_age_sec)
}

/// Requires a resolved principal (the `Authenticated` rule) after the endpoint
/// and mutation checks have run.
async fn require_auth(state: &ApiState, headers: &HeaderMap) -> Result<(), ApiError> {
    match authenticate_parts(headers, false, state).await? {
        // The reference's browser gate checks the session cookie only: an
        // API token is not a credential here, whatever its scope.
        Some(powview_core::token::Principal::User { .. }) => Ok(()),
        Some(_) | None => Err(ApiError::unauthenticated(UNAUTHENTICATED_MESSAGE)),
    }
}

/// `{ ok: true }` plus the session cookie.
fn session_response(
    state: &ApiState,
    headers: &HeaderMap,
    uri: &axum::http::Uri,
    token: &str,
    max_age_sec: f64,
) -> Result<Response, ApiError> {
    let cookie = session_cookie_header(
        headers,
        uri,
        state.config().secure_cookies,
        token,
        max_age_sec,
    );
    let mut response_headers = HeaderMap::new();
    if let Ok(value) = axum::http::HeaderValue::from_str(&cookie) {
        response_headers.insert(header::SET_COOKIE, value);
    }
    json_response_with(&OkResponse { ok: true }, StatusCode::OK, response_headers)
}

/// The `credentials` schema: two required strings, unknown keys ignored.
fn credentials_from_json(value: &serde_json::Value) -> Result<Credentials, ApiError> {
    let object = zod::object(value, "")?;
    Ok(Credentials {
        username: zod::string(object, "username", "")?.to_owned(),
        password: zod::string(object, "password", "")?.to_owned(),
    })
}

/// The `passwordChange` schema.
fn password_change_from_json(value: &serde_json::Value) -> Result<PasswordChange, ApiError> {
    let object = zod::object(value, "")?;
    Ok(PasswordChange {
        current: zod::string(object, "current", "")?.to_owned(),
        next: zod::string(object, "next", "")?.to_owned(),
    })
}

/// The reference's error text for each sign-in failure.
fn sign_in_error(error: SignInError) -> ApiError {
    match error {
        error @ SignInError::Disabled => {
            ApiError::new(StatusCode::BAD_REQUEST, "invalid_input", error.to_string())
        }
        SignInError::RateLimited(limit) => ApiError::RateLimited {
            retry_after_sec: limit.retry_after_sec,
        },
        SignInError::WrongCredentials => ApiError::unauthenticated("Wrong username or password."),
        other => ApiError::Internal(other.to_string()),
    }
}

/// The reference's error text for each setup failure.
fn setup_error(error: SetupFlowError) -> ApiError {
    match error {
        error @ (SetupFlowError::Disabled
        | SetupFlowError::AlreadySetUp
        | SetupFlowError::Setup(_)) => {
            ApiError::new(StatusCode::BAD_REQUEST, "invalid_input", error.to_string())
        }
        other => ApiError::Internal(other.to_string()),
    }
}

/// The reference's error text for each password-change failure.
fn own_password_error(error: OwnPasswordError) -> ApiError {
    match error {
        error @ (OwnPasswordError::Disabled | OwnPasswordError::Change(_)) => {
            ApiError::new(StatusCode::BAD_REQUEST, "invalid_input", error.to_string())
        }
        OwnPasswordError::NotSignedIn => {
            ApiError::unauthenticated("Sign in to change the password.")
        }
        other => ApiError::Internal(other.to_string()),
    }
}

/// The group's routes. A splat keeps the reference's "unknown endpoint is a
/// JSON 404" order before `guardMutation`.
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/session", any(handle))
        .route("/api/session/", any(handle))
        .route("/api/session/{*splat}", any(handle))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn credential_bodies_use_the_zod_messages() {
        assert_eq!(
            credentials_from_json(&json!({ "username": "a", "password": "b" }))
                .expect("valid")
                .username,
            "a"
        );
        assert_eq!(
            credentials_from_json(&json!({ "username": "a" }))
                .expect_err("missing")
                .to_string(),
            "password: Invalid input: expected string, received undefined"
        );
        assert_eq!(
            credentials_from_json(&json!([]))
                .expect_err("array")
                .to_string(),
            "Invalid input: expected object, received array"
        );
        assert_eq!(
            password_change_from_json(&json!({ "current": "a", "next": 1 }))
                .expect_err("type")
                .to_string(),
            "next: Invalid input: expected string, received number"
        );
    }

    #[test]
    fn disabled_sign_in_is_a_400_like_the_auth_api() {
        let error = sign_in_error(SignInError::Disabled);
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            error.to_string(),
            "Sign-in is turned off (POWVIEW_AUTH=off)."
        );
        let error = sign_in_error(SignInError::WrongCredentials);
        assert_eq!(error.status(), StatusCode::UNAUTHORIZED);
    }
}
