//! The CLI's error type.
//!
//! Every user-facing failure is one message line printed to stderr. The
//! variants here keep that message exact while still naming the operation that
//! failed.

use std::fmt;

use crate::signals::StopSignal;

/// A command failed. [`Display`](fmt::Display) is the line stderr shows.
#[derive(Debug)]
pub(crate) enum Error {
    /// A message the CLI builds itself (validation, API errors, hints).
    Message(String),
    /// The server could not be reached. The text is the full message, with the
    /// reason from the error chain.
    Unreachable(String),
    /// The server answered 2xx with a body that is not JSON.
    NotJson,
    /// The server answered 2xx with JSON of another shape. The text names the
    /// field or the rule that does not fit, never a value of the answer.
    Answer(String),
    /// The output could not be written.
    Write {
        /// The file, or "the output" for stdout.
        target: String,
        /// What the operating system said.
        error: std::io::Error,
    },
    /// A request body could not be written as JSON.
    Json(serde_json::Error),
    /// A pow/view setting such as `PORT` or `POWVIEW_DATA_DIR` has a value that
    /// cannot be used. The message names the setting.
    Setting(powview_core::config::SettingError),
    /// A signal stopped an export or a dump to a file before it was finished.
    Stopped(StopSignal),
}

impl Error {
    /// A message error.
    pub(crate) fn message(value: impl Into<String>) -> Self {
        Self::Message(value.into())
    }

    /// The exit code of the program for this error. A stopped command ends
    /// with the code a shell reports for its signal; every other error is 1.
    pub(crate) fn exit_code(&self) -> u8 {
        match self {
            Self::Stopped(signal) => signal.exit_code(),
            _ => 1,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Message(value) | Self::Unreachable(value) => formatter.write_str(value),
            Self::NotJson => formatter.write_str("pow/view sent a response that is not JSON."),
            Self::Answer(reason) => write!(
                formatter,
                "pow/view sent an unexpected answer: {reason}. Is the server the same version as this command?"
            ),
            Self::Write { target, error } => write!(formatter, "Could not write {target}: {error}"),
            Self::Json(error) => error.fmt(formatter),
            Self::Setting(error) => error.fmt(formatter),
            Self::Stopped(_) => formatter.write_str("Stopped before the command was finished."),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Write { error, .. } => Some(error),
            Self::Json(error) => Some(error),
            Self::Setting(error) => Some(error),
            Self::Message(_)
            | Self::Unreachable(_)
            | Self::NotJson
            | Self::Answer(_)
            | Self::Stopped(_) => None,
        }
    }
}

impl From<powview_core::config::SettingError> for Error {
    fn from(error: powview_core::config::SettingError) -> Self {
        Self::Setting(error)
    }
}

impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}
