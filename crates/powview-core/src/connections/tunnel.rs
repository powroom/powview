//! SSH tunnels to the databases of connections.
//!
//! A tunnel is an SSH session to the server of a connection, from where the database is reached.
//! Every stream of a tunnel is a channel of that session, so a database connection reads and
//! writes the channel itself. Nothing listens on this machine; a client program that needs an
//! address gets a local port from [`crate::transfer::local_port`].
//!
//! The session opens when a stream needs it, and it ends after a while without any stream. A
//! stream is a user of the tunnel until it is dropped. A tunnel that was replaced or closed lives
//! until its last user is gone: a statement that still runs ends on its own, and a running backup
//! goes on.
//!
//! The key of the SSH server is checked before the sign-in. When the settings have no fingerprint,
//! the first sign-in decides which one is right, and it is saved with the connection. That also
//! holds for a connection of `powview.yaml`, which keeps the key until its SSH host or port changes.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::net::Ipv4Addr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::future::{BoxFuture, FutureExt, Shared};
use russh::client::{self, Handle, Msg};
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate, decode_secret_key};
use russh::{Channel, ChannelOpenFailure, ChannelStream};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::watch;
use tokio::task::{JoinError, spawn_blocking};
use tokio::time::{sleep, timeout};
use tokio_util::task::AbortOnDropHandle;
use tracing::{info, warn};

use crate::config::DataSettings;
use crate::connections::secret::{SecretError, decrypt_secret};
use crate::connections::store::ConnectionStore;
use crate::connections::types::{ConnectionConfig, SshAuth, SshSettings};
use crate::postgres::{CONNECT_TIMEOUT, Passage, Socket};

/// How long the SSH server may take to connect and to check the sign-in.
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(15);

/// How often a silent SSH session is checked. It ends after three checks without an answer.
const KEEPALIVE: Duration = Duration::from_secs(15);

/// How long an SSH session stays open without a stream.
const IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// A tunnel does not work. Each kind has its own variant. The text is written for the user, and
/// [`std::error::Error::source`] gives the underlying error when there is one.
///
/// The sources are behind an [`Arc`] because the sign-in of a session is shared by everyone who
/// waits for it, and each of them gets the same error.
#[derive(Debug, Clone)]
pub enum TunnelError {
    /// The task that opens the SSH session stopped before it finished.
    Session(Arc<JoinError>),
    /// The SSH server did not connect and sign in within the time limit.
    SignInTimeout {
        /// The host name or address of the SSH server.
        server: String,
        /// The TCP port of the SSH server.
        port: u16,
    },
    /// The SSH server has another key than the one that is saved or learned.
    HostKeyChanged {
        /// The fingerprint that is expected.
        expected: String,
        /// The fingerprint that the server showed.
        seen: String,
        /// Whether the connection comes from `powview.yaml`, where the new key goes.
        managed: bool,
    },
    /// The SSH server could not be reached over TCP.
    Unreachable {
        /// The host name or address of the SSH server.
        server: String,
        /// The TCP port of the SSH server.
        port: u16,
        /// The network error.
        source: Arc<io::Error>,
    },
    /// The SSH server closed the connection.
    Closed {
        /// The host name or address of the SSH server.
        server: String,
        /// The TCP port of the SSH server.
        port: u16,
    },
    /// The SSH protocol failed.
    Protocol {
        /// The host name or address of the SSH server.
        server: String,
        /// The TCP port of the SSH server.
        port: u16,
        /// The error that russh reported.
        source: Arc<russh::Error>,
    },
    /// The SSH server refused the user or the secret.
    LoginFailed {
        /// The SSH user name.
        user: String,
        /// The host name or address of the SSH server.
        server: String,
    },
    /// The SSH server does not allow connections to the database.
    ChannelDenied {
        /// The database host, as the SSH server resolves it.
        host: String,
        /// The database port.
        port: u16,
    },
    /// The SSH server could not reach the database, or did not answer in time.
    DatabaseUnreachable {
        /// The database host, as the SSH server resolves it.
        host: String,
        /// The database port.
        port: u16,
    },
    /// The private key file could not be read.
    KeyFile {
        /// The path that the settings name.
        file: String,
        /// The error from the file system.
        source: Arc<io::Error>,
    },
    /// The task that reads a private key stopped before it finished.
    KeyTask(Arc<JoinError>),
    /// The private key could not be decoded.
    Key(Arc<russh::keys::Error>),
    /// A saved secret could not be decrypted.
    Secret(Arc<SecretError>),
    /// The settings have no SSH password, neither stored nor from the environment.
    MissingPassword,
    /// The settings have no SSH private key, neither stored nor from the environment or a file.
    MissingKey,
    /// The environment variable that holds a secret is not set, or is empty.
    EnvironmentUnset {
        /// What the variable holds, such as `password`.
        what: &'static str,
        /// The name of the environment variable.
        variable: String,
    },
    /// The environment variable that holds a secret is not valid Unicode text.
    EnvironmentNotUnicode {
        /// What the variable holds, such as `password`.
        what: &'static str,
        /// The name of the environment variable.
        variable: String,
    },
}

