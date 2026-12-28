//! Loads a CSV file into a table.
//!
//! The file is read while it arrives, and its rows go into the table in batches, so the size of the
//! file does not matter for the memory. One transaction holds all of them: the table gets the whole
//! file or nothing.
//!
//! PostgreSQL decides whether the columns and the values fit. `COPY` would be twice as fast, but it
//! refuses tables with row-level security and ignores rules.

use std::error::Error;
use std::{fmt, io, str};

use serde::Deserialize;
use tokio::io::AsyncBufRead;

use super::csv_reader::{CsvReader, Record};
use crate::postgres::{Connection, PgError, Pool, ServerMessage};
use crate::query::literal::{qualified_name, quote_ident};

/// How many rows one `INSERT` has. 200,000 rows with 6 columns took 1.1 s with 500, 2,000 and
/// 10,000 rows at a time, and 4 s one by one.
const ROWS_PER_INSERT: usize = 500;
/// A batch is complete when its values have this many bytes, so that long values do not pile up.
const BYTES_PER_INSERT: usize = 1024 * 1024;
/// How many parameters the protocol allows in one statement.
const MAX_PARAMETERS: usize = u16::MAX as usize;

/// Which rows go where.
#[derive(Debug, Clone)]
pub struct ImportRequest {
    /// The schema of the table.
    pub schema: String,
    /// The table.
    pub table: String,
    /// The columns that get a value. The others get their default.
    pub mapping: Vec<ImportMapping>,
    /// The ASCII character between two values.
    pub delimiter: u8,
    /// Whether the first record of the file has the names of the columns.
    pub header: bool,
    /// Whether an empty value is NULL.
    pub null_empty: bool,
}

/// A column of the table with the column of the file that fills it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ImportMapping {
    /// The name of the column in the table.
    pub column: String,
    /// The number of the column in the file, counted from 0.
    pub source: usize,
}

/// Why a file was not imported.
#[derive(Debug)]
pub enum ImportError {
    /// The file broke off.
    File(io::Error),
    /// A value is not UTF-8 text.
    Encoding {
        /// The line on which its record starts.
        line: u64,
    },
    /// The mapping is empty.
    NoColumns,
    /// The file has no data rows.
    NoRows,
    /// The mapping uses a column that the first line of the file does not have.
    UnknownColumn {
        /// The number of the column in the file, counted from 0.
        source: usize,
        /// How many values the first line has.
        values: usize,
    },
    /// A line has a different number of values than the first line of the file. Nothing is
    /// imported then.
    FieldCount {
        /// The line on which the record starts.
        line: u64,
        /// How many values the record has.
        values: usize,
        /// How many values the first line has.
        first: usize,
    },
    /// PostgreSQL refused a batch.
    Rows {
        /// The line on which the first row starts.
        first: u64,
        /// The line on which the last row starts.
        last: u64,
        /// What PostgreSQL said.
        message: Box<ServerMessage>,
    },
    /// PostgreSQL refused the request itself, or the connection broke.
    Postgres(PgError),
}

/// Loads the CSV file `file` into a table and returns the number of rows that were inserted.
///
/// # Errors
/// [`ImportError`]. The table is unchanged then.
pub async fn import_csv(
    pool: &Pool,
    request: &ImportRequest,
    file: impl AsyncBufRead + Unpin,
) -> Result<u64, ImportError> {
    if request.mapping.is_empty() {
        return Err(ImportError::NoColumns);
    }
    let mut batches = Batches::open(request, file).await?;
    let first = batches.next().await?;
    if first.rows == 0 {
        return Err(ImportError::NoRows);
    }
    let mut connection = pool.get().await?;
    let inserted = insert(&mut connection, request, first, &mut batches).await;
    connection.release();
    inserted
}

/// Inserts all batches in one transaction.
async fn insert(
    connection: &mut Connection,
    request: &ImportRequest,
    mut batch: Batch,
    batches: &mut Batches<'_, impl AsyncBufRead + Unpin>,
) -> Result<u64, ImportError> {
    connection.batch("BEGIN").await?;
    let mut inserted = 0;
    while batch.rows > 0 {
        // Batches with the same number of rows share a statement. PostgreSQL takes as long to parse
        // it as to insert the rows.
        let rows = batch.rows;
        let mut statement = connection.prepare(&insert_statement(request, rows)).await?;
        while batch.rows == rows {
            let values = batch.values.iter().map(Option::as_deref);
            inserted += match statement.execute(values).await {
                Ok(count) => count,
                Err(PgError::Server(message)) => {
                    return Err(ImportError::Rows {
                        first: batch.first_line,
                        last: batch.last_line,
                        message,
                    });
                }
                Err(error) => return Err(error.into()),
            };
            batch = batches.next().await?;
        }
    }
    connection.batch("COMMIT").await?;
    Ok(inserted)
}

