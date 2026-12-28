//! The query strings of `/api/roles`.
//!
//! Serde reads the names: the connection id is a [`Reference`], and a database name
//! is an [`Identifier`]. A blank name is a 400 from the type, which names the field.

use serde::Deserialize;

use crate::http::values::{Identifier, Reference};

/// The `connectionId` the role list and the role names need.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConnectionQuery {
    pub(crate) connection_id: Reference,
}

/// The `privileges` query: the connection and the open database.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PrivilegesQuery {
    pub(crate) connection_id: Reference,
    pub(crate) database: Identifier,
}