impl fmt::Display for TunnelError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Session(error) => write!(formatter, "Could not open the SSH tunnel: {error}"),
            Self::SignInTimeout { server, port } => {
                write!(
                    formatter,
                    "The SSH server {server}:{port} took too long to answer."
                )
            }
            Self::HostKeyChanged {
                expected,
                seen,
                managed,
            } => {
                let repair = if *managed {
                    "set host_key of this connection in powview.yaml to the new key"
                } else {
                    "remove and add the SSH settings again"
                };
                write!(
                    formatter,
                    "The SSH server's host key changed (expected {expected}, got {seen}). If this is expected, {repair}."
                )
            }
            Self::Unreachable {
                server,
                port,
                source,
            } => write!(
                formatter,
                "Could not reach the SSH server {server}:{port}: {source}"
            ),
            Self::Closed { server, port } => {
                write!(
                    formatter,
                    "The SSH server {server}:{port} closed the connection."
                )
            }
            Self::Protocol {
                server,
                port,
                source,
            } => write!(
                formatter,
                "The SSH connection to {server}:{port} failed: {source}"
            ),
            Self::LoginFailed { user, server } => write!(
                formatter,
                "SSH login failed for {user}@{server}. Check the user, password or key."
            ),
            Self::ChannelDenied { host, port } => write!(
                formatter,
                "The SSH server does not allow connections to {host}:{port}."
            ),
            Self::DatabaseUnreachable { host, port } => write!(
                formatter,
                "The SSH server could not reach {host}:{port}. The database host and port are resolved on the SSH server (often localhost:5432)."
            ),
            Self::KeyFile { file, source } => write!(
                formatter,
                "Could not read the SSH private key file {file}: {source}"
            ),
            Self::KeyTask(error) => {
                write!(
                    formatter,
                    "Reading the SSH private key was interrupted: {error}"
                )
            }
            Self::Key(error) => write!(formatter, "Could not read the SSH private key: {error}"),
            Self::Secret(error) => write!(formatter, "{error}"),
            Self::MissingPassword => formatter
                .write_str("The SSH password is missing. Enter it in the connection settings."),
            Self::MissingKey => formatter
                .write_str("The SSH private key is missing. Add it in the connection settings."),
            Self::EnvironmentUnset { what, variable } => write!(
                formatter,
                "The SSH {what} is not set. Set the environment variable {variable}."
            ),
            Self::EnvironmentNotUnicode { what, variable } => write!(
                formatter,
                "The SSH {what} in the environment variable {variable} is not valid Unicode text."
            ),
        }
    }
}

impl std::error::Error for TunnelError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Session(error) | Self::KeyTask(error) => Some(error.as_ref()),
            Self::Unreachable { source, .. } | Self::KeyFile { source, .. } => {
                Some(source.as_ref())
            }
            Self::Protocol { source, .. } => Some(source.as_ref()),
            Self::Key(error) => Some(error.as_ref()),
            Self::Secret(error) => Some(error.as_ref()),
            Self::SignInTimeout { .. }
            | Self::HostKeyChanged { .. }
            | Self::Closed { .. }
            | Self::LoginFailed { .. }
            | Self::ChannelDenied { .. }
            | Self::DatabaseUnreachable { .. }
            | Self::MissingPassword
            | Self::MissingKey
            | Self::EnvironmentUnset { .. }
            | Self::EnvironmentNotUnicode { .. } => None,
        }
    }
}