/// The statement that inserts `rows` rows, for example
/// `INSERT INTO "s"."t" ("a", "b") VALUES ($1, $2), ($3, $4)`.
fn insert_statement(request: &ImportRequest, rows: usize) -> String {
    let columns: Vec<String> = request
        .mapping
        .iter()
        .map(|mapping| quote_ident(&mapping.column))
        .collect();
    let parameters: Vec<String> = (1..=rows * columns.len())
        .map(|n| format!("${n}"))
        .collect();
    let values: Vec<String> = parameters
        .chunks(columns.len())
        .map(|row| format!("({})", row.join(", ")))
        .collect();
    format!(
        "INSERT INTO {} ({}) VALUES {}",
        qualified_name(&request.schema, &request.table),
        columns.join(", "),
        values.join(", ")
    )
}

/// Rows for one `INSERT`.
#[derive(Default)]
struct Batch {
    rows: usize,
    /// The values of all rows, in the order of the parameters.
    values: Vec<Option<String>>,
    first_line: u64,
    last_line: u64,
}

/// Checks a record against the first line of the file. The first line sets the number of values,
/// and every mapped column must exist in it. A later line must have the same number of values.
///
/// The reader is `csv-core`, which does not check the number of values, so the check is here.
fn check_record(
    request: &ImportRequest,
    values: &mut Option<usize>,
    record: &Record<'_>,
) -> Result<(), ImportError> {
    let Some(first) = *values else {
        if let Some(column) = request
            .mapping
            .iter()
            .find(|column| column.source >= record.values())
        {
            return Err(ImportError::UnknownColumn {
                source: column.source,
                values: record.values(),
            });
        }
        *values = Some(record.values());
        return Ok(());
    };
    if record.values() != first {
        return Err(ImportError::FieldCount {
            line: record.line,
            values: record.values(),
            first,
        });
    }
    Ok(())
}

/// The rows of the file, batch by batch.
struct Batches<'a, R> {
    reader: CsvReader<R>,
    request: &'a ImportRequest,
    /// How many values the first line of the file has, once that line has been read.
    values: Option<usize>,
}

impl<'a, R: AsyncBufRead + Unpin> Batches<'a, R> {
    async fn open(request: &'a ImportRequest, file: R) -> Result<Self, ImportError> {
        let mut batches = Self {
            reader: CsvReader::open(file, request.delimiter).await?,
            request,
            values: None,
        };
        if request.header
            && let Some(record) = batches.reader.next().await?
        {
            check_record(request, &mut batches.values, &record)?;
        }
        Ok(batches)
    }

    /// The next batch. It has no rows when the file is over.
    async fn next(&mut self) -> Result<Batch, ImportError> {
        let mapping = &self.request.mapping;
        let max_rows = (MAX_PARAMETERS / mapping.len()).clamp(1, ROWS_PER_INSERT);
        let mut batch = Batch::default();
        let mut bytes = 0;
        while batch.rows < max_rows && bytes < BYTES_PER_INSERT {
            let Some(record) = self.reader.next().await? else {
                break;
            };
            check_record(self.request, &mut self.values, &record)?;
            for column in mapping {
                // check_record gave every record as many values as the first line, and it checked
                // that the mapped columns exist there, so each mapped value is in the record.
                let value = record
                    .get(column.source)
                    .expect("every record has the mapped columns, checked on the first line");
                let value = str::from_utf8(value)
                    .map_err(|_| ImportError::Encoding { line: record.line })?;
                bytes += value.len();
                let is_null = self.request.null_empty && value.is_empty();
                batch.values.push((!is_null).then(|| value.to_owned()));
            }
            if batch.rows == 0 {
                batch.first_line = record.line;
            }
            batch.last_line = record.line;
            batch.rows += 1;
        }
        Ok(batch)
    }
}

