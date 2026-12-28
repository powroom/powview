//! SSH tunnels, against an SSH server and a database inside the test.
//!
//! The database is a server that sends every byte back. The tests that need PostgreSQL use a real
//! one (see `common`). `openssh.rs` runs the same tunnels through OpenSSH.

use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use common::folder::Folder;
use common::wait::wait_until;
use futures_util::future::join_all;
use getrandom::SysRng;
use postgres_types::Type;
use powview_core::config::DataSettings;
use powview_core::connections::draft::test_draft_connection;
use powview_core::connections::pool::PoolRegistry;
use powview_core::connections::secret::encrypt_secret;
use powview_core::connections::store::ConnectionStore;
use powview_core::connections::tunnel::{Tunnel, TunnelError, TunnelManager};
use powview_core::connections::types::{
    AiAccess, ConnectionColor, ConnectionConfig, ConnectionInput, SshAuth, SshInput,
    SshInputUpdate, SshSettings, SslMode,
};
use powview_core::postgres::{ConnectOptions, Passage, Pool};
use powview_core::transfer::local_port::LocalPort;
use russh::keys::ssh_key::LineEnding;
use russh::keys::ssh_key::rand_core::UnwrapErr;
use russh::keys::{Algorithm, EcdsaCurve, HashAlg, PrivateKey, PublicKey};
use russh::server::{self, Auth, ChannelOpenHandle, Msg, Session, VerifiedPublicKey};
use russh::{Channel, ChannelOpenFailure};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, copy, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_util::task::AbortOnDropHandle;

mod common;

const PASSWORD: &str = "the ssh password";

/// How much the flow test sends each way.
const EIGHT_MIB: usize = 8 * 1024 * 1024;

/// The name of the database, which only the SSH server knows.
const DATABASE: &str = "db.internal";

/// A host that the SSH server may not connect to.
const FORBIDDEN: &str = "forbidden.internal";

fn key(algorithm: Algorithm) -> PrivateKey {
    PrivateKey::random(&mut UnwrapErr(SysRng), algorithm).expect("a key")
}

fn fingerprint(key: &PrivateKey) -> String {
    key.fingerprint(HashAlg::Sha256).to_string()
}

/// An SSH server on 127.0.0.1. Dropping it ends its sessions.
struct SshServer {
    address: SocketAddr,
    /// The sign-ins so far, refused ones too.
    sign_ins: Arc<AtomicUsize>,
    /// The sessions that are open now.
    open_sessions: Arc<AtomicUsize>,
    /// Ends the open sessions when it is sent to.
    end_sessions: watch::Sender<()>,
    _sessions: AbortOnDropHandle<()>,
}

/// Counts one SSH session of the test server while it is open.
struct Counted(Arc<AtomicUsize>);

impl Counted {
    fn new(open: Arc<AtomicUsize>) -> Self {
        open.fetch_add(1, Ordering::SeqCst);
        Self(open)
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Whom the SSH server lets in, and the database behind it.
#[derive(Clone)]
struct Site {
    password: String,
    key: Option<PublicKey>,
    database: SocketAddr,
    sign_ins: Arc<AtomicUsize>,
}

impl SshServer {
    async fn start(host_key: PrivateKey, site: Site) -> Self {
        Self::start_at((Ipv4Addr::LOCALHOST, 0).into(), vec![host_key], site).await
    }

    async fn start_at(address: SocketAddr, keys: Vec<PrivateKey>, site: Site) -> Self {
        let mut config = server::Config::default();
        config.keys = keys;
        config.auth_rejection_time = Duration::ZERO;
        let config = Arc::new(config);
        let listener = TcpListener::bind(address).await.expect("the port is free");
        let address = listener.local_addr().expect("an address");
        let sign_ins = Arc::clone(&site.sign_ins);
        let open_sessions = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&open_sessions);
        let (end_sessions, ended) = watch::channel(());
        let sessions = tokio::spawn(async move {
            let mut sessions = JoinSet::new();
            loop {
                let (socket, _) = listener.accept().await.expect("a client");
                let (config, site) = (Arc::clone(&config), site.clone());
                let mut ended = ended.clone();
                ended.mark_unchanged();
                let counter = Arc::clone(&counter);
                sessions.spawn(async move {
                    let Ok((_handle, session)) = server::start_stream(config, socket, site).await
                    else {
                        return;
                    };
                    let _open = Counted::new(counter);
                    tokio::select! {
                        _ = session => {}
                        _ = ended.changed() => {}
                    }
                });
            }
        });
        Self {
            address,
            sign_ins,
            open_sessions,
            end_sessions,
            _sessions: AbortOnDropHandle::new(sessions),
        }
    }

    fn sign_ins(&self) -> usize {
        self.sign_ins.load(Ordering::SeqCst)
    }

    /// The SSH sessions that are open now.
    fn open_sessions(&self) -> usize {
        self.open_sessions.load(Ordering::SeqCst)
    }
}

impl Site {
    /// The echo database, for everybody who knows the password.
    async fn echo() -> Self {
        let listener = free_listener().await;
        let database = listener.local_addr().expect("an address");
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.expect("a client");
                tokio::spawn(async move {
                    let (mut reader, mut writer) = socket.split();
                    copy(&mut reader, &mut writer).await
                });
            }
        });
        Self::in_front_of(database)
    }

    fn in_front_of(database: SocketAddr) -> Self {
        Self {
            password: PASSWORD.to_owned(),
            key: None,
            database,
            sign_ins: Arc::default(),
        }
    }

    fn answer(&self, known: bool) -> Auth {
        self.sign_ins.fetch_add(1, Ordering::SeqCst);
        if known { Auth::Accept } else { Auth::reject() }
    }
}

