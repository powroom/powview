//! A small HTTP server for the CLI tests that need an answer the real server
//! never gives: a wrong shape, a path prefix, a download that breaks off, one
//! that stops in the middle, or a request that the test answers itself.

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, mpsc};
use std::time::Duration;

/// One canned answer.
#[derive(Clone)]
pub struct Route {
    /// The HTTP method, for example `GET`.
    pub method: &'static str,
    /// The exact request path, without the query.
    pub path: &'static str,
    /// The status code of the answer.
    pub status: u16,
    /// The body. It is sent in full, or cut to its first bytes when `truncate` is set.
    pub body: String,
    /// Declares the full length but sends only the first 3 bytes, then closes.
    pub truncate: bool,
    /// Declares the full length, sends only the first 3 bytes, then keeps the
    /// connection open without sending more. Takes precedence over `truncate`.
    pub stall: bool,
}

/// A running fake server.
pub struct Fake {
    /// Where it listens, `http://127.0.0.1:<port>`, without a path.
    pub url: String,
}

/// A running fake server whose requests the test answers one by one.
pub struct Manual {
    /// Where it listens, `http://127.0.0.1:<port>`, without a path.
    pub url: String,
    /// Each request as it arrives. The test answers it through [`Arrival::answer`].
    pub arrivals: mpsc::Receiver<Arrival>,
}

/// One request that a [`Manual`] server received.
pub struct Arrival {
    /// The HTTP method.
    pub method: String,
    /// The request path, without the query.
    pub path: String,
    /// The headers, with their names in lower case, in the order they came.
    pub headers: Vec<(String, String)>,
    /// The body.
    pub body: String,
    /// Sends the status and body of the answer. Dropping it without a value
    /// ends the connection without an answer.
    pub answer_tx: mpsc::Sender<(u16, String)>,
    /// Receives `()` when the client closes the connection before the answer.
    pub closed: mpsc::Receiver<()>,
}

impl Arrival {
    /// The value of the header `name` (lower case), when the request has it.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// Answers the request with `status` and `body` as JSON.
    pub fn answer(&self, status: u16, body: &str) {
        self.answer_tx
            .send((status, body.to_owned()))
            .expect("the fake server still waits for the answer");
    }
}

/// Starts a fake server with `routes` on a free port. Requests with no route
/// get a 404. The server runs until the test process ends.
pub fn start(routes: Vec<Route>) -> Fake {
    let listener = bind();
    let url = url_of(&listener);
    let routes = Arc::new(routes);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let routes = Arc::clone(&routes);
            std::thread::spawn(move || answer(stream, &routes));
        }
    });
    Fake { url }
}

/// Starts a fake server that hands every request to the test through
/// [`Manual::arrivals`]. The server runs until the test process ends.
pub fn start_manual() -> Manual {
    let listener = bind();
    let url = url_of(&listener);
    let (arrivals_tx, arrivals) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let arrivals_tx = arrivals_tx.clone();
            std::thread::spawn(move || answer_manual(stream, &arrivals_tx));
        }
    });
    Manual { url, arrivals }
}

fn bind() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").expect("a local port is free")
}

fn url_of(listener: &TcpListener) -> String {
    format!(
        "http://{}",
        listener.local_addr().expect("the listener has an address")
    )
}

/// One request as the server read it.
struct Request {
    /// The HTTP method.
    method: String,
    /// The request path, without the query.
    path: String,
    /// The headers, names in lower case.
    headers: Vec<(String, String)>,
    /// The body.
    body: String,
}

/// Reads the request line, the headers and the body. `None` when the client
/// closed the connection before the request line.
fn read_request(stream: &TcpStream) -> Option<Request> {
    let mut reader = BufReader::new(stream.try_clone().expect("the stream clones"));
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return None;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default().to_owned();
    let path = target.split('?').next().unwrap_or_default().to_owned();
    let mut headers = Vec::new();
    let mut length = 0_usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim().to_owned();
            if name == "content-length" {
                length = value.parse().unwrap_or(0);
            }
            headers.push((name, value));
        }
    }
    let mut body = vec![0_u8; length];
    let _ = reader.read_exact(&mut body);
    Some(Request {
        method,
        path,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

/// Writes a complete JSON answer and ends the connection.
fn respond(stream: &mut TcpStream, status: u16, body: &str) {
    let reason = if status == 200 { "OK" } else { "Error" };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

fn answer(mut stream: TcpStream, routes: &[Route]) {
    let Some(request) = read_request(&stream) else {
        return;
    };
    let route = routes
        .iter()
        .find(|route| route.method == request.method && route.path == request.path);
    let (status, body, truncate, stall) = match route {
        Some(route) => (
            route.status,
            route.body.as_str(),
            route.truncate,
            route.stall,
        ),
        None => (404, "{\"error\":{\"message\":\"no route\"}}", false, false),
    };
    let reason = if status == 200 { "OK" } else { "Error" };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    if stall {
        let _ = stream.write_all(&body.as_bytes()[..3.min(body.len())]);
        let _ = stream.flush();
        // Holds the connection until the test process ends or the client goes away.
        std::thread::sleep(std::time::Duration::from_secs(60));
        return;
    }
    if truncate {
        let _ = stream.write_all(&body.as_bytes()[..3.min(body.len())]);
    } else {
        let _ = stream.write_all(body.as_bytes());
    }
    let _ = stream.flush();
}

/// Hands the request to the test, then waits for the test's answer. While it
/// waits, it checks whether the client has closed the connection.
fn answer_manual(mut stream: TcpStream, arrivals: &mpsc::Sender<Arrival>) {
    let Some(request) = read_request(&stream) else {
        return;
    };
    let (answer_tx, answer_rx) = mpsc::channel();
    let (closed_tx, closed_rx) = mpsc::channel();
    let arrival = Arrival {
        method: request.method,
        path: request.path,
        headers: request.headers,
        body: request.body,
        answer_tx,
        closed: closed_rx,
    };
    if arrivals.send(arrival).is_err() {
        return;
    }
    loop {
        match answer_rx.recv_timeout(Duration::from_millis(10)) {
            Ok((status, body)) => {
                respond(&mut stream, status, &body);
                return;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if client_closed(&stream) {
                    let _ = closed_tx.send(());
                    return;
                }
            }
        }
    }
}

/// Whether the client has closed its end. A connection that is open has no
/// data to read, so the peek would block.
fn client_closed(stream: &TcpStream) -> bool {
    if stream.set_nonblocking(true).is_err() {
        return false;
    }
    let mut probe = [0_u8; 1];
    let closed = match stream.peek(&mut probe) {
        Ok(read) => read == 0,
        Err(error) => error.kind() != ErrorKind::WouldBlock,
    };
    let _ = stream.set_nonblocking(false);
    closed
}
