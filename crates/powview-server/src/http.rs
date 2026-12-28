//! The HTTP layer: application state, shared error type, request helpers and
//! the middleware every route sees.
//!
//! # Middleware order
//!
//! 1. **Tracing** (`tower_http::trace::TraceLayer`) wraps everything.
//! 2. **Whole bodies** (`request_body::read_to_end`): what a handler leaves of a
//!    request body is read, so the client gets the answer.
//! 3. **Host allowlist**: the `Host` header, lowercased with a trailing
//!    `:port` removed, must be one of `localhost`, `127.0.0.1`, `[::1]`, the
//!    listener hostname, or a `POWVIEW_ALLOWED_HOSTS` entry. An IPv6 address
//!    in brackets is compared in canonical form, see [`host_allowed`].
//!    Anything else is a plain-text 403 before any route or body is touched.
//! 4. **Compression** (`compression_layer`): gzip for the answers of the API,
//!    system and MCP routes whose type is in [`COMPRESSIBLE_TYPES`] and whose
//!    body is at least 1 KB. The client files are not in this layer: they
//!    come precompressed from the build.
//! 5. **Route groups** ([`crate::build_router`]). The JSON API group and the
//!    upload group refuse a cross-site request before the method is checked
//!    (`tower_http::csrf`, see [`crate::http::util::cross_site_check`]). The
//!    JSON group also needs `application/json` for a changing request that
//!    carries the session cookie. A path that no route matched is the page or
//!    a JSON 404, see [`crate::routes::frontend`].
//! 6. **Body limits**: the JSON API groups have a cap of 1 MB in
//!    `json_api_routes`, and a larger body is `body_too_large` from the typed
//!    body extractors. The two upload handlers read their body up to their own
//!    limit, see `upload`.
//! 7. **Auth resolution** is the [`principal::Authenticated`] extractor for
//!    private handlers: Bearer token, local key, session cookie, then the
//!    auth-off local user. The browser routes use [`principal::BrowserUser`],
//!    which accepts only a user principal.
//!
//! Setup-required behaviour lives in [`auth_store::AuthState`]: the server
//! only reports it and lets the SPA redirect; private calls need a session, so
//! they are 401 before setup exactly as after it.
//!
//! Ordinary responses carry no extra security headers: the protections are the
//! host allowlist, the cross-site check, and `HttpOnly; SameSite=Lax` (plus
//! `Secure` over https) on the session cookie.

pub mod auth_store;
pub mod error;
pub mod executions;
pub mod extract;
pub mod principal;
pub(crate) mod request_body;
pub mod state;
pub mod static_assets;
pub(crate) mod upload;
pub mod util;
pub mod values;

use std::collections::BTreeSet;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use powview_core::config::canonical_host;
use tower_http::compression::CompressionLayer;
use tower_http::compression::predicate::{And, Predicate, SizeAbove};

use state::ApiState;

/// The message and status returned for an unknown `Host`.
pub(crate) const FORBIDDEN_HOST_MESSAGE: &str =
    "Forbidden: unknown host. Add it to POWVIEW_ALLOWED_HOSTS.";

/// Rejects a request whose `Host` header is not allowlisted.
pub async fn host_guard(State(state): State<ApiState>, request: Request, next: Next) -> Response {
    if host_allowed(request.headers(), &state.config().allowed_hosts) {
        next.run(request).await
    } else {
        (StatusCode::FORBIDDEN, FORBIDDEN_HOST_MESSAGE).into_response()
    }
}

/// Whether the `Host` header names a host in `allowed`. The header is lowercased and its port is
/// removed. A bracketed IPv6 address is then put in canonical form, as the allowlist has it.
pub(crate) fn host_allowed(headers: &HeaderMap, allowed: &BTreeSet<String>) -> bool {
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_lowercase();
    let host = strip_port(&host);
    // A bare IPv6 address is not valid in a `Host` header (RFC 9110, section 7.2). `strip_port` cuts
    // its last group off, so the result matches no allowed name and the request is refused.
    let name = if host.starts_with('[') {
        canonical_host(host)
    } else {
        host.to_owned()
    };
    allowed.contains(&name)
}

/// The host without its port: one trailing `:<digits>` is removed.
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

