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
//! 4. **Global body limit**: `DefaultBodyLimit` uses the reference's
//!    `maxRequestBodySize` (the larger of the import and restore limits).
//!    [`util::read_text`] keeps the exact 1 MB JSON cap with the reference's
//!    `body_too_large` error.
//! 5. **Compression**: dynamic responses get the reference's gzip rules
//!    (`compression_layer`): 1 KB threshold, text-like types, q values and
//!    `Vary: Accept-Encoding`. Static assets keep their precompressed copies
//!    and are never recompressed.
//! 6. **Auth resolution** is the [`principal::Authenticated`] extractor for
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
pub mod executions;
pub mod principal;
pub mod state;
pub mod static_assets;
pub mod util;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use tower_http::compression::CompressionLayer;
use tower_http::compression::predicate::Predicate;

use self::static_assets::{asset_key, decode_request_path, is_static_request_path};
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

/// Marks a response that the reference would send through its dynamic
/// compression step (`server.ts`'s `forward`). Static assets and static 404s
/// bypass it.
#[derive(Debug, Clone, Copy)]
struct DynamicResponse;

/// Whether the request's original `Accept-Encoding` allowed gzip, as the
/// reference's `acceptsEncoding` decides. It travels from the normalizer to the
/// response marker, so a refused coding keeps both the bytes and the absent
/// `Vary` header.
#[derive(Debug, Clone, Copy)]
struct AcceptsGzip(bool);

/// The reference compresses gzip only, for text-like, non-small dynamic
/// responses. This predicate combines those rules with the [`DynamicResponse`]
/// marker, so a response that never reaches `forward` keeps its bytes.
/// It is public only because it is part of [`compression_layer`]'s type.
#[derive(Debug, Clone, Copy, Default)]
pub struct ReferenceCompression;

impl Predicate for ReferenceCompression {
    fn should_compress<B>(&self, response: &axum::http::Response<B>) -> bool
    where
        B: http_body::Body,
    {
        if response.extensions().get::<DynamicResponse>().is_none() {
            return false;
        }
        if matches!(
            response.status(),
            StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED
        ) {
            return false;
        }
        if !should_compress_content_type(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
        ) {
            return false;
        }
        // The reference refuses a body whose Content-Length says it is under
        // 1 KB; without a length it compresses.
        if let Some(length) = response
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
        {
            let text = length.trim();
            if !text.is_empty()
                && text.bytes().all(|byte| byte.is_ascii_digit())
                && text
                    .parse::<u64>()
                    .is_ok_and(|size| size < COMPRESS_MIN_BYTES)
            {
                return false;
            }
        }
        if let Some(size) = response.body().size_hint().exact()
            && size < COMPRESS_MIN_BYTES
        {
            return false;
        }
        true
    }
}

/// `COMPRESS_MIN_BYTES` in `src/lib/compression.ts`.
const COMPRESS_MIN_BYTES: u64 = 1024;

/// The layer the router installs: gzip only, with the reference's predicate.
pub fn compression_layer() -> CompressionLayer<ReferenceCompression> {
    CompressionLayer::new()
        .gzip(true)
        .compress_when(ReferenceCompression)
}

/// Marks dynamic responses, so the compression predicate can tell them from
/// static assets.
pub async fn mark_dynamic(State(state): State<ApiState>, request: Request, next: Next) -> Response {
    let accepted = request
        .extensions()
        .get::<AcceptsGzip>()
        .is_some_and(|accepted| accepted.0);
    let dynamic = is_dynamic_request(&state, &request);
    let mut response = next.run(request).await;
    if dynamic && accepted {
        response.extensions_mut().insert(DynamicResponse);
    }
    response
}

/// Whether this request goes through the reference's `forward` (and therefore
/// its compression step), rather than an exact asset response or the static
/// fast 404.
fn is_dynamic_request(state: &ApiState, request: &Request) -> bool {
    if request.method() != Method::GET && request.method() != Method::HEAD {
        return true;
    }
    let Some(decoded) = decode_request_path(request.uri().path()) else {
        return false;
    };
    if let Some(key) = asset_key(&decoded)
        && key != "index.html"
        && state.assets().get(key).is_some()
    {
        return false;
    }
    !is_static_request_path(&decoded)
}

