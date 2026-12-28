//! In-process checks of the `/api/v1` operations.
//!
//! The modules follow the subjects of the API: the credentials, the routes and paths, the
//! connections, their access rules, the queries and the audit log, the tokens, the live
//! PostgreSQL, the request bodies and the OpenAPI document. Every test builds its server state
//! from its own temp data folder.

#[path = "../support/mod.rs"]
mod support;

mod access;
mod connections;
mod credentials;
mod live;
mod openapi;
mod paths;
mod queries;
mod requests;
mod routing;
mod tokens;

use axum::http::{Method, StatusCode, header};
use powview_core::auth::audit::AuditAccess;
use powview_core::auth::file::{TokenConnections, TokenScope};
use powview_core::config::DataSettings;
use powview_core::connections::store::ConnectionStore;
use powview_core::connections::types::{AiAccess, ConnectionColor, ConnectionInput, SslMode};
use powview_server::{ApiState, ServerConfig};
use serde_json::{Value, json};
use support::{
    LOCALHOST, PASSWORD, TestDir, auth_file_with_admin, create_token, free_port, header, json_body,
    keys, local_key, save_auth, send, state,
};

const SESSION_COOKIE: &str = "powview_session";

fn text(value: &Value) -> String {
    serde_json::to_string(value).expect("serializes")
}

async fn seed_connection(
    dir: &TestDir,
    input: ConnectionInput,
) -> powview_core::connections::types::ConnectionConfig {
    let settings = DataSettings::in_dir(dir.path().to_owned());
    ConnectionStore::new(settings)
        .create(input)
        .await
        .expect("connection creates")
}

fn connection_input(name: &str, ai: AiAccess, read_only: bool) -> ConnectionInput {
    ConnectionInput {
        name: name.to_owned(),
        color: ConnectionColor::Blue,
        host: "127.0.0.1".to_owned(),
        port: free_port(),
        database: "shop".to_owned(),
        user: "demo".to_owned(),
        password: None,
        clear_password: false,
        ssl: SslMode::Disable,
        read_only,
        ai_access: Some(ai),
        production: Some(false),
        ssh: powview_core::connections::types::SshInputUpdate::Keep,
    }
}

/// A fixed store file, so the list bodies can be compared as a whole. The managed connection takes
/// its password from `PATH`, a variable that every test process has.
fn seed_fixed_store(dir: &TestDir) {
    let store = json!({
        "version": 1,
        "connections": [
            {
                "id": "prod",
                "name": "app @ db.invalid",
                "color": "neutral",
                "host": "db.invalid",
                "port": 5432,
                "database": "app",
                "user": "app_ro",
                "passwordEnv": "PATH",
                "ssl": "disable",
                "readOnly": true,
                "production": false,
                "aiAccess": "read",
                "managed": true,
                "createdAt": "2026-01-02T03:04:05.678Z"
            },
            {
                "id": "c0000001",
                "name": "Seeded",
                "color": "blue",
                "host": "db.example",
                "port": 5432,
                "database": "app",
                "user": "ann",
                "ssl": "disable",
                "readOnly": false,
                "production": false,
                "aiAccess": "write",
                "createdAt": "2026-01-02T03:04:05.678Z"
            }
        ]
    });
    std::fs::write(
        dir.path().join("connections.json"),
        serde_json::to_vec_pretty(&store).expect("serializes"),
    )
    .expect("store writes");
    std::fs::write(
        dir.path().join("powview.yaml"),
        "connections:\n  - id: prod\n    url: postgres://app_ro@db.invalid:5432/app\n    password_env: PATH\n    read_only: true\n",
    )
    .expect("yaml writes");
}

const SEEDED_USER_LIST: &str = concat!(
    "[{\"id\":\"prod\",\"name\":\"app @ db.invalid\",\"color\":\"neutral\",\"host\":\"db.invalid\",",
    "\"port\":5432,\"database\":\"app\",\"user\":\"app_ro\",\"ssl\":\"disable\",\"readOnly\":true,",
    "\"production\":false,\"aiAccess\":\"read\",\"managed\":true,",
    "\"createdAt\":\"2026-01-02T03:04:05.678Z\",\"hasPassword\":true,\"access\":\"read\"},",
    "{\"id\":\"c0000001\",\"name\":\"Seeded\",\"color\":\"blue\",\"host\":\"db.example\",\"port\":5432,",
    "\"database\":\"app\",\"user\":\"ann\",\"ssl\":\"disable\",\"readOnly\":false,\"production\":false,",
    "\"aiAccess\":\"write\",\"createdAt\":\"2026-01-02T03:04:05.678Z\",\"managed\":false,",
    "\"hasPassword\":false,\"access\":\"write\"}]"
);

const SEEDED_READ_LIST: &str = concat!(
    "[{\"id\":\"c0000001\",\"name\":\"Seeded\",\"color\":\"blue\",\"host\":\"db.example\",\"port\":5432,",
    "\"database\":\"app\",\"user\":\"ann\",\"ssl\":\"disable\",\"readOnly\":false,\"production\":false,",
    "\"aiAccess\":\"write\",\"createdAt\":\"2026-01-02T03:04:05.678Z\",\"managed\":false,",
    "\"hasPassword\":false,\"access\":\"read\"}]"
);

const UNAUTHENTICATED: &str = "{\"error\":{\"code\":\"unauthenticated\",\"message\":\"Sign in, or send a valid API token or the local key.\"}}";
