//! Everything that no route matched: the client's files and its page shell.
//!
//! `ServeDir` answers for the files of the build (see
//! [`super::super::http::static_assets`]). It also answers `405` with
//! `Allow: GET,HEAD` for any other method on a path. This module decides the
//! rest, in this order:
//!
//! 1. `/api`, `/api/…`, `/mcp` and `/mcp/…` that no route matched get the JSON
//!    `not_found` answer, for every method.
//! 2. A file of the build is `ServeDir`'s answer.
//! 3. A path that does not decode as text gets a plain-text `404 Not Found`.
//! 4. A client route gets `index.html` with 200.
//! 5. A path under `/assets/`, and a path whose last segment has a file
//!    extension, get the plain-text 404.
//! 6. Any other page gets `index.html` with 404, so the client shows its "not
//!    found" page. The conditional and range headers are removed for it, so it
//!    is never a 304 or a 206.
//!
//! Files under `/assets/` are immutable: their names change with their content.
//! Their 200, 206 and 304 answers are cached for a year. Every other answer is
//! `no-cache`, and a missing asset is never kept.

use std::io;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use powview_core::connections::url::percent_decode;
use rust_embed::RustEmbed;
use tower_http::services::fs::{DefaultServeDirFallback, ServeDir};

use crate::http::error::ApiError;
use crate::http::static_assets::EmbeddedBackend;

/// The `Cache-Control` of a file whose name changes with its content.
const IMMUTABLE_CACHE: &str = "public, max-age=31536000, immutable";
/// The `Cache-Control` of everything else.
const REVALIDATE_CACHE: &str = "no-cache";
/// The page shell, the document that every page path is answered with.
const SHELL_PATH: &str = "/index.html";

/// The file service of one embedded build.
type Files<E> = ServeDir<DefaultServeDirFallback, EmbeddedBackend<E>>;

/// The router for every path that no route of the application matched.
///
/// It serves the files of `E` and the page shell. Its fallback handles every
/// method, so the answer to a method the files do not accept comes from here.
pub(crate) fn frontend<E: RustEmbed + 'static>() -> Router {
    let files: Files<E> = ServeDir::with_backend("", EmbeddedBackend::new())
        .precompressed_br()
        .precompressed_gzip()
        .append_index_html_on_directories(false)
        .redirect_to_trailing_slash(false);
    Router::new().fallback(move |request: Request| {
        let mut files = files.clone();
        async move { serve(&mut files, request).await }
    })
}

/// The answer for one request that no route matched.
async fn serve<E: RustEmbed + 'static>(files: &mut Files<E>, request: Request) -> Response {
    let (parts, _body) = request.into_parts();
    let path = parts.uri.path();
    if is_api_path(path) {
        return ApiError::not_found("No such endpoint.").into_response();
    }
    let under_assets = path.starts_with("/assets/");
    let mut response = match read_file(files, &parts).await {
        Ok(response) if response.status() != StatusCode::NOT_FOUND => response,
        Ok(_) => page(files, &parts).await,
        Err(error) if error.kind() == io::ErrorKind::NotFound => page(files, &parts).await,
        Err(error) => return read_failure(path, &error),
    };
    let status = response.status();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, cache_control(under_assets, status));
    with_utf8_charset(response.headers_mut());
    response
}

/// The `ServeDir` answer for the request. Its body is not read, so a copy of
/// the request parts is enough: `ServeDir` answers a method it does not serve
/// itself.
async fn read_file<E: RustEmbed + 'static>(
    files: &mut Files<E>,
    parts: &Parts,
) -> io::Result<Response> {
    let request = Request::from_parts(parts.clone(), Body::empty());
    files
        .try_call(request)
        .await
        .map(|response| response.map(Body::new))
}

/// The answer for a path that no file of the build answers.
async fn page<E: RustEmbed + 'static>(files: &mut Files<E>, parts: &Parts) -> Response {
    // The escapes are checked, not used: a path with a broken escape is not a page. The routes
    // and the extension rule read the raw segments, so an encoded slash (`a%2Fb.c`) is one
    // segment.
    let path = parts.uri.path();
    if percent_decode(path).is_none() {
        return not_found();
    }
    if is_spa_route(path) {
        return shell(files, parts, true).await;
    }
    if is_static_path(path) {
        return not_found();
    }
    shell(files, parts, false).await
}

