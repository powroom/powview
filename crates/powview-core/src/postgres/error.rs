//! Errors from PostgreSQL and from the way to it.

use std::error::Error;
use std::fmt;
use std::io;

use fallible_iterator::FallibleIterator;
use postgres_protocol::message::backend::ErrorFields;

/// An error or a notice, with the fields PostgreSQL sent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerMessage {
    /// `ERROR`, `FATAL`, `WARNING`, `NOTICE`, ..., never translated.
    pub severity: String,
    /// The SQLSTATE.
    pub code: String,
    /// The primary message.
    pub message: String,
    /// More about the problem.
    pub detail: Option<String>,
    /// What to do about it.
    pub hint: Option<String>,
    /// The character in the statement the message is about, counted from 1.
    pub position: Option<usize>,
    /// The functions that were running.
    pub context: Option<String>,
    /// The column the message is about.
    pub column: Option<String>,
    /// The constraint the message is about.
    pub constraint: Option<String>,
}

impl ServerMessage {
    /// Reads the fields of an error or notice message. Before the sign-in is complete the server
    /// writes in its own encoding, so a field may hold bytes that are not UTF-8.
    pub(super) fn read(mut fields: ErrorFields<'_>) -> io::Result<Self> {
        let mut message = Self::default();
        while let Some(field) = fields.next()? {
            let value = String::from_utf8_lossy(field.value_bytes()).into_owned();
            match field.type_() {
                // `S` is in the language of the server and `V` is not. A pooler in front of the
                // server may send only `S`.
                b'S' if message.severity.is_empty() => message.severity = value,
                b'V' => message.severity = value,
                b'C' => message.code = value,
                b'M' => message.message = value,
                b'D' => message.detail = Some(value),
                b'H' => message.hint = Some(value),
                b'P' => message.position = value.parse().ok(),
                b'W' => message.context = Some(value),
                b'c' => message.column = Some(value),
                b'n' => message.constraint = Some(value),
                _ => {}
            }
        }
        Ok(message)
    }
}

impl fmt::Display for ServerMessage {
    /// The message with its detail and hint, one per line.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)?;
        if let Some(detail) = &self.detail {
            write!(formatter, "\n{detail}")?;
        }
        if let Some(hint) = &self.hint {
            write!(formatter, "\nHint: {hint}")?;
        }
        Ok(())
    }
}

/// A request to PostgreSQL that failed. The text is written for the user.
#[derive(Debug)]
pub enum PgError {
    /// No connection could be opened.
    Connect {
        /// `host:port` of the database.
        address: String,
        /// What went wrong.
        source: ConnectError,
    },
    /// The request to stop a statement could not be sent.
    Cancel {
        /// `host:port` of the database.
        address: String,
        /// What went wrong.
        source: ConnectError,
    },
    /// Every connection of the pool was in use for too long.
    Busy,
    /// The pool was closed, because the connection was changed or removed.
    PoolClosed,
    /// PostgreSQL refused the request.
    Server(Box<ServerMessage>),
    /// The connection broke, or the server sent something that is not the PostgreSQL protocol.
    Io(io::Error),
    /// The statement wants to exchange a file over the connection (`COPY ... FROM STDIN`).
    CopyTransfer,
    /// The request could not be written, for example because a text holds a NUL character.
    Request(Box<dyn Error + Send + Sync>),
    /// A query that always returns a row returned none.
    NoRow,
    /// A value does not fit the Rust type it is read into.
    Value {
        /// The column.
        column: String,
        /// Why it could not be read.
        source: Box<dyn Error + Send + Sync>,
    },
}

/// Why no connection could be opened.
#[derive(Debug)]
pub enum ConnectError {
    /// The server could not be reached, or it closed the connection.
    Io(io::Error),
    /// Opening the connection took too long.
    Timeout,
    /// The server does not support TLS.
    TlsRefused,
    /// TLS could not be set up, for example because the certificate is not trusted.
    Tls(io::Error),
    /// The system's certificates could not be loaded.
    Certificates(rustls::Error),
    /// TLS could not be prepared, for a reason other than the system's certificates. Boxed to keep
    /// the error types small.
    TlsSetup(Box<rustls::Error>),
    /// The host name cannot be the name in a certificate.
    ServerName,
    /// The server asks for a password and the connection has none.
    PasswordMissing,
    /// The server asks for a way to sign in that is not supported, such as Kerberos.
    SignInMethod,
    /// The server refused the connection, for example because the password is wrong.
    Server(Box<ServerMessage>),
}

impl PgError {
    /// What PostgreSQL itself reported, if the error comes from there.
    pub fn server(&self) -> Option<&ServerMessage> {
        match self {
            Self::Server(message)
            | Self::Connect {
                source: ConnectError::Server(message),
                ..
            } => Some(message),
            _ => None,
        }
    }