impl server::Handler for Site {
    type Error = russh::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, russh::Error> {
        Ok(self.answer(user == "deploy" && password == self.password))
    }

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: VerifiedPublicKey<'_>,
    ) -> Result<Auth, russh::Error> {
        let known = self.key.as_ref().map(PublicKey::key_data) == Some(key.public_key.key_data());
        Ok(self.answer(user == "deploy" && known))
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host: &str,
        _port: u32,
        _originator: &str,
        _originator_port: u32,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), russh::Error> {
        match host {
            DATABASE => match TcpStream::connect(self.database).await {
                Ok(mut database) => {
                    reply.accept().await;
                    tokio::spawn(async move {
                        copy_bidirectional(&mut channel.into_stream(), &mut database).await
                    });
                }
                // As sshd does, a database that cannot be reached refuses the channel. The
                // session itself stays open.
                Err(_) => reply.reject(ChannelOpenFailure::ConnectFailed).await,
            },
            FORBIDDEN => {
                reply
                    .reject(ChannelOpenFailure::AdministrativelyProhibited)
                    .await;
            }
            _ => reply.reject(ChannelOpenFailure::ConnectFailed).await,
        }
        Ok(())
    }
}

/// A connection to the database behind the SSH server at `server`, with the password.
fn connection(settings: &DataSettings, server: SocketAddr) -> ConnectionConfig {
    ConnectionConfig {
        id: "c1".to_owned(),
        name: "Shop".to_owned(),
        color: ConnectionColor::Blue,
        host: DATABASE.to_owned(),
        port: 5432,
        database: "shop".to_owned(),
        user: "demo".to_owned(),
        password: None,
        password_env: None,
        ssl: SslMode::Disable,
        read_only: false,
        production: false,
        ai_access: AiAccess::Read,
        ssh: Some(SshSettings {
            host: server.ip().to_string(),
            port: server.port(),
            user: "deploy".to_owned(),
            auth: SshAuth::Password,
            password: Some(encrypt_secret(settings, PASSWORD).expect("encrypts")),
            private_key: None,
            passphrase: None,
            host_key: None,
            password_env: None,
            private_key_env: None,
            private_key_file: None,
            passphrase_env: None,
        }),
        managed: true,
        created_at: "2026-01-01T00:00:00.000Z".parse().expect("a time"),
        last_used_at: None,
    }
}

/// The same connection with other SSH settings.
fn with_ssh(
    connection: &ConnectionConfig,
    change: impl FnOnce(&mut SshSettings),
) -> ConnectionConfig {
    let mut connection = connection.clone();
    change(connection.ssh.as_mut().expect("SSH settings"));
    connection
}

/// The tunnel of a connection that uses SSH.
async fn open(
    manager: &TunnelManager,
    store: &ConnectionStore,
    connection: &ConnectionConfig,
) -> Result<Arc<Tunnel>, TunnelError> {
    let tunnel = manager.ensure_tunnel(store, connection).await?;
    Ok(tunnel.expect("the connection uses SSH"))
}

async fn refusal(store: &ConnectionStore, connection: &ConnectionConfig) -> String {
    let manager = TunnelManager::default();
    let error = open(&manager, store, connection)
        .await
        .expect_err("the tunnel does not open");
    assert!(!manager.tunnel_open(&connection.id));
    error.to_string()
}

/// Sends `text` to the echo database and reads it back.
async fn echo(socket: &mut (impl AsyncRead + AsyncWrite + Unpin), text: &str) -> io::Result<()> {
    socket.write_all(text.as_bytes()).await?;
    let mut answer = vec![0; text.len()];
    socket.read_exact(&mut answer).await?;
    assert_eq!(answer, text.as_bytes());
    Ok(())
}

/// Waits for the tunnel to end the stream, for at most five seconds.
async fn end_of(socket: &mut (impl AsyncRead + Unpin)) -> io::Error {
    let read = timeout(Duration::from_secs(5), socket.read_u8()).await;
    read.expect("the socket ends")
        .expect_err("nobody sent this")
}

