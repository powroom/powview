//! Request helpers shared by the route groups.
//!
//! Cookie parsing, the session cookie, the cross-site and content-type rules,
//! and the client address used by the sign-in rate limit.

use std::future::Future;
use std::net::{IpAddr, SocketAddr};

use axum::Json;
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderName, Method, Uri, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use powview_core::auth::session::SESSION_COOKIE;
use powview_core::config::SecureCookieMode;
use tokio_util::task::TaskTracker;
use tower_http::csrf::{CsrfLayer, ProtectionError};

use super::error::ApiError;

/// Largest body the JSON and MCP routes read. File routes have their own limits.
pub(crate) const MAX_BODY_BYTES: usize = 1024 * 1024;

/// A JSON answer that no cache keeps: the body and its `Cache-Control: no-store` header.
pub(crate) type NoStore<T> = ([(HeaderName, &'static str); 1], Json<T>);

/// Makes a JSON answer that no cache keeps, such as a job record.
pub(crate) fn no_store<T>(value: T) -> NoStore<T> {
    ([(header::CACHE_CONTROL, "no-store")], Json(value))
}

/// Runs `work` on a task of its own and waits for its answer.
///
/// Use it for work with several steps that each take effect when they finish, such as statements
/// that each commit. The task goes on when the request that waits for it has gone away: dropping
/// the future of this function does not stop the work. `tasks` is
/// [`ApiState::tasks`](super::state::ApiState::tasks), which the shutdown waits for. A panic in the
/// work is passed on to the caller.
///
/// # Errors
/// [`ApiError`] internal when the runtime shut down while the work ran. The work may have stopped
/// between two of its steps.
pub(crate) async fn run_to_end<T>(
    tasks: TaskTracker,
    work: impl Future<Output = T> + Send + 'static,
) -> Result<T, ApiError>
where
    T: Send + 'static,
{
    match tasks.spawn(work).await {
        Ok(value) => Ok(value),
        Err(error) => match error.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(_) => Err(ApiError::internal(
                "The server shut down while the change was running.",
            )),
        },
    }
}

/// One cookie value by name; the first match wins. White space around the value is cut off, and
/// quotes around it are kept.
///
/// The header is split as bytes: a browser sends the cookies of every application on the same host
/// (all ports of `localhost` share them), and those may hold other bytes than ASCII.
pub(crate) fn read_cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let value = headers
        .get_all(header::COOKIE)
        .iter()
        .flat_map(|cookies| cookies.as_bytes().split(|byte| *byte == b';'))
        .find_map(|cookie| {
            let equals = cookie.iter().position(|byte| *byte == b'=')?;
            let (key, value) = (&cookie[..equals], &cookie[equals + 1..]);
            (key.trim_ascii() == name.as_bytes()).then(|| value.trim_ascii())
        })?;
    str::from_utf8(value).ok()
}

/// The session cookie header. `max_age_sec` 0 clears the cookie (logout).
pub(crate) fn session_cookie_header(
    headers: &HeaderMap,
    uri: &Uri,
    mode: SecureCookieMode,
    token: &str,
    max_age_sec: u64,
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
        "{SESSION_COOKIE}={token}; HttpOnly; SameSite=Lax; Path=/; Max-Age={max_age_sec}{secure}"
    )
}

/// The client address for the login rate limit.
///
/// With `POWVIEW_TRUST_PROXY=true`, the last entry of the last `X-Forwarded-For` header wins. That
/// entry is the one the proxy in front of pow/view wrote; the entries before it may come from the
/// client. Then `X-Real-IP` is used. Otherwise, or when neither holds an address, the address of
/// the socket is used.
pub(crate) fn client_ip_from(headers: &HeaderMap, socket: SocketAddr, trust_proxy: bool) -> IpAddr {
    let forwarded = headers
        .get_all("x-forwarded-for")
        .iter()
        .next_back()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.rsplit(',').next())
        .and_then(proxied_address);
    let real_ip = headers
        .get("x-real-ip")
        .and_then(|value| value.to_str().ok())
        .and_then(proxied_address);
    trust_proxy
        .then(|| forwarded.or(real_ip))
        .flatten()
        .unwrap_or(socket.ip())
}

/// The address in an entry of a proxy header. Some proxies write the port after it.
fn proxied_address(entry: &str) -> Option<IpAddr> {
    let entry = entry.trim();
    entry
        .parse::<IpAddr>()
        .or_else(|_| entry.parse::<SocketAddr>().map(|address| address.ip()))
        .ok()
}

