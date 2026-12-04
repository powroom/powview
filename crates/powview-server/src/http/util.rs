//! Request helpers shared by the route groups.
//!
//! Port of `src/server/http/util.server.ts`: body reading with the reference's
//! 1 MB JSON cap, cookie parsing, the session cookie, the same-origin and
//! mutation checks, query parameters, and the client address used by the
//! sign-in rate limit.

use std::net::SocketAddr;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, Uri, header};
use http_body_util::LengthLimitError;
use powview_core::config::SecureCookieMode;
use powview_core::session::SESSION_COOKIE;

use super::error::ApiError;

/// Largest body the JSON and MCP routes read. File routes have their own limits.
pub const MAX_BODY_BYTES: usize = 1024 * 1024;

/// The raw request body as text, capped at 1 MB.
///
/// A `Content-Length` over the cap is refused before anything is read.
/// Otherwise reading stops as soon as the cap is passed. A leading UTF-8 byte
/// order mark is dropped, like `TextDecoder`/`Request.text()`.
///
/// # Errors
/// [`ApiError`] 400 `body_too_large` for an oversized body, or an internal
/// error when the body cannot be read.
pub async fn read_text(headers: &HeaderMap, body: Body) -> Result<String, ApiError> {
    if let Some(declared) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.trim().parse::<u128>().ok())
        && declared > MAX_BODY_BYTES as u128
    {
        return Err(ApiError::body_too_large());
    }
    let bytes = axum::body::to_bytes(body, MAX_BODY_BYTES + 1)
        .await
        .map_err(|error| {
            let inner = error.into_inner();
            if inner.downcast_ref::<LengthLimitError>().is_some() {
                ApiError::body_too_large()
            } else {
                ApiError::Internal(format!("could not read the request body: {inner}"))
            }
        })?;
    if bytes.len() > MAX_BODY_BYTES {
        return Err(ApiError::body_too_large());
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Ok(text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned())
}

/// The request body as JSON. An empty body is an empty object.
///
/// # Errors
/// [`ApiError`] 400 `invalid_json` when the text is not JSON, or a body error
/// from [`read_text`].
pub async fn read_json(headers: &HeaderMap, body: Body) -> Result<serde_json::Value, ApiError> {
    let text = read_text(headers, body).await?;
    if text.trim().is_empty() {
        return Ok(serde_json::Value::Object(serde_json::Map::new()));
    }
    serde_json::from_str(&text).map_err(|_| ApiError::invalid_json())
}

/// A query string value, or `None` when it is missing or empty.
///
/// The first occurrence wins; `+` means space and percent escapes are decoded,
/// like `URLSearchParams`.
pub fn query_param(uri: &Uri, name: &str) -> Option<String> {
    let query = uri.query()?;
    for pair in query.split('&') {
        let (key, value) = match pair.split_once('=') {
            Some((key, value)) => (key, value),
            None => (pair, ""),
        };
        if decode_query_component(key) == name {
            let value = decode_query_component(value);
            let value = value.trim();
            return if value.is_empty() {
                None
            } else {
                Some(value.to_owned())
            };
        }
    }
    None
}

/// One cookie value by name; the first match wins. The value is trimmed, but
/// quotes are kept (the reference does not unquote).
pub fn read_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    let cookie = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in cookie.split(';') {
        let Some(index) = part.find('=') else {
            continue;
        };
        if part[..index].trim() == name {
            return Some(part[index + 1..].trim().to_owned());
        }
    }
    None
}

/// The session cookie header. `max_age_sec` 0 clears the cookie (logout).
pub fn session_cookie_header(
    headers: &HeaderMap,
    uri: &Uri,
    mode: SecureCookieMode,
    token: &str,
    max_age_sec: f64,
) -> String {
    let secure = match mode {
        SecureCookieMode::Always => true,
        SecureCookieMode::Never => false,
        SecureCookieMode::Auto => {
            let forwarded = headers
                .get("x-forwarded-proto")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.split(',').next())
                .map(|value| value.trim().to_ascii_lowercase());
            forwarded.as_deref() == Some("https") || uri.scheme_str() == Some("https")
        }
    };
    let secure = if secure { "; Secure" } else { "" };
    format!(
        "{SESSION_COOKIE}={token}; HttpOnly; SameSite=Lax; Path=/; Max-Age={}{secure}",
        js_number(max_age_sec)
    )
}

