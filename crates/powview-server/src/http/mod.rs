//! The HTTP layer: application state, shared error type, request helpers and
//! the middleware every route sees.
//!
//! # Middleware order
//!
//! 1. **Tracing** (`tower_http::trace::TraceLayer`) wraps everything.
//! 2. **Host allowlist**: the `Host` header, lowercased with a trailing
//!    `:port` removed, must be one of `localhost`, `127.0.0.1`, `[::1]`, the
//!    listener hostname, or a `POWVIEW_ALLOWED_HOSTS` entry. Anything else is
//!    the reference's plain-text 403 before any route or body is touched.
//! 3. **Route groups** ([`crate::routes`]). A mutating group calls
//!    [`util::guard_mutation`] after it has resolved the endpoint and method
//!    (so an unknown endpoint is still a 404), which applies the same-origin
//!    rule and, for a request carrying the session cookie, the JSON
//!    content-type rule.
//! 4. **Body limits** are inside [`util::read_text`]: JSON bodies are capped at
//!    1 MB with the reference's `body_too_large` error.
//! 5. **Auth resolution** is the [`principal::Authenticated`] extractor for
//!    private handlers: Bearer token, local key, session cookie, then the
//!    auth-off local user.
//!
//! Setup-required behaviour lives in [`auth_store::AuthState`]: the reference
//! only reports it and lets the SPA redirect; private calls need a session, so
//! they are 401 before setup exactly as after it.
//!
//! The reference sets no extra security headers on ordinary responses: its
//! protections are the host allowlist, the same-origin check, and
//! `HttpOnly; SameSite=Lax` (plus `Secure` over https) on the session cookie.
//! Those are ported here; no new headers are invented.

pub mod auth_store;
pub mod error;
pub mod principal;
pub mod state;
pub mod static_assets;
pub mod util;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;

use state::ApiState;

/// The message and status `server.ts` returns for an unknown `Host`.
pub const FORBIDDEN_HOST_MESSAGE: &str =
    "Forbidden: unknown host. Add it to POWVIEW_ALLOWED_HOSTS.";

/// Rejects a request whose `Host` header is not allowlisted.
pub async fn host_guard(State(state): State<ApiState>, request: Request, next: Next) -> Response {
    if host_allowed(request.headers(), &state) {
        next.run(request).await
    } else {
        util::text_response(StatusCode::FORBIDDEN, FORBIDDEN_HOST_MESSAGE, false)
    }
}

/// The reference's `hostAllowed`: the lowercased host with a trailing
/// `:<digits>` removed must be in the allowlist.
pub fn host_allowed(headers: &HeaderMap, state: &ApiState) -> bool {
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_lowercase();
    let host = strip_port(&host);
    state.config().allowed_hosts.contains(host)
}

/// Removes one trailing `:<digits>` (the reference's `replace(/:\d+$/, '')`).
fn strip_port(host: &str) -> &str {
    let Some((head, tail)) = host.rsplit_once(':') else {
        return host;
    };
    if !tail.is_empty() && tail.bytes().all(|byte| byte.is_ascii_digit()) {
        head
    } else {
        host
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports_are_stripped_like_the_reference() {
        assert_eq!(strip_port("localhost:3333"), "localhost");
        assert_eq!(strip_port("localhost"), "localhost");
        assert_eq!(strip_port("[::1]:3333"), "[::1]");
        assert_eq!(strip_port("[::1]"), "[::1]");
        assert_eq!(strip_port("localhost:"), "localhost:");
        assert_eq!(strip_port("evil:12:34"), "evil:12");
    }
}
