//! Route modules.
//!
//! # Convention for the following phases
//!
//! One module per route group. Each module exposes exactly one
//! `pub fn router() -> Router<ApiState>` whose routes already carry their full
//! public path, for example:
//!
//! ```ignore
//! // src/routes/v1.rs
//! pub fn router() -> Router<ApiState> {
//!     Router::new()
//!         .route("/api/v1/connections", get(list).post(create))
//!         .route("/api/v1/query", post(query))
//!         // A splat route sees every remaining /api/v1 path, so it must be
//!         // registered after the exact routes it cannot shadow.
//!         .route("/api/v1/{*splat}", any(dispatch))
//! }
//! ```
//!
//! `lib.rs`'s [`crate::build_router`] merges every module and applies the
//! shared state and middleware. A new group is added with one `use` and one
//! `.merge(...)`; it must not install its own state, tracing or host guard.
//!
//! Rules every module follows:
//!
//! * Handlers use `State<ApiState>` and the shared helpers in [`crate::http`].
//! * A route group that mutates must call
//!   [`crate::http::util::guard_mutation`] after it has resolved the endpoint
//!   and method, exactly where the reference calls `guardMutation`, so an
//!   unknown endpoint stays a 404 before the origin check.
//! * Private handlers take [`crate::http::principal::Authenticated`]; it
//!   answers the reference's 401 body.
//! * Responses use [`crate::http::error::json_response`] and errors return
//!   [`crate::http::error::ApiError`]; the JSON shape and statuses come from
//!   one place.
//! * `GET /api/v1/openapi.json` is registered before any `/api/v1/{*splat}`
//!   route so the document stays reachable.

pub mod auth;
pub mod frontend;
pub mod health;
pub mod openapi;
pub mod v1;

// --- Phase 5C-1 ---
pub mod activity;
pub mod audit;
pub mod connections;
pub mod db_health;
pub mod session;
pub mod tokens;
pub mod update;
pub(crate) mod zod;

// --- Phase 11A ---
pub(crate) mod input;

// --- Phase 5C-3 ---
pub mod apply;
pub mod data_common;
pub mod explain;
pub mod grid;
pub mod import;
pub mod query;
pub mod validate;

// --- Phase 5D-2 ---
pub mod jobs;
pub mod transfer;

// --- Phase 5E ---
pub mod databases;
pub mod explorer;
pub mod mcp;
pub mod roles;
pub mod saved;
