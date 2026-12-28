//! The query strings of `/api/databases`.
//!
//! Serde reads the names: the connection id is a [`Reference`], and a database name
//! is an [`Identifier`]. A blank name is a 400 from the type, which names the field.

use serde::Deserialize;

use crate::http::values::{Identifier, Reference};

/// The `connectionId` every database read needs.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConnectionQuery {
    pub(crate) connection_id: Reference,
}

/// The `scope` of the database list. Absent is the default list; `all` adds the templates and the
/// closed databases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum DatabaseScope {
    /// Every database, including templates and closed ones.
    All,
}

/// The `GET /api/databases` query: the connection and the optional scope.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ListQuery {
    pub(crate) connection_id: Reference,
    pub(crate) scope: Option<DatabaseScope>,
}

/// The `server-info` query: the connection and the database to connect to.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ServerInfoQuery {
    pub(crate) connection_id: Reference,
    pub(crate) database: Identifier,
}
