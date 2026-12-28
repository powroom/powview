//! Sends a request through a router in the test process and reads the whole answer. The request gets the headers that the server gets from the network: a Host, a
//! `Content-Length` for a body and the client address.

use std::net::SocketAddr;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use http_body_util::BodyExt;
use powview_server::{ApiState, build_router};
use serde_json::Value;
use tower::ServiceExt;

/// The status, headers and body of one answer.
pub type Reply = (StatusCode, HeaderMap, Vec<u8>);

/// Sends one request through `router`. The request gets the Host `127.0.0.1:3333` unless
/// `headers` names one, a `Content-Length` for `body` unless the headers name a length or a
/// transfer encoding, and the client address `127.0.0.1:45678`.
pub async fn send_router(
    router: Router,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<Vec<u8>>,
) -> Reply {
    let mut builder = Request::builder().method(method).uri(path);
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("host"))
    {
        builder = builder.header("host", "127.0.0.1:3333");
    }
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    // A client sends the length of its body, or a chunked encoding. The in-process router
    // needs the same header for the checks of the body.
    if let Some(bytes) = &body
        && !headers.iter().any(|(name, _)| {
            name.eq_ignore_ascii_case("content-length")
                || name.eq_ignore_ascii_case("transfer-encoding")
        })
    {
        builder = builder.header("content-length", bytes.len().to_string());
    }
    let request = builder
        .body(body.map_or_else(Body::empty, Body::from))
        .expect("request builds");
    send_request(router, request).await
}

/// Sends a request that the caller built, through `router`. The request gets the client address
/// `127.0.0.1:45678`. Its body may be a stream.
pub async fn send_request(router: Router, mut request: Request<Body>) -> Reply {
    request.extensions_mut().insert(ConnectInfo(
        "127.0.0.1:45678".parse::<SocketAddr>().expect("socket"),
    ));
    let response = router.oneshot(request).await.expect("router is infallible");
    let status = response.status();
    let headers = response.headers().clone();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body reads")
        .to_bytes()
        .to_vec();
    (status, headers, body)
}

/// Sends a request with a body of bytes through the router of `state`.
pub async fn send_bytes(
    state: &ApiState,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<Vec<u8>>,
) -> Reply {
    send_router(build_router(state.clone()), method, path, headers, body).await
}

/// Sends a request with a text body through the router of `state`.
pub async fn send(
    state: &ApiState,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> Reply {
    send_bytes(
        state,
        method,
        path,
        headers,
        body.map(|text| text.as_bytes().to_vec()),
    )
    .await
}

/// The `error.code` of a JSON answer, if it has one.
pub fn error_code(body: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    value["error"]["code"].as_str().map(str::to_owned)
}
