//! End-to-end: PostgreSQL behind SSH with `verify-full` TLS.
//!
//! The database is only reachable through the Spike C SSH fixture, and its
//! certificate is valid for the real database host (`p2a-tls-pg`), not for the
//! tunnel's loopback port. A successful verified query proves the tunnel keeps
//! the real host as the TLS server name.
//!
//! ```text
//! docker run -d --name p2a-tls-pg --network p2a-ssh_default \
//!   -e POSTGRES_USER=demo -e POSTGRES_PASSWORD=demo -e POSTGRES_DB=shop \
//!   -v /tmp/p2a-tls2:/certs:ro postgres:17-alpine \
//!   postgres -c ssl=on -c ssl_cert_file=/certs/server.crt \
//!     -c ssl_key_file=/certs/server.key -c ssl_ca_file=/certs/ca.crt
//! POWVIEW_TEST_SSH_HOST_KEY=... POWVIEW_TEST_TLS_DB_HOST=p2a-tls-pg \
//! POWVIEW_TEST_TLS_ROOT_CERT=/tmp/p2a-tls2/ca.crt \
//!   cargo test -p powview-core --test tunnel_tls -- --ignored --nocapture
//! ```

use powview_core::pool::client_config;
use powview_core::tunnel::TunnelManager;
use powview_core::types::{
    AiAccess, ConnectionColor, ConnectionConfig, SshAuth, SshSettings, SslMode,
};
use sqlx::Connection;

fn ssh_address() -> (String, u16) {
    let raw =
        std::env::var("POWVIEW_TEST_SSH_ADDR").unwrap_or_else(|_| "127.0.0.1:2223".to_owned());
    let (host, port) = raw.rsplit_once(':').expect("host:port");
    (host.to_owned(), port.parse().expect("port"))
}

#[tokio::test]
#[ignore = "needs the sshd + TLS postgres fixtures (see the module comment)"]
async fn verify_full_through_ssh_uses_the_real_database_name() {
    let db_host =
        std::env::var("POWVIEW_TEST_TLS_DB_HOST").unwrap_or_else(|_| "p2a-tls-pg".to_owned());
    let root = std::env::var("POWVIEW_TEST_TLS_ROOT_CERT")
        .unwrap_or_else(|_| "/tmp/p2a-tls2/ca.crt".to_owned());
    // SAFETY: this test binary has one test, so no concurrent environment reads.
    unsafe {
        std::env::set_var("P2A_PG_PASSWORD", "demo");
        std::env::set_var("P2A_SSH_PASSWORD", "spike-password");
        std::env::set_var("PGSSLROOTCERT", root);
    }
    let (host, port) = ssh_address();
    let ssh = SshSettings {
        host,
        port,
        user: "tunnel".to_owned(),
        auth: SshAuth::Password,
        password: None,
        private_key: None,
        passphrase: None,
        host_key: Some(
            std::env::var("POWVIEW_TEST_SSH_HOST_KEY")
                .expect("POWVIEW_TEST_SSH_HOST_KEY must be set"),
        ),
        password_env: Some("P2A_SSH_PASSWORD".to_owned()),
        private_key_env: None,
        private_key_file: None,
        passphrase_env: None,
    };
    let manager = TunnelManager::new();
    let tunnel = manager
        .test_tunnel(&ssh, &db_host, 5432, "tls test")
        .await
        .expect("tunnel to TLS postgres");
    let connection = ConnectionConfig {
        id: "p2a-tunnel-tls".to_owned(),
        name: "Tunnel TLS".to_owned(),
        color: ConnectionColor::Blue,
        host: db_host,
        port: 5432,
        database: "shop".to_owned(),
        user: "demo".to_owned(),
        password: None,
        password_env: Some("P2A_PG_PASSWORD".to_owned()),
        ssl: SslMode::VerifyFull,
        read_only: false,
        production: false,
        ai_access: AiAccess::Read,
        ssh: None,
        managed: None,
        created_at: String::new(),
        last_used_at: None,
    };
    let config = client_config(&connection, None, Some(tunnel.endpoint)).expect("config");
    let mut client = sqlx::PgConnection::connect_with(&config.options)
        .await
        .expect("verified TLS through SSH");
    let database: String = sqlx::query_scalar("SELECT current_database()::text")
        .fetch_one(&mut client)
        .await
        .expect("database");
    assert_eq!(database, "shop");
    let tls: bool = sqlx::query_scalar("SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()")
        .fetch_one(&mut client)
        .await
        .expect("ssl state");
    assert!(tls, "the tunneled connection was not TLS");
    let _ = client.close().await;
    tunnel.close();
    manager.close_all().await;
}
