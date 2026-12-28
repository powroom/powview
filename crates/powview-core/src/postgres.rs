//! Connections to PostgreSQL.
//!
//! [`Pool`] opens connections and keeps them, [`Connection`] runs statements on one of them, and
//! [`PgError`] says what went wrong. The messages of the wire protocol come from
//! `postgres-protocol` and the binary value formats from `postgres-types`.
//!
//! Statements go through the extended query protocol, unnamed; only fixed commands such as `ROLLBACK`
//! use the simple one. In the extended protocol PostgreSQL refuses a text with more than one
//! command, and it reports the columns with their types, the
//! command tag and whether a transaction is open, so nothing has to be guessed from the text of a
//! statement. `docs/architecture.md` explains why this is not a ready-made client.

mod connect;
mod connection;
mod error;
mod pool;
mod row;
mod tls;

#[cfg(test)]
pub(crate) use connect::NoPassage;
pub use connect::{CONNECT_TIMEOUT, ConnectOptions, Connector, Passage, Socket};
pub use connection::{
    APPLICATION_NAME, Answer, CancelToken, Connection, Notices, Prepared, Query, TransactionStatus,
};
pub use error::{ConnectError, PgError, ServerMessage};
pub use pool::{MAX_CONNECTIONS, Pool, PooledConnection, Rows};
pub use row::{Cell, Column, Letter, Row};
