//! Foreign-key lookup: readable rows for a key column, and labels for known key values.
//!
//! Both reads run on the connection of the request. The schema, table and column names are checked
//! against the catalog and quoted, and the search text and the key values are bound as parameters.

use postgres_types::Type;
use serde::Serialize;

use crate::postgres::{Connection, PgError, Row};
use crate::query::literal::{escape_like, qualified_name, quote_ident};

const LABEL_NAMES: [&str; 9] = [
    "name",
    "title",
    "label",
    "display_name",
    "full_name",
    "username",
    "email",
    "code",
    "slug",
];

/// A second column that tells rows with the same label apart.
const DETAIL_NAMES: [&str; 6] = ["email", "username", "sku", "code", "slug", "phone"];

/// One option in a foreign-key picker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReferenceOption {
    /// Key value as text.
    pub value: String,
    /// Readable label, when the table has a text column.
    pub label: Option<String>,
    /// A second readable column to tell equal labels apart.
    pub detail: Option<String>,
}

/// A foreign-key lookup result, the client's `ReferenceLookup` in `src/lib/types.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceLookup {
    /// Column shown next to the key, e.g. `name`.
    pub label_column: Option<String>,
    /// Second readable column, when one was chosen.
    pub detail_column: Option<String>,
    /// Matching rows.
    pub items: Vec<ReferenceOption>,
}

/// A lookup failed.
#[derive(Debug)]
pub enum LookupError {
    /// The requested key column is not in the table.
    ColumnNotFound {
        /// The column name as given.
        column: String,
        /// The qualified table name as used in the query.
        table: String,
    },
    /// PostgreSQL refused a query, or the connection broke.
    Postgres(PgError),
}

impl std::fmt::Display for LookupError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ColumnNotFound { column, table } => {
                write!(formatter, "Column \"{column}\" not found in {table}")
            }
            Self::Postgres(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for LookupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ColumnNotFound { .. } => None,
            Self::Postgres(error) => Some(error),
        }
    }
}

impl From<PgError> for LookupError {
    fn from(error: PgError) -> Self {
        Self::Postgres(error)
    }
}

/// A column of a referenced table.
struct TableColumn {
    name: String,
    is_text: bool,
}

/// The label and detail columns for a referenced table.
async fn reference_columns(
    connection: &mut Connection,
    table: &str,
    column: &str,
) -> Result<(Option<String>, Option<String>), LookupError> {
    let rows = connection
        .query(
            "SELECT a.attname AS name, t.typcategory = 'S' AS is_text
               FROM pg_attribute a JOIN pg_type t ON t.oid = a.atttypid
              WHERE a.attrelid = to_regclass($1) AND a.attnum > 0 AND NOT a.attisdropped
              ORDER BY a.attnum",
            &[(&table, Type::TEXT)],
        )
        .await?;
    let columns = rows
        .iter()
        .map(|row| {
            Ok::<_, PgError>(TableColumn {
                name: row.get("name")?,
                is_text: row.get("is_text")?,
            })
        })
        .collect::<Result<Vec<_>, PgError>>()?;
    if !columns.iter().any(|candidate| candidate.name == column) {
        return Err(LookupError::ColumnNotFound {
            column: column.to_owned(),
            table: table.to_owned(),
        });
    }
    let textual: Vec<&TableColumn> = columns
        .iter()
        .filter(|candidate| candidate.name != column && candidate.is_text)
        .collect();
    let by_name = |names: &[&str], skip: Option<&str>| -> Option<String> {
        names.iter().find_map(|name| {
            textual
                .iter()
                .find(|candidate| {
                    candidate.name.to_lowercase() == *name && Some(candidate.name.as_str()) != skip
                })
                .map(|candidate| candidate.name.clone())
        })
    };
    let label_column = by_name(&LABEL_NAMES, None)
        .or_else(|| textual.first().map(|candidate| candidate.name.clone()));
    let detail_column = label_column
        .as_deref()
        .and_then(|label| by_name(&DETAIL_NAMES, Some(label)));
    Ok((label_column, detail_column))
}

