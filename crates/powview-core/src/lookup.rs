//! Foreign-key lookup: readable rows for a key column and labels for known
//! key values.
//!
//! Port of `lookupReferences` / `referenceLabels` and their helpers
//! (`referenceColumns`, `LABEL_NAMES`, `DETAIL_NAMES`, `escapeLike`) from
//! `src/server/data.server.ts`.
//!
//! Both queries select only `::text` columns, the one narrow exception in
//! `docs/rust-spikes.md` where the prepared protocol is allowed: a text value
//! is byte-identical in the text and binary result formats.
//! [`crate::rows::text_cells_of`] proves every column is `text` (OID 25) before
//! reading it. `referenceLabels` builds its `text[]` with
//! [`crate::literal::text_array_literal`], the simple-protocol equivalent of
//! `ANY($1::text[])`.

use serde::Serialize;
use sqlx::{AssertSqlSafe, PgPool, Row as _, raw_sql};

use crate::literal::{LiteralError, escape_like, qualified_name, quote_ident, text_array_literal};
use crate::rows::{RowsError, text_cells_of};
use crate::text::javascript_trim;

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
    pub value: Option<String>,
    /// Readable label, when the table has a text column.
    pub label: Option<String>,
    /// A second readable column to tell equal labels apart.
    pub detail: Option<String>,
}

/// A foreign-key lookup result, like `ReferenceLookup`.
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
    /// The catalog or lookup query failed.
    Sql(sqlx::Error),
    /// A text literal or array could not be encoded.
    Literal(LiteralError),
    /// A result row could not be read as text.
    Rows(RowsError),
}

impl std::fmt::Display for LookupError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ColumnNotFound { column, table } => {
                write!(formatter, "Column \"{column}\" not found in {table}")
            }
            Self::Sql(error) => error.fmt(formatter),
            Self::Literal(error) => error.fmt(formatter),
            Self::Rows(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for LookupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ColumnNotFound { .. } => None,
            Self::Sql(error) => Some(error),
            Self::Literal(error) => Some(error),
            Self::Rows(error) => Some(error),
        }
    }
}

impl From<sqlx::Error> for LookupError {
    fn from(error: sqlx::Error) -> Self {
        Self::Sql(error)
    }
}

impl From<LiteralError> for LookupError {
    fn from(error: LiteralError) -> Self {
        Self::Literal(error)
    }
}

impl From<RowsError> for LookupError {
    fn from(error: RowsError) -> Self {
        Self::Rows(error)
    }
}

struct TableColumn {
    name: String,
    category: String,
}

/// The label and detail columns for a referenced table, like
/// `referenceColumns`.
async fn reference_columns(
    pool: &PgPool,
    table: &str,
    column: &str,
) -> Result<(Option<String>, Option<String>), LookupError> {
    let rows = sqlx::query(
        "SELECT a.attname::text AS name, t.typname::text AS type,
                t.typcategory::text AS category
           FROM pg_attribute a JOIN pg_type t ON t.oid = a.atttypid
          WHERE a.attrelid = to_regclass($1) AND a.attnum > 0 AND NOT a.attisdropped
          ORDER BY a.attnum",
    )
    .bind(table)
    .fetch_all(pool)
    .await?;
    let columns: Vec<TableColumn> = rows
        .into_iter()
        .map(|row| {
            Ok(TableColumn {
                name: row.try_get("name")?,
                category: row.try_get("category")?,
            })
        })
        .collect::<Result<_, sqlx::Error>>()?;
    if !columns.iter().any(|candidate| candidate.name == column) {
        return Err(LookupError::ColumnNotFound {
            column: column.to_owned(),
            table: table.to_owned(),
        });
    }
    let textual: Vec<&TableColumn> = columns
        .iter()
        .filter(|candidate| candidate.name != column && candidate.category == "S")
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

fn option_from_cells(cells: &[Option<String>]) -> ReferenceOption {
    ReferenceOption {
        value: cells.first().cloned().flatten(),
        label: cells.get(1).cloned().flatten(),
        detail: cells.get(2).cloned().flatten(),
    }
}

/// Rows of a referenced table for picking a foreign-key value: the key plus
/// one readable column, matched by search text, like `lookupReferences`.
pub async fn lookup_references(
    pool: &PgPool,
    schema: &str,
    table: &str,
    column: &str,
    search: &str,
    limit: i64,
) -> Result<ReferenceLookup, LookupError> {
    let table = qualified_name(schema, table);
    let (label_column, detail_column) = reference_columns(pool, &table, column).await?;
    let key = quote_ident(column);
    let label = label_column
        .as_deref()
        .map_or_else(|| "NULL".to_owned(), quote_ident);
    let detail = detail_column
        .as_deref()
        .map_or_else(|| "NULL".to_owned(), quote_ident);
    let search = javascript_trim(search);
    let like = escape_like(search);
    let order_label = label_column
        .as_deref()
        .map_or_else(String::new, |_| format!("{label} NULLS LAST, "));
    let sql = format!(
        "SELECT {key}::text AS value, {label}::text AS label, {detail}::text AS detail\n           FROM {table}\n          WHERE $1 = '' OR {key}::text ILIKE $2 OR {label}::text ILIKE $3 OR {detail}::text ILIKE $3\n          ORDER BY ({key}::text = $1) DESC, {order_label}{key}\n          LIMIT $4"
    );
    let rows = sqlx::query(AssertSqlSafe(sql))
        .bind(search)
        .bind(format!("{like}%"))
        .bind(format!("%{like}%"))
        .bind(limit)
        .fetch_all(pool)
        .await?;
    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        items.push(option_from_cells(&text_cells_of(row)?));
    }
    Ok(ReferenceLookup {
        label_column,
        detail_column,
        items,
    })
}

/// Labels for a set of key values (what the grid shows next to a foreign key),
/// like `referenceLabels`.
pub async fn reference_labels(
    pool: &PgPool,
    schema: &str,
    table: &str,
    column: &str,
    values: &[String],
) -> Result<ReferenceLookup, LookupError> {
    let table = qualified_name(schema, table);
    let (label_column, detail_column) = reference_columns(pool, &table, column).await?;
    if label_column.is_none() || values.is_empty() {
        return Ok(ReferenceLookup {
            label_column,
            detail_column,
            items: Vec::new(),
        });
    }
    let key = quote_ident(column);
    let label = quote_ident(label_column.as_deref().unwrap_or_default());
    let detail = detail_column
        .as_deref()
        .map_or_else(|| "NULL".to_owned(), quote_ident);
    let array = text_array_literal(values)?;
    let sql = format!(
        "SELECT {key}::text AS value, {label}::text AS label, {detail}::text AS detail\n           FROM {table}\n          WHERE {key}::text = ANY({array})"
    );
    let rows = raw_sql(AssertSqlSafe(sql)).fetch_all(pool).await?;
    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        items.push(option_from_cells(&text_cells_of(row)?));
    }
    Ok(ReferenceLookup {
        label_column,
        detail_column,
        items,
    })
}

/// Builds the simple-protocol escape of a string for tests of the LIKE rule.
#[cfg(test)]
fn like_pattern(value: &str) -> String {
    escape_like(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_like_wildcards() {
        assert_eq!(like_pattern("100%"), "100\\%");
        assert_eq!(like_pattern("a_b"), "a\\_b");
        assert_eq!(like_pattern("c\\d"), "c\\\\d");
        assert_eq!(like_pattern("plain"), "plain");
        assert_eq!(like_pattern("%_\\"), "\\%\\_\\\\");
    }
}