    /// The SQLSTATE of an error that PostgreSQL reported.
    pub fn code(&self) -> Option<&str> {
        self.server().map(|message| message.code.as_str())
    }
}

impl fmt::Display for PgError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connect { address, source } => source.describe(address, formatter),
            Self::Cancel { address, source } => {
                formatter
                    .write_str("Could not stop the statement, so it may still be running. ")?;
                source.describe(address, formatter)
            }
            Self::Busy => formatter.write_str(
                "All connections to this database are in use. Try again when a running query has finished.",
            ),
            Self::PoolClosed => {
                formatter.write_str("This connection was changed or removed. Try again.")
            }
            Self::Server(message) => write!(formatter, "{message}"),
            Self::Io(error) => write!(formatter, "The connection to PostgreSQL broke: {error}"),
            Self::CopyTransfer => formatter.write_str(
                "COPY from STDIN or to STDOUT needs a file. Use the import and export tools instead.",
            ),
            Self::Request(error) => write!(formatter, "The statement cannot be sent: {error}"),
            Self::NoRow => formatter.write_str("The query returned no row."),
            Self::Value { column, source } => {
                write!(formatter, "Could not read the column {column}: {source}")
            }
        }
    }
}

impl ConnectError {
    /// Writes the message for the database at `address`.
    fn describe(&self, address: &str, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) if error.kind() == io::ErrorKind::ConnectionRefused => write!(
                formatter,
                "Connection refused. Is PostgreSQL running, and can this machine reach it? ({address})"
            ),
            Self::Io(error) => write!(formatter, "Could not connect to {address}: {error}"),
            Self::Timeout => write!(formatter, "Connecting to {address} took too long."),
            Self::TlsRefused => write!(formatter, "The server at {address} does not support TLS."),
            Self::Tls(error) => write!(formatter, "Could not set up TLS with {address}: {error}"),
            Self::Certificates(error) => {
                write!(
                    formatter,
                    "Could not load the system's certificates: {error}"
                )
            }
            Self::TlsSetup(error) => {
                write!(formatter, "Could not prepare TLS for {address}: {error}")
            }
            Self::ServerName => write!(
                formatter,
                "TLS needs a host name or an IP address, which {address} is not."
            ),
            Self::PasswordMissing => {
                write!(formatter, "The server at {address} asks for a password.")
            }
            Self::SignInMethod => write!(
                formatter,
                "The server at {address} asks for a sign-in method that pow/view does not support."
            ),
            Self::Server(message) => write!(formatter, "{message}"),
        }
    }
}

impl Error for PgError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Connect {
                source: ConnectError::Io(error) | ConnectError::Tls(error),
                ..
            }
            | Self::Cancel {
                source: ConnectError::Io(error) | ConnectError::Tls(error),
                ..
            }
            | Self::Io(error) => Some(error),
            Self::Connect {
                source: ConnectError::Certificates(error),
                ..
            } => Some(error),
            Self::Connect {
                source: ConnectError::TlsSetup(error),
                ..
            } => Some(error.as_ref()),
            Self::Request(source) | Self::Value { source, .. } => Some(source.as_ref()),
            _ => None,
        }
    }
}

impl From<ServerMessage> for PgError {
    fn from(message: ServerMessage) -> Self {
        Self::Server(Box::new(message))
    }
}

impl From<io::Error> for PgError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<ServerMessage> for ConnectError {
    fn from(message: ServerMessage) -> Self {
        Self::Server(Box::new(message))
    }
}

impl From<io::Error> for ConnectError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[cfg(test)]
mod tests {
    use bytes::{BufMut, BytesMut};
    use postgres_protocol::message::backend::Message;

    use super::ServerMessage;

    /// Reads a notice with these fields, as the server writes them.
    fn notice(fields: &[(u8, &str)]) -> ServerMessage {
        let mut body = BytesMut::new();
        for (kind, value) in fields {
            body.put_u8(*kind);
            body.put_slice(value.as_bytes());
            body.put_u8(0);
        }
        body.put_u8(0);
        let mut message = BytesMut::new();
        message.put_u8(b'N');
        message.put_i32(i32::try_from(body.len() + 4).expect("a short message"));
        message.put_slice(&body);
        match Message::parse(&mut message).expect("a message") {
            Some(Message::NoticeResponse(body)) => {
                ServerMessage::read(body.fields()).expect("fields")
            }
            _ => panic!("not a notice"),
        }
    }

    #[test]
    fn the_severity_is_not_translated() {
        let translated = notice(&[(b'S', "WARNUNG"), (b'V', "WARNING"), (b'M', "Hallo")]);
        assert_eq!(translated.severity, "WARNING");
        assert_eq!(translated.message, "Hallo");
        assert_eq!(notice(&[(b'S', "FATAL")]).severity, "FATAL");
    }
}