impl fmt::Display for ImportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File(error) => write!(formatter, "The file could not be read: {error}"),
            Self::Encoding { line } => write!(
                formatter,
                "Line {line}: this is not UTF-8 text. Save the file as UTF-8 and try again."
            ),
            Self::NoColumns => formatter.write_str("Map at least one column."),
            Self::NoRows => formatter.write_str("The file has no data rows."),
            Self::UnknownColumn { source, values } => write!(
                formatter,
                "Column {} is mapped, but the first line ends at column {values}.",
                source + 1
            ),
            Self::FieldCount {
                line,
                values,
                first,
            } => write!(
                formatter,
                "Line {line}: the number of values is {values}, but in the first line it is {first}."
            ),
            Self::Rows {
                first,
                last,
                message,
            } if first == last => write!(formatter, "Line {first}: {message}"),
            Self::Rows {
                first,
                last,
                message,
            } => write!(formatter, "Lines {first}-{last}: {message}"),
            Self::Postgres(error) => error.fmt(formatter),
        }
    }
}

impl Error for ImportError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::File(error) => Some(error),
            Self::Postgres(error) => Some(error),
            Self::Encoding { .. }
            | Self::NoColumns
            | Self::NoRows
            | Self::UnknownColumn { .. }
            | Self::FieldCount { .. }
            | Self::Rows { .. } => None,
        }
    }
}

impl From<io::Error> for ImportError {
    fn from(error: io::Error) -> Self {
        Self::File(error)
    }
}

impl From<PgError> for ImportError {
    fn from(error: PgError) -> Self {
        Self::Postgres(error)
    }
}

#[cfg(test)]
mod tests {
    use super::{Batches, ImportMapping, ImportRequest, insert_statement};

    /// A request that maps the first `columns` columns of the file, in order.
    fn request(columns: usize, header: bool) -> ImportRequest {
        ImportRequest {
            schema: "public".to_owned(),
            table: "t".to_owned(),
            mapping: (0..columns)
                .map(|source| ImportMapping {
                    column: format!("c{source}"),
                    source,
                })
                .collect(),
            delimiter: b',',
            header,
            null_empty: false,
        }
    }

    /// The message of the error that `text` gives when its batches are read, or panics when it
    /// gives none.
    async fn error_of(request: &ImportRequest, text: &str) -> String {
        let mut batches = match Batches::open(request, text.as_bytes()).await {
            Ok(batches) => batches,
            Err(error) => return error.to_string(),
        };
        match batches.next().await {
            Ok(_) => panic!("the file was accepted: {text:?}"),
            Err(error) => error.to_string(),
        }
    }

    #[tokio::test]
    async fn a_short_line_is_refused_with_its_line_number() {
        assert_eq!(
            error_of(&request(3, true), "a,b,c\n1,2,3\n4,5\n").await,
            "Line 3: the number of values is 2, but in the first line it is 3."
        );
    }

    #[tokio::test]
    async fn a_long_line_is_refused_with_its_line_number() {
        assert_eq!(
            error_of(&request(2, true), "a,b\n1,2,3\n").await,
            "Line 2: the number of values is 3, but in the first line it is 2."
        );
    }

    #[tokio::test]
    async fn a_quoted_field_over_two_lines_keeps_the_line_numbers() {
        assert_eq!(
            error_of(&request(2, true), "a,b\n\"x\ny\",1\n2\n").await,
            "Line 4: the number of values is 1, but in the first line it is 2."
        );
    }

    #[tokio::test]
    async fn without_a_header_the_first_data_line_sets_the_count() {
        assert_eq!(
            error_of(&request(2, false), "1,2\n3\n").await,
            "Line 2: the number of values is 1, but in the first line it is 2."
        );
    }

    #[tokio::test]
    async fn a_mapped_column_that_the_first_line_lacks_is_refused() {
        assert_eq!(
            error_of(&request(3, true), "a,b\n1,2\n").await,
            "Column 3 is mapped, but the first line ends at column 2."
        );
    }

    #[tokio::test]
    async fn an_empty_line_at_the_end_is_no_record() {
        let request = request(2, true);
        let mut batches = Batches::open(&request, &b"a,b\n1,2\n\n"[..])
            .await
            .expect("a file");
        let batch = batches.next().await.expect("the rows");
        assert_eq!(batch.rows, 1);
        assert_eq!(batches.next().await.expect("the end").rows, 0);
    }

    #[test]
    fn the_statement_has_a_parameter_for_every_value() {
        let column = |name: &str| ImportMapping {
            column: name.to_owned(),
            source: 0,
        };
        let request = ImportRequest {
            schema: "public".to_owned(),
            table: "a \"b\"".to_owned(),
            mapping: vec![column("id"), column("Full name")],
            delimiter: b',',
            header: true,
            null_empty: true,
        };
        assert_eq!(
            insert_statement(&request, 2),
            r#"INSERT INTO "public"."a ""b""" ("id", "Full name") VALUES ($1, $2), ($3, $4)"#
        );
    }
}
