//! The UI "Test connection" flow: draft → optional tunnel → one client.
//!
//! ```text
//! docker run -d --name p2a-pg -p 127.0.0.1:55433:5432 \
//!   -e POSTGRES_USER=demo -e POSTGRES_PASSWORD=demo -e POSTGRES_DB=shop postgres:17-alpine
//! cargo test -p powview-core --test draft_flow -- --ignored --nocapture
//! ```

use powview_core::draft::test_draft_connection;
use powview_core::secret::encrypt_secret;
use powview_core::tunnel::TunnelManager;
use powview_core::types::{
    AiAccess, ConnectionColor, ConnectionConfig, ConnectionInput, SshInputUpdate, SslMode,
};

fn address() -> (String, u16) {
    let raw =
        std::env::var("POWVIEW_TEST_PG_ADDR").unwrap_or_else(|_| "127.0.0.1:55433".to_owned());
    let (host, port) = raw.rsplit_once(':').expect("host:port");
    (host.to_owned(), port.parse().expect("port"))
}

fn input(password: Option<&str>) -> ConnectionInput {
    let (host, port) = address();
    ConnectionInput {
        name: "Draft test".to_owned(),
        color: ConnectionColor::Blue,
        host,
        port,
        database: "shop".to_owned(),
        user: "demo".to_owned(),
        password: password.map(str::to_owned),
        clear_password: false,
        ssl: SslMode::Disable,
        read_only: false,
        ai_access: None,
        production: None,
        ssh: SshInputUpdate::Keep,
    }
}

fn saved() -> ConnectionConfig {
    let (host, port) = address();
    ConnectionConfig {
        id: "draft-saved".to_owned(),
        name: "Saved".to_owned(),
        color: ConnectionColor::Blue,
        host,
        port,
        database: "shop".to_owned(),
        user: "demo".to_owned(),
        password: Some(encrypt_secret("demo").expect("encrypt")),
        password_env: None,
        ssl: SslMode::Disable,
        read_only: false,
        production: false,
        ai_access: AiAccess::Read,
        ssh: None,
        managed: None,
        created_at: String::new(),
        last_used_at: None,
    }
}

#[tokio::test]
#[ignore = "needs the p2a-pg fixture (see the module comment)"]
async fn a_typed_password_is_sealed_and_tested_without_saving() {
    // SAFETY: this test binary has one test.
    unsafe { std::env::set_var("POWVIEW_SECRET", "p2a-draft-secret-0123456789") };
    let manager = TunnelManager::new();
    let result = test_draft_connection(&manager, None, &input(Some("demo")), encrypt_secret).await;
    assert!(result.ok, "{result:?}");
    assert!(result.latency_ms.is_some());
    assert!(
        result
            .server_version
            .as_deref()
            .is_some_and(|version| version.starts_with("17."))
    );
    assert_eq!(result.host_key, None);
    assert_eq!(result.error, None);

    let wrong = test_draft_connection(&manager, None, &input(Some("wrong")), encrypt_secret).await;
    assert!(!wrong.ok);
    assert!(
        wrong
            .error
            .as_deref()
            .is_some_and(|error| error.contains("password authentication failed")),
        "{wrong:?}"
    );

    // Editing a saved connection keeps its stored password when nothing is
    // typed, and clearPassword removes it.
    let saved = saved();
    let kept = test_draft_connection(&manager, Some(&saved), &input(None), encrypt_secret).await;
    assert!(kept.ok, "{kept:?}");
    let cleared = test_draft_connection(
        &manager,
        Some(&saved),
        &ConnectionInput {
            clear_password: true,
            ..input(None)
        },
        encrypt_secret,
    )
    .await;
    assert!(!cleared.ok);
    manager.close_all().await;
}
