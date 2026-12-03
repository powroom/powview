//! CSV import into an existing table.
//!
//! Port of `src/server/import-csv.server.ts`. The request body is parsed with
//! the reference's CSV state machine (RFC 4180 with its lenient edges), and
//! rows go in as batched multi-row `INSERT`s inside one transaction: if any
//! batch fails, the whole file is rolled back. The batch size follows the
//! reference's bind-parameter budget (`MAX_PARAMS`); values are emitted with
//! [`crate::literal`] because that path has no bind parameters.
//!
//! The caller owns the HTTP parts (authentication, origin, declared size) and
//! reads the import limit with [`crate::config::import_limit_mb`]. Request
//! parsing/schema validation (`parseImportParams`) belongs to the RPC layer.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use sqlx::{AssertSqlSafe, Connection as _, PgPool, Row as _, raw_sql};

use crate::literal::{qualified_name, quote_ident, string_literal};
use crate::pg_error::to_error_message;

const BATCH_ROWS: usize = 500;
/// PostgreSQL allows 65535 bind parameters per statement; stay well below that.
const MAX_PARAMS: usize = 60_000;
/// Text held back until the delimiter can be detected from the first line.
const SNIFF_CHARS: usize = 64 * 1024;
const CSV_DELIMITERS: [char; 4] = [',', ';', '\t', '|'];
const MIB: f64 = 1024.0 * 1024.0;

/// One CSV column mapped to a table column.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportMapping {
    /// Target column name.
    pub column: String,
    /// 0-based index of the CSV column.
    pub source: usize,
}

/// The validated import settings (the query string and mapping JSON).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportRequest {
    /// Whether the first row is a header.
    pub header: bool,
    /// Whether empty cells are imported as `NULL`.
    pub null_empty: bool,
    /// Delimiter; `None` detects it from the first line.
    pub delimiter: Option<char>,
    /// Column mapping in target order.
    pub mapping: Vec<ImportMapping>,
}

/// The table rows are imported into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportTarget {
    /// Schema name.
    pub schema: String,
    /// Table name.
    pub table: String,
}

/// An import failure with the reference's HTTP status and error code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportError {
    /// HTTP status the reference's error handler would use.
    pub status: u16,
    /// Error code (`invalid_request`, `not_found`, `too_large`, `import_failed`, ...).
    pub code: &'static str,
    /// Message shown to the user.
    pub message: String,
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ImportError {}

fn bad_request(message: impl Into<String>) -> ImportError {
    ImportError {
        status: 400,
        code: "invalid_request",
        message: message.into(),
    }
}

fn not_found(message: impl Into<String>) -> ImportError {
    ImportError {
        status: 404,
        code: "not_found",
        message: message.into(),
    }
}

fn file_too_large(limit_mb: f64) -> ImportError {
    ImportError {
        status: 413,
        code: "too_large",
        message: format!(
            "The file is larger than {limit_mb} MB. Set POWVIEW_MAX_IMPORT_MB to allow more."
        ),
    }
}

fn import_failed(message: impl Into<String>) -> ImportError {
    ImportError {
        status: 422,
        code: "import_failed",
        message: message.into(),
    }
}

fn internal(message: impl Into<String>) -> ImportError {
    ImportError {
        status: 500,
        code: "internal",
        message: message.into(),
    }
}

#[derive(Debug)]
struct TableColumn {
    name: String,
    not_null: bool,
    has_default: bool,
    identity: String,
    generated: String,
}

#[derive(Debug)]
struct ColumnPlan {
    names: Vec<String>,
    sources: Vec<usize>,
}

async fn load_table_columns(
    pool: &PgPool,
    target: &ImportTarget,
) -> Result<Vec<TableColumn>, ImportError> {
    let rows = sqlx::query(
        "SELECT a.attname::text AS name,
                a.attnotnull AS not_null,
                a.atthasdef AS has_default,
                a.attidentity::text AS identity,
                a.attgenerated::text AS generated,
                c.relkind::text AS relkind
           FROM pg_attribute a
           JOIN pg_class c ON c.oid = a.attrelid
          WHERE c.oid = to_regclass($1)
            AND a.attnum > 0
            AND NOT a.attisdropped
          ORDER BY a.attnum",
    )
    .bind(qualified_name(&target.schema, &target.table))
    .fetch_all(pool)
    .await
    .map_err(|error| internal(to_error_message(&error)))?;
    if rows.is_empty() {
        return Err(not_found(
            "Table not found. It may have been renamed or dropped.",
        ));
    }
    let relkind: String = rows[0]
        .try_get("relkind")
        .map_err(|error| internal(error.to_string()))?;
    if relkind != "r" && relkind != "p" {
        return Err(bad_request(
            "Rows can only be imported into a table, not a view.",
        ));
    }
    rows.into_iter()
        .map(|row| {
            Ok(TableColumn {
                name: row.try_get("name")?,
                not_null: row.try_get("not_null")?,
                has_default: row.try_get("has_default")?,
                identity: row.try_get("identity")?,
                generated: row.try_get("generated")?,
            })
        })
        .collect::<Result<_, sqlx::Error>>()
        .map_err(|error| internal(error.to_string()))
}