/// Formats a number the way JavaScript's `String(number)` does for the values
/// that occur here (session lifetimes are small and may be fractional).
fn js_number(value: f64) -> String {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

/// `Origin`, when sent, must name the same host as `Host` (403 otherwise).
///
/// The scheme is not compared; a different port is a different host. `Origin:
/// null` (an opaque origin) never matches.
///
/// # Errors
/// [`ApiError`] 403 `cross_origin`.
pub fn guard_origin(headers: &HeaderMap, uri: &Uri) -> Result<(), ApiError> {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return Ok(());
    };
    let origin = origin.to_str().map_err(|_| ApiError::cross_origin())?;
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
        .or_else(|| uri.authority().map(ToString::to_string))
        .unwrap_or_default()
        .to_lowercase();
    if origin_host(origin).as_deref() != Some(host.as_str()) {
        return Err(ApiError::cross_origin());
    }
    Ok(())
}

/// Whether this method changes state and therefore needs the mutation checks.
pub fn is_mutating(method: &Method) -> bool {
    matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    )
}

/// The state-changing request checks: the origin rule, then, for a request
/// that carries the session cookie, the JSON content-type rule.
///
/// # Errors
/// [`ApiError`] 403 `cross_origin` or 400 `content_type`.
pub fn guard_mutation(method: &Method, headers: &HeaderMap, uri: &Uri) -> Result<(), ApiError> {
    if !is_mutating(method) {
        return Ok(());
    }
    guard_origin(headers, uri)?;
    if read_cookie(headers, SESSION_COOKIE).is_some() {
        let content_type = headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .map(|value| value.trim().to_ascii_lowercase())
            .unwrap_or_default();
        if content_type != "application/json" {
            return Err(ApiError::content_type());
        }
    }
    Ok(())
}

/// The client address for the login rate limit.
///
/// With `POWVIEW_TRUST_PROXY=true`, the first address in `X-Forwarded-For`
/// wins, then `X-Real-IP`. Otherwise, or when the headers are missing, the
/// socket address is used. Without a socket address the result is `unknown`.
pub fn client_ip_from(
    headers: &HeaderMap,
    socket: Option<SocketAddr>,
    trust_proxy: bool,
) -> String {
    if trust_proxy {
        if let Some(forwarded) = headers
            .get("x-forwarded-for")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(',').next())
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return forwarded.to_owned();
        }
        if let Some(real_ip) = headers
            .get("x-real-ip")
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return real_ip.to_owned();
        }
    }
    socket.map_or_else(|| "unknown".to_owned(), |address| address.ip().to_string())
}

/// The host of an `Origin` header as JavaScript's `URL.host` reports it:
/// lowercased, the userinfo dropped, and the scheme's default port omitted.
/// `None` for an origin that is not a URL (including `null`).
fn origin_host(origin: &str) -> Option<String> {
    let origin = origin.trim_matches(|character: char| character <= ' ');
    let (scheme, rest) = origin.split_once("://")?;
    if scheme.is_empty() {
        return None;
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    if authority.is_empty() {
        return None;
    }
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let close = stripped.find(']')?;
        let host = format!("[{}]", &stripped[..close]);
        let port = match &stripped[close + 1..] {
            "" => None,
            rest => Some(rest.strip_prefix(':')?),
        };
        (host, port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port))
                if !host.contains(':') && port.bytes().all(|b| b.is_ascii_digit()) =>
            {
                (host.to_owned(), Some(port))
            }
            _ => (authority.to_owned(), None),
        }
    };
    if host.is_empty() || host == "[]" {
        return None;
    }
    let host = host.to_lowercase();
    match port {
        None => Some(host),
        Some(port) => {
            let port = port.parse::<u32>().ok()?;
            let default = match scheme.to_ascii_lowercase().as_str() {
                "http" | "ws" => Some(80),
                "https" | "wss" => Some(443),
                _ => None,
            };
            if port > 65_535 {
                return None;
            }
            if Some(port) == default {
                Some(host)
            } else {
                Some(format!("{host}:{port}"))
            }
        }
    }
}

