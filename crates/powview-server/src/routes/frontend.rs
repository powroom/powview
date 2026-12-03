//! Static assets, the SPA document and the `/api/v1` authentication gate.
//!
//! Port of the static half of `server.ts` plus `src/lib/static-assets.ts`.
//! `GET`/`HEAD` first look for an exact asset; a clearly static path that is
//! missing gets the plain 404; a known SPA route gets `index.html` with 200;
//! any other non-API path gets the same document with 404, like the
//! reference's router `notFoundComponent`.
//!
//! The reference renders its HTML through TanStack Start and forwards unknown
//! API paths to that router, so `/api/nope` is a 404 HTML page there. The Rust
//! server has no SPA router yet: unknown `/api/*` paths answer the JSON
//! `not_found` body, which is the one shape difference in this module.

use std::convert::Infallible;
use std::pin::Pin;
use std::task::{Context, Poll};

use axum::body::{Body, Bytes};
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::Response;
use http_body::Frame;

use crate::http::error::ApiError;
use crate::http::state::ApiState;
use crate::http::static_assets::{
    AssetTable, asset_key, decode_request_path, is_static_request_path, not_found_response,
};
use crate::http::util::empty_response;

/// The fallback for every path no route matched.
pub async fn fallback(
    State(state): State<ApiState>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let path = uri.path();
    if path.starts_with("/api/") || path == "/mcp" || path.starts_with("/mcp/") {
        return ApiError::not_found("No such endpoint.").into_response();
    }
    if method == Method::GET || method == Method::HEAD {
        let Some(decoded) = decode_request_path(path) else {
            // The reference's router answers a malformed escape with an empty
            // 400 before the app handler runs.
            return empty_response(StatusCode::BAD_REQUEST);
        };
        // `index.html` is the SPA fallback template, not a servable key: the
        // reference has no such file (TanStack renders the shell) and answers
        // `/index.html` with its 404 page.
        if let Some(key) = asset_key(&decoded)
            && key != "index.html"
            && let Some(response) = state.assets().response(key, &method, &headers)
        {
            return response;
        }
        if is_static_request_path(&decoded) {
            return not_found_response();
        }
        let status = if is_spa_route(&decoded) {
            StatusCode::OK
        } else {
            StatusCode::NOT_FOUND
        };
        return document_response(state.assets(), &method, status);
    }
    // The reference forwards every method to the app, which renders the shell
    // for `POST /` as well.
    document_response(state.assets(), &method, StatusCode::OK)
}

/// The SPA shell, with the reference's dynamic-document headers: no cache
/// headers, no ETag, and (over HTTP/1.1) chunked rather than a length.
pub fn document_response(table: &AssetTable, method: &Method, status: StatusCode) -> Response {
    let Some(asset) = table.get("index.html") else {
        return not_found_response();
    };
    let mut response = if *method == Method::HEAD {
        Response::new(Body::empty())
    } else {
        Response::new(Body::new(BytesBody {
            data: Some(Bytes::from(asset.identity.body.clone())),
        }))
    };
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    response
}

/// The full SPA route list from `src/routeTree.gen.ts`; everything else is the
/// router's 404 page (the same document, status 404).
fn is_spa_route(path: &str) -> bool {
    if path == "/" || matches!(path, "/login" | "/setup") {
        return true;
    }
    let segments: Vec<&str> = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    match segments.as_slice() {
        ["c", _] => true,
        ["c", _, _] => true,
        ["c", _, _, page] => matches!(*page, "databases" | "diagram" | "roles" | "sql"),
        ["c", _, _, "t", _, _] => true,
        _ => false,
    }
}

/// A body with an unknown size hint, so axum does not add a `Content-Length`
/// the reference's dynamic HTML does not have.
struct BytesBody {
    data: Option<Bytes>,
}

impl http_body::Body for BytesBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        Poll::Ready(self.data.take().map(|data| Ok(Frame::data(data))))
    }
}

#[cfg(test)]
mod tests {
    use super::is_spa_route;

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
}