fn plan_mapping(
    columns: &[TableColumn],
    mapping: &[ImportMapping],
) -> Result<ColumnPlan, ImportError> {
    if mapping.is_empty() {
        return Err(bad_request("Map at least one column."));
    }
    let by_name: HashMap<&str, &TableColumn> = columns
        .iter()
        .map(|column| (column.name.as_str(), column))
        .collect();
    let mut mapped = std::collections::HashSet::new();
    for item in mapping {
        let Some(column) = by_name.get(item.column.as_str()) else {
            return Err(bad_request(format!("Unknown column \"{}\".", item.column)));
        };
        if !mapped.insert(item.column.as_str()) {
            return Err(bad_request(format!(
                "Column \"{}\" is mapped more than once.",
                item.column
            )));
        }
        if column.identity == "a" || !column.generated.is_empty() {
            return Err(bad_request(format!(
                "\"{}\" is generated by the database and cannot be imported.",
                item.column
            )));
        }
    }
    if let Some(missing) = columns.iter().find(|column| {
        column.not_null
            && !column.has_default
            && column.identity.is_empty()
            && column.generated.is_empty()
            && !mapped.contains(column.name.as_str())
    }) {
        return Err(bad_request(format!(
            "{} is required and has no default.",
            missing.name
        )));
    }
    Ok(ColumnPlan {
        names: mapping.iter().map(|item| item.column.clone()).collect(),
        sources: mapping.iter().map(|item| item.source).collect(),
    })
}

// ---------------------------------------------------------------------------
// CSV parsing (port of src/lib/csv.ts)
// ---------------------------------------------------------------------------

const BOM: char = '\u{FEFF}';

#[derive(Debug, Clone, PartialEq, Eq)]
struct CsvRecord {
    cells: Vec<String>,
    line: usize,
}

/// Streaming CSV parser. Its state survives chunk boundaries, exactly like
/// `CsvStream`; the import feeds the decoded body in one chunk.
#[derive(Debug)]
struct CsvStream {
    delimiter: char,
    row: Vec<String>,
    field: String,
    field_start: bool,
    in_quotes: bool,
    /// Inside a quoted field, the previous character was a quote.
    quote_seen: bool,
    record_chars: bool,
    record_line: usize,
    line: usize,
    prev_cr: bool,
    started: bool,
}

impl CsvStream {
    fn new(delimiter: char) -> Self {
        Self {
            delimiter,
            row: Vec::new(),
            field: String::new(),
            field_start: true,
            in_quotes: false,
            quote_seen: false,
            record_chars: false,
            record_line: 1,
            line: 1,
            prev_cr: false,
            started: false,
        }
    }

    fn push(&mut self, chunk: &str) -> Vec<CsvRecord> {
        let mut out = Vec::new();
        for character in chunk.chars() {
            self.consume(character, &mut out);
        }
        out
    }

    fn end(&mut self) -> Vec<CsvRecord> {
        let mut out = Vec::new();
        self.in_quotes = false;
        self.quote_seen = false;
        if self.record_chars {
            self.end_record(&mut out);
        }
        out
    }

    fn consume(&mut self, character: char, out: &mut Vec<CsvRecord>) {
        if !self.started {
            self.started = true;
            if character == BOM {
                return;
            }
        }
        let previous_cr = self.prev_cr;
        self.prev_cr = character == '\r';
        let is_break = character == '\n' || character == '\r';
        // A CRLF is one line break; a lone CR or LF is one too.
        if is_break && !(character == '\n' && previous_cr) {
            self.line += 1;
        }

        if self.in_quotes {
            if self.quote_seen {
                self.quote_seen = false;
                if character == '"' {
                    self.field.push('"');
                    return;
                }
                // The quote closed the field; this character is handled as unquoted.
                self.in_quotes = false;
            } else {
                if character == '"' {
                    self.quote_seen = true;
                } else {
                    self.field.push(character);
                }
                return;
            }
        }

        // An unquoted line break: the second half of a CRLF is ignored.
        if character == '\n' && previous_cr {
            return;
        }
        if character == '\r' || character == '\n' {
            self.end_record(out);
            return;
        }

        if !self.record_chars {
            self.record_chars = true;
            self.record_line = self.line;
        }

        if character == self.delimiter {
            self.row.push(std::mem::take(&mut self.field));
            self.field_start = true;
            return;
        }
        if character == '"' && self.field_start {
            self.in_quotes = true;
            self.field_start = false;
            return;
        }
        self.field.push(character);
        self.field_start = false;
    }