/// The page shell for the request. A client route keeps the request's headers
/// and gets 200. Any other page gets 404, and its conditional and range headers
/// are removed first.
async fn shell<E: RustEmbed + 'static>(
    files: &mut Files<E>,
    parts: &Parts,
    route: bool,
) -> Response {
    let mut shell_parts = parts.clone();
    shell_parts.uri = Uri::from_static(SHELL_PATH);
    if !route {
        for name in [
            header::IF_MATCH,
            header::IF_UNMODIFIED_SINCE,
            header::IF_NONE_MATCH,
            header::IF_MODIFIED_SINCE,
            header::RANGE,
            header::IF_RANGE,
        ] {
            shell_parts.headers.remove(name);
        }
    }
    let mut response = match read_file(files, &shell_parts).await {
        Ok(response) => response,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return not_found(),
        Err(error) => return read_failure(parts.uri.path(), &error),
    };
    if !route && response.status() == StatusCode::OK {
        *response.status_mut() = StatusCode::NOT_FOUND;
    }
    response
}

/// The plain-text 404 for a static path or an undecodable path.
fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "Not Found").into_response()
}

/// The 500 for a file that could not be read. The cause goes to the log only.
fn read_failure(path: &str, error: &io::Error) -> Response {
    tracing::error!(path, %error, "could not read a file of the client build");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

/// `Cache-Control` for an answer: the immutable value for a file under
/// `/assets/` that is sent (200, 206) or still valid (304), and `no-cache`
/// otherwise.
fn cache_control(under_assets: bool, status: StatusCode) -> HeaderValue {
    let immutable = under_assets
        && matches!(
            status,
            StatusCode::OK | StatusCode::PARTIAL_CONTENT | StatusCode::NOT_MODIFIED
        );
    HeaderValue::from_static(if immutable {
        IMMUTABLE_CACHE
    } else {
        REVALIDATE_CACHE
    })
}

/// `mime_guess` names text types without a charset. The build is UTF-8, so
/// text answers say so.
fn with_utf8_charset(headers: &mut HeaderMap) {
    let Some(content_type) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
    else {
        return;
    };
    if content_type.starts_with("text/") && !content_type.contains("charset=") {
        let value = format!("{content_type}; charset=utf-8");
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_str(&value).expect("a MIME type with a charset is a header value"),
        );
    }
}

/// Whether the path is under the API or MCP prefix. Any such path that no
/// route matched is the JSON 404, never the page.
fn is_api_path(path: &str) -> bool {
    path == "/api" || path.starts_with("/api/") || path == "/mcp" || path.starts_with("/mcp/")
}

/// Whether a raw path is a file-like path: under `/assets/`, or with a file
/// extension on its last segment. Client routes are checked first, so a table
/// called `a.b` still gets the page.
fn is_static_path(path: &str) -> bool {
    if path.starts_with("/assets/") {
        return true;
    }
    let last = path.rsplit('/').next().unwrap_or_default();
    last.rsplit_once('.')
        .is_some_and(|(name, extension)| !name.is_empty() && !extension.is_empty())
}

