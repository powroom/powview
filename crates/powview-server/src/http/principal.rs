//! Authentication resolution for private route groups.
//!
//! The reference calls `authenticate(request)` at the top of `/api/v1` and
//! `/mcp`: a Bearer token first, then the `X-PowView-Local-Key` header, then
//! the session cookie; with auth off, a request without credentials is the
//! local user. Once either auth header is present, nothing else is tried.
//!
//! [`Authenticated`] is the axum extractor for that rule. A request without a
//! valid principal becomes the reference's 401 body.

use axum::extract::FromRequestParts;
use axum::http::HeaderMap;
use axum::http::request::Parts;
use powview_core::access::{AGENT_SCOPE_HEADER, LOCAL_KEY_HEADER};
use powview_core::session::SESSION_COOKIE;
use powview_core::token::{CredentialValues, Principal};

use super::error::ApiError;
use super::state::ApiState;
use super::util::read_cookie;

/// The message `/api/v1` answers without a principal.
pub const UNAUTHENTICATED_MESSAGE: &str = "Sign in, or send a valid API token or the local key.";

/// A resolved principal, extracted from the request's credentials.
#[derive(Debug, Clone)]
pub struct Authenticated(pub Principal);

impl FromRequestParts<ApiState> for Authenticated {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &ApiState,
    ) -> Result<Self, Self::Rejection> {
        let principal = authenticate_parts(&parts.headers, false, state).await?;
        principal.map_or_else(
            || Err(ApiError::unauthenticated(UNAUTHENTICATED_MESSAGE)),
            |principal| Ok(Self(principal)),
        )
    }
}

/// Resolves a principal from the request headers. `mcp` selects the MCP
/// credential rules (the session cookie is refused and the local key becomes an
/// agent whose scope comes from `X-PowView-Agent-Scope`).
///
/// # Errors
/// [`ApiError`] internal when the auth file cannot be saved.
pub async fn authenticate_parts(
    headers: &HeaderMap,
    mcp: bool,
    state: &ApiState,
) -> Result<Option<Principal>, ApiError> {
    let authorization = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    // A present-but-undecodable local key must not fall back to the cookie;
    // an empty string is present and never matches.
    let local_key = headers
        .get(LOCAL_KEY_HEADER)
        .map(|value| value.to_str().unwrap_or(""));
    let session = read_cookie(headers, SESSION_COOKIE);
    let agent_scope = headers
        .get(AGENT_SCOPE_HEADER)
        .and_then(|value| value.to_str().ok());
    state
        .auth()
        .authenticate(
            CredentialValues {
                authorization,
                local_key,
                session: session.as_deref(),
            },
            mcp,
            agent_scope,
        )
        .await
        .map_err(|error| ApiError::Internal(error.to_string()))
}
