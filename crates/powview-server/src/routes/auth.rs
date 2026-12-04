//! `/api/auth/*` for the CLI: the sign-in state and the local-key password
//! reset.
//!
//! Port of `src/server/http/auth-api.server.ts`. The browser's sign-in, setup,
//! sign-out and password change are TanStack server functions in the
//! reference, not REST; their old `/api/auth/{login,setup,logout,password}`
//! paths return 404 there, and they return 404 here too. The service methods
//! that back those flows live on [`crate::http::auth_store::AuthStore`] and are
//! ready for the phase that ports the browser API.

use axum::Router;
use axum::body::Body;
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use axum::routing::any;
use powview_core::access::LOCAL_KEY_HEADER;
use powview_core::session::SESSION_COOKIE;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::http::auth_store::AuthState;
use crate::http::error::{ApiError, json_response};
use crate::http::state::ApiState;
use crate::http::util::{empty_response, guard_mutation, read_cookie, read_json};

/// The `POST /api/auth/reset-password` body.
#[allow(dead_code)]
#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct PasswordReset {
    /// The new admin password. At least 8 characters.
    password: String,
}

/// The success body shared by the auth routes.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct OkResponse {
    /// Always `true`.
    pub(crate) ok: bool,
}

/// One `/api/auth/*` request. The splat route reaches this for every name; an
/// unknown name is a JSON 404, like the reference handler.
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
    let tail = uri.path().strip_prefix("/api/auth").unwrap_or(uri.path());
    let Some(decoded) = crate::http::util::decode_path(tail) else {
        // The reference's router answers a malformed escape with an empty 400
        // before the auth handler runs.
        return Ok(empty_response(StatusCode::BAD_REQUEST));
    };
    let name = decoded.trim_matches('/');
    match name {
        "state" => {
            if *method != Method::GET {
                return Err(ApiError::method_not_allowed(&["GET"]));
            }
            guard_mutation(method, headers, uri)?;
            auth_state(state, headers).await
        }
        "reset-password" => {
            if *method != Method::POST {
                return Err(ApiError::method_not_allowed(&["POST"]));
            }
            guard_mutation(method, headers, uri)?;
            reset_password(state, headers, body).await
        }
        _ => Err(ApiError::not_found("No such auth endpoint.")),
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
pub(crate) async fn auth_state(state: ApiState, headers: &HeaderMap) -> Result<Response, ApiError> {
    let session = read_cookie(headers, SESSION_COOKIE);
    let state = state.auth().state(session.as_deref()).await;
    json_response(&state, StatusCode::OK)
}

/// `POST /api/auth/reset-password` `{ password }`, local key only.
#[utoipa::path(
    post,
    path = "/api/auth/reset-password",
    tag = "auth",
    request_body = PasswordReset,
    responses(
        (status = 200, description = "The password was changed", body = OkResponse),
        (status = 400, description = "Invalid body or password", body = crate::http::error::ErrorBody),
        (status = 401, description = "The local key is required", body = crate::http::error::ErrorBody),
        (status = 403, description = "Cross-origin request", body = crate::http::error::ErrorBody),
    )
)]
pub(crate) async fn reset_password(
    state: ApiState,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let key = headers
        .get(LOCAL_KEY_HEADER)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty());
    let Some(key) = key else {
        return Err(ApiError::unauthenticated(
            "The local key is required to reset the password.",
        ));
    };
    if !state.auth().is_local_key(key).await {
        return Err(ApiError::unauthenticated(
            "The local key is required to reset the password.",
        ));
    }
    let value = read_json(headers, body).await?;
    let password = password_from_json(&value)?;
    state
        .auth()
        .reset_password(&password)
        .await
        .map_err(|error| {
            ApiError::new(StatusCode::BAD_REQUEST, "invalid_input", error.to_string())
        })?;
    json_response(&OkResponse { ok: true }, StatusCode::OK)
}

/// The `passwordReset` schema: an object with one string field; unknown keys
/// are ignored and the usual zod messages are produced for a wrong shape.
fn password_from_json(value: &serde_json::Value) -> Result<String, ApiError> {
    let Some(object) = value.as_object() else {
        return Err(ApiError::bad_request(format!(
            "Invalid input: expected object, received {}",
            received(value)
        )));
    };
    match object.get("password") {
        Some(serde_json::Value::String(password)) => Ok(password.clone()),
        Some(other) => Err(ApiError::bad_request(format!(
            "password: Invalid input: expected string, received {}",
            received(other)
        ))),
        None => Err(ApiError::bad_request(
            "password: Invalid input: expected string, received undefined",
        )),
    }
}

/// What zod calls the received type.
fn received(value: &serde_json::Value) -> &'static str {
    match value {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

/// The group's routes. `any` keeps method handling inside [`handle`], where the
/// reference resolves the endpoint before checking the method.
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/auth", any(handle))
        .route("/api/auth/", any(handle))
        .route("/api/auth/{*splat}", any(handle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_bodies_use_the_zod_messages() {
        let valid = serde_json::json!({ "password": "correct horse", "extra": 1 });
        assert_eq!(password_from_json(&valid).expect("valid"), "correct horse");

        let missing = serde_json::json!({});
        assert_eq!(
            password_from_json(&missing)
                .expect_err("missing")
                .to_string(),
            "password: Invalid input: expected string, received undefined"
        );
        let number = serde_json::json!({ "password": 5 });
        assert_eq!(
            password_from_json(&number).expect_err("number").to_string(),
            "password: Invalid input: expected string, received number"
        );
        let array = serde_json::json!([1]);
        assert_eq!(
            password_from_json(&array).expect_err("array").to_string(),
            "Invalid input: expected object, received array"
        );
        let null = serde_json::Value::Null;
        assert_eq!(
            password_from_json(&null).expect_err("null").to_string(),
            "Invalid input: expected object, received null"
        );
    }
}