/// The tunnels of the saved connections, one for each.
#[derive(Debug)]
pub struct TunnelManager {
    /// By connection id.
    tunnels: Mutex<HashMap<String, Arc<Tunnel>>>,
    idle: Duration,
}

impl Default for TunnelManager {
    fn default() -> Self {
        Self::with_idle_timeout(IDLE_TIMEOUT)
    }
}

impl TunnelManager {
    /// A manager without tunnels, whose SSH sessions end after `idle` without a stream.
    pub fn with_idle_timeout(idle: Duration) -> Self {
        Self {
            tunnels: Mutex::default(),
            idle,
        }
    }

    /// The tunnel of a connection, with an SSH session that works. `None` when the connection does
    /// not use SSH. The same settings give the same tunnel. A tunnel with other settings replaces
    /// the old one, which lives on until its last user is gone.
    ///
    /// # Errors
    /// [`TunnelError`] when the SSH server refuses the sign-in or does not reach the database.
    pub async fn ensure_tunnel(
        &self,
        store: &ConnectionStore,
        connection: &ConnectionConfig,
    ) -> Result<Option<Arc<Tunnel>>, TunnelError> {
        let Some(ssh) = &connection.ssh else {
            return Ok(None);
        };
        let mut route = Route::read(store.settings(), connection, ssh).await?;
        route.saved_as = Some((store.clone(), connection.id.clone()));
        let tunnel = self.tunnel(&connection.id, route);
        tunnel.line.session().await?;
        Ok(Some(tunnel))
    }

    /// The tunnel of a connection. One that leads elsewhere is replaced.
    fn tunnel(&self, connection_id: &str, route: Route) -> Arc<Tunnel> {
        let mut tunnels = lock(&self.tunnels);
        if let Some(tunnel) = tunnels.get(connection_id)
            && tunnel.line.route.is_same_as(&route)
        {
            return Arc::clone(tunnel);
        }
        let tunnel = Arc::new(Tunnel::new(route, self.idle));
        tunnels.insert(connection_id.to_owned(), Arc::clone(&tunnel));
        tunnel
    }

    /// Whether the connection has an open SSH session.
    pub fn tunnel_open(&self, connection_id: &str) -> bool {
        lock(&self.tunnels)
            .get(connection_id)
            .is_some_and(|tunnel| tunnel.line.is_open())
    }

    /// Takes the tunnel of a connection out of the map. Its users keep it until they are gone.
    pub fn close_tunnel(&self, connection_id: &str) {
        lock(&self.tunnels).remove(connection_id);
    }
}

/// An SSH session to the database of a connection, which opens when a stream needs it. Its
/// streams are channels of that session. Dropping the tunnel stops the idle timer; the session
/// itself ends when its last stream is gone.
pub struct Tunnel {
    line: Arc<Line>,
    /// Ends the session when nobody uses it for the idle time.
    _idle: AbortOnDropHandle<()>,
}

impl Tunnel {
    /// A tunnel for a connection that is not saved yet, for "Test connection". It is in no map, so
    /// it ends with its last user. `None` when the connection does not use SSH.
    ///
    /// # Errors
    /// [`TunnelError`] when the SSH server refuses the sign-in or does not reach the database.
    pub(crate) async fn for_test(
        settings: &DataSettings,
        connection: &ConnectionConfig,
    ) -> Result<Option<Arc<Self>>, TunnelError> {
        let Some(ssh) = &connection.ssh else {
            return Ok(None);
        };
        let route = Route::read(settings, connection, ssh).await?;
        let tunnel = Arc::new(Self::new(route, IDLE_TIMEOUT));
        tunnel.line.session().await?;
        Ok(Some(tunnel))
    }

    /// The fingerprint of the SSH server, once it is known: from the settings, or from the first
    /// sign-in.
    pub fn host_key(&self) -> Option<&str> {
        self.line.route.host_key()
    }

