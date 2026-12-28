//! Database admin, roles, explorer reads, saved views and the request gate, over HTTP.
//!
//! The in-process tests (sessions, origins, routing, validation messages) run always. The live
//! tests need `POWVIEW_TEST_DATABASE_URL`, a URL of the form
//! `postgres://USER:PASSWORD@HOST:PORT/DATABASE`, and skip when it is not set. The database and the
//! user come from that URL, so the suite runs with any database and any role that can create
//! databases and roles.
//!
//! ```text
//! POWVIEW_TEST_DATABASE_URL=postgres://USER:PASSWORD@127.0.0.1:5432/DATABASE \
//!   cargo test -p powview-server --test routes_admin
//! ```

#[path = "../support/mod.rs"]
mod support;

mod databases;
mod explorer;
mod gate;
mod roles;
mod routing;
mod saved;

use std::sync::atomic::{AtomicU64, Ordering};

use axum::http::{Method, StatusCode, header};
use postgres_types::Type;
use powview_core::connections::types::AiAccess;
use powview_core::postgres::{ConnectOptions, Connection, Connector, Pool};
use powview_core::saved::views::SAVED_VIEW_MAX_PER_TABLE;
use powview_server::ApiState;
use serde_json::{Value, json};
use support::cleanup::Cleanup;
use support::{TestDir, auth_file_with_admin, json_body, local_key, save_auth, send, state};

const LOCAL_KEY: &str = "x-powview-local-key";

/// The headers of a request from the signed-in admin: the local key and a JSON body.
fn authed(key: &str) -> Vec<(&str, &str)> {
    vec![(LOCAL_KEY, key), ("content-type", "application/json")]
}

/// The `error.code` and `error.message` of a JSON error answer.
fn error_body(body: &[u8]) -> (String, String) {
    let value = json_body(body);
    (
        value["error"]["code"].as_str().expect("code").to_owned(),
        value["error"]["message"]
            .as_str()
            .expect("message")
            .to_owned(),
    )
}

/// Sends a request that must be refused with 400 `invalid_request`, and returns the message.
async fn bad_request(
    state: &ApiState,
    key: &str,
    method: Method,
    path: &str,
    body: Option<&str>,
) -> String {
    let (status, _, bytes) = send(state, method, path, &authed(key), body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
    let (code, message) = error_body(&bytes);
    assert_eq!(code, "invalid_request", "{path}");
    message
}

/// Asserts that a request is a 400 whose message contains `needle`.
async fn refused_with(
    state: &ApiState,
    key: &str,
    method: Method,
    path: &str,
    body: &str,
    needle: &str,
) {
    let message = bad_request(state, key, method, path, Some(body)).await;
    assert!(
        message.contains(needle),
        "{path}: {message} (wanted {needle})"
    );
}

/// Asserts that a request is a 400 whose message is exactly `expected`.
async fn refused_as(
    state: &ApiState,
    key: &str,
    method: Method,
    path: &str,
    body: &str,
    expected: &str,
) {
    let message = bad_request(state, key, method, path, Some(body)).await;
    assert_eq!(message, expected, "{path}");
}

/// A name for an object that a test creates. It has the process id, so runs do not collide, and a
/// counter, so names within one run differ.
fn unique(tag: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let index = NEXT.fetch_add(1, Ordering::SeqCst);
    format!("powview_test_{tag}_{}_{index}", std::process::id())
}

/// Saves a connection to the test database through the API and returns its answer. The connection
/// is read-only when `read_only` is set.
async fn seed_connection(
    state: &ApiState,
    key: &str,
    url: &str,
    name: &str,
    read_only: bool,
) -> Value {
    let mut body = support::live_connection_body(&support::pg_target(url), name);
    body["readOnly"] = json!(read_only);
    let (status, _, reply) = send(
        state,
        Method::POST,
        "/api/connections",
        &authed(key),
        Some(&body.to_string()),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{name}: {}",
        support::text_body(&reply)
    );
    json_body(&reply)
}

/// Sets every field of `changes` on `base`, which is a JSON object.
fn overlay(mut base: Value, changes: Value) -> Value {
    base.as_object_mut()
        .expect("a JSON object")
        .extend(changes.as_object().expect("a JSON object").clone());
    base
}

/// The JSON object `value` without its member `field`.
fn drop_field(mut value: Value, field: &str) -> Value {
    value
        .as_object_mut()
        .expect("a JSON object")
        .remove(field)
        .unwrap_or_else(|| panic!("no field {field}"));
    value
}

/// A complete draft for the create database route. `changes` replaces the fields it names.
fn database_draft(name: &str, changes: Value) -> Value {
    overlay(
        json!({
            "name": name,
            "owner": null,
            "template": null,
            "encoding": null,
            "localeProvider": null,
            "locale": null,
            "lcCollate": null,
            "lcCtype": null,
            "icuLocale": null,
            "icuRules": null,
            "builtinLocale": null,
            "collationVersion": null,
            "tablespace": null,
            "strategy": null,
            "allowConnections": true,
            "connectionLimit": null,
            "isTemplate": false,
            "oid": null,
            "comment": null,
            "settings": [],
        }),
        changes,
    )
}

/// A complete desired state for the alter database route, with `owner` as the owner. `changes`
/// replaces the fields it names.
fn database_desired(name: &str, owner: &str, changes: Value) -> Value {
    overlay(
        json!({
            "name": name,
            "owner": owner,
            "comment": null,
            "connectionLimit": null,
            "allowConnections": true,
            "settings": [],
        }),
        changes,
    )
}

/// A complete draft for the create role route. `changes` replaces the fields it names.
fn role_draft(name: &str, changes: Value) -> Value {
    overlay(
        json!({
            "name": name,
            "canLogin": false,
            "password": null,
            "superuser": false,
            "createDb": false,
            "createRole": false,
            "inherit": true,
            "replication": false,
            "bypassRls": false,
            "connectionLimit": null,
            "validUntil": null,
            "memberOf": [],
            "comment": null,
            "settings": [],
        }),
        changes,
    )
}