/// Decodes one query-string component (`+` is a space); malformed escapes are
/// kept as typed and invalid UTF-8 becomes U+FFFD, like `URLSearchParams`.
pub(crate) fn decode_query_component(value: &str) -> String {
    let replaced = value.replace('+', " ");
    decode_percent(&replaced, true).unwrap_or(replaced)
}

/// Strict percent-decoding for paths, mirroring `decodeURIComponent`: a `%`
/// not followed by two hex digits, or bytes that are not UTF-8, fail.
pub(crate) fn decode_path(value: &str) -> Option<String> {
    decode_percent(value, false)
}

fn decode_percent(value: &str, lossy: bool) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = *bytes.get(index + 1)?;
            let low = *bytes.get(index + 2)?;
            out.push(hex_value(high)? << 4 | hex_value(low)?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    if lossy {
        Some(String::from_utf8_lossy(&out).into_owned())
    } else {
        String::from_utf8(out).ok()
    }
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// A plain-text response, used for the host refusal and static 404s.
/// `cache_control` adds `Cache-Control: no-cache` (the static 404 does).
pub fn text_response(
    status: axum::http::StatusCode,
    body: &'static str,
    cache_control: bool,
) -> axum::response::Response {
    let mut response = axum::response::Response::new(Body::from(body));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain;charset=utf-8"),
    );
    if let Ok(value) = HeaderValue::from_str(&body.len().to_string()) {
        headers.insert(header::CONTENT_LENGTH, value);
    }
    if cache_control {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    }
    response
}

/// An empty response with just a status, for routing-level failures that the
/// reference's router answers without a body (a malformed path escape).
pub fn empty_response(status: axum::http::StatusCode) -> axum::response::Response {
    let mut response = axum::response::Response::new(Body::empty());
    *response.status_mut() = status;
    response
}

// --- Phase 5D-2 ---