    /// A tunnel whose session ends after `idle` without a stream. It does not open the session.
    fn new(route: Route, idle: Duration) -> Self {
        let (users, _) = watch::channel(0);
        let line = Arc::new(Line {
            route: Arc::new(route),
            session: Mutex::default(),
            users,
        });
        let idle_task = tokio::spawn(end_when_idle(
            Arc::clone(&line),
            line.users.subscribe(),
            idle,
        ));
        Self {
            line,
            _idle: AbortOnDropHandle::new(idle_task),
        }
    }

    /// Opens a stream: a channel of the session, which opens first when there is none.
    async fn open_stream(&self) -> io::Result<Box<dyn Socket>> {
        // The stream is a user from here on, so the session cannot end while its channel opens.
        let user = User::new(Arc::clone(&self.line));
        let session = self.line.session().await.map_err(io::Error::other)?;
        let channel = self
            .line
            .route
            .open_channel(&session)
            .await
            .map_err(io::Error::other)?;
        Ok(Box::new(TunnelStream {
            channel: channel.into_stream(),
            _user: user,
        }))
    }
}

impl Passage for Tunnel {
    fn open(&self) -> BoxFuture<'_, io::Result<Box<dyn Socket>>> {
        self.open_stream().boxed()
    }
}

impl fmt::Debug for Tunnel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Tunnel")
            .field("name", &self.line.route.name)
            .finish_non_exhaustive()
    }
}

/// A stream through a tunnel. It is a channel of the SSH session, and a user of the tunnel until
/// it is dropped.
struct TunnelStream {
    channel: ChannelStream<Msg>,
    _user: User,
}

impl AsyncRead for TunnelStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.channel).poll_read(cx, buf)
    }
}

impl AsyncWrite for TunnelStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.channel).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.channel).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.channel).poll_shutdown(cx)
    }
}

/// One user of a tunnel. It counts until it is dropped.
struct User(Arc<Line>);

impl User {
    fn new(line: Arc<Line>) -> Self {
        line.users.send_modify(|users| *users += 1);
        Self(line)
    }
}

impl Drop for User {
    fn drop(&mut self) {
        self.0.users.send_modify(|users| *users -= 1);
    }
}

/// Ends the SSH session of `line` after `idle` without a user. Every session has the whole `idle`
/// time: each change of the users starts the wait again. The task ends when the tunnel aborts it.
async fn end_when_idle(line: Arc<Line>, mut users: watch::Receiver<usize>, idle: Duration) {
    loop {
        if users.wait_for(|users| *users == 0).await.is_err() {
            return;
        }
        tokio::select! {
            () = sleep(idle) => {
                line.end_session();
                // A change of the users, or a new session, starts the wait again.
                if users.changed().await.is_err() {
                    return;
                }
            }
            changed = users.changed() => {
                if changed.is_err() {
                    return;
                }
            }
        }
    }
}

type Session = Handle<HostKeyCheck>;

/// An SSH session that is opening or open. Everybody who waits for it gets the same result.
type SharedSession = Shared<BoxFuture<'static, Result<Arc<Session>, TunnelError>>>;

/// The SSH session of a tunnel, and the number of its users.
struct Line {
    route: Arc<Route>,
    session: Mutex<Option<SharedSession>>,
    /// The number of users, see [`User`]. Every change starts the idle wait again.
    users: watch::Sender<usize>,
}

impl Line {
    /// The session. A new one opens when there is none, or when the last one failed or ended.
    fn session(&self) -> SharedSession {
        let mut current = lock(&self.session);
        match current.as_ref().map(|session| (session, session.peek())) {
            Some((session, None)) => return session.clone(),
            Some((session, Some(Ok(open)))) if !open.is_closed() => return session.clone(),
            Some((_, Some(Ok(_)))) => {
                info!(
                    "[powview] ssh tunnel for {}: the SSH session ended; opening a new one",
                    self.route.name
                );
            }
            Some((_, Some(Err(_)))) | None => {}
        }
        // The task goes on when the request that started it is dropped, and it ends when nobody
        // can use its result any more.
        let task = AbortOnDropHandle::new(tokio::spawn(Arc::clone(&self.route).open_session()));
        let session = async move {
            match task.await {
                Ok(result) => result,
                Err(error) => Err(TunnelError::Session(Arc::new(error))),
            }
        };
        let session = session.boxed().shared();
        *current = Some(session.clone());
        // A new session starts the idle wait, even when nobody uses it yet.
        self.users.send_modify(|_| {});
        session
    }

