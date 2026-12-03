//! The liveness probe. Not part of the TypeScript reference; Phase 0 added it
//! for containers, and it stays at `GET /healthz`.

use axum::Json;
use axum::Router;
use axum::routing::get;
use serde::Serialize;
use utoipa::ToSchema;

use crate::http::state::ApiState;

/// The health probe payload.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct Health {
    /// Always `ok` while the process accepts requests.
    status: &'static str,
}

/// Liveness probe. It reports the process, not the databases pow/view manages.
#[utoipa::path(
    get,
    path = "/healthz",
    tag = "system",
    responses((status = 200, description = "The process is accepting requests", body = Health))
)]
pub(crate) async fn healthz() -> Json<Health> {
    Json(Health { status: "ok" })
}

/// The group's routes.
pub fn router() -> Router<ApiState> {
    Router::new().route("/healthz", get(healthz))
}
