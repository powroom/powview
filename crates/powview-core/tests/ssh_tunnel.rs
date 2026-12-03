//! SSH tunnel integration against the Spike C fixture.
//!
//! ```text
//! docker compose -p p2a-ssh \
//!   -f crates/powview-server/tests/fixtures/ssh-spike/compose.yaml up -d --build
//! docker compose -p p2a-ssh -f crates/powview-server/tests/fixtures/ssh-spike/compose.yaml \
//!   exec sshd ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub
//! POWVIEW_TEST_SSH_ADDR=127.0.0.1:2222 \
//! POWVIEW_TEST_SSH_HOST_KEY=SHA256:... \
//! cargo test -p powview-core --test ssh_tunnel -- --ignored --nocapture
//! ```
//!
//! The key test additionally needs `POWVIEW_TEST_SSH_KEY_FILE` pointing at a
//! key whose public half is in the fixture's `tunnel` authorized_keys. When the
//! variable is absent the test prints a skip message.

use std::time::Duration;

use powview_core::pool::client_config;
use powview_core::tunnel::{TunnelManager, TunnelTiming};
use powview_core::types::{
    AiAccess, ConnectionColor, ConnectionConfig, SshAuth, SshSettings, SslMode,
};
use sqlx::Connection;

fn ssh_address() -> (String, u16) {
    let raw =
        std::env::var("POWVIEW_TEST_SSH_ADDR").unwrap_or_else(|_| "127.0.0.1:2222".to_owned());
    let (host, port) = raw.rsplit_once(':').expect("host:port");
    (host.to_owned(), port.parse().expect("port"))
}

fn host_key() -> String {
    std::env::var("POWVIEW_TEST_SSH_HOST_KEY")
        .expect("POWVIEW_TEST_SSH_HOST_KEY must be set to the fixture fingerprint")
}

fn ssh_settings(password_env: &str) -> SshSettings {
    let (host, port) = ssh_address();
    SshSettings {
        host,
        port,
        user: "tunnel".to_owned(),
        auth: SshAuth::Password,
        password: None,
        private_key: None,
        passphrase: None,
        host_key: Some(host_key()),
        password_env: Some(password_env.to_owned()),
        private_key_env: None,
        private_key_file: None,
        passphrase_env: None,
    }
}

fn connection() -> ConnectionConfig {
    let (host, port) = ssh_address();
    ConnectionConfig {
        id: "p2a-ssh".to_owned(),
        name: "SSH test".to_owned(),
        color: ConnectionColor::Blue,
        host: "postgres".to_owned(),
        port: 5432,
        database: "shop".to_owned(),
        user: "demo".to_owned(),
        password: None,
        password_env: Some("P2A_PG_PASSWORD".to_owned()),
        ssl: SslMode::Disable,
        read_only: false,
        production: false,
        ai_access: AiAccess::Read,
        ssh: Some(SshSettings {
            host: host.clone(),
            port,
            ..ssh_settings("P2A_SSH_PASSWORD")
        }),
        managed: None,
        created_at: String::new(),
        last_used_at: None,
    }
}