/// Every decoded query-string pair of a URI, in order, like
/// `new URL(url).searchParams`.
///
/// `+` means space and percent escapes are decoded; the pairs keep duplicates
/// so a caller can apply `URLSearchParams.get` (the first value). An empty
/// pair contributes nothing.
pub fn query_pairs(uri: &Uri) -> Vec<(String, String)> {
    let Some(query) = uri.query() else {
        return Vec::new();
    };
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (decode_query_component(key), decode_query_component(value))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uri(value: &str) -> Uri {
        value.parse().expect("test URI parses")
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(
                axum::http::HeaderName::from_bytes(name.as_bytes()).expect("header name"),
                HeaderValue::from_str(value).expect("header value"),
            );
        }
        headers
    }

    #[test]
    fn cookies_are_found_like_the_reference() {
        let all = headers(&[("cookie", "theme=dark;  powview_session=abc123 ;lang=id")]);
        assert_eq!(read_cookie(&all, "theme").as_deref(), Some("dark"));
        assert_eq!(
            read_cookie(&all, "powview_session").as_deref(),
            Some("abc123")
        );
        assert_eq!(read_cookie(&all, "lang").as_deref(), Some("id"));

        let prefix = headers(&[(
            "cookie",
            "powview_session_old=stale; xpowview_session=other",
        )]);
        assert_eq!(read_cookie(&prefix, "powview_session"), None);

        let empty = headers(&[("cookie", "powview_session=")]);
        assert_eq!(read_cookie(&empty, "powview_session").as_deref(), Some(""));

        let no_equals = headers(&[("cookie", "flag; powview_session=xyz")]);
        assert_eq!(
            read_cookie(&no_equals, "powview_session").as_deref(),
            Some("xyz")
        );

        let quoted = headers(&[("cookie", "name=\"Ada Lovelace\"")]);
        assert_eq!(
            read_cookie(&quoted, "name").as_deref(),
            Some("\"Ada Lovelace\"")
        );

        let equals = headers(&[("cookie", "token=YWJj==; other=1")]);
        assert_eq!(read_cookie(&equals, "token").as_deref(), Some("YWJj=="));
        assert_eq!(read_cookie(&headers(&[]), "powview_session"), None);
    }

    #[test]
    fn origin_hosts_match_javascript_url() {
        assert_eq!(
            origin_host("http://localhost:3335").as_deref(),
            Some("localhost:3335")
        );
        assert_eq!(
            origin_host("https://powview.example.test").as_deref(),
            Some("powview.example.test")
        );
        assert_eq!(
            origin_host("http://localhost:80").as_deref(),
            Some("localhost")
        );
        assert_eq!(
            origin_host("https://localhost:443").as_deref(),
            Some("localhost")
        );
        assert_eq!(
            origin_host("http://[::1]:3335").as_deref(),
            Some("[::1]:3335")
        );
        assert_eq!(
            origin_host("http://user:pw@Host.TEST:8080/x").as_deref(),
            Some("host.test:8080")
        );
        assert_eq!(origin_host("null"), None);
        assert_eq!(origin_host("not a url"), None);
        assert_eq!(origin_host("http://"), None);
    }

    #[test]
    fn origins_are_checked_like_the_reference() {
        let target = uri("http://localhost:3335/api/x");
        assert!(guard_origin(&headers(&[]), &target).is_ok());
        assert!(
            guard_origin(
                &headers(&[
                    ("host", "localhost:3335"),
                    ("origin", "http://localhost:3335")
                ]),
                &target
            )
            .is_ok()
        );
        assert!(
            guard_origin(
                &headers(&[
                    ("host", "PowView.Example.test"),
                    ("origin", "https://powview.example.test")
                ]),
                &target
            )
            .is_ok()
        );
        assert!(
            guard_origin(
                &headers(&[
                    ("host", "localhost:3335"),
                    ("origin", "https://localhost:3335")
                ]),
                &target
            )
            .is_ok()
        );
        assert!(
            guard_origin(
                &headers(&[("host", "localhost:3335"), ("origin", "https://evil.test")]),
                &target
            )
            .is_err()
        );
        assert!(
            guard_origin(
                &headers(&[
                    ("host", "localhost:3335"),
                    ("origin", "http://localhost:4000")
                ]),
                &target
            )
            .is_err()
        );
        assert!(
            guard_origin(
                &headers(&[("host", "localhost:3335"), ("origin", "null")]),
                &target
            )
            .is_err()
        );
        let no_host = uri("http://localhost:3335/api/x");
        assert!(guard_origin(&headers(&[("origin", "http://localhost:3335")]), &no_host).is_ok());
        assert!(guard_origin(&headers(&[("origin", "http://other.test")]), &no_host).is_err());
    }

    #[test]
    fn mutations_follow_the_cookie_and_content_type_rules() {
        let target = uri("http://localhost:3335/api/x");
        let session = ("cookie", "powview_session=powview_abc");
        for method in [Method::GET, Method::HEAD] {
            assert!(
                guard_mutation(
                    &method,
                    &headers(&[("host", "localhost:3335"), ("origin", "https://evil.test")]),
                    &target
                )
                .is_ok()
            );
        }
        for method in [Method::POST, Method::PUT, Method::PATCH, Method::DELETE] {
            assert!(
                guard_mutation(
                    &method,
                    &headers(&[("host", "localhost:3335"), ("origin", "https://evil.test")]),
                    &target
                )
                .is_err()
            );
        }
        assert!(
            guard_mutation(
                &Method::POST,
                &headers(&[("host", "localhost:3335"), ("content-type", "text/plain")]),
                &target
            )
            .is_ok()
        );
        assert!(
            guard_mutation(
                &Method::POST,
                &headers(&[
                    ("host", "localhost:3335"),
                    session,
                    ("content-type", "text/plain")
                ]),
                &target
            )
            .is_err()
        );
        assert!(
            guard_mutation(
                &Method::POST,
                &headers(&[
                    ("host", "localhost:3335"),
                    session,
                    ("content-type", "Application/JSON; charset=utf-8")
                ]),
                &target
            )
            .is_ok()
        );
        assert!(
            guard_mutation(
                &Method::POST,
                &headers(&[
                    ("host", "localhost:3335"),
                    ("cookie", "powview_session="),
                    ("content-type", "text/plain")
                ]),
                &target
            )
            .is_err()
        );
        assert!(
            guard_mutation(
                &Method::POST,
                &headers(&[
                    ("host", "localhost:3335"),
                    ("cookie", "theme=dark"),
                    ("content-type", "text/plain")
                ]),
                &target
            )
            .is_ok()
        );
        let error = guard_mutation(
            &Method::POST,
            &headers(&[
                ("host", "localhost:3335"),
                ("origin", "https://evil.test"),
                session,
                ("content-type", "text/plain"),
            ]),
            &target,
        )
        .expect_err("cross origin wins");
        assert_eq!(
            error.to_string(),
            "Requests from another site are not allowed."
        );
    }

    #[test]
    fn session_cookies_have_the_reference_attributes() {
        let target = uri("http://localhost:3335/");
        assert_eq!(
            session_cookie_header(
                &headers(&[]),
                &target,
                SecureCookieMode::Auto,
                "powview_abc",
                3600.0
            ),
            "powview_session=powview_abc; HttpOnly; SameSite=Lax; Path=/; Max-Age=3600"
        );
        assert_eq!(
            session_cookie_header(
                &headers(&[]),
                &uri("https://powview.example.test/"),
                SecureCookieMode::Auto,
                "t",
                60.0
            ),
            "powview_session=t; HttpOnly; SameSite=Lax; Path=/; Max-Age=60; Secure"
        );
        assert!(
            session_cookie_header(
                &headers(&[("x-forwarded-proto", "https, http")]),
                &target,
                SecureCookieMode::Auto,
                "t",
                60.0
            )
            .ends_with("; Secure")
        );
        assert_eq!(
            session_cookie_header(&headers(&[]), &target, SecureCookieMode::Always, "", 0.0),
            "powview_session=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0; Secure"
        );
        assert_eq!(
            session_cookie_header(
                &headers(&[]),
                &uri("https://powview.example.test/"),
                SecureCookieMode::Never,
                "t",
                60.0
            ),
            "powview_session=t; HttpOnly; SameSite=Lax; Path=/; Max-Age=60"
        );
        assert_eq!(
            session_cookie_header(&headers(&[]), &target, SecureCookieMode::Auto, "t", 0.5),
            "powview_session=t; HttpOnly; SameSite=Lax; Path=/; Max-Age=0.5"
        );
    }

    #[test]
    fn query_parameters_are_trimmed_and_decoded() {
        let target = uri("http://localhost:3335/api/rows?table=users&limit=20");
        assert_eq!(query_param(&target, "table").as_deref(), Some("users"));
        assert_eq!(query_param(&target, "schema"), None);
        assert_eq!(query_param(&uri("http://localhost/"), "table"), None);
        assert_eq!(query_param(&uri("http://localhost/?table="), "table"), None);
        assert_eq!(
            query_param(&uri("http://localhost/?table=%20%20users%20"), "table").as_deref(),
            Some("users")
        );
        assert_eq!(
            query_param(&uri("http://localhost/?q=a%2Bb"), "q").as_deref(),
            Some("a+b")
        );
        assert_eq!(
            query_param(&uri("http://localhost/?q=a+b"), "q").as_deref(),
            Some("a b")
        );
        assert_eq!(
            query_param(&uri("http://localhost/?id=1&id=2"), "id").as_deref(),
            Some("1")
        );
    }

    #[test]
    fn client_ip_respects_the_proxy_setting() {
        let socket = Some("203.0.113.9:4321".parse().expect("socket parses"));
        assert_eq!(
            client_ip_from(
                &headers(&[("x-forwarded-for", "1.2.3.4, 5.6.7.8")]),
                socket,
                false
            ),
            "203.0.113.9"
        );
        assert_eq!(
            client_ip_from(
                &headers(&[("x-forwarded-for", "1.2.3.4, 5.6.7.8")]),
                socket,
                true
            ),
            "1.2.3.4"
        );
        assert_eq!(
            client_ip_from(&headers(&[("x-real-ip", "9.9.9.9")]), socket, true),
            "9.9.9.9"
        );
        assert_eq!(
            client_ip_from(&headers(&[("x-real-ip", "9.9.9.9")]), None, true),
            "9.9.9.9"
        );
        assert_eq!(client_ip_from(&headers(&[]), None, true), "unknown");
    }

    #[test]
    fn path_decoding_is_strict() {
        assert_eq!(decode_path("/a%20b").as_deref(), Some("/a b"));
        assert_eq!(decode_path("/%73tate").as_deref(), Some("/state"));
        assert_eq!(decode_path("/%zz"), None);
        assert_eq!(decode_path("/%2"), None);
        assert_eq!(decode_path("/%FF"), None);
        assert_eq!(decode_path("/a+b").as_deref(), Some("/a+b"));
    }
}