    fn is_open(&self) -> bool {
        is_open(lock(&self.session).as_ref())
    }

    /// Ends the session when nobody uses the tunnel. The next stream opens a new one.
    fn end_session(&self) {
        let mut current = lock(&self.session);
        if *self.users.borrow() > 0 {
            return;
        }
        if is_open(current.take().as_ref()) {
            info!(
                "[powview] ssh tunnel for {}: closed the idle SSH session",
                self.route.name
            );
        }
    }
}

/// Whether a session is open: it was opened, and the SSH server has not ended it.
fn is_open(session: Option<&SharedSession>) -> bool {
    session
        .and_then(Shared::peek)
        .is_some_and(|session| session.as_ref().is_ok_and(|session| !session.is_closed()))
}

/// The way to a database: which SSH server, how to sign in, and what to reach from there.
struct Route {
    /// The name of the connection, for the log.
    name: String,
    /// Whether the connection comes from `powview.yaml`.
    managed: bool,
    server: String,
    port: u16,
    user: String,
    secret: Secret,
    /// The fingerprint of the server from the settings.
    configured_key: Option<String>,
    /// The fingerprint of the first sign-in, when the settings have none.
    learned_key: OnceLock<String>,
    /// The connection in the store that a learned fingerprint is saved to.
    saved_as: Option<(ConnectionStore, String)>,
    database: (String, u16),
}

/// What the user signs in with, in clear text.
#[derive(PartialEq, Eq)]
enum Secret {
    Password(String),
    Key {
        key: String,
        passphrase: Option<String>,
    },
}

impl Route {
    async fn read(
        settings: &DataSettings,
        connection: &ConnectionConfig,
        ssh: &SshSettings,
    ) -> Result<Self, TunnelError> {
        Ok(Self {
            name: connection.name.clone(),
            managed: connection.managed,
            server: ssh.host.clone(),
            port: ssh.port,
            user: ssh.user.clone(),
            secret: Secret::read(settings, ssh).await?,
            configured_key: ssh.host_key.clone(),
            learned_key: OnceLock::new(),
            saved_as: None,
            database: (connection.host.clone(), connection.port),
        })
    }

    /// Whether `other` leads to the same database in the same way. That the settings now have the
    /// fingerprint this route learned is no difference.
    fn is_same_as(&self, other: &Self) -> bool {
        self.server == other.server
            && self.port == other.port
            && self.user == other.user
            && self.secret == other.secret
            && self.database == other.database
            && (self.configured_key == other.configured_key
                || (other.configured_key.is_some()
                    && other.configured_key.as_ref() == self.learned_key.get()))
    }

    /// The fingerprint that the server must have, once it is known.
    fn host_key(&self) -> Option<&str> {
        self.configured_key
            .as_deref()
            .or_else(|| self.learned_key.get().map(String::as_str))
    }

    /// Signs in, and checks that the server reaches the database.
    async fn open_session(self: Arc<Self>) -> Result<Arc<Session>, TunnelError> {
        let seen = Arc::new(OnceLock::new());
        let check = HostKeyCheck {
            expected: self.host_key().map(str::to_owned),
            seen: Arc::clone(&seen),
        };
        let session = timeout(SIGN_IN_TIMEOUT, self.sign_in(check))
            .await
            .unwrap_or_else(|_| {
                Err(TunnelError::SignInTimeout {
                    server: self.server.clone(),
                    port: self.port,
                })
            })?;
        let channel = self.open_channel(&session).await?;
        channel
            .close()
            .await
            .map_err(|error| self.failure(error.into()))?;
        if self.host_key().is_none()
            && let Some(seen) = seen.get()
        {
            self.remember(seen).await;
        }
        Ok(Arc::new(session))
    }