#[tokio::test]
#[ignore = "needs the sshd + postgres fixture (see the module comment)"]
async fn password_tunnel_reaches_postgres_and_pins_the_host_key() {
    // SAFETY: this test binary has one test, so no other test reads the
    // environment concurrently.
    unsafe {
        std::env::set_var("P2A_SSH_PASSWORD", "spike-password");
        std::env::set_var("P2A_PG_PASSWORD", "demo");
    }
    let manager = TunnelManager::new();
    let tunnel = manager
        .test_tunnel(&ssh_settings("P2A_SSH_PASSWORD"), "postgres", 5432, "test")
        .await
        .expect("test tunnel");
    assert_eq!(tunnel.host_key, host_key());

    let config = client_config(&connection(), None, Some(tunnel.endpoint)).expect("config");
    let mut client = sqlx::PgConnection::connect_with(&config.options)
        .await
        .expect("database through tunnel");
    let database: String = sqlx::query_scalar("SELECT current_database()::text")
        .fetch_one(&mut client)
        .await
        .expect("query through tunnel");
    assert_eq!(database, "shop");
    let _ = client.close().await;
    tunnel.close();
    manager.close_all().await;

    // A wrong pin is rejected with the reference's message and the actual key.
    let mut wrong = ssh_settings("P2A_SSH_PASSWORD");
    let expected = "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_owned();
    wrong.host_key = Some(expected.clone());
    let error = manager
        .test_tunnel(&wrong, "postgres", 5432, "test")
        .await
        .expect_err("wrong pin");
    let text = error.to_string();
    assert!(text.starts_with(&format!(
        "The SSH server's host key changed (expected {expected}, got SHA256:"
    )));
    assert!(text.ends_with("). If this is expected, remove and add the SSH settings again."));

    // Without a pin the observed key is returned for the user to check.
    let mut unpinned = ssh_settings("P2A_SSH_PASSWORD");
    unpinned.host_key = None;
    let tunnel = manager
        .test_tunnel(&unpinned, "postgres", 5432, "test")
        .await
        .expect("unpinned tunnel");
    assert_eq!(tunnel.host_key, host_key());

    // Wrong credentials use the authentication message.
    let mut bad_password = ssh_settings("P2A_SSH_PASSWORD");
    // SAFETY: same test process; a different variable name than the good one.
    unsafe { std::env::set_var("P2A_SSH_BAD_PASSWORD", "wrong") };
    bad_password.password_env = Some("P2A_SSH_BAD_PASSWORD".to_owned());
    let error = manager
        .test_tunnel(&bad_password, "postgres", 5432, "test")
        .await
        .expect_err("bad password");
    assert_eq!(
        error.to_string(),
        format!(
            "SSH login failed for tunnel@{}. Check the user, password or key.",
            bad_password.host
        )
    );
}

#[tokio::test]
#[ignore = "needs the sshd + postgres fixture (see the module comment)"]
async fn tunnels_are_reused_idled_and_closed() {
    // SAFETY: this test binary shares no environment mutation with other tests.
    unsafe { std::env::set_var("P2A_SSH_PASSWORD", "spike-password") };
    let manager = TunnelManager::with_timing(TunnelTiming {
        idle: Duration::from_millis(150),
        ..TunnelTiming::default()
    });
    let mut conn = connection();
    // Managed connections never write the host key to the store.
    conn.managed = Some(true);
    let first = manager.ensure_tunnel(&conn).await.expect("first tunnel");
    assert!(manager.tunnel_open(&conn.id));
    let second = manager.ensure_tunnel(&conn).await.expect("reuse");
    assert_eq!(first, second);

    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        !manager.tunnel_open(&conn.id),
        "the idle SSH session stayed open"
    );

    let reopened = manager.ensure_tunnel(&conn).await.expect("reconnect");
    assert_eq!(first, reopened);
    assert!(manager.tunnel_open(&conn.id));
    manager.close_tunnel(&conn.id).await;
    assert!(!manager.tunnel_open(&conn.id));

    // A tunnel that was never started is not open.
    assert!(!manager.tunnel_open("missing"));
    manager.close_all().await;
}

