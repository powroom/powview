//! TLS and the ways to sign in, against a small server inside the test.
//!
//! The server speaks the first messages of the PostgreSQL protocol and remembers what the client
//! sent. No database is needed. `connection.rs` and `openssh.rs` sign in to a real one.

use std::net::SocketAddr;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use powview_core::connections::types::SslMode;
use powview_core::postgres::{ConnectError, ConnectOptions, Connector, PgError};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::sign::{CertifiedKey, SingleCertAndKey};
use rustls::version::{TLS12, TLS13};
use rustls::{ServerConfig, SupportedProtocolVersion};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

mod common;

use common::TcpPassage;

/// A version 1 certificate for `db.example.com`, signed with its own Ed25519 key. OpenSSL 3.0 makes
/// one from the key [`private_key`]`(1)` with `openssl req -new` and `openssl x509 -req -signkey`, as
/// PostgreSQL's documentation describes it.
const SELF_SIGNED: &str = "MIHbMIGOAgEBMAUGAytlcDAZMRcwFQYDVQQDDA5kYi5leGFtcGxlLmNvbTAgFw0yNjEyMjMxMDEzMzlaGA8yMTI2MTEyOTEwMTMzOVowGTEXMBUGA1UEAwwOZGIuZXhhbXBsZS5jb20wKjAFBgMrZXADIQCKiOPddAnxlf1S2y08ul1yymcJvx2UEhvzdIgBtA9vXDAFBgMrZXADQQB0xLwqaLjcPskemEuYvcHlR50GAkqZbBYFDF11ogh6QDtqfaLrfmquAXMc/CjPj+/LIyQN7u2gZFWOkkMm+9gA";

/// A certificate for the same key, signed by an authority with ECDSA and SHA-256.
const SIGNED_WITH_SHA_256: &str = "MIHkMIGMAgECMAoGCCqGSM49BAMCMBIxEDAOBgNVBAMMB1Rlc3QgQ0EwIBcNMjYxMjIzMTAxMzM5WhgPMjEyNjExMjkxMDEzMzlaMBkxFzAVBgNVBAMMDmRiLmV4YW1wbGUuY29tMCowBQYDK2VwAyEAiojj3XQJ8ZX9UtstPLpdcspnCb8dlBIb83SIAbQPb1wwCgYIKoZIzj0EAwIDRwAwRAIgfkRrPgZsh4x/JdHY52OPIIhM0w8lOPhSg9g2HSzTMksCID42Yj3WoC5020UWqBZ/dmcra/vo3npUQ0Mx6Ar7fP3c";

/// An Ed25519 key made of 32 times the same byte.
fn private_key(byte: u8) -> PrivateKeyDer<'static> {
    let mut key = vec![
        0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04,
        0x20,
    ];
    key.extend([byte; 32]);
    PrivatePkcs8KeyDer::from(key).into()
}

fn tls_server(
    certificate: &str,
    key: u8,
    version: &'static SupportedProtocolVersion,
) -> TlsAcceptor {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let certificate = CertificateDer::from(STANDARD.decode(certificate).expect("base64"));
    let key = provider
        .key_provider
        .load_private_key(private_key(key))
        .expect("the key loads");
    let certified = CertifiedKey::new(vec![certificate], key);
    let config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[version])
        .expect("the version is supported")
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(SingleCertAndKey::from(certified)));
    TlsAcceptor::from(Arc::new(config))
}

/// What the server asks the client for, before it refuses the sign-in.
#[derive(Clone, Copy)]
enum Ask {
    /// Nothing.
    Nothing,
    /// The authentication request with this number and these bytes.
    Method(i32, &'static [u8]),
}

/// SCRAM with and without channel binding.
const SCRAM_PLUS: Ask = Ask::Method(10, b"SCRAM-SHA-256-PLUS\0SCRAM-SHA-256\0\0");
const SCRAM: Ask = Ask::Method(10, b"SCRAM-SHA-256\0\0");

/// What the server saw.
#[derive(Debug, Default)]
struct Seen {
    /// The host name in the TLS handshake.
    server_name: Option<String>,
    /// The startup message, without its length and version.
    startup: String,
    /// The answer to [`Ask::Method`], as text.
    answer: String,
}

/// Starts a server for one connection. It uses TLS when `tls` is given, asks for `ask`, reads the
/// answer and ends the sign-in with SQLSTATE 57P03.
async fn server(tls: Option<TlsAcceptor>, ask: Ask) -> (u16, JoinHandle<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
    let port = listener.local_addr().expect("an address").port();
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("a client");
        let Some(tls) = tls else {
            return serve(socket, ask).await;
        };
        let mut request = [0; 8];
        socket.read_exact(&mut request).await.expect("a request");
        assert_eq!(request, [0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f], "SSLRequest");
        socket.write_all(b"S").await.expect("the answer is sent");
        let Ok(socket) = tls.accept(socket).await else {
            return Seen::default();
        };
        let server_name = socket.get_ref().1.server_name().map(str::to_owned);
        Seen {
            server_name,
            ..serve(socket, ask).await
        }
    });
    (port, task)
}

