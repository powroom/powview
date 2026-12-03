//! TLS modes against a PostgreSQL fixture with a test CA.
//!
//! The server certificate has `SAN DNS:postgres,DNS:localhost,IP:127.0.0.1`.
//! Start it with:
//!
//! ```text
//! docker run -d --name p2a-tls-pg -p 127.0.0.1:55436:5432 \
//!   -e POSTGRES_USER=demo -e POSTGRES_PASSWORD=demo -e POSTGRES_DB=shop \
//!   -v /tmp/p2a-tls:/certs:ro postgres:17-alpine \
//!   postgres -c ssl=on -c ssl_cert_file=/certs/server.crt \
//!     -c ssl_key_file=/certs/server.key -c ssl_ca_file=/certs/ca.crt
//! POWVIEW_TEST_TLS_ROOT_CERT=/tmp/p2a-tls/ca.crt \
//!   cargo test -p powview-core --test tls_postgres -- --ignored --nocapture
//! ```
//!
//! `PGSSLROOTCERT` supplies the extra trust anchor to sqlx's rustls store, the
//! same way the test CA would be trusted by Node's certificate store.

use powview_core::pool::{PoolRegistry, client_config, test_connection};
use powview_core::tunnel::TunnelEndpoint;
use powview_core::types::{AiAccess, ConnectionColor, ConnectionConfig, SslMode};

fn address() -> (String, u16) {
    let raw =
        std::env::var("POWVIEW_TEST_TLS_ADDR").unwrap_or_else(|_| "127.0.0.1:55436".to_owned());
    let (host, port) = raw.rsplit_once(':').expect("host:port");
    (host.to_owned(), port.parse().expect("port"))
}

fn connection(mode: SslMode, host: Option<&str>) -> ConnectionConfig {
    let (default_host, port) = address();
    ConnectionConfig {
        id: "p2a-tls".to_owned(),
        name: "TLS test".to_owned(),
        color: ConnectionColor::Blue,
        host: host.unwrap_or(&default_host).to_owned(),
        port,
        database: "shop".to_owned(),
        user: "demo".to_owned(),
        password: None,
        password_env: Some("P2A_PG_PASSWORD".to_owned()),
        ssl: mode,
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
#[ignore = "needs the p2a TLS PostgreSQL fixture (see the module comment)"]
async fn require_encrypts_without_checking_the_certificate() {
    // SAFETY: this test binary has one test.
    unsafe { std::env::set_var("P2A_PG_PASSWORD", "demo") };
    let config = client_config(&connection(SslMode::Require, None), None, None).expect("config");
    let result = test_connection(&config).await.expect("require connection");
    assert!(result.server_version.starts_with("17."));
}

#[tokio::test]
#[ignore = "needs the p2a TLS PostgreSQL fixture (see the module comment)"]
async fn verify_full_checks_certificate_and_hostname() {
    let root = std::env::var("POWVIEW_TEST_TLS_ROOT_CERT")
        .unwrap_or_else(|_| "/tmp/p2a-tls/ca.crt".to_owned());
    // SAFETY: this test binary has one test; sqlx reads this at
    // PgConnectOptions::new() to add the test CA.
    unsafe {
        std::env::set_var("P2A_PG_PASSWORD", "demo");
        std::env::set_var("PGSSLROOTCERT", root);
    }
    let (host, port) = address();
    let direct = client_config(&connection(SslMode::VerifyFull, None), None, None).expect("config");
    let result = test_connection(&direct).await.expect("verified connection");
    assert!(result.server_version.starts_with("17."));

    // The same socket address with a host the certificate is not valid for
    // must fail. `hostaddr` keeps the real name as the TLS server name.
    let wrong = connection(SslMode::VerifyFull, Some("not-in-cert.example"));
    let config = client_config(
        &wrong,
        None,
        Some(TunnelEndpoint {
            host: "127.0.0.1",
            port,
        }),
    )
    .expect("config");
    let error = test_connection(&config).await.expect_err("name mismatch");
    assert!(
        error.message.to_lowercase().contains("certificate")
            || error.message.to_lowercase().contains("name"),
        "unexpected TLS error: {}",
        error.message
    );

    // The real loopback address is in the certificate and still verifies when
    // the connection goes through the `hostaddr` path.
    let real = connection(SslMode::VerifyFull, Some(&host));
    let config = client_config(
        &real,
        None,
        Some(TunnelEndpoint {
            host: "127.0.0.1",
            port,
        }),
    )
    .expect("config");
    let result = test_connection(&config)
        .await
        .expect("verified hostaddr connection");
    assert!(result.server_version.starts_with("17."));

    // The pool registry uses the same options and keeps TLS on its connections.
    let registry = PoolRegistry::new();
    let pooled = registry
        .pool_for_connection(&real, None)
        .await
        .expect("TLS pool");
    let tls: bool = sqlx::query_scalar("SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()")
        .fetch_one(pooled.pool())
        .await
        .expect("pool ssl state");
    assert!(tls, "the pooled connection was not TLS");
    registry.close_pools(&real.id).await;
}
