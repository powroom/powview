//! Authentication resolution for private route groups.
//!
//! `/api/v1` and `/mcp` authenticate every request up front: a Bearer token first, then the
//! `X-PowView-Local-Key` header, then the session cookie; with auth off, a request without
//! credentials is the local user. Once either auth header is present, nothing else is tried.
//!
//! [`Authenticated`] is the axum extractor for that rule. A request without a
//! valid principal becomes a 401 `unauthenticated` error.

use std::borrow::Cow;
use std::marker::PhantomData;

use axum::extract::FromRequestParts;
use axum::http::header::AsHeaderName;
use axum::http::request::Parts;
use axum::http::{HeaderMap, header};
use powview_core::auth::principal::{
    AGENT_SCOPE_HEADER, AgentScope, CredentialValues, LOCAL_KEY_HEADER, Principal, Surface,
};
use powview_core::auth::session::SESSION_COOKIE;

use super::error::ApiError;
use super::state::ApiState;
use super::util::read_cookie;

/// The message `/api/v1` answers without a principal.
pub(crate) const UNAUTHENTICATED_MESSAGE: &str =
    "Sign in, or send a valid API token or the local key.";

/// A resolved principal, extracted from the request's credentials.
#[derive(Debug, Clone)]
pub struct Authenticated(pub Principal);

impl FromRequestParts<ApiState> for Authenticated {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &ApiState,
    ) -> Result<Self, Self::Rejection> {
        let principal = authenticate_parts(&parts.headers, Surface::Api, state).await;
        principal.map_or_else(
            || Err(ApiError::unauthenticated(UNAUTHENTICATED_MESSAGE)),
            |principal| Ok(Self(principal)),
        )
    }
}

/// Resolves a principal from the request headers. [`Surface::Mcp`] selects the MCP
/// credential rules: the session cookie is refused and the local key becomes an
/// agent whose scope comes from `X-PowView-Agent-Scope`.
pub async fn authenticate_parts(
    headers: &HeaderMap,
    surface: Surface,
    state: &ApiState,
) -> Option<Principal> {
    let authorization = header_text(headers, header::AUTHORIZATION);
    let local_key = header_text(headers, LOCAL_KEY_HEADER);
    let session = read_cookie(headers, SESSION_COOKIE);
    state.auth().authenticate(
        CredentialValues {
            authorization: authorization.as_deref(),
            local_key: local_key.as_deref(),
            session,
        },
        surface,
        agent_scope(headers),
    )
}

/// The scope of the local key on MCP, from `X-PowView-Agent-Scope`. Only `write` grants write;
/// any other value, and no header, grants read.
fn agent_scope(headers: &HeaderMap) -> AgentScope {
    match header_text(headers, AGENT_SCOPE_HEADER).as_deref() {
        Some("write") => AgentScope::Write,
        _ => AgentScope::Read,
    }
}

/// The text of a header, with replacement characters for bytes that are not text. A credential with
/// such bytes counts as presented and never matches, so it is refused instead of being replaced by
/// the session cookie.
fn header_text(headers: &HeaderMap, name: impl AsHeaderName) -> Option<Cow<'_, str>> {
    headers
        .get(name)
        .map(|value| String::from_utf8_lossy(value.as_bytes()))
}

/// The sign-in rule of routes that only a signed-in user may use: the 401
/// text when there is no credential, and the 403 text for an API token.
pub(crate) trait UserRule {
    /// The 401 `unauthenticated` message, which names the action.
    const SIGN_IN: &'static str;
    /// The 403 `forbidden` message for an API token (an agent).
    const TOKENS: &'static str;
}

/// A signed-in user, checked with the rules of `R`.
///
/// A session cookie, the local key and the auth-off local user pass. Without a
/// credential the answer is 401 with `R::SIGN_IN`; an API token gets 403 with
/// `R::TOKENS`, whatever its scope. Declare it as a handler argument before the
/// body extractor.
///
/// Axum resolves the method and the path before any extractor runs, so a
/// request with the wrong method is a 405 and an unknown path a 404 without
/// reaching this check.
#[derive(Debug)]
pub(crate) struct SignedInUser<R>(PhantomData<fn() -> R>);

impl<R: UserRule> FromRequestParts<ApiState> for SignedInUser<R> {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &ApiState,
    ) -> Result<Self, Self::Rejection> {
        match authenticate_parts(&parts.headers, Surface::Api, state).await {
            Some(Principal::User { .. }) => Ok(Self(PhantomData)),
            Some(_) => Err(ApiError::forbidden(R::TOKENS)),
            None => Err(ApiError::unauthenticated(R::SIGN_IN)),
        }
    }
}

/// The rule of the routes that serve the web client.
#[derive(Debug)]
pub(crate) struct BrowserRule;

impl UserRule for BrowserRule {
    const SIGN_IN: &'static str = "Sign in, or send the local key.";
    const TOKENS: &'static str =
        "This route is for signed-in users only. API tokens work on /api/v1 and /mcp.";
}

/// The gate of the routes that serve the web client.
pub(crate) type BrowserUser = SignedInUser<BrowserRule>;

#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, HeaderValue};

    use super::{AGENT_SCOPE_HEADER, AgentScope, agent_scope};

    fn headers_with(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            AGENT_SCOPE_HEADER,
            HeaderValue::from_str(value).expect("ascii"),
        );
        headers
    }

    #[test]
    fn only_write_grants_write_and_everything_else_is_read() {
        assert_eq!(agent_scope(&HeaderMap::new()), AgentScope::Read);
        assert_eq!(agent_scope(&headers_with("write")), AgentScope::Write);
        assert_eq!(agent_scope(&headers_with("read")), AgentScope::Read);
        assert_eq!(agent_scope(&headers_with("admin")), AgentScope::Read);
        assert_eq!(agent_scope(&headers_with("Write")), AgentScope::Read);
    }
}
