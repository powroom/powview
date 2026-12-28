//! `/api/v1`: connections, queries, tokens and the audit log.
//!
//! Each path is registered with its own method router, so axum answers an
//! unknown path with 404 and a wrong method with 405 and the `Allow` header.
//! The checks that run on a matched request keep their order: the cross-site
//! check of the group runs first, for every method, then the credential extractor
//! ([`Authenticated`](crate::http::principal::Authenticated) or the admin extractors
//! in [`access`]), then the path, query and body extractors, then the handler.
//!
//! Credentials are the same as the rest of the server: a Bearer token, the
//! local key header, a session cookie, or with `POWVIEW_AUTH=off` no
//! credentials at all. Only token management and the audit log are limited to
//! users (the signed-in admin or the local key).
//!
//! The OpenAPI document lists these paths; see [`crate::openapi`].

pub(crate) mod access;
pub(crate) mod audit;
pub(crate) mod body;
pub(crate) mod connections;
pub(crate) mod queries;
pub(crate) mod tokens;

use axum::Router;
use axum::routing::{delete, get, patch, post};

use crate::http::state::ApiState;

/// The group's routes. They are merged into the JSON API router, which caps
/// the bodies at 1 MB and answers a wrong method with the shared 405.
pub fn router() -> Router<ApiState> {
    Router::new()
        .route(
            "/api/v1/connections",
            get(connections::list).post(connections::create),
        )
        .route(
            "/api/v1/connections/{id}",
            patch(connections::patch).delete(connections::delete),
        )
        .route("/api/v1/connections/{id}/test", post(connections::test))
        .route(
            "/api/v1/connections/{id}/schemas",
            get(connections::schemas),
        )
        .route("/api/v1/connections/{id}/tables", get(connections::tables))
        .route(
            "/api/v1/connections/{id}/tables/{schema}/{table}",
            get(connections::describe),
        )
        .route("/api/v1/query", post(queries::query))
        .route("/api/v1/tokens", get(tokens::list).post(tokens::create))
        .route("/api/v1/tokens/{id}", delete(tokens::revoke))
        .route("/api/v1/audit", get(audit::list))
}