#[tokio::test]
async fn sockets_reach_the_database_through_one_session() {
    let folder = Folder::new("sockets");
    let settings = folder.settings();
    let store = ConnectionStore::new(settings.clone());
    let server = SshServer::start(key(Algorithm::Ed25519), Site::echo().await).await;
    let connection = connection(&settings, server.address);
    let manager = TunnelManager::default();
    let tunnel = open(&manager, &store, &connection).await.expect("opens");

    let mut first = tunnel.open().await.expect("a stream");
    let mut second = tunnel.open().await.expect("a stream");
    echo(&mut first, "one").await.expect("an answer");
    echo(&mut second, "two").await.expect("an answer");
    echo(&mut first, "three").await.expect("an answer");

    let again = open(&manager, &store, &connection).await.expect("opens");
    assert!(Arc::ptr_eq(&again, &tunnel), "the same tunnel");
    assert!(manager.tunnel_open("c1"));
    assert!(!manager.tunnel_open("c2"));
    assert_eq!(server.sign_ins(), 1);

    let plain = ConnectionConfig {
        ssh: None,
        ..connection
    };
    let none = manager.ensure_tunnel(&store, &plain).await;
    assert!(none.expect("no error").is_none());
}

#[tokio::test]
async fn requests_at_the_same_time_share_one_sign_in() {
    let folder = Folder::new("together");
    let settings = folder.settings();
    let store = ConnectionStore::new(settings.clone());
    let server = SshServer::start(key(Algorithm::Ed25519), Site::echo().await).await;
    let connection = connection(&settings, server.address);
    let manager = TunnelManager::default();
    let all = |connection: &ConnectionConfig| {
        let connection = connection.clone();
        let (manager, store) = (&manager, &store);
        async move { join_all((0..8).map(|_| open(manager, store, &connection))).await }
    };

    let opened = all(&connection).await;
    assert!(opened[0].is_ok(), "{opened:?}");
    let first = opened[0].as_ref().expect("opens");
    assert!(
        opened
            .iter()
            .all(|tunnel| Arc::ptr_eq(tunnel.as_ref().expect("opens"), first))
    );
    assert_eq!(server.sign_ins(), 1);

    let wrong = with_ssh(&connection, |ssh| ssh.user = "somebody".to_owned());
    let refused = all(&wrong).await;
    let expected = format!(
        "SSH login failed for somebody@{}. Check the user, password or key.",
        server.address.ip()
    );
    for error in &refused {
        assert_eq!(error.as_ref().expect_err("refused").to_string(), expected);
    }
    assert_eq!(server.sign_ins(), 2);

    // A failure is not kept.
    assert!(open(&manager, &store, &wrong).await.is_err());
    assert_eq!(server.sign_ins(), 3);
}

#[tokio::test]
async fn an_idle_session_ends_and_the_next_socket_opens_a_new_one() {
    let folder = Folder::new("idle");
    let settings = folder.settings();
    let store = ConnectionStore::new(settings.clone());
    let server = SshServer::start(key(Algorithm::Ed25519), Site::echo().await).await;
    let connection = connection(&settings, server.address);
    let idle = Duration::from_millis(300);
    let manager = TunnelManager::with_idle_timeout(idle);
    let tunnel = open(&manager, &store, &connection).await.expect("opens");

    let mut socket = tunnel.open().await.expect("a stream");
    echo(&mut socket, "one").await.expect("an answer");
    tokio::time::sleep(idle * 2).await;
    assert!(manager.tunnel_open("c1"), "a socket keeps the session open");
    echo(&mut socket, "two").await.expect("an answer");
    assert_eq!(server.sign_ins(), 1);
    drop(socket);
    wait_until("the end of the idle session", async || {
        !manager.tunnel_open("c1")
    })
    .await;

    let mut socket = tunnel.open().await.expect("a stream");
    echo(&mut socket, "three").await.expect("an answer");
    assert_eq!(server.sign_ins(), 2);
}

#[tokio::test]
async fn every_session_has_the_whole_idle_time() {
    let folder = Folder::new("idle-time");
    let settings = folder.settings();
    let store = ConnectionStore::new(settings.clone());
    let server = SshServer::start(key(Algorithm::Ed25519), Site::echo().await).await;
    let connection = connection(&settings, server.address);
    let idle = Duration::from_millis(300);
    let manager = TunnelManager::with_idle_timeout(idle);
    for _ in 0..2 {
        let opened = Instant::now();
        open(&manager, &store, &connection).await.expect("opens");
        wait_until("the end of the idle session", async || {
            !manager.tunnel_open("c1")
        })
        .await;
        assert!(opened.elapsed() >= idle, "{:?}", opened.elapsed());
        // The next session opens in the middle of a wait.
        tokio::time::sleep(idle / 2).await;
    }
    assert_eq!(server.sign_ins(), 2);
}

