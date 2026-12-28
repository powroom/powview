//! In-process checks of the HTTP router: middleware, the auth API, static
//! assets and the OpenAPI document. Every server uses its own temp data dir.

#[path = "../support/mod.rs"]
mod support;

mod auth;
mod host;
mod principal;
mod static_files;
mod system;
mod v1;

use std::net::IpAddr;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::routing::get;
use http_body_util::BodyExt;
use powview_core::auth::file;
use powview_core::auth::principal::{Principal, Surface};
use powview_server::http::principal::Authenticated;
use powview_server::{ApiError, ApiState, build_router, build_router_with_files};
use rust_embed::RustEmbed;
use serde_json::{Value, json};
use support::seed::seed_auth;
use support::{
    LOCALHOST, PASSWORD, TestDir, header, json_body, local_key, send, state, state_with,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower::ServiceExt;

const SESSION_COOKIE: &str = "powview_session";
