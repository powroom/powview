//! Spike C: open a PostgreSQL connection through an SSH `direct-tcpip` channel
//! with russh, and pin the SSH host key.
//!
//! The test starts a local TCP listener and forwards it into the SSH channel,
//! which is the shape `src/server/tunnel.server.ts` uses: a PostgreSQL client
//! connects to `127.0.0.1:<port>` and never learns about SSH.
//!
//! The server side is `fixtures/ssh-spike/compose.yaml`: PostgreSQL is not
//! published on the host, only the bastion is, so a successful query proves the
//! bytes travelled through the SSH channel.
//!
//! ```text
//! docker compose -f crates/powview-server/tests/fixtures/ssh-spike/compose.yaml up -d --build
//! docker compose -f crates/powview-server/tests/fixtures/ssh-spike/compose.yaml \
//!   exec sshd ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub
//!
//! POWVIEW_SPIKE_SSH_ADDR=127.0.0.1:2222 \
//! POWVIEW_SPIKE_SSH_USER=tunnel \
//! POWVIEW_SPIKE_SSH_PASSWORD=spike-password \
//! POWVIEW_SPIKE_SSH_HOST_KEY=SHA256:XZYxFJD8DDYUOREozotsQhcHVK8mLvjO6mplqOMI+bk \
//! POWVIEW_SPIKE_SSH_DB=postgres:5432 \
//! POWVIEW_SPIKE_PG_USER=demo POWVIEW_SPIKE_PG_PASSWORD=demo POWVIEW_SPIKE_PG_DATABASE=shop \
//!   cargo test --test spike_ssh_tunnel -- --ignored --nocapture
//! ```

use std::sync::{Arc, Mutex};
use std::time::Duration;

use russh::client::{self, Config, Handle, Handler};
use russh::keys::{HashAlg, PublicKeyOrCertificate};
use russh::{Channel, Disconnect};
use sqlx::postgres::{PgConnectOptions, PgConnection};
use sqlx::{Connection, Row};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

/// Environment-driven fixture settings.
struct SpikeConfig {
    ssh_addr: String,
    ssh_user: String,
    ssh_password: String,
    /// The expected OpenSSH fingerprint, `SHA256:<base64 without padding>`.
    host_key: String,
    /// Database address as resolved by the SSH server, e.g. `postgres:5432`.
    db_addr: String,
    db_user: String,
    db_password: String,
    db_name: String,
}

fn required(name: &str) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    std::env::var(name)
        .map_err(|_| format!("{name} must be set (see docs/compatibility.md)").into())
}

impl SpikeConfig {
    fn from_env() -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Self {
            ssh_addr: required("POWVIEW_SPIKE_SSH_ADDR")?,
            ssh_user: required("POWVIEW_SPIKE_SSH_USER")?,
            ssh_password: required("POWVIEW_SPIKE_SSH_PASSWORD")?,
            host_key: required("POWVIEW_SPIKE_SSH_HOST_KEY")?,
            db_addr: required("POWVIEW_SPIKE_SSH_DB")?,
            db_user: required("POWVIEW_SPIKE_PG_USER")?,
            db_password: required("POWVIEW_SPIKE_PG_PASSWORD")?,
            db_name: required("POWVIEW_SPIKE_PG_DATABASE")?,
        })
    }

    /// Splits `host:port`, rejecting anything the SSH channel cannot use.
    fn db_target(&self) -> Result<(String, u16), Box<dyn std::error::Error + Send + Sync>> {
        let (host, port) = self
            .db_addr
            .rsplit_once(':')
            .ok_or("POWVIEW_SPIKE_SSH_DB must be host:port")?;
        Ok((host.to_owned(), port.parse()?))
    }
}

/// Records the host key the server presented and enforces the pin.
///
/// `check_server_key` is russh's equivalent of ssh2's `hostVerifier`
/// (`src/server/tunnel.server.ts`): it is called during key exchange with the
/// key or certificate, before authentication.
struct HostKeyVerifier {
    pinned: Option<String>,
    observed: Arc<Mutex<Option<String>>>,
}

impl Handler for HostKeyVerifier {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        // Always SHA-256, like ssh2's `hostHash: 'sha256'`; the hash is not
        // taken from the negotiated key algorithm.
        let fingerprint = server_public_key
            .public_key()
            .fingerprint(HashAlg::Sha256)
            .to_string();
        *self
            .observed
            .lock()
            .expect("host key observation lock is not poisoned") = Some(fingerprint.clone());
        Ok(self
            .pinned
            .as_deref()
            .is_none_or(|pinned| pinned == fingerprint))
    }
}