    async fn sign_in(&self, check: HostKeyCheck) -> Result<Session, TunnelError> {
        let mut config = client::Config::default();
        config.keepalive_interval = Some(KEEPALIVE);
        config.nodelay = true;
        let server = (self.server.as_str(), self.port);
        let mut session = client::connect(Arc::new(config), server, check)
            .await
            .map_err(|error| self.failure(error))?;
        let answer = match &self.secret {
            Secret::Password(password) => session.authenticate_password(&self.user, password).await,
            Secret::Key { key, passphrase } => {
                let (key, passphrase) = (key.clone(), passphrase.clone());
                // A key with a passphrase takes a noticeable time to decrypt, by design.
                let key = spawn_blocking(move || decode_secret_key(&key, passphrase.as_deref()))
                    .await
                    .map_err(|error| TunnelError::KeyTask(Arc::new(error)))?
                    .map_err(|error| TunnelError::Key(Arc::new(error)))?;
                // Only RSA keys can be used with more than one hash. The question can take a
                // second, because a server without an answer says nothing.
                let hash = if key.algorithm().is_rsa() {
                    session
                        .best_supported_rsa_hash()
                        .await
                        .map_err(|error| self.failure(error.into()))?
                        .flatten()
                } else {
                    None
                };
                let key = PrivateKeyWithHashAlg::new(Arc::new(key), hash);
                session.authenticate_publickey(&self.user, key).await
            }
        };
        if !answer
            .map_err(|error| self.failure(error.into()))?
            .success()
        {
            return Err(TunnelError::LoginFailed {
                user: self.user.clone(),
                server: self.server.clone(),
            });
        }
        Ok(session)
    }

    /// Opens a channel to the database. The SSH server sees the originator as 127.0.0.1, port 0,
    /// because no socket of this machine is behind the channel.
    async fn open_channel(&self, session: &Session) -> Result<Channel<Msg>, TunnelError> {
        let (host, database_port) = &self.database;
        let opening = session.channel_open_direct_tcpip(
            host,
            u32::from(*database_port),
            Ipv4Addr::LOCALHOST.to_string(),
            0,
        );
        let unreachable = || TunnelError::DatabaseUnreachable {
            host: host.clone(),
            port: *database_port,
        };
        match timeout(CONNECT_TIMEOUT, opening).await {
            Ok(Ok(channel)) => Ok(channel),
            Ok(Err(russh::Error::ChannelOpenFailure(
                ChannelOpenFailure::AdministrativelyProhibited,
            ))) => Err(TunnelError::ChannelDenied {
                host: host.clone(),
                port: *database_port,
            }),
            Ok(Err(russh::Error::ChannelOpenFailure(_))) | Err(_) => Err(unreachable()),
            Ok(Err(error)) => Err(self.failure(error.into())),
        }
    }

    /// Keeps the fingerprint of the first sign-in, here and with the saved connection. The saved
    /// connection keeps it only while it still names this SSH host and port.
    async fn remember(&self, host_key: &str) {
        self.learned_key.get_or_init(|| host_key.to_owned());
        let Some((store, connection_id)) = self.saved_as.clone() else {
            return;
        };
        if let Err(error) = store
            .remember_host_key(&connection_id, &self.server, self.port, host_key)
            .await
        {
            warn!(
                "[powview] could not remember the SSH host key for {}: {error}",
                self.name
            );
        }
    }

    fn failure(&self, error: SessionError) -> TunnelError {
        let server = self.server.clone();
        let port = self.port;
        match error {
            SessionError::HostKeyChanged { expected, seen } => TunnelError::HostKeyChanged {
                expected,
                seen,
                managed: self.managed,
            },
            SessionError::Ssh(russh::Error::IO(source)) => TunnelError::Unreachable {
                server,
                port,
                source: Arc::new(source),
            },
            SessionError::Ssh(
                russh::Error::HUP | russh::Error::Disconnect | russh::Error::SendError,
            ) => TunnelError::Closed { server, port },
            SessionError::Ssh(source) => TunnelError::Protocol {
                server,
                port,
                source: Arc::new(source),
            },
        }
    }
}

