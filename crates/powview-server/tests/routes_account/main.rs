//! In-process router tests for the account, token, connection, activity, audit, health and update
//! routes.
//!
//! The byte fixtures (`CONNECTIONS_LIST_BEFORE`, ...) are the exact response bodies for the seeded
//! data dir; the shapes are compared byte for byte where the data is deterministic. Live PostgreSQL
//! tests run only with `POWVIEW_TEST_DATABASE_URL`, and each one removes the role it creates.

#[path = "../support/mod.rs"]
mod support;

mod activity;
mod audit_update;
mod connections;
mod health;
mod live;
mod session;
mod tokens;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::http::{Method, StatusCode, header};
use axum::routing::get;
use powview_core::postgres::Connector;
use powview_server::ApiState;
use serde_json::{Value, json};
use support::*;
