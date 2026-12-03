//! The CLI's error type.
//!
//! Every user-facing failure in the reference is a JavaScript `Error` whose
//! `message` is printed to stderr by `main`. The variants here keep that
//! message exact while still naming the operation that failed.

use std::fmt;

/// A command failed. [`Display`](fmt::Display) is the line stderr shows.
#[derive(Debug)]
pub(crate) enum Error {
    /// A message the reference builds itself (validation, API errors, hints).
    Message(String),
    /// The server could not be reached; the URL is already formatted.
    Unreachable(String),
    /// The server answered 2xx with a body that is not JSON.
    NotJson,
    /// A local file could not be read or written.
    Io(std::io::Error),
    /// Serializing a request body failed (cannot happen for our value types).
    Json(serde_json::Error),
}

impl Error {
    /// A reference message.
    pub(crate) fn message(value: impl Into<String>) -> Self {
        Self::Message(value.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Message(value) => formatter.write_str(value),
            Self::Unreachable(value) => formatter.write_str(value),
            Self::NotJson => formatter.write_str("pow/view sent a response that is not JSON."),
            Self::Io(error) => error.fmt(formatter),
            Self::Json(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Json(error) => Some(error),
            Self::Message(_) | Self::Unreachable(_) | Self::NotJson => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}
