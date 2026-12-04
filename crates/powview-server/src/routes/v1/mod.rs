//! `/api/v1/*`: connections, queries, tokens and the audit log.
//!
//! Port of `src/server/http/v1-api.server.ts`. The reference's order is kept:
//! the file router decodes the path first (a malformed escape is its bare 400),
//! then `guardMutation` (403 `cross_origin`, then the cookie content-type
//! rule), then `authenticate` (401 `unauthenticated`), then routing. Every
//! route returns the reference's JSON bodies and statuses; unknown operations
//! are 404 `not_found` and a wrong method is 405 `method_not_allowed` with the
//! `Allow` header.
//!
//! Credentials are the same as the rest of the server: a Bearer token, the
//! local key header, a session cookie, or with `POWVIEW_AUTH=off` no
//! credentials at all. Only token management and the audit log are limited to
//! users (the signed-in admin or the local key).

pub(crate) mod access;
mod audit;
mod body;
mod connections;
mod queries;
mod tokens;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Method, Uri};
use axum::response::Response;
use axum::routing::any;
use powview_core::token::Principal;

use crate::http::error::ApiError;
use crate::http::principal::{UNAUTHENTICATED_MESSAGE, authenticate_parts};
use crate::http::state::ApiState;
use crate::http::util::{decode_path, empty_response, guard_mutation};

/// One request under `/api/v1`.
pub(crate) async fn handle(
    State(state): State<ApiState>,
    uri: Uri,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Response {
    match dispatch(state, &uri, &method, &headers, body).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn dispatch(
    state: ApiState,
    uri: &Uri,
    method: &Method,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    // The reference's file router decodes the splat before the handler runs.
    // A malformed escape there is its bare 400, before the origin check and
    // authentication.
    let path = uri.path();
    let tail = path.strip_prefix("/api/v1").unwrap_or(path);
    let Some(decoded_tail) = decode_path(tail) else {
        return Ok(empty_response(axum::http::StatusCode::BAD_REQUEST));
    };
    guard_mutation(method, headers, uri)?;
    let Some(principal) = authenticate_parts(headers, false, &state).await? else {
        return Err(ApiError::unauthenticated(UNAUTHENTICATED_MESSAGE));
    };
    let parts = path_parts(&decoded_tail)?;
    route(state, uri, method, headers, body, &principal, &parts).await
}

/// Splits the router-decoded splat and decodes each part again, like
/// `splat.split('/').filter(Boolean).map(decodePart)`. The reference's router
/// already decoded once, so `%252F` ends up as a slash inside one part.
fn path_parts(decoded_tail: &str) -> Result<Vec<String>, ApiError> {
    decoded_tail
        .split('/')
        .filter(|part| !part.is_empty())
        .map(|part| {
            decode_path(part).ok_or_else(|| {
                ApiError::new(
                    axum::http::StatusCode::BAD_REQUEST,
                    "invalid_path",
                    "The path contains an invalid escape.",
                )
            })
        })
        .collect()
}

async fn route(
    state: ApiState,
    uri: &Uri,
    method: &Method,
    headers: &HeaderMap,
    body: Body,
    principal: &Principal,
    parts: &[String],
) -> Result<Response, ApiError> {
    let head = parts.first().map(String::as_str);
    match head {
        Some("connections") => {
            connections_route(state, uri, method, headers, body, principal, parts).await
        }
        Some("query") if parts.len() == 1 => {
            if *method != Method::POST {
                return Err(ApiError::method_not_allowed(&["POST"]));
            }
            queries::query(&state, principal, headers, body).await
        }
        Some("tokens") if parts.len() <= 2 => {
            tokens_route(state, method, headers, body, principal, parts).await
        }
        Some("audit") if parts.len() == 1 => {
            if *method != Method::GET {
                return Err(ApiError::method_not_allowed(&["GET"]));
            }
            audit::list(&state, principal, uri).await
        }
        _ => Err(not_found()),
    }
}

async fn connections_route(
    state: ApiState,
    uri: &Uri,
    method: &Method,
    headers: &HeaderMap,
    body: Body,
    principal: &Principal,
    parts: &[String],
) -> Result<Response, ApiError> {
    if parts.len() == 1 {
        return match *method {
            Method::GET => connections::list(&state, principal).await,
            Method::POST => connections::create(&state, principal, headers, body).await,
            _ => Err(ApiError::method_not_allowed(&["GET", "POST"])),
        };
    }
    let id = &parts[1];
    if parts.len() == 2 {
        return match *method {
            Method::PATCH => connections::patch(&state, principal, headers, body, id).await,
            Method::DELETE => connections::delete(&state, principal, id).await,
            _ => Err(ApiError::method_not_allowed(&["PATCH", "DELETE"])),
        };
    }
    match parts[2].as_str() {
        "test" if parts.len() == 3 => {
            if *method != Method::POST {
                return Err(ApiError::method_not_allowed(&["POST"]));
            }
            connections::test(&state, principal, id).await
        }
        "schemas" if parts.len() == 3 => {
            if *method != Method::GET {
                return Err(ApiError::method_not_allowed(&["GET"]));
            }
            connections::schemas(&state, principal, uri, id).await
        }
        "tables" => {
            if *method != Method::GET {
                return Err(ApiError::method_not_allowed(&["GET"]));
            }
            match parts.len() {
                3 => connections::tables(&state, principal, uri, id).await,
                5 => connections::describe(&state, principal, uri, id, &parts[3], &parts[4]).await,
                _ => Err(not_found()),
            }
        }
        _ => Err(not_found()),
    }
}

async fn tokens_route(
    state: ApiState,
    method: &Method,
    headers: &HeaderMap,
    body: Body,
    principal: &Principal,
    parts: &[String],
) -> Result<Response, ApiError> {
    if parts.len() == 1 {
        return match *method {
            Method::GET => tokens::list(&state, principal).await,
            Method::POST => tokens::create(&state, principal, headers, body).await,
            _ => Err(ApiError::method_not_allowed(&["GET", "POST"])),
        };
    }
    if *method != Method::DELETE {
        return Err(ApiError::method_not_allowed(&["DELETE"]));
    }
    tokens::revoke(&state, principal, &parts[1]).await
}

fn not_found() -> ApiError {
    ApiError::not_found("No such endpoint.")
}

/// The group's routes. The exact openapi path is registered before this module
/// in [`crate::build_router`], so it is never shadowed.
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/v1", any(handle))
        .route("/api/v1/", any(handle))
        .route("/api/v1/{*splat}", any(handle))
}
