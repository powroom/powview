//! A small HTTP server for the CLI tests that need an answer the real server
//! never gives: a wrong shape, a path prefix, a download that breaks off, or one
//! that stops in the middle.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::Arc;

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

/// Starts a fake server with `routes` on a free port. Requests with no route
/// get a 404. The server runs until the test process ends.
pub fn start(routes: Vec<Route>) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a local port is free");
    let url = format!(
        "http://{}",
        listener.local_addr().expect("the listener has an address")
    );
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

fn answer(mut stream: std::net::TcpStream, routes: &[Route]) {
    let mut reader = BufReader::new(stream.try_clone().expect("the stream clones"));
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default().to_owned();
    let path = target.split('?').next().unwrap_or_default().to_owned();
    let mut length = 0_usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0_u8; length];
    let _ = reader.read_exact(&mut body);

    let route = routes
        .iter()
        .find(|route| route.method == method && route.path == path);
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