/// The cross-site check of a route group, for `Router::route_layer`.
///
/// It is `tower-http`'s CSRF layer. A request passes when `Sec-Fetch-Site` is
/// `same-origin` or `none`, when neither `Sec-Fetch-Site` nor `Origin` is sent
/// (the CLI and scripts), or when its `Origin` has the same authority (host and
/// port) as the request's effective host, compared byte for byte. `GET`,
/// `HEAD` and `OPTIONS` always pass. A refused request gets the JSON 403
/// `cross_origin`.
pub(crate) fn cross_site_check() -> CsrfLayer<fn(ProtectionError) -> Response> {
    CsrfLayer::new().with_rejection_response(cross_site_refusal as fn(ProtectionError) -> Response)
}

/// The answer for a request that [`cross_site_check`] refuses.
fn cross_site_refusal(_: ProtectionError) -> Response {
    ApiError::cross_origin().into_response()
}

/// The content-type rule of the JSON routes. A changing request that carries
/// the session cookie must send `application/json`, which a plain cross-site
/// form cannot do. It runs after [`cross_site_check`].
pub(crate) async fn session_json_rule(request: Request, next: Next) -> Response {
    let changing = matches!(
        *request.method(),
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    );
    if changing
        && read_cookie(request.headers(), SESSION_COOKIE).is_some()
        && !is_json(request.headers())
    {
        return ApiError::content_type().into_response();
    }
    next.run(request).await
}