#[tokio::test]
async fn a_session_that_the_server_ended_is_replaced() {
    let folder = Folder::new("ended");
    let settings = folder.settings();
    let store = ConnectionStore::new(settings.clone());
    let server = SshServer::start(key(Algorithm::Ed25519), Site::echo().await).await;
    let connection = connection(&settings, server.address);
    let manager = TunnelManager::default();
    let tunnel = open(&manager, &store, &connection).await.expect("opens");
    let mut socket = tunnel.open().await.expect("a stream");
    echo(&mut socket, "one").await.expect("an answer");

    server.end_sessions.send_replace(());
    assert_eq!(
        end_of(&mut socket).await.kind(),
        io::ErrorKind::UnexpectedEof
    );
    assert!(!manager.tunnel_open("c1"));

    let again = open(&manager, &store, &connection).await.expect("opens");
    assert!(Arc::ptr_eq(&again, &tunnel), "the same tunnel");
    let mut socket = again.open().await.expect("a stream");
    echo(&mut socket, "two").await.expect("an answer");
    assert_eq!(server.sign_ins(), 2);
}

#[tokio::test]
async fn a_replaced_or_closed_tunnel_lives_until_its_last_user_is_gone() {
    let folder = Folder::new("replaced");
    let settings = folder.settings();
    let store = ConnectionStore::new(settings.clone());
    let server = SshServer::start(key(Algorithm::Ed25519), Site::echo().await).await;
    let connection = connection(&settings, server.address);
    let manager = TunnelManager::default();

    let first = open(&manager, &store, &connection).await.expect("opens");
    let mut socket = first.open().await.expect("a stream");
    echo(&mut socket, "one").await.expect("an answer");

    // A changed connection replaces the tunnel. The old one still answers its stream.
    let changed = ConnectionConfig {
        port: 5433,
        ..connection.clone()
    };
    let second = open(&manager, &store, &changed).await.expect("opens");
    assert!(!Arc::ptr_eq(&first, &second));
    echo(&mut socket, "two")
        .await
        .expect("the replaced tunnel answers");
    assert_eq!(server.open_sessions(), 2);

    // The replaced tunnel is dropped, and the closed one leaves the map. Both keep their streams.
    drop(first);
    manager.close_tunnel("c1");
    assert!(!manager.tunnel_open("c1"));
    let mut closed = second.open().await.expect("a stream of the closed tunnel");
    echo(&mut closed, "three").await.expect("an answer");
    drop(second);
    echo(&mut closed, "four")
        .await
        .expect("the closed tunnel answers");
    assert_eq!(server.open_sessions(), 2);

    // Each session ends with its last stream, and not before.
    drop(socket);
    wait_until("the first session ends", async || {
        server.open_sessions() == 1
    })
    .await;
    drop(closed);
    wait_until("the second session ends", async || {
        server.open_sessions() == 0
    })
    .await;
}

#[tokio::test]
async fn the_password_never_goes_to_a_server_with_another_key() {
    let folder = Folder::new("pinned");
    let settings = folder.settings();
    let store = ConnectionStore::new(settings.clone());
    let (right, wrong) = (key(Algorithm::Ed25519), key(Algorithm::Ed25519));
    let server = SshServer::start(wrong.clone(), Site::echo().await).await;
    let connection = with_ssh(&connection(&settings, server.address), |ssh| {
        ssh.host_key = Some(fingerprint(&right));
    });
    assert_eq!(
        refusal(&store, &connection).await,
        format!(
            "The SSH server's host key changed (expected {}, got {}). If this is expected, set host_key of this connection in powview.yaml to the new key.",
            fingerprint(&right),
            fingerprint(&wrong)
        )
    );
    assert_eq!(server.sign_ins(), 0);
}