async fn serve(mut socket: impl AsyncRead + AsyncWrite + Unpin, ask: Ask) -> Seen {
    let mut seen = Seen::default();
    // A client that gives up closes the socket, which ends the reads below early.
    let Ok(startup) = read_body(&mut socket).await else {
        return seen;
    };
    seen.startup = String::from_utf8_lossy(&startup[4..]).replace('\0', " ");
    if let Ask::Method(number, data) = ask {
        let mut body = number.to_be_bytes().to_vec();
        body.extend_from_slice(data);
        send(&mut socket, b'R', &body).await;
        let Ok(b'p') = socket.read_u8().await else {
            return seen;
        };
        let answer = read_body(&mut socket).await.expect("an answer");
        seen.answer = String::from_utf8_lossy(&answer).into_owned();
    }
    send(
        &mut socket,
        b'E',
        b"SFATAL\0C57P03\0Mthe test ends here\0\0",
    )
    .await;
    // Wait for the client, so the message is not lost.
    let _ = socket.read_u8().await;
    seen
}

async fn read_body(socket: &mut (impl AsyncRead + Unpin)) -> std::io::Result<Vec<u8>> {
    let length = socket.read_u32().await?;
    let mut body = vec![0; length as usize - 4];
    socket.read_exact(&mut body).await?;
    Ok(body)
}

async fn send(socket: &mut (impl AsyncWrite + Unpin), tag: u8, body: &[u8]) {
    let mut message = vec![tag];
    message.extend((body.len() as u32 + 4).to_be_bytes());
    message.extend_from_slice(body);
    socket.write_all(&message).await.expect("a message is sent");
    socket.flush().await.expect("a message is sent");
}

fn options(port: u16, ssl: SslMode) -> ConnectOptions {
    ConnectOptions {
        host: "127.0.0.1".to_owned(),
        port,
        tunnel: None,
        user: "demo".to_owned(),
        password: Some("secret".to_owned()),
        database: "shop".to_owned(),
        ssl,
        read_only: false,
    }
}

/// Connects, which always fails here, and returns the reason.
async fn refusal(options: ConnectOptions) -> ConnectError {
    let connector = Connector::new(options).expect("the options are valid");
    match connector.connect().await.expect_err("the server refuses") {
        PgError::Connect { source, .. } => source,
        other => panic!("not a connection error: {other}"),
    }
}

/// Whether the client got through to the end of the sign-in.
fn reached_the_end(reason: &ConnectError) -> bool {
    matches!(reason, ConnectError::Server(message) if message.code == "57P03")
}

#[tokio::test]
async fn require_accepts_the_certificates_from_the_postgresql_documentation() {
    for version in [&TLS13, &TLS12] {
        let (port, server) = server(Some(tls_server(SELF_SIGNED, 1, version)), Ask::Nothing).await;
        let reason = refusal(options(port, SslMode::Require)).await;
        assert!(reached_the_end(&reason), "{version:?}: {reason:?}");
        let seen = server.await.expect("the server ends");
        assert_eq!(
            seen.startup,
            "client_encoding UTF8 user demo database shop application_name powview  "
        );
    }
}

#[tokio::test]
async fn require_refuses_a_server_without_the_key_of_its_certificate() {
    for version in [&TLS13, &TLS12] {
        let (port, _server) = server(Some(tls_server(SELF_SIGNED, 2, version)), Ask::Nothing).await;
        let reason = refusal(options(port, SslMode::Require)).await;
        assert!(
            matches!(&reason, ConnectError::Tls(error) if error.to_string().contains("BadSignature")),
            "{version:?}: {reason:?}"
        );
    }
}

#[tokio::test]
async fn verify_full_refuses_a_certificate_that_nobody_trusts() {
    let tls = tls_server(SIGNED_WITH_SHA_256, 1, &TLS13);
    let (port, _server) = server(Some(tls), Ask::Nothing).await;
    let reason = refusal(options(port, SslMode::VerifyFull)).await;
    assert!(matches!(reason, ConnectError::Tls(_)), "{reason:?}");
}

#[tokio::test]
async fn a_tunnel_keeps_the_name_of_the_real_host() {
    let tls = tls_server(SELF_SIGNED, 1, &TLS13);
    let (port, server) = server(Some(tls), Ask::Nothing).await;
    let reason = refusal(ConnectOptions {
        host: "db.example.com".to_owned(),
        tunnel: Some(Arc::new(TcpPassage::new("127.0.0.1", port))),
        ..options(5432, SslMode::Require)
    })
    .await;
    assert!(reached_the_end(&reason), "{reason:?}");
    let seen = server.await.expect("the server ends");
    assert_eq!(seen.server_name.as_deref(), Some("db.example.com"));
}

