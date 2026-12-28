//! Values, rows and columns.

use std::error::Error;
use std::io;
use std::ops::Range;
use std::sync::Arc;

use bytes::BytesMut;
use fallible_iterator::FallibleIterator;
use postgres_protocol::Oid;
use postgres_protocol::message::backend::{DataRowBody, RowDescriptionBody};
use postgres_types::{Format, FromSql, IsNull, ToSql, Type, WrongType};
use serde::de::IntoDeserializer;
use serde::de::value::{self, StrDeserializer};
use serde::{Deserialize, Serialize};

use super::error::PgError;

/// A column of a result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    /// The name.
    pub name: String,
    /// The number of the type in `pg_type`.
    pub type_oid: Oid,
}

impl Column {
    pub(super) fn read_all(description: &RowDescriptionBody) -> io::Result<Vec<Self>> {
        description
            .fields()
            .map(|field| {
                Ok(Self {
                    name: field.name().to_owned(),
                    type_oid: field.type_oid(),
                })
            })
            .collect()
    }
}

/// A value as the client gets it: the text PostgreSQL writes, and a real boolean for `bool`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Cell {
    /// SQL NULL.
    Null,
    /// A value of a `bool` column.
    Bool(bool),
    /// Any other value, exactly as PostgreSQL writes it.
    Text(String),
}

impl Cell {
    /// Reads a row in text format.
    pub(super) fn read_row(columns: &[Column], row: &DataRowBody) -> io::Result<Vec<Self>> {
        let mut columns = columns.iter();
        row.ranges()
            .map(|range| {
                let is_bool = columns
                    .next()
                    .is_some_and(|column| column.type_oid == Type::BOOL.oid());
                Ok(match range.map(|range| &row.buffer()[range]) {
                    None => Self::Null,
                    Some(value) if is_bool => Self::Bool(value == b"t"),
                    // PostgreSQL checks that text is UTF-8 before it sends it. Only the type "char" is
                    // a plain byte, which versions before 16 send as it is: above 127 it is shown as
                    // a replacement character.
                    Some(value) => Self::Text(String::from_utf8_lossy(value).into_owned()),
                })
            })
            .collect()
    }
}

/// As a parameter a cell is the text form of a value, which PostgreSQL reads like a quoted literal.
/// Declare it as [`Type::UNKNOWN`] to let the statement decide the type.
impl ToSql for Cell {
    fn to_sql(
        &self,
        _: &Type,
        buffer: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Send + Sync>> {
        let value = match self {
            Self::Null => return Ok(IsNull::Yes),
            Self::Bool(true) => "true",
            Self::Bool(false) => "false",
            Self::Text(text) => text,
        };
        buffer.extend_from_slice(value.as_bytes());
        Ok(IsNull::No)
    }

    fn accepts(_: &Type) -> bool {
        true
    }

    fn encode_format(&self, _: &Type) -> Format {
        Format::Text
    }

    postgres_types::to_sql_checked!();
}

/// A row of one of our own queries.
#[derive(Debug)]
pub struct Row {
    columns: Arc<[Column]>,
    ranges: Vec<Option<Range<usize>>>,
    body: DataRowBody,
}

impl Row {
    pub(super) fn new(columns: Arc<[Column]>, body: DataRowBody) -> io::Result<Self> {
        let ranges = body.ranges().collect()?;
        Ok(Self {
            columns,
            ranges,
            body,
        })
    }

    /// The value of the column `name`. Read a column that can be NULL into an [`Option`].
    ///
    /// # Errors
    /// [`PgError::Value`] when there is no such column or its value does not fit `T`.
    pub fn get<'a, T: FromSql<'a>>(&'a self, name: &str) -> Result<T, PgError> {
        self.read(name).map_err(|source| PgError::Value {
            column: name.to_owned(),
            source,
        })
    }

    fn read<'a, T: FromSql<'a>>(&'a self, name: &str) -> Result<T, Box<dyn Error + Send + Sync>> {
        let (column, range) = self
            .columns
            .iter()
            .zip(&self.ranges)
            .find(|(column, _)| column.name == name)
            .ok_or("the result has no such column")?;
        let r#type = Type::from_oid(column.type_oid).ok_or("its type is not built in")?;
        if !T::accepts(&r#type) {
            return Err(WrongType::new::<T>(r#type).into());
        }
        let value = range.clone().map(|range| &self.body.buffer()[range]);
        T::from_sql_nullable(&r#type, value)
    }
}

/// A value of the type `"char"`, with which the catalogs tell kinds apart, read as the enum variant
/// that serde knows by this letter. The variant for "not set" has the empty name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Letter<T>(pub T);

impl<'a, T: Deserialize<'a>> FromSql<'a> for Letter<T> {
    fn from_sql(_: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let letter = match raw {
            [0] => "",
            _ => std::str::from_utf8(raw)?,
        };
        let letter: StrDeserializer<'_, value::Error> = letter.into_deserializer();
        Ok(Self(T::deserialize(letter)?))
    }

    fn accepts(r#type: &Type) -> bool {
        *r#type == Type::CHAR
    }
}
