//! Lossless text rows from PostgreSQL (the `rawTypes` equivalent).
//!
//! Dynamic result sets travel through the simple protocol (`sqlx::raw_sql`),
//! which returns every value as the text PostgreSQL printed. This module maps
//! those values to [`Cell`] exactly like `rawTypes` in
//! `src/server/pool.server.ts`: text stays text, `bool` (OID 16) becomes a
//! real boolean, NULL stays null.
//!
//! Values that arrive in binary format are an error, never silently read as
//! text: `as_str` on binary numbers corrupts them (pinned by
//! `prepared_statement_values_are_binary` in the Phase 0 spike).

use serde::Deserialize;
use serde::Serialize;
use sqlx::postgres::{PgRow, PgValueFormat};
use sqlx::{Column as _, Row, ValueRef};

/// PostgreSQL's `bool` type OID, the one exception in `rawTypes`.
pub const BOOL_OID: u32 = 16;

/// PostgreSQL's `text` type OID. The value bytes are identical in the text and
/// binary result formats.
pub const TEXT_OID: u32 = 25;

/// One cell of a dynamic result set, shaped like the frontend's `Cell`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Cell {
    /// SQL NULL.
    Null,
    /// A `bool` column.
    Bool(bool),
    /// Everything else, exactly as PostgreSQL printed it.
    Text(String),
}

/// A column of a dynamic result set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RowColumn {
    /// Column name.
    pub name: String,
    /// Type OID, when the driver reports one.
    pub oid: Option<u32>,
}

/// Reading a dynamic row failed.
#[derive(Debug)]
pub enum RowsError {
    /// The database driver failed to read the value.
    Sql(Box<dyn std::error::Error + Send + Sync>),
    /// The value arrived in binary format, which has no lossless text form
    /// here. Dynamic reads must use the simple protocol.
    BinaryFormat {
        /// The column that arrived binary.
        column: String,
    },
    /// A prepared row was read as text, but a column is not the `text` type.
    /// Only the narrow `::text` lookup queries may read prepared rows this way.
    NotText {
        /// The column that is not `text`.
        column: String,
        /// Its type OID.
        oid: Option<u32>,
    },
}

impl std::fmt::Display for RowsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sql(error) => write!(formatter, "could not read a result row: {error}"),
            Self::BinaryFormat { column } => write!(
                formatter,
                "column {column} arrived in binary format; dynamic reads must use the simple protocol"
            ),
            Self::NotText { column, oid } => write!(
                formatter,
                "column {column} is not text (type OID {}); prepared text reads need every column cast to ::text",
                oid.map_or_else(|| "unknown".to_owned(), |oid| oid.to_string())
            ),
        }
    }
}

impl std::error::Error for RowsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sql(error) => Some(error.as_ref()),
            Self::BinaryFormat { .. } | Self::NotText { .. } => None,
        }
    }
}

impl From<sqlx::Error> for RowsError {
    fn from(error: sqlx::Error) -> Self {
        Self::Sql(Box::new(error))
    }
}

impl From<Box<dyn std::error::Error + Send + Sync>> for RowsError {
    fn from(error: Box<dyn std::error::Error + Send + Sync>) -> Self {
        Self::Sql(error)
    }
}

/// Column metadata of a dynamic result row.
pub fn columns_of(row: &PgRow) -> Vec<RowColumn> {
    row.columns()
        .iter()
        .map(|column| RowColumn {
            name: column.name().to_owned(),
            oid: column.type_info().oid().map(|oid| oid.0),
        })
        .collect()
}

/// Cell values of a dynamic result row.
pub fn cells_of(row: &PgRow) -> Result<Vec<Cell>, RowsError> {
    let columns = row.columns();
    let mut cells = Vec::with_capacity(columns.len());
    for (index, column) in columns.iter().enumerate() {
        let value = row.try_get_raw(index)?;
        if value.format() != PgValueFormat::Text {
            return Err(RowsError::BinaryFormat {
                column: column.name().to_owned(),
            });
        }
        if value.is_null() {
            cells.push(Cell::Null);
        } else if column.type_info().oid().map(|oid| oid.0) == Some(BOOL_OID) {
            // Same conversion as rawTypes: PostgreSQL prints `t` or `f`.
            cells.push(Cell::Bool(value.as_str()? == "t"));
        } else {
            cells.push(Cell::Text(value.as_str()?.to_owned()));
        }
    }
    Ok(cells)
}

/// Text values of a prepared result row, for the narrow exception where every
/// selected column is cast to `::text` (`lookupReferences`, `referenceLabels`).
///
/// Prepared statements return the binary format even for `text`. The bytes of
/// a `text` value are the same in both formats, so reading them is lossless, but
/// this helper first proves that every column really is `text` (OID 25). A
/// query that forgets a cast is an error instead of silently mis-decoded data.
pub fn text_cells_of(row: &PgRow) -> Result<Vec<Option<String>>, RowsError> {
    let columns = row.columns();
    let mut cells = Vec::with_capacity(columns.len());
    for (index, column) in columns.iter().enumerate() {
        let oid = column.type_info().oid().map(|oid| oid.0);
        if oid != Some(TEXT_OID) {
            return Err(RowsError::NotText {
                column: column.name().to_owned(),
                oid,
            });
        }
        let value = row.try_get_raw(index)?;
        if value.is_null() {
            cells.push(None);
        } else {
            cells.push(Some(value.as_str()?.to_owned()));
        }
    }
    Ok(cells)
}