    fn end_record(&mut self, out: &mut Vec<CsvRecord>) {
        if self.record_chars {
            self.row.push(std::mem::take(&mut self.field));
            out.push(CsvRecord {
                cells: std::mem::take(&mut self.row),
                line: self.record_line,
            });
        }
        self.row.clear();
        self.field.clear();
        self.field_start = true;
        self.record_chars = false;
    }
}

/// The delimiter used by the first line: the candidate that occurs most often
/// outside quotes. Ties go to the earlier candidate (comma first).
fn detect_delimiter(sample: &str) -> char {
    let mut counts: HashMap<char, usize> = CSV_DELIMITERS.iter().map(|&d| (d, 0)).collect();
    let mut in_quotes = false;
    for (index, character) in sample.chars().enumerate() {
        if index == 0 && character == BOM {
            continue;
        }
        if character == '"' {
            in_quotes = !in_quotes;
            continue;
        }
        if in_quotes {
            continue;
        }
        if character == '\n' || character == '\r' {
            break;
        }
        if let Some(count) = counts.get_mut(&character) {
            *count += 1;
        }
    }
    let mut best = ',';
    let mut best_count = 0;
    for delimiter in CSV_DELIMITERS {
        let count = counts[&delimiter];
        if count > best_count {
            best = delimiter;
            best_count = count;
        }
    }
    best
}

/// The first `SNIFF_CHARS` UTF-16 units, like the reference's `head.length`
/// window. The reference holds back whole network chunks, so its window can
/// overshoot on a first line longer than 64K; that much is transport-dependent
/// and cannot match exactly, but detection stops at the first line break
/// either way, so only a longer-than-64K first line can differ.
fn sniff_sample(text: &str) -> String {
    let mut units = 0;
    text.chars()
        .take_while(|character| {
            units += character.len_utf16();
            units <= SNIFF_CHARS
        })
        .collect()
}

/// All records of a complete text, skipping completely empty lines.
fn parse_csv(text: &str) -> Vec<CsvRecord> {
    let delimiter = detect_delimiter(&sniff_sample(text));
    let mut stream = CsvStream::new(delimiter);
    let mut records = stream.push(text);
    records.extend(stream.end());
    records
}

fn parse_csv_with_delimiter(text: &str, delimiter: char) -> Vec<CsvRecord> {
    let mut stream = CsvStream::new(delimiter);
    let mut records = stream.push(text);
    records.extend(stream.end());
    records
}

// ---------------------------------------------------------------------------
// Import
// ---------------------------------------------------------------------------

fn row_groups(
    rows: &[CsvRecord],
    plan: &ColumnPlan,
    null_empty: bool,
) -> Result<String, ImportError> {
    let mut groups = Vec::with_capacity(rows.len());
    for record in rows {
        let values = plan
            .sources
            .iter()
            .map(|&source| {
                let value = record.cells.get(source).map_or("", String::as_str);
                if null_empty && value.is_empty() {
                    Ok("NULL".to_owned())
                } else {
                    string_literal(value).map_err(|error| import_failed(error.to_string()))
                }
            })
            .collect::<Result<Vec<_>, ImportError>>()?;
        groups.push(format!("({})", values.join(", ")));
    }
    Ok(groups.join(", "))
}

