//! HTTP surface of pow/view.
//!
//! The router is kept separate from `main` so integration tests can exercise it
//! without binding a port. Phase 0 only exposes the health probe and the
//! OpenAPI document; the versioned API paths are added in later phases.

#![warn(missing_docs)]

use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;
use tower_http::trace::TraceLayer;
use utoipa::OpenApi;

mod openapi;

use openapi::ApiDoc;

/// Builds the application router.
///
/// `GET /healthz` answers `{"status":"ok"}` whenever the process is accepting
/// requests. `GET /api/v1/openapi.json` serves the generated OpenAPI document.
pub fn router() -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/api/v1/openapi.json", get(openapi_json))
        .layer(TraceLayer::new_for_http())
}

/// The health probe payload.
#[derive(Debug, Serialize)]
struct Health {
    status: &'static str,
}

/// Liveness probe. It reports the process, not the databases pow/view manages.
async fn healthz() -> Json<Health> {
    Json(Health { status: "ok" })
}

/// The OpenAPI document, generated from the annotations in this crate.
async fn openapi_json() -> Json<utoipa::openapi::OpenApi> {
    let mut document = ApiDoc::openapi();
    // The workspace package version is the single source of truth; the derive
    // attribute cannot expand `env!` in a literal position.
    document.info.version = powview_core::VERSION.to_owned();
    Json(document)
}