/// Whether the request's `Content-Type` is `application/json`, without its
/// parameters and in any letter case.
fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::http::HeaderValue;

    use super::*;

    #[tokio::test]
    async fn work_goes_on_after_its_request_and_the_tracker_waits_for_it() {
        let tasks = TaskTracker::new();
        let (allow, allowed) = tokio::sync::oneshot::channel::<()>();
        let (report, reported) = tokio::sync::oneshot::channel::<&str>();
        let request = run_to_end(tasks.clone(), async move {
            allowed.await.expect("the test allows the work to end");
            report.send("done").expect("the test listens");
        });
        // The request starts the work and is dropped before the work ends.
        assert!(
            tokio::time::timeout(Duration::ZERO, request).await.is_err(),
            "the work still runs"
        );
        tasks.close();
        assert_eq!(tasks.len(), 1, "the work outlives its request");
        allow.send(()).expect("the work listens");
        tasks.wait().await;
        assert_eq!(reported.await, Ok("done"));
    }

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
    fn cookies_are_found_by_first_match_and_trimmed() {
        let all = headers(&[("cookie", "theme=dark;  powview_session=abc123 ;lang=id")]);
        assert_eq!(read_cookie(&all, "theme"), Some("dark"));
        assert_eq!(read_cookie(&all, "powview_session"), Some("abc123"));
        assert_eq!(read_cookie(&all, "lang"), Some("id"));

        let prefix = headers(&[(
            "cookie",
            "powview_session_old=stale; xpowview_session=other",
        )]);
        assert_eq!(read_cookie(&prefix, "powview_session"), None);

        let empty = headers(&[("cookie", "powview_session=")]);
        assert_eq!(read_cookie(&empty, "powview_session"), Some(""));

        let no_equals = headers(&[("cookie", "flag; powview_session=xyz")]);
        assert_eq!(read_cookie(&no_equals, "powview_session"), Some("xyz"));

        let quoted = headers(&[("cookie", "name=\"Ada Lovelace\"")]);
        assert_eq!(read_cookie(&quoted, "name"), Some("\"Ada Lovelace\""));

        let equals = headers(&[("cookie", "token=YWJj==; other=1")]);
        assert_eq!(read_cookie(&equals, "token"), Some("YWJj=="));
        assert_eq!(read_cookie(&headers(&[]), "powview_session"), None);
    }

    #[test]
    fn cookies_of_other_applications_do_not_hide_ours() {
        let mut both = HeaderMap::new();
        let mixed = "name=Zoë; powview_session=abc123; city=\u{6771}\u{4eac}";
        both.insert(
            header::COOKIE,
            HeaderValue::from_bytes(mixed.as_bytes()).expect("a header may hold these bytes"),
        );
        assert_eq!(read_cookie(&both, "powview_session"), Some("abc123"));

        // HTTP allows more than one header; the first match wins over all of them.
        both.append(
            header::COOKIE,
            HeaderValue::from_static("theme=dark; powview_session=second"),
        );
        assert_eq!(read_cookie(&both, "powview_session"), Some("abc123"));
        assert_eq!(read_cookie(&both, "theme"), Some("dark"));

        let mut broken = HeaderMap::new();
        broken.insert(
            header::COOKIE,
            HeaderValue::from_bytes(b"powview_session=\xff").expect("a header may hold this byte"),
        );
        assert_eq!(read_cookie(&broken, "powview_session"), None);
    }

    #[test]
    fn session_cookies_carry_httponly_samesite_and_secure() {
        let target = uri("http://localhost:3335/");
        assert_eq!(
            session_cookie_header(
                &headers(&[]),
                &target,
                SecureCookieMode::Auto,
                "powview_abc",
                3600
            ),
            "powview_session=powview_abc; HttpOnly; SameSite=Lax; Path=/; Max-Age=3600"
        );
        assert_eq!(
            session_cookie_header(
                &headers(&[]),
                &uri("https://powview.example.test/"),
                SecureCookieMode::Auto,
                "t",
                60
            ),
            "powview_session=t; HttpOnly; SameSite=Lax; Path=/; Max-Age=60; Secure"
        );
        assert!(
            session_cookie_header(
                &headers(&[("x-forwarded-proto", "https, http")]),
                &target,
                SecureCookieMode::Auto,
                "t",
                60
            )
            .ends_with("; Secure")
        );
        assert_eq!(
            session_cookie_header(&headers(&[]), &target, SecureCookieMode::Always, "", 0),
            "powview_session=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0; Secure"
        );
        assert_eq!(
            session_cookie_header(
                &headers(&[]),
                &uri("https://powview.example.test/"),
                SecureCookieMode::Never,
                "t",
                60
            ),
            "powview_session=t; HttpOnly; SameSite=Lax; Path=/; Max-Age=60"
        );
    }

    #[test]
    fn client_ip_respects_the_proxy_setting() {
        let socket = "203.0.113.9:4321".parse().expect("a socket address");
        let address = |list: &[(&str, &str)], trust_proxy| {
            client_ip_from(&headers(list), socket, trust_proxy).to_string()
        };
        // The proxy appends the address it saw, so the last entry is the client's.
        let forwarded = [("x-forwarded-for", "1.2.3.4, 5.6.7.8")];
        assert_eq!(address(&forwarded, false), "203.0.113.9");
        assert_eq!(address(&forwarded, true), "5.6.7.8");
        // A client that sends a fake first entry does not choose its own address.
        let faked = [("x-forwarded-for", "6.6.6.6, 1.2.3.4")];
        assert_eq!(address(&faked, true), "1.2.3.4");
        // Several headers count as one list: the last entry of the last header wins.
        let mut two_headers = HeaderMap::new();
        two_headers.append("x-forwarded-for", HeaderValue::from_static("6.6.6.6"));
        two_headers.append(
            "x-forwarded-for",
            HeaderValue::from_static("7.7.7.7, 1.2.3.4"),
        );
        assert_eq!(
            client_ip_from(&two_headers, socket, true).to_string(),
            "1.2.3.4"
        );
        // An entry that is no address falls back to X-Real-IP.
        assert_eq!(
            address(
                &[
                    ("x-forwarded-for", "1.2.3.4, junk"),
                    ("x-real-ip", "9.9.9.9")
                ],
                true
            ),
            "9.9.9.9"
        );
        assert_eq!(address(&[("x-real-ip", "9.9.9.9")], true), "9.9.9.9");
        assert_eq!(address(&[], true), "203.0.113.9");
        // With a port, as some proxies write it.
        for (entry, expected) in [
            ("1.2.3.4:5678", "1.2.3.4"),
            ("2001:db8::1", "2001:db8::1"),
            ("[2001:db8::1]:5678", "2001:db8::1"),
        ] {
            assert_eq!(address(&[("x-forwarded-for", entry)], true), expected);
        }
        // Text that is no address does not start a count of its own.
        for entry in ["unknown", "", "1.2.3", "client-7"] {
            assert_eq!(
                address(&[("x-forwarded-for", entry)], true),
                "203.0.113.9",
                "{entry:?}"
            );
        }
    }
}
