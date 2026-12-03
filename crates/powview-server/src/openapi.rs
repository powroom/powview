//! The OpenAPI document for `/api/v1`.
//!
//! Every mounted handler is listed in `paths(...)`; the schemas in
//! `components(...)` are the response bodies. Add a handler here when its route
//! module is merged into [`crate::build_router`].

use utoipa::OpenApi;

use crate::http::auth_store::AuthState;
use crate::http::error::{ErrorBody, ErrorDetail};
use crate::routes::auth::{OkResponse, PasswordReset};
use crate::routes::health::Health;

/// OpenAPI metadata collected from the handlers annotated in this crate.
#[derive(OpenApi)]
#[openapi(
    info(
        title = "pow/view API",
        description = "HTTP API for pow/view, a web manager for PostgreSQL.",
        license(
            name = "Apache-2.0",
            url = "https://www.apache.org/licenses/LICENSE-2.0"
        )
    ),
    paths(
        crate::routes::health::healthz,
        crate::routes::auth::auth_state,
        crate::routes::auth::reset_password
    ),
    components(schemas(Health, AuthState, ErrorBody, ErrorDetail, PasswordReset, OkResponse))
)]
pub struct ApiDoc;
