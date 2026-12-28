//! A proxy between a pool and the test database. It counts the answers of the server and the
//! cancel requests of the clients.
//!
//! PostgreSQL ends every answer with a `ReadyForQuery` message. The client waits for one answer per
//! sync and per simple query, so the number of answers is the number of requests that the client
//! waited for. The count reads what the server sends only, and it counts a message before the
//! message goes on to the client. So the count does not depend on timing: once the client has an
//! answer, the proxy has counted it.
//!
//! A cancel request is the first message of a connection that asks the server to stop a statement.
//! The proxy counts it before it goes on to the server.
//!
//! A test can keep answers back, to show that a client does not wait for them.
//!
//! The proxy passes the bytes on unchanged. It needs a connection without TLS, because it reads the
//! messages of the server and the first message of the client.

use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use bytes::BytesMut;
use postgres_protocol::message::frontend;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// The type byte of `ReadyForQuery`.
const READY_FOR_QUERY: u8 = b'Z';
/// The size of the header of a message: its type byte and its length.
const HEADER: usize = 5;

/// The state that the connections of one proxy share.
struct Shared {
    answers: AtomicUsize,
    /// The number of answers after which the clients get nothing more.
    limit: watch::Sender<usize>,
    cancels: AtomicUsize,
    /// The connections that could not be forwarded. The proxy reports them when it is dropped.
    failures: Mutex<Vec<io::Error>>,
}

/// A proxy that accepts connections until it is dropped. Dropping it fails the test when a
/// connection could not be forwarded.
pub struct Proxy {
    port: u16,
    shared: Arc<Shared>,
    task: JoinHandle<()>,
}

impl Proxy {
    /// Accepts connections on a free port of this machine and forwards each one to the database.
    pub async fn start(database_host: &str, database_port: u16) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the proxy listens on a free port");
        let port = listener
            .local_addr()
            .expect("the proxy has an address")
            .port();
        let shared = Arc::new(Shared {
            answers: AtomicUsize::new(0),
            limit: watch::Sender::new(usize::MAX),
            cancels: AtomicUsize::new(0),
            failures: Mutex::default(),
        });
        let database = (database_host.to_owned(), database_port);
        let accepting = Arc::clone(&shared);
        let task = tokio::spawn(async move {
            loop {
                let (client, _) = match listener.accept().await {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        accepting.fail(error);
                        return;
                    }
                };
                tokio::spawn(forward(client, database.clone(), Arc::clone(&accepting)));
            }
        });
        Self { port, shared, task }
    }

    /// The port that the pool connects to.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// How many answers the server sent through this proxy so far.
    pub fn answers(&self) -> usize {
        self.shared.answers.load(Ordering::SeqCst)
    }

    /// Passes this many more answers on to the clients and keeps the ones after them.
    pub fn keep_after(&self, answers: usize) {
        self.shared.limit.send_replace(self.answers() + answers);
    }

    /// Passes on what [`Self::keep_after`] kept, and everything after it.
    pub fn pass_on(&self) {
        self.shared.limit.send_replace(usize::MAX);
    }

    /// How many cancel requests the clients sent through this proxy so far.
    pub fn cancels(&self) -> usize {
        self.shared.cancels.load(Ordering::SeqCst)
    }
}

impl Shared {
    /// Keeps an error of a connection, so that the test fails when the proxy is dropped.
    fn fail(&self, error: io::Error) {
        self.failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(error);
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.task.abort();
        let failures: Vec<String> = self
            .shared
            .failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(ToString::to_string)
            .collect();
        // A panic that is already under way is the first failure. A second one would hide it.
        if !std::thread::panicking() {
            assert!(
                failures.is_empty(),
                "the proxy could not forward a connection: {failures:?}"
            );
        }
    }
}

/// The first eight bytes of a cancel request: its length and the code that tells it apart.
fn cancel_request_start() -> [u8; 8] {
    let mut request = BytesMut::new();
    frontend::cancel_request(0, 0, &mut request);
    request[..8]
        .try_into()
        .expect("a cancel request starts with eight bytes")
}

/// Passes the bytes of one connection on in both directions. A failure is kept by the proxy.
async fn forward(client: TcpStream, database: (String, u16), shared: Arc<Shared>) {
    if let Err(error) = relay(client, &database, &shared).await {
        shared.fail(error);
    }
}

async fn relay(mut client: TcpStream, database: &(String, u16), shared: &Shared) -> io::Result<()> {
    client.set_nodelay(true)?;
    let mut start = [0_u8; 8];
    client.read_exact(&mut start).await?;
    if start == cancel_request_start() {
        shared.cancels.fetch_add(1, Ordering::SeqCst);
    }
    let mut server = TcpStream::connect((database.0.as_str(), database.1)).await?;
    server.set_nodelay(true)?;
    server.write_all(&start).await?;

    let (mut client_read, mut client_write) = client.into_split();
    let (mut server_read, mut server_write) = server.into_split();
    let to_server = async {
        // A closed connection ends the copy. The other side sees it as well.
        let _ = tokio::io::copy(&mut client_read, &mut server_write).await;
    };
    let to_client = async {
        let mut pending = Vec::new();
        let mut buffer = vec![0_u8; 8192];
        loop {
            let read = match server_read.read(&mut buffer).await {
                // The database closed the connection, so the client sees the end as well.
                Ok(0) | Err(_) => break,
                Ok(read) => read,
            };
            let answers = count_answers(&mut pending, &buffer[..read]);
            let sent = shared.answers.fetch_add(answers, Ordering::SeqCst) + answers;
            let mut limit = shared.limit.subscribe();
            limit
                .wait_for(|limit| sent <= *limit)
                .await
                .expect("the proxy keeps the sender");
            if client_write.write_all(&buffer[..read]).await.is_err() {
                break;
            }
        }
    };
    tokio::select! {
        () = to_server => {}
        () = to_client => {}
    }
    Ok(())
}

/// Counts the `ReadyForQuery` messages in the bytes that came from the server. A message that is
/// not complete yet waits in `pending` for the next bytes.
pub fn count_answers(pending: &mut Vec<u8>, bytes: &[u8]) -> usize {
    pending.extend_from_slice(bytes);
    let mut count = 0;
    let mut start = 0;
    while pending.len() - start >= HEADER {
        let length = u32::from_be_bytes([
            pending[start + 1],
            pending[start + 2],
            pending[start + 3],
            pending[start + 4],
        ]) as usize;
        // The length counts itself, but not the type byte.
        assert!(length >= 4, "the server sent a message of length {length}");
        let total = 1 + length;
        if pending.len() - start < total {
            break;
        }
        if pending[start] == READY_FOR_QUERY {
            count += 1;
        }
        start += total;
    }
    pending.drain(..start);
    count
}
