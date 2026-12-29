//! HTTP surface of pow/view.
//!
//! The router is kept separate from `main` so integration tests can exercise it without binding a
//! port. [`build_router`] merges the route groups and applies the shared state and middleware; see
//! [`routes`] for the convention every route group follows.

#![warn(missing_docs)]

use axum::Router;
use axum::extract::DefaultBodyLimit;
use rust_embed::RustEmbed;
use tower_http::timeout::RequestBodyTimeoutLayer;
use tower_http::trace::TraceLayer;

pub mod cli;
pub mod http;
mod mcp;
mod openapi;
mod routes;
pub mod serve;
mod signals;

pub use http::auth_store::AuthState;
pub use http::error::{ApiError, ErrorBody};
pub use http::state::{ApiState, ServerConfig};

/// The JSON API route groups: typed extractors and axum method routing.
///
/// A path's method router answers only the methods it lists. The cross-site
/// check is a `route_layer` over the whole group, so it runs first, for every
/// method of every route in the group, including the 405 answer. The
/// session-cookie content-type rule runs after it, for the methods that a path
/// lists. The JSON bodies are capped at the 1 MB JSON limit here.
fn json_api_routes() -> Router<ApiState> {
    Router::new()
        .merge(routes::connections::router())
        .merge(routes::auth::router())
        .merge(routes::session::router())
        .merge(routes::tokens::router())
        .merge(routes::v1::router())
        .merge(routes::saved::router())
        .merge(routes::explorer::router())
        .merge(routes::activity::router())
        .merge(routes::db_health::router())
        .merge(routes::audit::router())
        .merge(routes::update::router())
        .merge(routes::databases::router())
        .merge(routes::roles::router())
        .merge(routes::query::router())
        .merge(routes::grid::router())
        .merge(routes::apply::router())
        .merge(routes::explain::router())
        .merge(routes::jobs::router())
        .merge(routes::transfer::export_router())
        .route_layer(axum::middleware::from_fn(http::util::session_json_rule))
        .method_not_allowed_fallback(http::error::method_not_allowed_fallback)
        .route_layer(http::util::cross_site_check())
        .layer(DefaultBodyLimit::max(http::util::MAX_BODY_BYTES))
}

/// The upload routes: the restore and the CSV import. Each handler reads its raw body up to its own
/// limit from [`ServerConfig`], so the 1 MB cap of the JSON routes is not for them. The cross-site
/// check covers the group, as for the JSON routes.
fn upload_routes() -> Router<ApiState> {
    Router::new()
        .merge(routes::import::router())
        .merge(routes::transfer::router())
        .method_not_allowed_fallback(http::error::method_not_allowed_fallback)
        .route_layer(http::util::cross_site_check())
}

/// The MCP endpoint. It has its own group: it has no browser session, and the SDK answers with
/// JSON-RPC errors and limits the body itself. The protocol asks for the check of the origin.
fn mcp_routes(state: &ApiState) -> Router<ApiState> {
    Router::new()
        .merge(routes::mcp::router(state))
        .method_not_allowed_fallback(http::error::method_not_allowed_fallback)
        .route_layer(http::util::cross_site_check())
}

/// The system routes: the liveness probe and the OpenAPI document. They share
/// the JSON 405 fallback with the other groups.
fn system_routes() -> Router<ApiState> {
    Router::new()
        .merge(routes::health::router())
        .merge(routes::openapi::router())
        .method_not_allowed_fallback(http::error::method_not_allowed_fallback)
}

/// Builds the application router, with the client files of the binary.
///
/// It merges the system routes, the upload routes, the JSON API routes and
/// the MCP endpoint. Every other path goes to the client files and the page
/// shell.
pub fn build_router(state: ApiState) -> Router {
    build_router_with_files::<http::static_assets::EmbeddedAssets>(state)
}

/// Builds the application router, with the client files of `E` in place of the
/// binary's build. Tests use it to serve files whose content they know.
pub fn build_router_with_files<E: RustEmbed + 'static>(state: ApiState) -> Router {
    Router::new()
        .merge(system_routes())
        .merge(upload_routes())
        .merge(json_api_routes())
        .merge(mcp_routes(&state))
        // A request body that stands still ends after the idle limit, see `request_body`.
        .layer(RequestBodyTimeoutLayer::new(
            http::request_body::BODY_IDLE_LIMIT,
        ))
        // The compression layer is applied before the fallback is set: it wraps the routes only,
        // so the client files never pass through it.
        .layer(http::compression_layer())
        .fallback_service(routes::frontend::frontend::<E>())
        .with_state(state.clone())
        .layer(axum::middleware::from_fn_with_state(
            state,
            http::host_guard,
        ))
        .layer(axum::middleware::from_fn(http::request_body::read_to_end))
        .layer(TraceLayer::new_for_http())
}
