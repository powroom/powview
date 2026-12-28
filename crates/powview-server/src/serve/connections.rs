//! The accept loop of `powview serve`. It serves each connection with HTTP/1 and the time limits
//! of hyper, and it closes the connections in two steps when the server stops.

use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::Request;
use axum::serve::Listener;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use socket2::SockRef;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt as _;
use tracing::{debug, warn};

/// Accepts connections until `stop` is cancelled. Then it closes the idle ones, lets the running
/// requests finish, and returns when the last connection has ended. `cut` ends all of them at once.
///
/// A connection that does not send its next request head within `head_limit` is closed. That
/// includes an idle connection and one that sent half of a head.
pub(super) async fn serve_connections(
    mut listener: TcpListener,
    router: Router,
    head_limit: Duration,
    stop: CancellationToken,
    cut: CancellationToken,
) {
    let mut http = http1::Builder::new();
    // The head limit needs a timer. Without one hyper never ends a connection for it.
    http.timer(TokioTimer::new())
        .header_read_timeout(head_limit);
    let graceful = GracefulShutdown::new();
    loop {
        let (stream, client) = tokio::select! {
            biased;
            () = stop.cancelled() => break,
            accepted = Listener::accept(&mut listener) => accepted,
        };
        // Small answers should not wait for Nagle. Neither setting is needed for the connection to
        // work, so a failure is only reported.
        if let Err(error) = stream.set_nodelay(true) {
            warn!(%error, "could not set TCP_NODELAY");
        }
        // Keepalive lets the system notice a client that has vanished while the server still works
        // on its request. The system's keepalive time is used, which is hours by default. A request
        // body that stands still is ended by its own idle limit, see `request_body`, not by keepalive.
        if let Err(error) = SockRef::from(&stream).set_keepalive(true) {
            warn!(%error, "could not turn on TCP keepalive");
        }
        let service = {
            let router = router.clone();
            service_fn(move |mut request: Request<Incoming>| {
                request.extensions_mut().insert(ConnectInfo(client));
                router.clone().oneshot(request.map(Body::new))
            })
        };
        // Watching happens here, not in the task: the connection must be counted before the
        // shutdown starts.
        let connection = graceful.watch(http.serve_connection(TokioIo::new(stream), service));
        let cut = cut.clone();
        tokio::spawn(async move {
            if let Some(Err(error)) = cut.run_until_cancelled(connection).await {
                debug!(%error, "a connection ended with an error");
            }
        });
    }
    // Nobody waits for an answer that never comes: no new connection can arrive from here on.
    drop(listener);
    graceful.shutdown().await;
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::net::SocketAddr;
    use std::sync::Arc;

    use axum::body::to_bytes;
    use axum::extract::ConnectInfo;
    use axum::routing::{get, post};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::sync::Notify;
    use tokio::task::JoinHandle;
    use tokio::time::timeout;

    use super::*;

    /// The head limit of the tests: short, and much longer than a request that is answered at once.
    const LIMIT: Duration = Duration::from_millis(100);
    /// Something that has not happened after this time does not happen.
    const PATIENCE: Duration = Duration::from_secs(10);

    /// How the handlers of a test talk to the test.
    #[derive(Clone, Default)]
    struct Events {
        /// A handler of `/hold` has started.
        started: Arc<Notify>,
        /// The test lets the handler of `/hold` answer.
        release: Arc<Notify>,
        /// The future of a handler of `/hold` was dropped, or it ended.
        dropped: Arc<Notify>,
    }

    /// Sends the `dropped` event when it goes away, which is when the handler's future is dropped.
    struct Dropped(Arc<Notify>);

    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }

    /// Answers when the test releases it. It tells the test that it has started.
    async fn hold(events: Events) -> &'static str {
        let _dropped = Dropped(Arc::clone(&events.dropped));
        events.started.notify_one();
        events.release.notified().await;
        "released"
    }

    /// Reads the body of the request, which the test sends in pieces.
    async fn upload(events: Events, body: Body) -> String {
        events.started.notify_one();
        let bytes = to_bytes(body, 1024).await.expect("the body arrives");
        format!("{} bytes", bytes.len())
    }

    async fn client(ConnectInfo(address): ConnectInfo<SocketAddr>) -> String {
        address.to_string()
    }

    fn router(events: &Events) -> Router {
        Router::new()
            .route("/ok", get(|| async { "ok" }))
            .route(
                "/hold",
                get({
                    let events = events.clone();
                    move || hold(events.clone())
                }),
            )
            .route(
                "/upload",
                post({
                    let events = events.clone();
                    move |body: Body| upload(events.clone(), body)
                }),
            )
            .route("/client", get(client))
    }

    /// A server on a free port of this machine.
    struct Server {
        address: SocketAddr,
        stop: CancellationToken,
        cut: CancellationToken,
        serving: JoinHandle<()>,
    }

    impl Server {
        async fn start(router: Router) -> Self {
            Self::start_with(router, LIMIT).await
        }

        async fn start_with(router: Router, limit: Duration) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("the test listens");
            let address = listener.local_addr().expect("the listener has an address");
            let stop = CancellationToken::new();
            let cut = CancellationToken::new();
            let serving = tokio::spawn(serve_connections(
                listener,
                router,
                limit,
                stop.clone(),
                cut.clone(),
            ));
            Self {
                address,
                stop,
                cut,
                serving,
            }
        }

        async fn connect(&self) -> TcpStream {
            patient("the connection", TcpStream::connect(self.address))
                .await
                .expect("the server accepts")
        }

        /// Stops the server and waits for it to end. No connection may be left open.
        async fn end(mut self) {
            self.stop.cancel();
            patient("the server ends", &mut self.serving)
                .await
                .expect("the server does not panic");
        }
    }

    /// Waits for `work` until [`PATIENCE`] has passed, and fails the test when it has not come.
    async fn patient<T>(what: &str, work: impl Future<Output = T>) -> T {
        timeout(PATIENCE, work)
            .await
            .unwrap_or_else(|_| panic!("{what} did not happen"))
    }

    /// Reads one answer with a `Content-Length` and returns its body.
    async fn read_answer(stream: &mut TcpStream) -> String {
        let head = patient("the head of the answer", async {
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(stream.read_u8().await.expect("the head arrives"));
            }
            head
        })
        .await;
        let head = String::from_utf8(head).expect("the head is text");
        let length = head
            .lines()
            .find_map(|line| {
                let value = line.to_ascii_lowercase();
                let value = value.strip_prefix("content-length:")?;
                Some(value.trim().parse::<usize>().expect("a length"))
            })
            .expect("the answer has a Content-Length");
        let mut body = vec![0; length];
        patient("the body of the answer", stream.read_exact(&mut body))
            .await
            .expect("the body arrives");
        String::from_utf8(body).expect("the body is text")
    }

    /// Waits until the server closes the connection: the next read ends without data.
    async fn closed_by_server(stream: &mut TcpStream) {
        let mut byte = [0; 1];
        let read = patient("the close", stream.read(&mut byte)).await;
        assert!(
            !matches!(read, Ok(count) if count > 0),
            "the server sent data after the answer"
        );
    }

    #[tokio::test]
    async fn a_head_that_stays_half_is_closed() {
        let events = Events::default();
        let server = Server::start(router(&events)).await;
        let mut stream = server.connect().await;
        stream
            .write_all(b"GET /ok HTTP/1.1\r\nHost: test\r\n")
            .await
            .expect("the half head is sent");

        closed_by_server(&mut stream).await;
        server.end().await;
    }

    #[tokio::test]
    async fn an_idle_connection_is_closed_after_its_answer() {
        let events = Events::default();
        let server = Server::start(router(&events)).await;
        let mut stream = server.connect().await;
        stream
            .write_all(b"GET /ok HTTP/1.1\r\nHost: test\r\n\r\n")
            .await
            .expect("the request is sent");
        assert_eq!(read_answer(&mut stream).await, "ok");

        closed_by_server(&mut stream).await;
        server.end().await;
    }

    #[tokio::test]
    async fn an_answer_that_takes_longer_than_the_limit_arrives_whole() {
        let events = Events::default();
        let server = Server::start(router(&events)).await;
        let mut stream = server.connect().await;
        stream
            .write_all(b"GET /hold HTTP/1.1\r\nHost: test\r\n\r\n")
            .await
            .expect("the request is sent");
        patient("the handler starts", events.started.notified()).await;
        // The head was read in time, so the limit does not apply to the handler. The wait is longer
        // than the limit on purpose.
        tokio::time::sleep(LIMIT * 3).await;

        events.release.notify_one();
        assert_eq!(read_answer(&mut stream).await, "released");
        server.end().await;
    }

    #[tokio::test]
    async fn a_body_that_arrives_in_pieces_over_longer_than_the_limit_arrives_whole() {
        let events = Events::default();
        let server = Server::start(router(&events)).await;
        let mut stream = server.connect().await;
        stream
            .write_all(b"POST /upload HTTP/1.1\r\nHost: test\r\nContent-Length: 10\r\n\r\n01234")
            .await
            .expect("the head and the start of the body are sent");
        patient("the handler starts", events.started.notified()).await;
        // The head is complete, so the limit no longer applies to this request.
        tokio::time::sleep(LIMIT * 3).await;

        stream
            .write_all(b"56789")
            .await
            .expect("the rest of the body is sent");
        assert_eq!(read_answer(&mut stream).await, "10 bytes");
        server.end().await;
    }

    #[tokio::test]
    async fn stop_closes_an_idle_connection_at_once_and_lets_a_running_request_finish() {
        let events = Events::default();
        // Longer than the wait below, so that the head limit cannot be what closes the idle connection.
        let limit = Duration::from_secs(5);
        let server = Server::start_with(router(&events), limit).await;
        let mut idle = server.connect().await;
        idle.write_all(b"GET /ok HTTP/1.1\r\nHost: test\r\n\r\n")
            .await
            .expect("the request is sent");
        assert_eq!(read_answer(&mut idle).await, "ok");
        let mut running = server.connect().await;
        running
            .write_all(b"GET /hold HTTP/1.1\r\nHost: test\r\n\r\n")
            .await
            .expect("the request is sent");
        patient("the handler starts", events.started.notified()).await;

        let stopped = std::time::Instant::now();
        server.stop.cancel();
        closed_by_server(&mut idle).await;
        assert!(stopped.elapsed() < limit, "the idle connection closed late");
        assert!(
            !server.serving.is_finished(),
            "the server waits for the running request"
        );

        events.release.notify_one();
        assert_eq!(read_answer(&mut running).await, "released");
        server.end().await;
    }

    #[tokio::test]
    async fn cut_ends_a_running_request() {
        let events = Events::default();
        let mut server = Server::start(router(&events)).await;
        let mut running = server.connect().await;
        running
            .write_all(b"GET /hold HTTP/1.1\r\nHost: test\r\n\r\n")
            .await
            .expect("the request is sent");
        patient("the handler starts", events.started.notified()).await;

        server.stop.cancel();
        server.cut.cancel();
        closed_by_server(&mut running).await;
        patient("the handler is dropped", events.dropped.notified()).await;
        patient("the server ends", &mut server.serving)
            .await
            .expect("the server does not panic");
    }

    #[tokio::test]
    async fn the_handler_sees_the_address_of_the_client() {
        let events = Events::default();
        let server = Server::start(router(&events)).await;
        let mut stream = server.connect().await;
        stream
            .write_all(b"GET /client HTTP/1.1\r\nHost: test\r\n\r\n")
            .await
            .expect("the request is sent");
        let local = stream.local_addr().expect("the client has an address");
        assert_eq!(read_answer(&mut stream).await, local.to_string());
        server.end().await;
    }
}
