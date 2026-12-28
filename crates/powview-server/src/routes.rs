//! Route modules.
//!
//! # Convention for route modules
//!
//! One module per route group. Each module exposes a
//! `pub fn router() -> Router<ApiState>` whose routes already carry their full
//! public path and their method routers:
//!
//! ```ignore
//! // src/routes/tokens.rs
//! pub fn router() -> Router<ApiState> {
//!     Router::new()
//!         .route("/api/tokens", get(list).post(create))
//!         .route("/api/tokens/{id}", delete(revoke))
//! }
//! ```
//!
//! `lib.rs`'s [`crate::build_router`] merges every module and applies the
//! shared state and middleware. A new group is added with one `use` and one
//! `.merge(...)`; it must not install its own state, tracing or host guard.
//!
//! # JSON API groups (axum extractors)
//!
//! `tokens.rs` is the pattern. Each path is registered with axum method routing,
//! and each handler takes its inputs as extractors:
//!
//! * The handlers take `State<ApiState>`, then [`crate::http::principal::BrowserUser`]
//!   (or [`crate::http::principal::Authenticated`]) for a private route, then the
//!   path and query values ([`crate::http::extract::ApiPath`],
//!   [`crate::http::extract::ApiQuery`]), with the body last as
//!   [`crate::http::extract::ApiJson`]. Each returns `Result<Response, ApiError>`.
//! * The group is merged into `json_api_routes` in `lib.rs`, which puts the
//!   cross-site check and the session content-type rule on every route of the
//!   group, with the 405 fallback and the 1 MB body cap. A route cannot opt out
//!   of them. Routes that take a file as their body merge into `upload_routes`
//!   instead, which has the cross-site check and the 405 fallback without the
//!   1 MB cap. `transfer.rs` has routes of both kinds, so it exposes one router
//!   for each.
//! * A route whose rule depends on the parsed input (not on the credential)
//!   checks it in the handler, after the body extractor.
//!
//! `/api/v1/*` follows the same rules. `/mcp` is its own group in `lib.rs`: it
//! has no cross-site check, and it reads its credentials before its body and
//! answers JSON-RPC errors itself.
//!
//! `GET /api/v1/openapi.json` is its own route in [`openapi`], so the REST paths
//! never shadow it.

pub mod auth;
pub mod frontend;
pub mod health;
pub mod openapi;
pub mod v1;

pub mod activity;
pub mod audit;
pub mod connections;
pub mod db_health;
pub mod session;
pub mod tokens;
pub mod update;

pub mod apply;
pub mod data_common;
pub mod explain;
pub mod grid;
pub mod import;
pub mod query;

pub mod jobs;
pub mod transfer;

pub mod databases;
pub mod explorer;
pub mod mcp;
pub mod roles;
pub mod saved;