#[tokio::test]
async fn the_first_sign_in_decides_which_key_is_right() {
    let folder = Folder::new("first-use");
    let settings = folder.settings();
    let store = ConnectionStore::new(settings.clone());
    let host_key = key(Algorithm::Ed25519);
    let site = Site::echo().await;
    let server = SshServer::start(host_key.clone(), site.clone()).await;
    let address = server.address;
    let input = ConnectionInput {
        name: "Shop".to_owned(),
        color: ConnectionColor::Blue,
        host: DATABASE.to_owned(),
        port: 5432,
        database: "shop".to_owned(),
        user: "demo".to_owned(),
        password: None,
        clear_password: false,
        ssl: SslMode::Disable,
        read_only: false,
        ai_access: None,
        production: None,
        ssh: SshInputUpdate::Set(SshInput {
            host: address.ip().to_string(),
            port: address.port(),
            user: "deploy".to_owned(),
            auth: SshAuth::Password,
            password: Some(PASSWORD.to_owned()),
            private_key: None,
            passphrase: None,
            clear_password: false,
            clear_key: false,
        }),
    };
    let connection = store.create(input).await.expect("saves");
    let manager = TunnelManager::default();
    let tunnel = open(&manager, &store, &connection).await.expect("opens");

    // The fingerprint is saved, and the tunnel does not start again because of that.
    let saved = store.get(&connection.id).await.expect("reads");
    let saved_key = saved.ssh.as_ref().and_then(|ssh| ssh.host_key.clone());
    assert_eq!(saved_key, Some(fingerprint(&host_key)));
    let again = open(&manager, &store, &saved).await.expect("opens");
    assert!(Arc::ptr_eq(&again, &tunnel), "the same tunnel");
    assert_eq!(server.sign_ins(), 1);

    // Another server at the same address is refused, whether the settings were read again or not.
    drop(server);
    wait_until("the end of the session", async || {
        !manager.tunnel_open(&connection.id)
    })
    .await;
    let server = SshServer::start_at(address, vec![key(Algorithm::Ed25519)], site).await;
    for connection in [&connection, &saved] {
        let error = open(&manager, &store, connection)
            .await
            .expect_err("another key");
        assert!(error.to_string().contains("host key changed"), "{error}");
    }
    assert_eq!(server.sign_ins(), 1, "only the one before");
}

#[tokio::test]
async fn a_server_with_several_keys_shows_the_ed25519_one() {
    // Saved fingerprints are of the key that comes first in this order.
    let folder = Folder::new("key-order");
    let settings = folder.settings();
    let store = ConnectionStore::new(settings.clone());
    let ed25519 = key(Algorithm::Ed25519);
    let ecdsa = key(Algorithm::Ecdsa {
        curve: EcdsaCurve::NistP256,
    });
    let server = SshServer::start_at(
        (Ipv4Addr::LOCALHOST, 0).into(),
        vec![ecdsa, ed25519.clone()],
        Site::echo().await,
    )
    .await;
    let connection = with_ssh(&connection(&settings, server.address), |ssh| {
        ssh.host_key = Some(fingerprint(&ed25519));
    });
    let opened = open(&TunnelManager::default(), &store, &connection).await;
    assert!(opened.is_ok(), "{opened:?}");
}

#[tokio::test]
async fn a_private_key_signs_in() {
    let folder = Folder::new("key");
    let settings = folder.settings();
    let store = ConnectionStore::new(settings.clone());
    let user_key = key(Algorithm::Ed25519);
    let pem = |key: &PrivateKey| key.to_openssh(LineEnding::LF).expect("encodes").to_string();
    let protected = user_key
        .encrypt(&mut SysRng, "open sesame")
        .expect("encrypts");
    let sealed = |text: &str| Some(encrypt_secret(&settings, text).expect("encrypts"));
    let mut site = Site::echo().await;
    site.key = Some(user_key.public_key().clone());
    let server = SshServer::start(key(Algorithm::Ed25519), site).await;
    let connection = with_ssh(&connection(&settings, server.address), |ssh| {
        ssh.auth = SshAuth::Key;
        ssh.password = None;
    });
    assert_eq!(
        refusal(&store, &connection).await,
        "The SSH private key is missing. Add it in the connection settings."
    );

    let file = folder.path().join("id_ed25519");
    std::fs::write(&file, pem(&protected)).expect("writes");
    let file = file.to_string_lossy().into_owned();
    let good = [
        with_ssh(&connection, |ssh| ssh.private_key = sealed(&pem(&user_key))),
        with_ssh(&connection, |ssh| {
            ssh.private_key = sealed(&pem(&protected));
            ssh.passphrase = sealed("open sesame");
        }),
        with_ssh(&connection, |ssh| {
            ssh.private_key_file = Some(file.clone());
            ssh.passphrase = sealed("open sesame");
        }),
    ];
    for connection in &good {
        let opened = open(&TunnelManager::default(), &store, connection).await;
        assert!(opened.is_ok(), "{opened:?}");
    }

    let missing = format!("{file}.missing");
    let bad = [
        (
            with_ssh(&connection, |ssh| {
                ssh.private_key = sealed(&pem(&protected));
                ssh.passphrase = sealed("a guess");
            }),
            "Could not read the SSH private key: ".to_owned(),
        ),
        (
            with_ssh(&connection, |ssh| {
                ssh.private_key = sealed(&pem(&key(Algorithm::Ed25519)));
            }),
            format!("SSH login failed for deploy@{}.", server.address.ip()),
        ),
        (
            with_ssh(&connection, |ssh| ssh.private_key_file = Some(missing.clone())),
            format!("Could not read the SSH private key file {missing}: "),
        ),
        (
            with_ssh(&connection, |ssh| {
                ssh.private_key = sealed(&pem(&protected));
                ssh.passphrase_env = Some("POWVIEW_TEST_NO_SUCH_VARIABLE".to_owned());
            }),
            "The SSH key passphrase is not set. Set the environment variable POWVIEW_TEST_NO_SUCH_VARIABLE.".to_owned(),
        ),
    ];
    for (connection, expected) in &bad {
        let error = refusal(&store, connection).await;
        assert!(error.starts_with(expected), "{error}");
    }
}