/// Imports a CSV file into `target`, like the row-writing part of
/// `handleCsvImport` with `importRows`.
///
/// `body` is the raw request body; `limit_mb` comes from
/// [`crate::config::import_limit_mb`]. Returns the number of inserted rows.
/// Every batch is inserted inside one transaction.
pub async fn import_csv(
    pool: &PgPool,
    target: &ImportTarget,
    request: &ImportRequest,
    body: &[u8],
    limit_mb: f64,
) -> Result<u64, ImportError> {
    let columns = load_table_columns(pool, target).await?;
    let plan = plan_mapping(&columns, &request.mapping)?;
    let limit_bytes = limit_mb * MIB;
    if body.len() as f64 > limit_bytes {
        return Err(file_too_large(limit_mb));
    }

    let text = String::from_utf8_lossy(body);
    let records = match request.delimiter {
        Some(delimiter) => parse_csv_with_delimiter(&text, delimiter),
        None => parse_csv(&text),
    };

    let batch_rows = (MAX_PARAMS / plan.sources.len()).clamp(1, BATCH_ROWS);
    let table = qualified_name(&target.schema, &target.table);
    let column_list = plan
        .names
        .iter()
        .map(|name| quote_ident(name))
        .collect::<Vec<_>>()
        .join(", ");

    let mut connection = pool
        .acquire()
        .await
        .map_err(|error| internal(to_error_message(&error)))?;
    let mut transaction = connection
        .begin()
        .await
        .map_err(|error| internal(to_error_message(&error)))?;
    let mut inserted = 0_u64;
    let mut skip_header = request.header;
    let mut pending: Vec<CsvRecord> = Vec::new();

    let outcome: Result<u64, ImportError> = async {
        for record in records {
            if skip_header {
                skip_header = false;
                continue;
            }
            pending.push(record);
            if pending.len() >= batch_rows {
                inserted += flush_batch(
                    &mut transaction,
                    &table,
                    &column_list,
                    &plan,
                    request.null_empty,
                    &pending,
                )
                .await?;
                pending.clear();
            }
        }
        if !pending.is_empty() {
            inserted += flush_batch(
                &mut transaction,
                &table,
                &column_list,
                &plan,
                request.null_empty,
                &pending,
            )
            .await?;
        }
        if inserted == 0 {
            return Err(bad_request("The file has no data rows."));
        }
        Ok(inserted)
    }
    .await;

    match outcome {
        Ok(inserted) => match transaction.commit().await {
            Ok(()) => Ok(inserted),
            Err(error) => {
                connection.close_on_drop();
                Err(internal(to_error_message(&error)))
            }
        },
        Err(error) => {
            if transaction.rollback().await.is_err() {
                connection.close_on_drop();
            }
            Err(error)
        }
    }
}