/// Reads one row with the key, label and detail columns, all as text.
fn option(row: &Row) -> Result<ReferenceOption, PgError> {
    Ok(ReferenceOption {
        value: row.get("value")?,
        label: row.get("label")?,
        detail: row.get("detail")?,
    })
}

/// Rows of a referenced table for picking a foreign-key value: the key with up to two readable
/// columns, matched by search text. A unique key can be NULL in some rows; no row can refer to
/// those, so they are left out. The search text is used as it is given.
///
/// # Errors
/// [`LookupError::ColumnNotFound`] when the table has no such key column, and
/// [`LookupError::Postgres`] when PostgreSQL refuses a query.
pub async fn lookup_references(
    connection: &mut Connection,
    schema: &str,
    table: &str,
    column: &str,
    search: &str,
    limit: i64,
) -> Result<ReferenceLookup, LookupError> {
    let table = qualified_name(schema, table);
    let (label_column, detail_column) = reference_columns(connection, &table, column).await?;
    let key = quote_ident(column);
    let label = label_column
        .as_deref()
        .map_or_else(|| "NULL".to_owned(), quote_ident);
    let detail = detail_column
        .as_deref()
        .map_or_else(|| "NULL".to_owned(), quote_ident);
    let like = escape_like(search);
    let order_label = label_column
        .as_deref()
        .map_or_else(String::new, |_| format!("{label} NULLS LAST, "));
    let sql = format!(
        "SELECT {key}::text AS value, {label}::text AS label, {detail}::text AS detail
           FROM {table}
          WHERE {key} IS NOT NULL
            AND ($1 = '' OR {key}::text ILIKE $2 OR {label}::text ILIKE $3 OR {detail}::text ILIKE $3)
          ORDER BY ({key}::text = $1) DESC, {order_label}{key}
          LIMIT $4"
    );
    let contains = format!("%{like}%");
    let starts_with = format!("{like}%");
    let rows = connection
        .query(
            &sql,
            &[
                (&search, Type::TEXT),
                (&starts_with, Type::TEXT),
                (&contains, Type::TEXT),
                (&limit, Type::INT8),
            ],
        )
        .await?;
    let items = rows
        .iter()
        .map(option)
        .collect::<Result<Vec<_>, PgError>>()?;
    Ok(ReferenceLookup {
        label_column,
        detail_column,
        items,
    })
}

/// Labels for a set of key values (what the grid shows next to a foreign key).
///
/// # Errors
/// [`LookupError::ColumnNotFound`] when the table has no such key column, and
/// [`LookupError::Postgres`] when PostgreSQL refuses a query.
pub async fn reference_labels(
    connection: &mut Connection,
    schema: &str,
    table: &str,
    column: &str,
    values: &[String],
) -> Result<ReferenceLookup, LookupError> {
    let table = qualified_name(schema, table);
    let (label_column, detail_column) = reference_columns(connection, &table, column).await?;
    let Some(label) = label_column
        .as_deref()
        .filter(|_| !values.is_empty())
        .map(quote_ident)
    else {
        return Ok(ReferenceLookup {
            label_column,
            detail_column,
            items: Vec::new(),
        });
    };
    let key = quote_ident(column);
    let detail = detail_column
        .as_deref()
        .map_or_else(|| "NULL".to_owned(), quote_ident);
    let sql = format!(
        "SELECT {key}::text AS value, {label}::text AS label, {detail}::text AS detail
           FROM {table}
          WHERE {key}::text = ANY($1)"
    );
    let rows = connection
        .query(&sql, &[(&values, Type::TEXT_ARRAY)])
        .await?;
    let items = rows
        .iter()
        .map(option)
        .collect::<Result<Vec<_>, PgError>>()?;
    Ok(ReferenceLookup {
        label_column,
        detail_column,
        items,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_like_wildcards() {
        assert_eq!(escape_like("100%"), "100\\%");
        assert_eq!(escape_like("a_b"), "a\\_b");
        assert_eq!(escape_like("c\\d"), "c\\\\d");
        assert_eq!(escape_like("plain"), "plain");
        assert_eq!(escape_like("%_\\"), "\\%\\_\\\\");
    }
}