#[tokio::test]
async fn a_password_can_come_from_the_environment() {
    let folder = Folder::new("environment");
    let settings = folder.settings();
    let store = ConnectionStore::new(settings.clone());
    // A variable that every process has.
    let mut site = Site::echo().await;
    site.password = std::env::var("PATH").expect("PATH is set");
    let server = SshServer::start(key(Algorithm::Ed25519), site).await;
    let connection = connection(&settings, server.address);
    let from = |variable: &str| {
        with_ssh(&connection, |ssh| {
            ssh.password_env = Some(variable.to_owned());
        })
    };
    let opened = open(&TunnelManager::default(), &store, &from("PATH")).await;
    assert!(opened.is_ok(), "{opened:?}");
    assert_eq!(
        refusal(&store, &from("POWVIEW_TEST_NO_SUCH_VARIABLE")).await,
        "The SSH password is not set. Set the environment variable POWVIEW_TEST_NO_SUCH_VARIABLE."
    );
    let without = with_ssh(&connection, |ssh| ssh.password = None);
    assert_eq!(
        refusal(&store, &without).await,
        "The SSH password is missing. Enter it in the connection settings."
    );
}

#[tokio::test]
async fn a_database_that_the_server_does_not_reach_is_named() {
    let folder = Folder::new("unreachable");
    let settings = folder.settings();
    let store = ConnectionStore::new(settings.clone());
    let server = SshServer::start(key(Algorithm::Ed25519), Site::echo().await).await;
    let to = |host: &str| ConnectionConfig {
        host: host.to_owned(),
        ..connection(&settings, server.address)
    };
    assert_eq!(
        refusal(&store, &to("nowhere.internal")).await,
        "The SSH server could not reach nowhere.internal:5432. The database host and port are resolved on the SSH server (often localhost:5432)."
    );
    assert_eq!(
        refusal(&store, &to(FORBIDDEN)).await,
        "The SSH server does not allow connections to forbidden.internal:5432."
    );
}

#[tokio::test]
async fn an_ssh_server_that_does_not_answer_is_named() {
    let folder = Folder::new("no-server");
    let settings = folder.settings();
    let store = ConnectionStore::new(settings.clone());
    let listener = free_listener().await;
    let address = listener.local_addr().expect("an address");
    let connection = connection(&settings, address);

    let hang_up = async {
        let (socket, _) = listener.accept().await.expect("a client");
        drop(socket);
    };
    let (error, ()) = tokio::join!(refusal(&store, &connection), hang_up);
    assert!(error.contains(&address.to_string()), "{error}");

    drop(listener);
    let error = refusal(&store, &connection).await;
    let expected = format!("Could not reach the SSH server {address}: ");
    assert!(error.starts_with(&expected), "{error}");
}

#[tokio::test(start_paused = true)]
async fn a_silent_ssh_server_does_not_hold_the_request_forever() {
    let folder = Folder::new("silent");
    let settings = folder.settings();
    let store = ConnectionStore::new(settings.clone());
    let listener = free_listener().await;
    let address = listener.local_addr().expect("an address");
    let error = refusal(&store, &connection(&settings, address)).await;
    assert_eq!(
        error,
        format!("The SSH server {address} took too long to answer.")
    );
}

#[tokio::test]
async fn a_pool_and_a_draft_reach_postgresql_through_a_tunnel() {
    let Some((database, address)) = database_address().await else {
        return;
    };
    let folder = Folder::new("postgresql");
    let settings = folder.settings();
    let store = ConnectionStore::new(settings.clone());
    let host_key = key(Algorithm::Ed25519);
    let server = SshServer::start(host_key.clone(), Site::in_front_of(address)).await;
    let connection = ConnectionConfig {
        database: database.database,
        user: database.user,
        password: database
            .password
            .map(|password| encrypt_secret(&settings, &password).expect("encrypts")),
        ..connection(&settings, server.address)
    };

    let registry = PoolRegistry::new(store.clone());
    let pooled = registry.pool_for_connection(&connection, None).await;
    let pooled = pooled.expect("the tunnel opens");
    let mut session = pooled.pool().get().await.expect("connects");
    let row = session.query_one("SELECT 1 AS one", &[]).await;
    assert_eq!(row.expect("a row").get::<i32>("one").expect("a number"), 1);
    assert_eq!(registry.connected_ids(), ["c1"]);
    registry.close_pools("c1").await;
    assert!(registry.connected_ids().is_empty());

    let result = test_draft_connection(&settings, &connection).await;
    assert!(result.ok, "{result:?}");
    assert_eq!(result.host_key, Some(fingerprint(&host_key)));
}

