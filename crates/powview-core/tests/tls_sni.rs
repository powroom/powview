//! Proves that a tunnel connection keeps the real database host as the TLS
//! server name while the socket goes to the local tunnel endpoint.
//!
//! The listener speaks just enough of the PostgreSQL SSL negotiation to see the
//! TLS ClientHello: it reads the 8-byte SSLRequest, answers `S`, then captures
//! the SNI extension. No TLS library or database is needed.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use powview_core::pool::client_config;
use powview_core::tunnel::TunnelEndpoint;
use powview_core::types::{AiAccess, ConnectionColor, ConnectionConfig, SslMode};
use sqlx::Connection;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[tokio::test]
async fn a_tunnel_keeps_the_real_host_as_tls_server_name() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let port = listener.local_addr().expect("address").port();
    let captured = Arc::new(Mutex::new(None));
    let server_captured = Arc::clone(&captured);
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut ssl_request = [0u8; 8];
        socket
            .read_exact(&mut ssl_request)
            .await
            .expect("ssl request");
        assert_eq!(ssl_request, [0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f]);
        socket.write_all(b"S").await.expect("ssl answer");
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let read = socket.read(&mut chunk).await.expect("client hello");
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
            if let Some(name) = parse_sni(&buffer) {
                *server_captured.lock().expect("capture lock") = Some(name);
                break;
            }
        }
    });

    let connection = ConnectionConfig {
        id: "sni".to_owned(),
        name: "SNI".to_owned(),
        color: ConnectionColor::Blue,
        host: "db.example.com".to_owned(),
        port: 5432,
        database: "shop".to_owned(),
        user: "demo".to_owned(),
        password: None,
        password_env: None,
        ssl: SslMode::VerifyFull,
        read_only: false,
        production: false,
        ai_access: AiAccess::Read,
        ssh: None,
        managed: None,
        created_at: String::new(),
        last_used_at: None,
    };
    let config = client_config(
        &connection,
        None,
        Some(TunnelEndpoint {
            host: "127.0.0.1",
            port,
        }),
    )
    .expect("config");
    // The server closes after the ClientHello, so this cannot complete. The
    // captured server name is the behavior under test.
    let _ = tokio::time::timeout(
        Duration::from_secs(5),
        sqlx::PgConnection::connect_with(&config.options),
    )
    .await;
    server.await.expect("server task");
    assert_eq!(
        captured.lock().expect("capture lock").as_deref(),
        Some("db.example.com")
    );
}

/// Parses the server_name extension of a TLS ClientHello. Returns `None` while
/// the buffer is incomplete.
fn parse_sni(buffer: &[u8]) -> Option<String> {
    // TLS record: content type, version (2), length (2).
    if buffer.len() < 5 || buffer[0] != 0x16 {
        return None;
    }
    let record_len = usize::from(u16::from_be_bytes([buffer[3], buffer[4]]));
    if buffer.len() < 5 + record_len {
        return None;
    }
    let handshake = &buffer[5..5 + record_len];
    // Handshake: client_hello (1), length (3).
    if handshake.len() < 4 || handshake[0] != 0x01 {
        return None;
    }
    let hello_len = (usize::from(handshake[1]) << 16)
        | (usize::from(handshake[2]) << 8)
        | usize::from(handshake[3]);
    if handshake.len() < 4 + hello_len {
        return None;
    }
    let body = &handshake[4..4 + hello_len];
    let mut offset = 0;
    offset += 2; // legacy version
    offset += 32; // random
    let session_id_len = usize::from(*body.get(offset)?);
    offset += 1 + session_id_len;
    let cipher_len = usize::from(u16::from_be_bytes([
        *body.get(offset)?,
        *body.get(offset + 1)?,
    ]));
    offset += 2 + cipher_len;
    let compression_len = usize::from(*body.get(offset)?);
    offset += 1 + compression_len;
    let extension_len = usize::from(u16::from_be_bytes([
        *body.get(offset)?,
        *body.get(offset + 1)?,
    ]));
    offset += 2;
    let end = offset.checked_add(extension_len)?;
    if body.len() < end {
        return None;
    }
    while offset + 4 <= end {
        let extension_type = u16::from_be_bytes([body[offset], body[offset + 1]]);
        let extension_size = usize::from(u16::from_be_bytes([body[offset + 2], body[offset + 3]]));
        offset += 4;
        let extension = body.get(offset..offset + extension_size)?;
        if extension_type == 0 {
            // server_name_list length (2), name type (1), name length (2).
            let list_len = usize::from(u16::from_be_bytes([extension[0], extension[1]]));
            let list = extension.get(2..2 + list_len)?;
            if list.first() != Some(&0) {
                return None;
            }
            let name_len = usize::from(u16::from_be_bytes([list[1], list[2]]));
            return String::from_utf8(list.get(3..3 + name_len)?.to_vec()).ok();
        }
        offset += extension_size;
    }
    None
}