/// Connects, authenticates and returns the session plus the observed host key.
async fn connect_ssh(
    config: &SpikeConfig,
    pinned: Option<String>,
) -> Result<(Handle<HostKeyVerifier>, String), Box<dyn std::error::Error + Send + Sync>> {
    let observed = Arc::new(Mutex::new(None));
    let handler = HostKeyVerifier {
        pinned,
        observed: Arc::clone(&observed),
    };
    // Keepalive mirrors the 15 s interval in tunnel.server.ts.
    let ssh_config = Config {
        keepalive_interval: Some(Duration::from_secs(15)),
        ..Config::default()
    };
    let mut session = client::connect(Arc::new(ssh_config), &config.ssh_addr, handler).await?;
    let auth = session
        .authenticate_password(&config.ssh_user, &config.ssh_password)
        .await?;
    if !auth.success() {
        return Err("SSH password authentication failed".into());
    }
    let fingerprint = observed
        .lock()
        .expect("host key observation lock is not poisoned")
        .clone()
        .ok_or("the SSH server did not present a host key")?;
    Ok((session, fingerprint))
}

/// Opens the SSH channel and forwards one local TCP connection into it.
async fn forward_once(listener: TcpListener, channel: Channel<client::Msg>) -> std::io::Result<()> {
    let (mut socket, _peer) = listener.accept().await?;
    let mut stream = channel.into_stream();
    tokio::io::copy_bidirectional(&mut socket, &mut stream).await?;
    Ok(())
}

/// Connects, tunnels, and runs one query through the channel.
async fn query_through_tunnel(
    config: &SpikeConfig,
) -> Result<(String, String), Box<dyn std::error::Error + Send + Sync>> {
    let (host, port) = config.db_target()?;
    let (session, fingerprint) = connect_ssh(config, Some(config.host_key.clone())).await?;

    let channel = session
        .channel_open_direct_tcpip(&host, u32::from(port), "127.0.0.1", 0)
        .await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let local_port = listener.local_addr()?.port();
    let forwarder: JoinHandle<std::io::Result<()>> = tokio::spawn(forward_once(listener, channel));

    let options = PgConnectOptions::new()
        .host("127.0.0.1")
        .port(local_port)
        .username(&config.db_user)
        .password(&config.db_password)
        .database(&config.db_name);
    let mut connection = PgConnection::connect_with(&options).await?;
    let row = sqlx::query("SELECT current_database()::text AS database, 1::int4 AS one")
        .fetch_one(&mut connection)
        .await?;
    let database: String = row.try_get("database")?;
    let one: i32 = row.try_get("one")?;
    if one != 1 {
        return Err(format!("the query through the tunnel returned {one}, expected 1").into());
    }
    connection.close().await?;

    tokio::time::timeout(Duration::from_secs(10), forwarder)
        .await
        .map_err(|_| "the local forwarder did not stop")???;
    session
        .disconnect(Disconnect::ByApplication, "spike complete", "")
        .await?;
    println!(
        "spike C: queried database {database:?} through ssh {} (host key {fingerprint}, local port {local_port})",
        config.ssh_addr
    );
    Ok((database, fingerprint))
}

#[tokio::test]
#[ignore = "spike C: needs the sshd + postgres fixture (see docs/compatibility.md)"]
async fn direct_tcpip_reaches_postgres_and_matches_the_pinned_host_key()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let config = SpikeConfig::from_env()?;
    let (database, fingerprint) = query_through_tunnel(&config).await?;
    assert_eq!(database, config.db_name);
    assert_eq!(fingerprint, config.host_key);
    Ok(())
}

#[tokio::test]
#[ignore = "spike C: needs the sshd + postgres fixture (see docs/compatibility.md)"]
async fn a_changed_host_key_is_rejected() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let config = SpikeConfig::from_env()?;
    // A syntactically valid SHA-256 fingerprint that is not the fixture's key.
    let wrong = "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_owned();
    match connect_ssh(&config, Some(wrong)).await {
        Ok(_) => Err("the client trusted the wrong host key".into()),
        Err(error) => {
            let text = error.to_string();
            assert!(
                matches!(
                    *error.downcast_ref::<russh::Error>().unwrap(),
                    russh::Error::UnknownKey
                ),
                "expected UnknownKey, got {text}"
            );
            println!("spike C: wrong pinned host key rejected: {text}");
            Ok(())
        }
    }
}