impl Secret {
    /// Reads the secret from the environment variable or file that the settings name, or decrypts
    /// the one they hold.
    async fn read(settings: &DataSettings, ssh: &SshSettings) -> Result<Self, TunnelError> {
        let decrypt = |stored: &str| {
            decrypt_secret(settings, stored).map_err(|error| TunnelError::Secret(Arc::new(error)))
        };
        match ssh.auth {
            SshAuth::Password => {
                let password = if let Some(variable) = &ssh.password_env {
                    from_env(variable, "password")?
                } else if let Some(stored) = &ssh.password {
                    decrypt(stored)?
                } else {
                    return Err(TunnelError::MissingPassword);
                };
                Ok(Self::Password(password))
            }
            SshAuth::Key => {
                let key = if let Some(file) = &ssh.private_key_file {
                    tokio::fs::read_to_string(file)
                        .await
                        .map_err(|error| TunnelError::KeyFile {
                            file: file.clone(),
                            source: Arc::new(error),
                        })?
                } else if let Some(variable) = &ssh.private_key_env {
                    from_env(variable, "private key")?
                } else if let Some(stored) = &ssh.private_key {
                    decrypt(stored)?
                } else {
                    return Err(TunnelError::MissingKey);
                };
                let passphrase = if let Some(variable) = &ssh.passphrase_env {
                    Some(from_env(variable, "key passphrase")?)
                } else {
                    ssh.passphrase.as_deref().map(decrypt).transpose()?
                };
                Ok(Self::Key { key, passphrase })
            }
        }
    }
}

fn from_env(variable: &str, what: &'static str) -> Result<String, TunnelError> {
    match std::env::var(variable) {
        Ok(value) if !value.is_empty() => Ok(value),
        Ok(_) | Err(std::env::VarError::NotPresent) => Err(TunnelError::EnvironmentUnset {
            what,
            variable: variable.to_owned(),
        }),
        Err(std::env::VarError::NotUnicode(_)) => Err(TunnelError::EnvironmentNotUnicode {
            what,
            variable: variable.to_owned(),
        }),
    }
}

/// Checks the key of the SSH server before the sign-in.
struct HostKeyCheck {
    expected: Option<String>,
    /// The fingerprint of the server.
    seen: Arc<OnceLock<String>>,
}

impl client::Handler for HostKeyCheck {
    type Error = SessionError;

    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, SessionError> {
        let seen = key.public_key().fingerprint(HashAlg::Sha256).to_string();
        if let Some(expected) = &self.expected
            && *expected != seen
        {
            return Err(SessionError::HostKeyChanged {
                expected: expected.clone(),
                seen,
            });
        }
        self.seen.get_or_init(|| seen);
        Ok(true)
    }
}

/// Why an SSH session could not be opened, or ended.
#[derive(Debug)]
enum SessionError {
    /// The server has another key than expected. It may not be the same server.
    HostKeyChanged { expected: String, seen: String },
    /// Everything that russh reports.
    Ssh(russh::Error),
}

impl From<russh::Error> for SessionError {
    fn from(error: russh::Error) -> Self {
        Self::Ssh(error)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;

    use super::*;
    use crate::connections::secret::UNREADABLE;

    #[test]
    fn a_secret_that_cannot_be_decrypted_keeps_its_cause() {
        let error = TunnelError::Secret(Arc::new(SecretError::Unreadable));
        assert_eq!(error.to_string(), UNREADABLE);
        let cause = error.source().expect("the secret error is the source");
        assert_eq!(cause.to_string(), UNREADABLE);
    }

    #[test]
    fn a_changed_host_key_says_where_the_new_key_goes() {
        let text = |managed| {
            TunnelError::HostKeyChanged {
                expected: "SHA256:old".to_owned(),
                seen: "SHA256:new".to_owned(),
                managed,
            }
            .to_string()
        };
        assert_eq!(
            text(false),
            "The SSH server's host key changed (expected SHA256:old, got SHA256:new). If this is expected, remove and add the SSH settings again."
        );
        assert_eq!(
            text(true),
            "The SSH server's host key changed (expected SHA256:old, got SHA256:new). If this is expected, set host_key of this connection in powview.yaml to the new key."
        );
    }

    #[test]
    fn a_missing_environment_variable_is_named_in_the_message() {
        let variable = "POWVIEW_TEST_TUNNEL_VARIABLE_THAT_IS_NOT_SET";
        let error = from_env(variable, "password").expect_err("the variable is not set");
        assert_eq!(
            error.to_string(),
            format!("The SSH password is not set. Set the environment variable {variable}.")
        );
        assert!(error.source().is_none());
    }
}
