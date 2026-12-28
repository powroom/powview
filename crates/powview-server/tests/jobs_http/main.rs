//! In-process checks of the job and transfer routes: the jobs panel, the database
//! export job, the restore upload and the table export.
//!
//! Every server uses its own temp data dir. The tool paths (`POWVIEW_PG_DUMP`,
//! `POWVIEW_PG_BIN`) go into the server configuration.

#[path = "../support/mod.rs"]
mod support;

mod dropped;
mod export;
mod restore;
mod shapes;
mod table;

use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{Method, Request, StatusCode, header};
use http_body::Frame;
use http_body_util::BodyExt;
use powview_core::auth::file::AuthFile;
use powview_core::connections::types::{
    AiAccess, ConnectionColor, ConnectionConfig, SshAuth, SshSettings, SslMode,
};
use powview_core::transfer::jobs::{Job, JobStatus, is_active_job};
use powview_server::{ApiState, build_router};
use serde_json::{Value, json};
use support::program::write_script;
use support::requests::{self, send_bytes as send};
use support::seed::{seed_auth, state_with_auth};
use support::{
    PASSWORD, TestDir, header, json_body, keys, local_key, pg_target, seed_live_connection,
};
use tower::ServiceExt;

/// Seeds an admin (and optionally an API token) and builds the state with the default config.
async fn state_auth(dir: &TestDir, with_token: bool) -> (ApiState, AuthFile, Option<String>) {
    state_with_auth(dir, with_token, |_| {}).await
}

fn error_code(body: &[u8]) -> String {
    requests::error_code(body).expect("an error code")
}

fn connection(id: &str, name: &str, read_only: bool) -> ConnectionConfig {
    ConnectionConfig {
        id: id.to_owned(),
        name: name.to_owned(),
        color: ConnectionColor::Blue,
        host: "127.0.0.1".to_owned(),
        port: 59_999,
        database: "shop".to_owned(),
        user: "demo".to_owned(),
        password: None,
        password_env: None,
        ssl: SslMode::Disable,
        read_only,
        production: false,
        ai_access: AiAccess::Off,
        ssh: None,
        managed: false,
        created_at: "2026-01-01T00:00:00.000Z".parse().expect("a time"),
        last_used_at: None,
    }
}

/// Saves a connection to the test database and returns its id. Call this after `write_connections`,
/// which replaces the whole file.
async fn save_live_connection(dir: &TestDir, url: &str) -> String {
    seed_live_connection(dir, url, "Live test server", AiAccess::Off)
        .await
        .id
}

/// A connection whose SSH tunnel fails before any socket is opened, so a
/// request that uses it fails at once and does not wait for a connect timeout.
fn connection_with_missing_ssh(id: &str) -> ConnectionConfig {
    let mut connection = connection(id, "SSH without a password", false);
    connection.ssh = Some(SshSettings {
        host: "127.0.0.1".to_owned(),
        port: 22,
        user: "demo".to_owned(),
        auth: SshAuth::Password,
        password: None,
        private_key: None,
        passphrase: None,
        host_key: None,
        password_env: None,
        private_key_env: None,
        private_key_file: None,
        passphrase_env: None,
    });
    connection
}

fn write_connections(dir: &TestDir, connections: &[ConnectionConfig]) {
    let file = json!({
        "version": 1,
        "connections": connections,
    });
    std::fs::write(
        dir.path().join("connections.json"),
        serde_json::to_vec(&file).expect("connections serialize"),
    )
    .expect("connections write");
}

fn error_message(body: &[u8]) -> String {
    json_body(body)["error"]["message"]
        .as_str()
        .expect("an error message")
        .to_owned()
}

/// Asserts which keys a JSON object has. Their order is not part of the contract.
fn assert_keys(value: &Value, expected: &[&str]) {
    let mut actual = keys(value);
    actual.sort_unstable();
    let mut expected = expected.to_vec();
    expected.sort_unstable();
    assert_eq!(actual, expected);
}

fn job_summary(json: &Value) -> &Value {
    &json["job"]
}

async fn wait_for(
    state: &ApiState,
    id: &str,
    done: impl Fn(&Job) -> bool,
    timeout: Duration,
) -> Job {
    let started = std::time::Instant::now();
    loop {
        let job = state.jobs().get(id).expect("the job exists");
        if done(&job) {
            return job;
        }
        assert!(
            started.elapsed() < timeout,
            "the job stayed {:?}: {job:?}",
            job.status
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn bearer(token: &str) -> String {
    format!("Bearer {token}")
}

/// Waits until no job the store lists is still queued, uploading or running. Panics with the
/// statuses that remain when the time runs out.
async fn wait_until_settled(state: &ApiState, timeout: Duration) {
    let started = std::time::Instant::now();
    loop {
        let active: Vec<String> = state
            .jobs()
            .list()
            .iter()
            .filter(|job| is_active_job(job.status))
            .map(|job| format!("{} {:?}", job.id, job.status))
            .collect();
        if active.is_empty() {
            return;
        }
        assert!(started.elapsed() < timeout, "jobs never ended: {active:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Sends `request` again and again and drops it a little later each time, `step` more than the time
/// before, until it is answered in time. Panics when no answer comes within 30 seconds.
async fn drop_later_each_time<T>(step: Duration, request: impl AsyncFn() -> T) {
    let started = std::time::Instant::now();
    for count in 0_u32.. {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the request was never answered"
        );
        if tokio::time::timeout(step * count, request()).await.is_ok() {
            return;
        }
    }
}