#[tokio::test]
#[ignore = "needs the sshd + postgres fixture (see the module comment)"]
async fn the_first_host_key_is_remembered_for_a_saved_connection() {
    // SAFETY: this test binary sets its own variables; it is ignored by default.
    unsafe {
        std::env::set_var("P2A_SSH_PASSWORD", "spike-password");
    }
    let dir = std::env::temp_dir().join(format!("p2a-host-key-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("data dir");
    // SAFETY: this test owns the data directory variable.
    unsafe { std::env::set_var("POWVIEW_DATA_DIR", &dir) };
    let mut conn = connection();
    if let Some(ssh) = conn.ssh.as_mut() {
        ssh.host_key = None;
    }
    let stored = serde_json::json!({
        "version": 1,
        "connections": [conn],
    });
    std::fs::write(
        dir.join("connections.json"),
        serde_json::to_string_pretty(&stored).expect("json"),
    )
    .expect("store file");

    let manager = TunnelManager::new();
    manager.ensure_tunnel(&conn).await.expect("tunnel");
    let mut remembered = None;
    for _ in 0..100 {
        if let Ok(saved) = powview_core::store::get_connection(&conn.id)
            && let Some(ssh) = saved.ssh
            && let Some(host_key) = ssh.host_key
        {
            remembered = Some(host_key);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(remembered.as_deref(), Some(host_key().as_str()));
    manager.close_all().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
#[ignore = "needs POWVIEW_TEST_SSH_KEY_FILE and the fixture"]
async fn key_file_authentication_reaches_postgres() {
    let key_file = match std::env::var("POWVIEW_TEST_SSH_KEY_FILE") {
        Ok(file) => file,
        Err(_) => {
            eprintln!("skipping key test: POWVIEW_TEST_SSH_KEY_FILE is not set");
            return;
        }
    };
    // SAFETY: this test binary has one test.
    unsafe { std::env::set_var("P2A_PG_PASSWORD", "demo") };
    let manager = TunnelManager::new();
    let mut ssh = ssh_settings("unused");
    ssh.auth = SshAuth::Key;
    ssh.password_env = None;
    ssh.private_key_file = Some(key_file);
    if std::env::var("POWVIEW_TEST_SSH_KEY_PASSPHRASE").is_ok() {
        ssh.passphrase_env = Some("POWVIEW_TEST_SSH_KEY_PASSPHRASE".to_owned());
    }
    let tunnel = manager
        .test_tunnel(&ssh, "postgres", 5432, "test")
        .await
        .expect("key tunnel");
    let config = client_config(&connection(), None, Some(tunnel.endpoint)).expect("config");
    let mut client = sqlx::PgConnection::connect_with(&config.options)
        .await
        .expect("database through key tunnel");
    let database: String = sqlx::query_scalar("SELECT current_database()::text")
        .fetch_one(&mut client)
        .await
        .expect("query through key tunnel");
    assert_eq!(database, "shop");
    let _ = client.close().await;
    tunnel.close();
    manager.close_all().await;
}

#[tokio::test]
#[ignore = "needs the sshd + postgres fixture (see the module comment)"]
async fn resolve_messages_are_returned_before_connecting() {
    let manager = TunnelManager::new();
    let mut ssh = ssh_settings("P2A_SSH_MISSING_FOR_SURE");
    // SAFETY: unique variable for this test.
    unsafe { std::env::remove_var("P2A_SSH_MISSING_FOR_SURE") };
    let error = manager
        .test_tunnel(&ssh, "postgres", 5432, "test")
        .await
        .expect_err("env missing");
    assert_eq!(
        error.to_string(),
        "The SSH password is not set. Set the environment variable P2A_SSH_MISSING_FOR_SURE."
    );

    ssh.host_key = None;
    ssh.password_env = None;
    let error = manager
        .test_tunnel(&ssh, "postgres", 5432, "test")
        .await
        .expect_err("password missing");
    assert_eq!(
        error.to_string(),
        "The SSH password is missing. Enter it in the connection settings."
    );
}

#[tokio::test]
#[ignore = "needs the sshd + postgres fixture (see the module comment)"]
async fn stored_encrypted_password_is_decrypted_and_used() {
    // SAFETY: only this test in the binary touches POWVIEW_SECRET.
    unsafe { std::env::set_var("POWVIEW_SECRET", "0123456789abcdef-test-only") };
    let sealed =
        powview_core::secret::encrypt_secret("spike-password").expect("seal test password");
    let mut ssh = ssh_settings("unused");
    ssh.password_env = None;
    ssh.password = Some(sealed);
    let manager = TunnelManager::new();
    let tunnel = manager
        .test_tunnel(&ssh, "postgres", 5432, "test")
        .await
        .expect("tunnel with stored password");
    assert_eq!(tunnel.host_key, host_key());
    tunnel.close();
    manager.close_all().await;
    // SAFETY: same variable, restored so no other test can see it.
    unsafe { std::env::remove_var("POWVIEW_SECRET") };
}