/// Passes every connection that comes to `listener` on to `target`, until the returned handle is
/// dropped.
fn relay(listener: TcpListener, target: SocketAddr) -> AbortOnDropHandle<()> {
    AbortOnDropHandle::new(tokio::spawn(async move {
        loop {
            let (mut client, _) = listener.accept().await.expect("a client");
            tokio::spawn(async move {
                let mut server = TcpStream::connect(target).await.expect("the database");
                let _ = copy_bidirectional(&mut client, &mut server).await;
            });
        }
    }))
}

/// A listener on a free port of this machine.
async fn free_listener() -> TcpListener {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("a free port")
}

/// The options of the test database, and its address as seen from this machine. `None` when no
/// URL is configured.
async fn database_address() -> Option<(ConnectOptions, SocketAddr)> {
    let database = common::options()?;
    let address = tokio::net::lookup_host((database.host.as_str(), database.port))
        .await
        .expect("resolves")
        .next()
        .expect("an address");
    Some((database, address))
}

#[tokio::test]
async fn eight_mebibytes_go_both_ways_through_one_stream() {
    let folder = Folder::new("flow");
    let settings = folder.settings();
    let store = ConnectionStore::new(settings.clone());
    let server = SshServer::start(key(Algorithm::Ed25519), Site::echo().await).await;
    let connection = connection(&settings, server.address);
    let manager = TunnelManager::default();
    let tunnel = open(&manager, &store, &connection).await.expect("opens");

    // The second stream sends, but nobody reads what comes back. Its window fills up, and that
    // must not hold back the first stream.
    let stalled = tunnel.open().await.expect("a stream");
    let _stalled = AbortOnDropHandle::new(tokio::spawn(async move {
        let mut stalled = stalled;
        // The other side never reads, so this write waits until the test ends and aborts it. Its
        // result is not needed.
        let _ = stalled.write_all(&vec![0; EIGHT_MIB]).await;
    }));

    let payload: Vec<u8> = (0..EIGHT_MIB).map(|index| index as u8).collect();
    let (mut reader, mut writer) = tokio::io::split(tunnel.open().await.expect("a stream"));
    let send = async { writer.write_all(&payload).await };
    let receive = async {
        let mut answer = vec![0; payload.len()];
        reader.read_exact(&mut answer).await.map(|_| answer)
    };
    let (sent, answer) = timeout(Duration::from_secs(30), async {
        tokio::join!(send, receive)
    })
    .await
    .expect("the transfer does not stall");
    sent.expect("the payload is sent");
    assert_eq!(answer.expect("the payload comes back"), payload);
}

#[tokio::test]
async fn a_database_that_is_gone_is_named_and_reached_again_when_it_is_back() {
    let Some((database, address)) = database_address().await else {
        return;
    };
    let folder = Folder::new("database-gone");
    let settings = folder.settings();
    let store = ConnectionStore::new(settings.clone());
    // The way from the SSH server to the database: a port that the test can close and open again.
    let listener = free_listener().await;
    let front = listener.local_addr().expect("an address");
    let server = SshServer::start(key(Algorithm::Ed25519), Site::in_front_of(front)).await;
    let first = relay(listener, address);
    let connection = connection(&settings, server.address);
    let manager = TunnelManager::default();
    let tunnel = open(&manager, &store, &connection).await.expect("opens");
    let pool = Pool::new(ConnectOptions {
        host: DATABASE.to_owned(),
        port: 5432,
        tunnel: Some(Arc::clone(&tunnel) as Arc<dyn Passage>),
        ..database.clone()
    })
    .expect("the options are valid");

    // The database goes away while the SSH session stays open.
    drop(first);
    wait_until("the database is gone", async || {
        TcpStream::connect(front).await.is_err()
    })
    .await;
    assert!(manager.tunnel_open("c1"));
    let refused = pool.get().await.expect_err("the database is gone");
    assert!(
        refused
            .to_string()
            .contains("The SSH server could not reach db.internal:5432."),
        "{refused}"
    );
    assert!(manager.tunnel_open("c1"));

    // The database is back: the same tunnel reaches it again.
    let listener = TcpListener::bind(front)
        .await
        .expect("the port is free again");
    let _relay = relay(listener, address);
    let mut session = pool.get().await.expect("the database is back");
    let row = session.query_one("SELECT 1 AS one", &[]).await;
    assert_eq!(row.expect("a row").get::<i32>("one").expect("a number"), 1);
}

