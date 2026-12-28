//! A local port for a client program that needs an address, such as `pg_dump`.
//!
//! libpq connects to an address, but a tunnel has none on this machine. A [`LocalPort`] listens on
//! a free port of 127.0.0.1 and passes every socket on to a stream of the tunnel. TLS still checks
//! the name of the real host, because libpq only uses the address. A Unix socket would need no
//! port, but it cannot carry TLS.

use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::sleep;
use tokio_util::task::AbortOnDropHandle;
use tracing::{debug, warn};

use crate::postgres::Passage;

/// How long the port waits after a failed `accept` before it tries again.
const ACCEPT_RETRY: Duration = Duration::from_secs(1);

/// A port of 127.0.0.1 whose sockets go through streams of a passage. Dropping it closes the port
/// and every socket that is still open.
pub struct LocalPort {
    endpoint: SocketAddr,
    _forward: AbortOnDropHandle<()>,
}

impl LocalPort {
    /// Listens on a free port of 127.0.0.1. Every socket that connects gets a stream of `passage`.
    ///
    /// # Errors
    /// [`io::Error`] when no port can be bound.
    pub fn open(passage: Arc<dyn Passage>) -> io::Result<Self> {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let endpoint = listener.local_addr()?;
        let listener = TcpListener::from_std(listener)?;
        let forward = tokio::spawn(forward_sockets(listener, passage));
        Ok(Self {
            endpoint,
            _forward: AbortOnDropHandle::new(forward),
        })
    }

    /// The address of the port, on 127.0.0.1.
    pub fn endpoint(&self) -> SocketAddr {
        self.endpoint
    }
}

/// Passes every socket of `listener` on to a stream of `passage`, until the port is dropped.
async fn forward_sockets(listener: TcpListener, passage: Arc<dyn Passage>) {
    // Dropping the set ends the sockets that are still open.
    let mut sockets = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((socket, _)) => {
                    sockets.spawn(forward(socket, Arc::clone(&passage)));
                }
                Err(error) => {
                    warn!("[powview] could not accept a local socket: {error}");
                    // Usually the process has too many open files. The next try fails too until
                    // some of them are closed.
                    sleep(ACCEPT_RETRY).await;
                }
            },
            Some(_) = sockets.join_next() => {}
        }
    }
}

/// Copies one local socket with a stream of the passage, until one side ends.
async fn forward(mut socket: TcpStream, passage: Arc<dyn Passage>) {
    let mut stream = match passage.open().await {
        Ok(stream) => stream,
        Err(error) => {
            // The program only sees that its socket was closed, so the reason goes to the log.
            warn!("[powview] a local socket could not open its stream: {error}");
            return;
        }
    };
    let copied = async {
        // Without this the end of an answer can wait until the network confirms the packets before.
        socket.set_nodelay(true)?;
        copy_bidirectional(&mut socket, &mut stream).await
    };
    if let Err(error) = copied.await {
        debug!("[powview] a local socket broke: {error}");
    }
}
