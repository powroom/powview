//! Opening connections: the socket, TLS and the limits in time.

use std::fmt;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use bytes::BytesMut;
use futures_util::future::BoxFuture;
use postgres_protocol::authentication::sasl::ChannelBinding;
use postgres_protocol::message::frontend;
use rustls::pki_types::ServerName;
use socket2::SockRef;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_util::task::TaskTracker;

use super::connection::Connection;
use super::error::{ConnectError, PgError};
use super::tls;
use crate::connections::types::SslMode;

/// How long opening a connection may take, sign-in included.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// A way to the server that is not a socket of this machine, such as an SSH session.
pub trait Passage: fmt::Debug + Send + Sync {
    /// Opens a new stream to the server.
    fn open(&self) -> BoxFuture<'_, io::Result<Box<dyn Socket>>>;
}

/// A passage that opens no stream. Tests use it where an option needs a passage.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct NoPassage;

#[cfg(test)]
impl Passage for NoPassage {
    fn open(&self) -> BoxFuture<'_, io::Result<Box<dyn Socket>>> {
        Box::pin(async { Err(io::Error::other("this passage opens no stream")) })
    }
}

/// Two passages are the same when they are the same object, not when their settings are equal.
impl PartialEq for dyn Passage {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::addr_eq(self, other)
    }
}

impl Eq for dyn Passage {}

/// Where and how to connect.
#[derive(Clone, PartialEq, Eq)]
pub struct ConnectOptions {
    /// The host name or address, or the folder of a Unix socket (not on Windows).
    pub host: String,
    /// The port.
    pub port: u16,
    /// The way to `host` and `port`, such as an SSH session. TLS still checks the name `host`.
    pub tunnel: Option<Arc<dyn Passage>>,
    /// The role to sign in as.
    pub user: String,
    /// Its password.
    pub password: Option<String>,
    /// The database.
    pub database: String,
    /// How to use TLS. A Unix socket never uses it, as in libpq.
    pub ssl: SslMode,
    /// Whether transactions are read-only unless a statement says otherwise.
    pub read_only: bool,
}

impl ConnectOptions {
    /// `host:port` of the database, for messages.
    pub fn address(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    /// Whether `host` is the folder of a Unix socket.
    fn is_unix_socket(&self) -> bool {
        cfg!(unix) && self.host.starts_with('/')
    }
}

impl fmt::Debug for ConnectOptions {
    /// Leaves the password out.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ConnectOptions")
            .field("address", &self.address())
            .field("tunnel", &self.tunnel)
            .field("user", &self.user)
            .field("database", &self.database)
            .field("ssl", &self.ssl)
            .field("read_only", &self.read_only)
            .finish_non_exhaustive()
    }
}

/// A stream to the server, with or without TLS.
pub trait Socket: AsyncRead + AsyncWrite + Send + Unpin {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin> Socket for T {}

/// Opens connections with one set of options.
#[derive(Clone)]
pub struct Connector {
    options: Arc<ConnectOptions>,
    tls: Option<TlsConnector>,
    /// The tasks that go on after a request is done with its connection: the clearing of a released
    /// connection, and the request that stops the statement of a dropped one.
    tasks: TaskTracker,
}

impl fmt::Debug for Connector {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.options.fmt(formatter)
    }
}

/// The error of a TLS setup. Protocol versions and certificates have their own messages.
fn tls_setup_error(error: tls::SetupError) -> ConnectError {
    match error {
        tls::SetupError::Protocols(error) => ConnectError::TlsSetup(Box::new(error)),
        tls::SetupError::Certificates(error) => ConnectError::Certificates(error),
    }
}

impl Connector {
    /// Prepares TLS for `options`. Nothing is opened yet. The connections of this connector track
    /// their own tasks; see [`Self::with_tasks`] to share them.
    ///
    /// # Errors
    /// [`PgError::Connect`] when the system's certificates could not be loaded.
    pub fn new(options: ConnectOptions) -> Result<Self, PgError> {
        Self::with_tasks(options, TaskTracker::new())
    }

