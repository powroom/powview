//! The error of the catalog reads and of the administration requests.

use std::error::Error;
use std::fmt;

use crate::connections::pool::PoolError;
use crate::connections::types::ReadOnlyConnection;
use crate::postgres::PgError;

/// Why a catalog read or an administration request failed.
#[derive(Debug)]
pub enum AdminError {
    /// PostgreSQL refused a query, or the connection broke.
    Postgres(PgError),
    /// An object that was asked for does not exist, such as a relation or a role.
    NotFound(String),
    /// The change cannot be made as asked. The text says why.
    Refused(String),
    /// The connection is read-only.
    ReadOnly(ReadOnlyConnection),
    /// No connection could be opened.
    Pool(PoolError),
    /// Some changes run from another database than the one they change. None of these could be
    /// reached.
    NoMaintenanceDatabase {
        /// The databases that were tried, in order.
        tried: Vec<String>,
        /// The error of the last attempt.
        source: PoolError,
    },
}

impl fmt::Display for AdminError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Postgres(error) => error.fmt(formatter),
            Self::NotFound(message) | Self::Refused(message) => formatter.write_str(message),
            Self::ReadOnly(error) => error.fmt(formatter),
            Self::Pool(error) => error.fmt(formatter),
            Self::NoMaintenanceDatabase { tried, source } => write!(
                formatter,
                "Could not connect to {} to run this change. {source}",
                tried.join(" or ")
            ),
        }
    }
}

impl Error for AdminError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Postgres(error) => Some(error),
            Self::NotFound(_) | Self::Refused(_) => None,
            Self::ReadOnly(error) => Some(error),
            Self::Pool(error) => Some(error),
            Self::NoMaintenanceDatabase { source, .. } => Some(source),
        }
    }
}

impl From<PgError> for AdminError {
    fn from(error: PgError) -> Self {
        Self::Postgres(error)
    }
}

impl From<PoolError> for AdminError {
    fn from(error: PoolError) -> Self {
        Self::Pool(error)
    }
}

impl From<ReadOnlyConnection> for AdminError {
    fn from(error: ReadOnlyConnection) -> Self {
        Self::ReadOnly(error)
    }
}
