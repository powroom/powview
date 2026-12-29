//! `POST /mcp`: the MCP endpoint (Streamable HTTP, stateless, JSON answers).
//!
//! The SDK speaks the protocol and checks its headers. This route checks the credentials first:
//! an API token or the local key, never the session cookie. The host of a request is checked for
//! the whole application, so the SDK does not check it again.

use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, header};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::post_service;
use powview_core::auth::principal::Surface;
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};

use crate::http::error::ApiError;
use crate::http::principal::authenticate_parts;
use crate::http::state::ApiState;
use crate::http::util::MAX_BODY_BYTES;
use crate::mcp::McpServer;

/// The group's route: `POST /mcp`. Any other method is the JSON API's 405.
pub fn router(state: &ApiState) -> Router<ApiState> {
    let server = McpServer::new(state.clone());
    let mut config = StreamableHttpServerConfig::default().disable_allowed_hosts();
    config.legacy_session_mode = false;
    config.json_response = true;
    config.max_request_body_bytes = MAX_BODY_BYTES;
    let service = StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::new(NeverSessionManager::default()),
        config,
    );
    Router::new().route(
        "/mcp",
        post_service(service).layer(from_fn_with_state(state.clone(), authenticate)),
    )
}

/// Resolves the principal of a request, for the tools. A request without valid credentials is the
/// 401 with the Bearer challenge.
async fn authenticate(State(state): State<ApiState>, mut request: Request, next: Next) -> Response {
    match authenticate_parts(request.headers(), Surface::Mcp, &state).await {
        Some(principal) => {
            request.extensions_mut().insert(principal);
            next.run(request).await
        }
        None => {
            let mut response =
                ApiError::unauthenticated("Send a pow/view API token or the local key.")
                    .into_response();
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
            response
        }
    }
}