/// `shouldCompress`: every `text/*` type except event streams, plus JSON,
/// JavaScript, SQL, XML, SVG and the framed server-function type.
fn should_compress_content_type(content_type: Option<&str>) -> bool {
    let Some(content_type) = content_type else {
        return false;
    };
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if mime.is_empty() || mime == "text/event-stream" {
        return false;
    }
    if mime.starts_with("text/") {
        return true;
    }
    matches!(
        mime.as_str(),
        "application/javascript"
            | "application/json"
            | "application/ndjson"
            | "application/x-ndjson"
            | "application/sql"
            | "application/xml"
            | "application/x-tss-framed"
            | "image/svg+xml"
    ) || mime.ends_with("+json")
}

/// Rewrites `Accept-Encoding` to the one coding the reference can send. This
/// keeps tower-http's negotiation from answering 406 for a header the
/// reference passes through (`*;q=0`, `identity;q=0`, ...) and keeps its
/// choice aligned with `acceptsEncoding(header, 'gzip')`.
pub async fn normalize_accept_encoding(
    State(state): State<ApiState>,
    mut request: Request,
    next: Next,
) -> Response {
    let header = request
        .headers()
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect::<Vec<_>>()
        .join(", ");
    let accepted = accepts_gzip(&header);
    request.extensions_mut().insert(AcceptsGzip(accepted));
    // Static assets choose their own precompressed copy from the original
    // header; only a dynamic response goes through this negotiation.
    if is_dynamic_request(&state, &request) {
        request.headers_mut().insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static(if accepted { "gzip" } else { "identity" }),
        );
    }
    next.run(request).await
}

/// Rewrites tower-http's lowercase `Vary: accept-encoding` to the reference's
/// `Vary: Accept-Encoding`. The value is a case-sensitive string in the
/// response, so the oracle would otherwise see a different header.
pub async fn reference_vary_header(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    if response.headers().contains_key(header::VARY) {
        let values: Vec<HeaderValue> = response
            .headers()
            .get_all(header::VARY)
            .iter()
            .cloned()
            .collect();
        response.headers_mut().remove(header::VARY);
        for value in values {
            let replaced = if value
                .to_str()
                .is_ok_and(|text| text.eq_ignore_ascii_case("accept-encoding"))
            {
                HeaderValue::from_static("Accept-Encoding")
            } else {
                value
            };
            response.headers_mut().append(header::VARY, replaced);
        }
    }
    response
}

/// `acceptsEncoding(header, 'gzip')`: an entry for the coding itself wins over
/// `*`, names are case-insensitive, and a q value of 0 refuses the coding.
fn accepts_gzip(header: &str) -> bool {
    let mut named: Option<f64> = None;
    let mut wildcard: Option<f64> = None;
    for entry in header.split(',') {
        let mut parts = entry.split(';');
        let name = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
        let params: Vec<&str> = parts.collect();
        if name == "gzip" || name == "x-gzip" {
            if named.is_none() {
                named = Some(quality_of(&params));
            }
        } else if name == "*" && wildcard.is_none() {
            wildcard = Some(quality_of(&params));
        }
    }
    named.or(wildcard).unwrap_or(0.0) > 0.0
}

/// The q value of one `Accept-Encoding` entry's parameters: the first `q`
/// parameter wins; a missing one is 1 and an invalid one is 0.
fn quality_of(params: &[&str]) -> f64 {
    for param in params {
        let Some((key, value)) = param.split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("q") {
            continue;
        }
        let value = value.trim();
        return if valid_quality(value) {
            value.parse::<f64>().unwrap_or(0.0)
        } else {
            0.0
        };
    }
    1.0
}

/// `^(?:0(?:\.\d{0,3})?|1(?:\.0{0,3})?)$`.
fn valid_quality(value: &str) -> bool {
    let bytes = value.as_bytes();
    let (whole, fraction) = match bytes.first() {
        Some(b'0') => (0_u8, &bytes[1..]),
        Some(b'1') => (1_u8, &bytes[1..]),
        _ => return false,
    };
    if fraction.is_empty() {
        return true;
    }
    if fraction[0] != b'.' {
        return false;
    }
    let digits = &fraction[1..];
    if digits.len() > 3 || !digits.iter().all(u8::is_ascii_digit) {
        return false;
    }
    whole == 0 || digits.iter().all(|digit| *digit == b'0')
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