#[tokio::test]
async fn a_statement_through_a_tunnel_stops_with_its_cancel_token() {
    let Some((database, address)) = database_address().await else {
        return;
    };
    let folder = Folder::new("cancel");
    let settings = folder.settings();
    let store = ConnectionStore::new(settings.clone());
    let server = SshServer::start(key(Algorithm::Ed25519), Site::in_front_of(address)).await;
    let connection = connection(&settings, server.address);
    let manager = TunnelManager::default();
    let tunnel = open(&manager, &store, &connection).await.expect("opens");
    let pool = Pool::new(ConnectOptions {
        host: DATABASE.to_owned(),
        port: 5432,
        tunnel: Some(tunnel as Arc<dyn Passage>),
        ..database
    })
    .expect("the options are valid");

    let mut session = pool.get().await.expect("connects");
    let process: i32 = session
        .query_one("SELECT pg_backend_pid() AS pid", &[])
        .await
        .expect("the process id is read")
        .get("pid")
        .expect("a number");
    let token = session.cancel_token();
    let started = Instant::now();
    let cancel = async {
        // The request is sent once the statement sleeps on the server.
        let mut check = common::connect()
            .await
            .expect("the test database is configured");
        wait_until("the statement sleeps", async || {
            check
                .query_one(
                    "SELECT count(*) = 1 AS done FROM pg_stat_activity
                      WHERE pid = $1 AND wait_event = 'PgSleep'",
                    &[(&process, Type::INT4)],
                )
                .await
                .expect("pg_stat_activity is readable")
                .get("done")
                .expect("a boolean")
        })
        .await;
        token.cancel().await.expect("the request is sent");
    };
    let (answer, ()) = tokio::join!(session.run("SELECT pg_sleep(20)", 1), cancel);
    assert_eq!(answer.expect_err("cancelled").code(), Some("57014"));
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn a_local_port_passes_each_socket_on_and_closes_with_them() {
    let folder = Folder::new("local-port");
    let settings = folder.settings();
    let store = ConnectionStore::new(settings.clone());
    let server = SshServer::start(key(Algorithm::Ed25519), Site::echo().await).await;
    let connection = connection(&settings, server.address);
    let manager = TunnelManager::default();
    let tunnel = open(&manager, &store, &connection).await.expect("opens");

    let port = LocalPort::open(tunnel as Arc<dyn Passage>).expect("a local port");
    let endpoint = port.endpoint();
    assert!(endpoint.ip().is_loopback());
    let mut first = TcpStream::connect(endpoint).await.expect("connects");
    let mut second = TcpStream::connect(endpoint).await.expect("connects");
    echo(&mut first, "one").await.expect("an answer");
    echo(&mut second, "two").await.expect("an answer");
    assert_eq!(server.sign_ins(), 1, "both sockets share one session");

    drop(port);
    end_of(&mut first).await;
    end_of(&mut second).await;
    wait_until("the port is closed", async || {
        TcpStream::connect(endpoint).await.is_err()
    })
    .await;
}

#[tokio::test]
async fn a_managed_connection_keeps_the_key_of_its_first_sign_in() {
    let folder = Folder::new("managed-first-use");
    let settings = folder.settings();
    let store = ConnectionStore::new(settings.clone());
    let user_key = key(Algorithm::Ed25519);
    let key_file = folder.path().join("id_ed25519");
    std::fs::write(
        &key_file,
        user_key.to_openssh(LineEnding::LF).expect("encodes"),
    )
    .expect("writes");
    let mut site = Site::echo().await;
    site.key = Some(user_key.public_key().clone());
    let host_key = key(Algorithm::Ed25519);
    let server = SshServer::start(host_key.clone(), site).await;
    // The file names the SSH server but no host key, so the first sign-in decides.
    std::fs::write(
        settings.config_file(),
        format!(
            "connections:\n  - id: prod\n    url: postgres://demo@{DATABASE}:5432/shop\n    ssh:\n      host: {}\n      port: {}\n      user: deploy\n      private_key_file: {}\n",
            server.address.ip(),
            server.address.port(),
            key_file.to_string_lossy(),
        ),
    )
    .expect("writes powview.yaml");
    let connection = store.get("prod").await.expect("loads");
    assert_eq!(
        connection
            .ssh
            .as_ref()
            .and_then(|ssh| ssh.host_key.as_deref()),
        None
    );
    open(&TunnelManager::default(), &store, &connection)
        .await
        .expect("opens");

    // The key is saved in connections.json, so a new store reads it back.
    let reopened = ConnectionStore::new(settings.clone());
    let again = reopened.get("prod").await.expect("loads again");
    assert_eq!(
        again.ssh.as_ref().and_then(|ssh| ssh.host_key.clone()),
        Some(fingerprint(&host_key))
    );
}