    /// Like [`Self::new`], with the tasks of released and dropped connections on `tasks`. Whoever
    /// owns the tracker can wait for those tasks, so that a statement is stopped before the process
    /// ends.
    ///
    /// # Errors
    /// [`PgError::Connect`] when the system's certificates could not be loaded.
    pub fn with_tasks(options: ConnectOptions, tasks: TaskTracker) -> Result<Self, PgError> {
        let tls = match options.ssl {
            SslMode::Disable => Ok(None),
            _ if options.is_unix_socket() => Ok(None),
            SslMode::Require => tls::encrypting().map(Some).map_err(tls_setup_error),
            SslMode::VerifyFull => tls::verifying().map(Some).map_err(tls_setup_error),
        };
        match tls {
            Ok(tls) => Ok(Self {
                options: Arc::new(options),
                tls,
                tasks,
            }),
            Err(source) => Err(PgError::Connect {
                address: options.address(),
                source,
            }),
        }
    }

    /// The options this connector was made with.
    pub fn options(&self) -> &ConnectOptions {
        &self.options
    }

    /// The tasks of the connections of this connector.
    pub(super) fn tasks(&self) -> &TaskTracker {
        &self.tasks
    }

    /// Opens a connection and signs in.
    ///
    /// # Errors
    /// [`PgError::Connect`].
    pub async fn connect(&self) -> Result<Connection, PgError> {
        in_time(async {
            let (socket, binding) = self.open_socket().await?;
            Connection::sign_in(socket, binding, self).await
        })
        .await
        .map_err(|source| PgError::Connect {
            address: self.options.address(),
            source,
        })
    }

    /// Asks the server to stop what the connection with this key runs. Returns when the server has
    /// passed the request on, so it cannot hit a statement that is sent afterwards.
    ///
    /// # Errors
    /// [`PgError::Cancel`] when the request could not be sent.
    pub(super) async fn cancel(&self, process_id: i32, secret_key: i32) -> Result<(), PgError> {
        in_time(async {
            let (mut socket, _) = self.open_socket().await?;
            let mut request = BytesMut::new();
            frontend::cancel_request(process_id, secret_key, &mut request);
            socket.write_all(&request).await?;
            socket.flush().await?;
            // The server sends nothing back. It ends the connection when the request was handled,
            // and how it does that says nothing about the result.
            let _ = socket.read_u8().await;
            Ok(())
        })
        .await
        .map_err(|source| PgError::Cancel {
            address: self.options.address(),
            source,
        })
    }

    /// Opens a stream to the server: through the passage, a Unix socket or TCP. TLS follows when
    /// the options ask for it.
    async fn open_socket(&self) -> Result<(Box<dyn Socket>, Option<ChannelBinding>), ConnectError> {
        let options = &self.options;
        if let Some(passage) = &options.tunnel {
            let socket = passage.open().await?;
            return self.secure(socket).await;
        }
        #[cfg(unix)]
        if options.is_unix_socket() {
            let path = format!("{}/.s.PGSQL.{}", options.host, options.port);
            let socket = tokio::net::UnixStream::connect(path).await?;
            return self.secure(socket).await;
        }
        let socket = TcpStream::connect((options.host.as_str(), options.port)).await?;
        socket.set_nodelay(true)?;
        // On by default in libpq too: without it a statement waits forever when the network goes
        // away while the server works on it.
        SockRef::from(&socket).set_keepalive(true)?;
        self.secure(socket).await
    }

    /// Runs TLS over `socket` when the options ask for it. Returns the stream and the channel
    /// binding of the server's certificate.
    async fn secure<S: Socket + 'static>(
        &self,
        mut socket: S,
    ) -> Result<(Box<dyn Socket>, Option<ChannelBinding>), ConnectError> {
        let Some(tls) = &self.tls else {
            return Ok((Box::new(socket), None));
        };
        let mut request = BytesMut::new();
        frontend::ssl_request(&mut request);
        socket.write_all(&request).await?;
        // Exactly one byte is read. More would be data that somebody put in front of the TLS
        // handshake, and that must not count as part of the encrypted connection.
        if socket.read_u8().await? != b'S' {
            return Err(ConnectError::TlsRefused);
        }
        let name = ServerName::try_from(self.options.host.clone())
            .map_err(|_| ConnectError::ServerName)?;
        let socket = tls.connect(name, socket).await.map_err(ConnectError::Tls)?;
        let binding = match socket.get_ref().1.peer_certificates() {
            Some([certificate, ..]) => tls::channel_binding(certificate),
            _ => None,
        };
        Ok((Box::new(socket), binding))
    }
}

/// Ends `work` after [`CONNECT_TIMEOUT`].
async fn in_time<T>(
    work: impl Future<Output = Result<T, ConnectError>>,
) -> Result<T, ConnectError> {
    tokio::time::timeout(CONNECT_TIMEOUT, work)
        .await
        .unwrap_or(Err(ConnectError::Timeout))
}