/// Inserts one batch and returns its row count, wrapping a failure with the
/// batch's physical line range.
async fn flush_batch(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    table: &str,
    column_list: &str,
    plan: &ColumnPlan,
    null_empty: bool,
    batch: &[CsvRecord],
) -> Result<u64, ImportError> {
    let values = row_groups(batch, plan, null_empty)?;
    let sql = format!("INSERT INTO {table} ({column_list}) VALUES {values}");
    match raw_sql(AssertSqlSafe(sql))
        .execute(&mut **transaction)
        .await
    {
        Ok(_) => Ok(u64::try_from(batch.len()).unwrap_or(u64::MAX)),
        Err(error) => {
            let first = batch.first().map_or(0, |record| record.line);
            let last = batch.last().map_or(0, |record| record.line);
            let where_text = if first == last {
                format!("Line {first}")
            } else {
                format!("Lines {first}-{last}")
            };
            Err(import_failed(format!(
                "{where_text}: {}",
                to_error_message(&error)
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cells(records: &[CsvRecord]) -> Vec<Vec<String>> {
        records.iter().map(|record| record.cells.clone()).collect()
    }

    #[test]
    fn parses_quotes_crlf_and_empty_lines() {
        let records =
            parse_csv_with_delimiter("a,b\r\n\"x,y\",\"he said \"\"hi\"\"\"\r\n\r\n,\nlast", ',');
        assert_eq!(
            cells(&records),
            [
                vec!["a".to_owned(), "b".to_owned()],
                vec!["x,y".to_owned(), "he said \"hi\"".to_owned()],
                vec![String::new(), String::new()],
                vec!["last".to_owned()],
            ]
        );
        assert_eq!(
            records.iter().map(|record| record.line).collect::<Vec<_>>(),
            [1, 2, 4, 5]
        );
    }

    #[test]
    fn quoted_fields_can_span_lines() {
        let records = parse_csv_with_delimiter("a,\"one\ntwo\",b\nc,d,e", ',');
        assert_eq!(
            cells(&records),
            [
                vec!["a".to_owned(), "one\ntwo".to_owned(), "b".to_owned()],
                vec!["c".to_owned(), "d".to_owned(), "e".to_owned()],
            ]
        );
        assert_eq!(
            records.iter().map(|record| record.line).collect::<Vec<_>>(),
            [1, 3]
        );
    }

    #[test]
    fn lenient_quote_rules_match_the_reference() {
        // A quote only opens at the field start; elsewhere it is kept.
        assert_eq!(
            cells(&parse_csv_with_delimiter("a\"b,c", ',')),
            [vec!["a\"b".to_owned(), "c".to_owned()]]
        );
        // A quote after a closing quote is kept.
        assert_eq!(
            cells(&parse_csv_with_delimiter("\"a\"x,b", ',')),
            [vec!["ax".to_owned(), "b".to_owned()]]
        );
        // An unterminated quote keeps its content.
        assert_eq!(
            cells(&parse_csv_with_delimiter("\"abc", ',')),
            [vec!["abc".to_owned()]]
        );
        // An empty line is skipped, but a delimiter-only line is a record.
        assert_eq!(
            cells(&parse_csv_with_delimiter("\n,\n", ',')),
            [vec![String::new(), String::new()]]
        );
    }

    #[test]
    fn drops_a_utf8_bom() {
        let records = parse_csv_with_delimiter("\u{FEFF}a,b\nc,d", ',');
        assert_eq!(cells(&records)[0], vec!["a".to_owned(), "b".to_owned()]);
    }

    #[test]
    fn detects_the_delimiter_from_the_first_line() {
        assert_eq!(detect_delimiter("a;b;c\n1,2,3"), ';');
        assert_eq!(detect_delimiter("a\tb\nc\td"), '\t');
        assert_eq!(detect_delimiter("a|b|c|d"), '|');
        assert_eq!(detect_delimiter("a,b,c"), ',');
        assert_eq!(detect_delimiter("one column"), ',');
        // Ties go to the earlier candidate.
        assert_eq!(detect_delimiter("a;b,c"), ',');
        // A delimiter inside quotes does not count.
        assert_eq!(detect_delimiter("\"a;b;c\",d"), ',');
        assert_eq!(detect_delimiter("\u{FEFF}a;b"), ';');
    }

    #[test]
    fn parses_a_crlf_split_between_chunks() {
        let mut stream = CsvStream::new(',');
        let mut records = stream.push("a,b\r");
        records.extend(stream.push("\nc,d"));
        records.extend(stream.end());
        assert_eq!(
            cells(&records),
            [
                vec!["a".to_owned(), "b".to_owned()],
                vec!["c".to_owned(), "d".to_owned()],
            ]
        );
    }

    #[test]
    fn batch_size_follows_the_parameter_budget() {
        // The expression used by import_csv.
        let batch = |columns: usize| (MAX_PARAMS / columns).clamp(1, BATCH_ROWS);
        assert_eq!(batch(1), 500);
        assert_eq!(batch(120), 500);
        assert_eq!(batch(500), 120);
        assert_eq!(batch(100_000), 1);
    }

    #[test]
    fn plans_columns_like_the_reference() {
        let columns = vec![
            TableColumn {
                name: "id".to_owned(),
                not_null: true,
                has_default: false,
                identity: "a".to_owned(),
                generated: String::new(),
            },
            TableColumn {
                name: "name".to_owned(),
                not_null: true,
                has_default: false,
                identity: String::new(),
                generated: String::new(),
            },
        ];
        let error = plan_mapping(
            &columns,
            &[ImportMapping {
                column: "id".to_owned(),
                source: 0,
            }],
        )
        .expect_err("generated");
        assert_eq!(
            error.message,
            "\"id\" is generated by the database and cannot be imported."
        );

        let error = plan_mapping(&columns, &[]).expect_err("empty");
        assert_eq!(error.message, "Map at least one column.");

        let plan = plan_mapping(
            &columns,
            &[ImportMapping {
                column: "name".to_owned(),
                source: 0,
            }],
        )
        .expect("an always-identity column is not required");
        assert_eq!(plan.names, ["name"]);
        assert_eq!(plan.sources, [0]);

        let mut required = columns;
        required.push(TableColumn {
            name: "sku".to_owned(),
            not_null: true,
            has_default: false,
            identity: String::new(),
            generated: String::new(),
        });
        let error = plan_mapping(
            &required,
            &[ImportMapping {
                column: "name".to_owned(),
                source: 0,
            }],
        )
        .expect_err("required");
        assert_eq!(error.message, "sku is required and has no default.");
    }

    #[test]
    fn formats_the_size_limit_message() {
        assert_eq!(
            file_too_large(200.0).message,
            "The file is larger than 200 MB. Set POWVIEW_MAX_IMPORT_MB to allow more."
        );
        assert_eq!(
            file_too_large(512.5).message,
            "The file is larger than 512.5 MB. Set POWVIEW_MAX_IMPORT_MB to allow more."
        );
    }
}