/// The response types that are compressed: the ones the server sends. JSON
/// answers, the NDJSON, SQL and CSV exports, and plain text (the 403 of the
/// host check, for one). Files, binary downloads and ranges are not in it.
pub(crate) const COMPRESSIBLE_TYPES: [&str; 5] = [
    "application/json",
    "application/sql",
    "application/x-ndjson",
    "text/csv",
    "text/plain",
];

/// Responses smaller than this many bytes are not compressed.
const COMPRESS_MIN_BYTES: u64 = 1024;

/// The response types of [`COMPRESSIBLE_TYPES`], matched without their
/// parameters (`; charset=utf-8`) and in any letter case.
#[derive(Debug, Clone, Copy, Default)]
pub struct CompressibleTypes;

impl Predicate for CompressibleTypes {
    fn should_compress<B>(&self, response: &axum::http::Response<B>) -> bool
    where
        B: http_body::Body,
    {
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| {
                let (mime, _) = value.split_once(';').unwrap_or((value, ""));
                COMPRESSIBLE_TYPES
                    .iter()
                    .any(|kind| kind.eq_ignore_ascii_case(mime.trim()))
            })
    }
}

/// The compression layer of the API, system and MCP routes: gzip only, for a
/// compressible type of at least 1 KB. `tower-http` reads `Accept-Encoding`
/// and writes `Vary`, and it never compresses a response that has a
/// `Content-Range` or a `Content-Encoding` already.
pub fn compression_layer() -> CompressionLayer<And<CompressibleTypes, SizeAbove>> {
    CompressionLayer::new()
        .gzip(true)
        .compress_when(CompressibleTypes.and(SizeAbove::new(COMPRESS_MIN_BYTES)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use powview_core::config::allowed_hosts;

    fn header_allowed(allowed: &BTreeSet<String>, host: &str) -> bool {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::HOST,
            HeaderValue::from_str(host).expect("a valid header value"),
        );
        host_allowed(&headers, allowed)
    }

    #[test]
    fn a_bracketed_listener_address_matches_in_every_spelling() {
        let allowed = allowed_hosts(None, "fd00::1");
        for host in [
            "[fd00::1]",
            "[fd00::1]:4518",
            "[FD00::1]:4518",
            "[FD00:0:0::1]:4518",
            "[fd00:0:0:0:0:0:0:1]:4518",
        ] {
            assert!(header_allowed(&allowed, host), "{host} is allowed");
        }
        for host in [
            "[fd00::2]:4518",
            "[fd00::1:4518",
            "[fd00::1]x",
            "[fd00::1]:",
        ] {
            assert!(!header_allowed(&allowed, host), "{host} is refused");
        }
    }

    #[test]
    fn a_bare_ipv6_host_header_is_refused() {
        // Without brackets the port cannot be told apart from the address, so these never match.
        let allowed = allowed_hosts(None, "fd00::1");
        for host in ["fd00::1", "fd00::1:4518", "fd00::1:3333"] {
            assert!(!header_allowed(&allowed, host), "{host} is refused");
        }
    }

    #[test]
    fn the_loopback_hosts_are_allowed_with_and_without_a_port() {
        let allowed = allowed_hosts(None, "127.0.0.1");
        for host in [
            "localhost",
            "LOCALHOST:3333",
            "127.0.0.1:4518",
            "[::1]",
            "[::1]:4518",
            "[0:0:0:0:0:0:0:1]:4518",
        ] {
            assert!(header_allowed(&allowed, host), "{host} is allowed");
        }
        assert!(!header_allowed(&allowed, "evil.example:4518"));
    }

    #[test]
    fn an_unspecified_listener_allows_no_address_of_its_own() {
        for hostname in ["::", "0.0.0.0"] {
            let allowed = allowed_hosts(None, hostname);
            assert!(!header_allowed(&allowed, "[::]:4518"), "{hostname}");
            assert!(!header_allowed(&allowed, "0.0.0.0:4518"), "{hostname}");
        }
    }

    #[test]
    fn trailing_ports_are_stripped() {
        assert_eq!(strip_port("localhost:3333"), "localhost");
        assert_eq!(strip_port("localhost"), "localhost");
        assert_eq!(strip_port("[::1]:3333"), "[::1]");
        assert_eq!(strip_port("[::1]"), "[::1]");
        assert_eq!(strip_port("localhost:"), "localhost:");
        assert_eq!(strip_port("evil:12:34"), "evil:12");
    }
}
