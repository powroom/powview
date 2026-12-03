//! The OpenAPI document for `/api/v1`.
//!
//! Phase 0 has no versioned API paths yet, so the document intentionally
//! contains an empty `paths` object. Handlers are added to `paths(...)` as they
//! are ported.

use utoipa::OpenApi;

/// OpenAPI metadata collected from the handlers annotated in this crate.
#[derive(OpenApi)]
#[openapi(info(
    title = "pow/view API",
    description = "HTTP API for pow/view, a web manager for PostgreSQL.",
    license(
        name = "Apache-2.0",
        url = "https://www.apache.org/licenses/LICENSE-2.0"
    )
))]
pub struct ApiDoc;
