//! HTTP surface of pow/view.
//!
//! The router is kept separate from `main` so integration tests can exercise it
//! without binding a port. [`build_router`] merges the route groups and applies
//! the shared state and middleware; see [`routes`] for the convention every
//! following phase follows.

#![warn(missing_docs)]
// Product code stays safe; the only `unsafe` blocks are environment helpers inside `#[cfg(test)]`.
#![cfg_attr(not(test), forbid(unsafe_code))]

use axum::Router;
use axum::extract::DefaultBodyLimit;
use tower_http::trace::TraceLayer;

pub mod cli;
pub mod http;
mod openapi;
mod routes;

pub use http::auth_store::{AuthSettings, AuthState, AuthStore};
pub use http::error::{ApiError, ErrorBody, ErrorDetail};
pub use http::state::{ApiState, ConfigError, ServerConfig, ShutdownRegistry};

/// Builds the application router.
///
/// Mounted today: `GET /healthz`, `GET /api/v1/openapi.json`, the `/api/v1`
/// authentication gate, `/api/auth/*` and the static/SPA fallback. Following
/// phases add a module under [`routes`] and one `.merge(...)` here.
pub fn build_router(state: ApiState) -> Router {
    let router = Router::new()
        .merge(routes::health::router())
        .merge(routes::openapi::router())
        .merge(routes::v1::router())
        .merge(routes::auth::router())
        // --- Phase 5C-1 ---
        .merge(routes::session::router())
        .merge(routes::tokens::router())
        .merge(routes::connections::router())
        .merge(routes::activity::router())
        .merge(routes::db_health::router())
        .merge(routes::audit::router())
        .merge(routes::update::router())
        // --- Phase 5C-3 ---
        .merge(routes::query::router())
        .merge(routes::grid::router())
        .merge(routes::apply::router())
        .merge(routes::explain::router())
        .merge(routes::import::router())
        // --- Phase 5D-2 ---
        .merge(routes::jobs::router())
        .merge(routes::transfer::router())
        // --- Phase 5E ---
        .merge(routes::databases::router())
        .merge(routes::roles::router())
        .merge(routes::explorer::router())
        .merge(routes::saved::router())
        .merge(routes::mcp::router())
        .fallback(routes::frontend::fallback);
    let body_limit = usize::try_from(state.config().request_body_limit_bytes).unwrap_or(usize::MAX);
    router
        .with_state(state.clone())
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            http::mark_dynamic,
        ))
        .layer(http::compression_layer())
        .layer(axum::middleware::from_fn(http::reference_vary_header))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            http::normalize_accept_encoding,
        ))
        .layer(DefaultBodyLimit::max(body_limit))
        .layer(axum::middleware::from_fn_with_state(
            state,
            http::host_guard,
        ))
        .layer(TraceLayer::new_for_http())
}
