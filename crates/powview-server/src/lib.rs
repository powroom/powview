//! HTTP surface of pow/view.
//!
//! The router is kept separate from `main` so integration tests can exercise it
//! without binding a port. [`build_router`] merges the route groups and applies
//! the shared state and middleware; see [`routes`] for the convention every
//! following phase follows.

#![warn(missing_docs)]

use axum::Router;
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
        .fallback(routes::frontend::fallback);
    router
        .with_state(state.clone())
        .layer(axum::middleware::from_fn_with_state(
            state,
            http::host_guard,
        ))
        .layer(TraceLayer::new_for_http())
}