#[tokio::test]
async fn a_server_without_tls_is_refused() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
    let port = listener.local_addr().expect("an address").port();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("a client");
        socket.write_all(b"N").await.expect("the answer is sent");
        let _ = socket.read_to_end(&mut Vec::new()).await;
    });
    let reason = refusal(options(port, SslMode::Require)).await;
    assert!(matches!(reason, ConnectError::TlsRefused), "{reason:?}");
}

#[tokio::test]
async fn bytes_in_front_of_the_tls_handshake_do_not_count() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
    let port = listener.local_addr().expect("an address").port();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("a client");
        // "Authentication is done", as somebody between the client and the server could add it.
        let answer = b"SR\0\0\0\x08\0\0\0\0";
        socket.write_all(answer).await.expect("the answer is sent");
        let _ = socket.read_to_end(&mut Vec::new()).await;
    });
    let reason = refusal(options(port, SslMode::Require)).await;
    assert!(matches!(reason, ConnectError::Tls(_)), "{reason:?}");
}

#[tokio::test]
async fn scram_is_tied_to_the_tls_connection_when_both_sides_can() {
    let cases = [
        // (certificate, offer, chosen mechanism, start of the client's message)
        (
            SIGNED_WITH_SHA_256,
            SCRAM_PLUS,
            "SCRAM-SHA-256-PLUS\0",
            "p=tls-server-end-point,,",
        ),
        // The client could, the server does not offer it.
        (SIGNED_WITH_SHA_256, SCRAM, "SCRAM-SHA-256\0", "y,,"),
        // An Ed25519 signature has no hash of its own to tie the sign-in to.
        (SELF_SIGNED, SCRAM_PLUS, "SCRAM-SHA-256\0", "n,,"),
    ];
    for (certificate, ask, mechanism, start) in cases {
        let (port, server) = server(Some(tls_server(certificate, 1, &TLS13)), ask).await;
        let reason = refusal(options(port, SslMode::Require)).await;
        assert!(reached_the_end(&reason), "{reason:?}");
        let answer = server.await.expect("the server ends").answer;
        assert!(answer.starts_with(mechanism), "{answer:?}");
        // The message comes right after the mechanism and its length, which has four bytes.
        assert!(
            answer[mechanism.len() + 4..].starts_with(start),
            "{answer:?}"
        );
    }
}

#[tokio::test]
async fn the_password_goes_out_in_the_form_the_server_asks_for() {
    let cases = [
        (Ask::Method(3, b""), "secret\0"),
        // md5(md5("secret" + "demo") + salt)
        (
            Ask::Method(5, b"salt"),
            "md503f5292c837f452fd0b7f0753da0a268\0",
        ),
    ];
    for (ask, expected) in cases {
        let (port, server) = server(None, ask).await;
        let reason = refusal(options(port, SslMode::Disable)).await;
        assert!(reached_the_end(&reason), "{reason:?}");
        assert_eq!(server.await.expect("the server ends").answer, expected);
    }
}

#[tokio::test]
async fn a_sign_in_that_cannot_work_says_why() {
    let (port, _server) = server(None, SCRAM).await;
    let without_password = ConnectOptions {
        password: None,
        ..options(port, SslMode::Disable)
    };
    let reason = refusal(without_password).await;
    assert!(
        matches!(reason, ConnectError::PasswordMissing),
        "{reason:?}"
    );

    // 7 is GSSAPI. An unknown SCRAM variant is not supported either.
    for ask in [Ask::Method(7, b""), Ask::Method(10, b"SCRAM-SHA-512\0\0")] {
        let (port, _server) = server(None, ask).await;
        let reason = refusal(options(port, SslMode::Disable)).await;
        assert!(matches!(reason, ConnectError::SignInMethod), "{reason:?}");
    }
}

/// The clock stands still while something happens and jumps ahead when everything waits.
#[tokio::test(start_paused = true)]
async fn a_silent_server_does_not_hold_the_request_forever() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
    let port = listener.local_addr().expect("an address").port();
    let reason = refusal(options(port, SslMode::Disable)).await;
    assert!(matches!(reason, ConnectError::Timeout), "{reason:?}");
}

#[tokio::test]
async fn errors_name_the_address_and_never_the_password() {
    // The socket holds the port for the test, and it is bound without a listen call. Nothing else
    // can take the port, and a connection to it is refused.
    let socket = TcpSocket::new_v4().expect("a socket");
    socket
        .bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .expect("a free port");
    let port = socket.local_addr().expect("an address").port();
    let connector = Connector::new(options(port, SslMode::Disable)).expect("options");
    let error = connector.connect().await.expect_err("nothing listens");
    assert_eq!(
        error.to_string(),
        format!(
            "Connection refused. Is PostgreSQL running, and can this machine reach it? (127.0.0.1:{port})"
        )
    );
    let debug = format!("{connector:?}");
    assert!(
        debug.contains("demo") && !debug.contains("secret"),
        "{debug}"
    );
}