/// Whether a raw path is a route of the client. The segments are compared as they
/// are sent, so an encoded character inside a parameter (`a%2Fb.c`) stays one
/// segment. The list is `fullPaths` in `src/routeTree.gen.ts`; a unit test keeps
/// the two equal. Trailing slashes do not count.
fn is_spa_route(path: &str) -> bool {
    let segments: Vec<&str> = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    match segments.as_slice() {
        [] | ["login"] | ["setup"] => true,
        ["c", _] | ["c", _, _] | ["c", _, _, "t", _, _] => true,
        ["c", _, _, page] => matches!(*page, "databases" | "diagram" | "roles" | "sql"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::{is_api_path, is_spa_route, is_static_path};

    #[test]
    fn spa_routes_match_the_built_route_tree() {
        for path in [
            "/",
            "/login",
            "/setup",
            "/c/one",
            "/c/one/",
            "/c/one/shop",
            "/c/one/shop/",
            "/c/one/shop/databases",
            "/c/one/shop/diagram",
            "/c/one/shop/roles",
            "/c/one/shop/sql",
            "/c/one/shop/t/public/users",
            "/c/one/shop/t/public/a.b",
            "/c/one/shop/t/public/a%2Fb.c",
            "/c/one/shop/t/public/a%2Fb",
        ] {
            assert!(is_spa_route(path), "{path}");
        }
        for path in [
            "/whatever",
            "/favicon.ico.bak",
            "/c",
            "/c/one/shop/extra",
            "/c/one/shop/t/public",
            "/c/one/shop/t/public/users/extra",
            "/t/public/users",
        ] {
            assert!(!is_spa_route(path), "{path}");
        }
    }

    #[test]
    fn static_paths_have_an_extension_or_live_under_assets() {
        assert!(is_static_path("/assets/app.js"));
        assert!(is_static_path("/assets/nope"));
        assert!(is_static_path("/favicon.ico"));
        assert!(is_static_path("/apple-touch-icon-180x180.png"));
        assert!(is_static_path("/app.js.map"));
        assert!(is_static_path("/whatever.bak"));
        assert!(!is_static_path("/login"));
        assert!(!is_static_path("/c/one/shop/t/public/a.b/x"));
        assert!(!is_static_path("/.hidden"));
    }

    #[test]
    fn api_paths_are_the_api_and_mcp_prefixes() {
        assert!(is_api_path("/api"));
        assert!(is_api_path("/api/nope"));
        assert!(is_api_path("/mcp"));
        assert!(is_api_path("/mcp/x"));
        assert!(!is_api_path("/apiary"));
        assert!(!is_api_path("/mcpx"));
    }

    /// The `fullPaths` of the generated route tree: each line is `| '<pattern>'`.
    fn full_paths(source: &str) -> Vec<&str> {
        let mut paths = Vec::new();
        let mut in_list = false;
        for line in source.lines().map(str::trim) {
            if line == "fullPaths:" {
                in_list = true;
            } else if let Some(pattern) = in_list
                .then(|| line.strip_prefix("| '")?.strip_suffix('\''))
                .flatten()
            {
                paths.push(pattern);
            } else if in_list {
                break;
            }
        }
        paths
    }

    /// Whether a concrete path matches a route pattern: `$name` matches one
    /// non-empty segment, and trailing slashes do not count.
    fn matches_pattern(pattern: &str, path: &str) -> bool {
        let pattern: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
        let path: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        pattern.len() == path.len()
            && pattern
                .iter()
                .zip(&path)
                .all(|(part, segment)| part.starts_with('$') || part == segment)
    }

    #[test]
    fn the_server_knows_the_client_routes_and_no_others() {
        let source = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../src/routeTree.gen.ts"
        ))
        .expect("the generated route tree is readable");
        let patterns = full_paths(&source);
        assert!(patterns.len() >= 10, "found {} routes", patterns.len());

        // Every client route is a page: a path that fills each parameter.
        for pattern in &patterns {
            let concrete: Vec<&str> = pattern
                .split('/')
                .map(|part| if part.starts_with('$') { "x" } else { part })
                .collect();
            let concrete = concrete.join("/");
            assert!(is_spa_route(&concrete), "{pattern} as {concrete}");
        }

        // Every path that is a page matches a client route, and no other: each
        // route with one segment dropped, one added, or one literal replaced by
        // each other literal of the routes.
        let words = [
            "c",
            "t",
            "x",
            "databases",
            "diagram",
            "roles",
            "sql",
            "login",
            "setup",
        ];
        let mut paths = vec!["/".to_owned()];
        for pattern in &patterns {
            let concrete: Vec<&str> = pattern
                .split('/')
                .map(|part| if part.starts_with('$') { "x" } else { part })
                .collect();
            let segments: Vec<&str> = concrete.iter().copied().filter(|s| !s.is_empty()).collect();
            let joined = segments.join("/");
            paths.push(format!("/{joined}"));
            if !segments.is_empty() {
                paths.push(format!("/{joined}/"));
                paths.push(format!("/{joined}/x"));
            }
            for cut in 0..segments.len() {
                let mut shorter = segments.clone();
                shorter.remove(cut);
                paths.push(format!("/{}", shorter.join("/")));
            }
            for position in 0..segments.len() {
                for word in words {
                    let mut changed = segments.clone();
                    changed[position] = word;
                    paths.push(format!("/{}", changed.join("/")));
                }
            }
        }
        for path in &paths {
            let known = patterns
                .iter()
                .any(|pattern| matches_pattern(pattern, path));
            assert_eq!(is_spa_route(path), known, "{path}");
        }
    }
}
