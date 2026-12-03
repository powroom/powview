//! The `/api/v1` authentication gate.
//!
//! Phase 5A mounts no REST operations yet. This module keeps the reference's
//! request order so unauthenticated access already answers exactly like
//! `/api/v1/*` in `src/server/http/v1-api.server.ts`: `guardMutation` first
//! (403 `cross_origin`), then `authenticate` (401 `unauthenticated`), and only
//! then routing. An authenticated request for an operation this phase does not
//! have yet is the reference's 404 `not_found` body.
//!
//! Phase 6 replaces the 404 branch with the real route catalogue and keeps the
//! guard and authentication order.

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, Method, Uri};
use axum::response::Response;
use axum::routing::any;

use crate::http::error::ApiError;
use crate::http::principal::authenticate_parts;
use crate::http::state::ApiState;
use crate::http::util::guard_mutation;

/// One request under `/api/v1`.
pub(crate) async fn handle(
    State(state): State<ApiState>,
    uri: Uri,
    method: Method,
    headers: HeaderMap,
) -> Response {
    match dispatch(state, &uri, &method, &headers).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn dispatch(
    state: ApiState,
    uri: &Uri,
    method: &Method,
    headers: &HeaderMap,
) -> Result<Response, ApiError> {
    guard_mutation(method, headers, uri)?;
    if authenticate_parts(headers, false, &state).await?.is_none() {
        return Err(ApiError::unauthenticated(
            crate::http::principal::UNAUTHENTICATED_MESSAGE,
        ));
    }
    Err(ApiError::not_found("No such endpoint."))
}

/// The group's routes. The exact openapi path is registered before this module
/// in [`crate::build_router`], so it is never shadowed.
pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/api/v1", any(handle))
        .route("/api/v1/", any(handle))
        .route("/api/v1/{*splat}", any(handle))
}
