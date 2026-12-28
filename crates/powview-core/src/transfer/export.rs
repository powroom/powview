//! Whole-table export: a table or a view of it, written as CSV, JSON, NDJSON or SQL `INSERT`s.
//!
//! The file comes in pieces. [`export_table`] starts the query on one connection, and
//! [`TableExport::next_chunk`] reads the rows of the next piece of about 64 KB. A piece is read when
//! the caller asks for it, so PostgreSQL waits while nothing is taken. A dropped export drops its
//! connection, which stops the statement. The export runs in one read-only transaction without a
//! statement timeout.
//!
//! The HTTP handler (authentication, query parsing and the response) stays with the HTTP layer.

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::postgres::{Cell, Connection, PgError, Pool, Rows};
use crate::query::literal::{display_ident, qualified_name, quote_literal};
use crate::query::pg_types::{ValueKind, result_fields};
use crate::query::view::{TableView, ViewError, ViewPurpose, relation_shape, view_query};
use crate::transfer::safe_file_stem;

/// The text of the rows that one piece holds before it is sent.
const PIECE_BYTES: usize = 64 * 1024;

/// The largest whole number that RFC 8259 section 6 names as interoperable (2^53 - 1). The RFC says
/// that software agrees exactly on the integers in [-(2^53)+1, (2^53)-1]; a larger integer may read
/// back with a different value, so it is written as a string.
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// One export column: name and value kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportField {
    /// Column name.
    pub name: String,
    /// Value kind, used by the JSON and SQL encoders.
    pub kind: ValueKind,
}

/// What the encoders need to know about the export. `table` is the qualified SQL name
/// (`"schema"."table"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportTarget {
    /// Qualified SQL table name.
    pub table: String,
    /// Export columns.
    pub fields: Vec<ExportField>,
}

/// Whole-table export formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TableExportFormat {
    /// Comma-separated values with a header row.
    Csv,
    /// A JSON array of objects.
    Json,
    /// One JSON object per line.
    Ndjson,
    /// `INSERT` statements.
    Sql,
}

impl TableExportFormat {
    /// The wire value (`csv`, `json`, `ndjson`, `sql`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Json => "json",
            Self::Ndjson => "ndjson",
            Self::Sql => "sql",
        }
    }

    /// The response content type.
    pub fn content_type(self) -> &'static str {
        match self {
            Self::Csv => "text/csv; charset=utf-8",
            Self::Json => "application/json",
            Self::Ndjson => "application/x-ndjson",
            Self::Sql => "application/sql",
        }
    }

    /// The file extension.
    pub fn ext(self) -> &'static str {
        self.as_str()
    }

    /// The bytes written once, before the first rows.
    pub fn head(self, target: &ExportTarget) -> Vec<u8> {
        match self {
            Self::Csv => csv_records([target.fields.iter().map(|field| field.name.as_str())]),
            Self::Json => b"[".to_vec(),
            Self::Ndjson | Self::Sql => Vec::new(),
        }
    }

    /// The bytes of some rows. `offset` is how many rows came before them.
    pub fn rows(self, target: &ExportTarget, rows: &[Vec<Cell>], offset: usize) -> Vec<u8> {
        match self {
            Self::Csv => csv_records(rows.iter().map(|row| row.iter().map(cell_to_text))),
            Self::Json => {
                let mut out = Vec::new();
                for (index, row) in rows.iter().enumerate() {
                    if offset + index > 0 {
                        out.push(b',');
                    }
                    out.push(b'\n');
                    out.extend_from_slice(row_object_text(&target.fields, row).as_bytes());
                }
                out
            }
            Self::Ndjson => {
                let mut out = Vec::new();
                for row in rows {
                    // A `json` value keeps the line breaks between its parts, which would end the
                    // line here. A line break inside a JSON string is always escaped.
                    let object = row_object_text(&target.fields, row).replace(['\r', '\n'], " ");
                    out.extend_from_slice(object.as_bytes());
                    out.push(b'\n');
                }
                out
            }
            Self::Sql => {
                let columns = target
                    .fields
                    .iter()
                    .map(|field| display_ident(&field.name))
                    .collect::<Vec<_>>()
                    .join(", ");
                let mut out = String::new();
                for row in rows {
                    let values = target
                        .fields
                        .iter()
                        .zip(row)
                        .map(|(field, cell)| sql_value(cell, field.kind))
                        .collect::<Vec<_>>()
                        .join(", ");
                    out.push_str(&format!(
                        "INSERT INTO {} ({columns}) VALUES ({values});\n",
                        target.table
                    ));
                }
                out.into_bytes()
            }
        }
    }

    /// The bytes written once, after the last rows. `count` is the total number of rows.
    pub(crate) fn foot(self, count: usize) -> Vec<u8> {
        match self {
            Self::Csv | Self::Ndjson => Vec::new(),
            Self::Json => b"\n]\n".to_vec(),
            Self::Sql => {
                if count == 0 {
                    b"-- no rows\n".to_vec()
                } else {
                    Vec::new()
                }
            }
        }
    }
}

/// Writes CSV records with CRLF line ends. The `csv` crate quotes a field that holds a comma, a
/// quote or a line break, and it quotes a record that is one empty field: without quotes that
/// record would be an empty line, which no reader counts as a row.
fn csv_records<'a, Records, Record>(records: Records) -> Vec<u8>
where
    Records: IntoIterator<Item = Record>,
    Record: IntoIterator<Item = &'a str>,
{
    let mut writer = csv::WriterBuilder::new()
        .terminator(csv::Terminator::CRLF)
        .from_writer(Vec::new());
    for record in records {
        writer
            .write_record(record)
            .expect("writing a record to a Vec cannot fail");
    }
    writer.into_inner().expect("flushing a Vec cannot fail")
}

/// The text of a cell as CSV shows it: NULL and the empty text are both empty.
fn cell_to_text(cell: &Cell) -> &str {
    match cell {
        Cell::Null => "",
        Cell::Bool(true) => "true",
        Cell::Bool(false) => "false",
        Cell::Text(value) => value,
    }
}

/// The number that the text of a `number` cell stands for. `1e-07` is one; `NaN`, `Infinity` and
/// `$1.00` are not.
fn number(text: &str) -> Option<serde_json::Number> {
    serde_json::from_str(text).ok()
}

/// The text of a `number` cell as a JSON number, or `None` when it stays a string: the text is not
/// a [`number`], or its integer part is larger than [`MAX_SAFE_INTEGER`]. Only the integer part is
/// checked. A value with a fraction is returned as it is, with all its digits, and a reader may
/// round those digits, as RFC 8259 section 6 leaves them open.
fn safe_number(text: &str) -> Option<&RawValue> {
    let whole = number(text)?.as_f64()?.trunc();
    if whole.abs() > MAX_SAFE_INTEGER {
        return None;
    }
    serde_json::from_str(text).ok()
}

/// One cell of a JSON export.
pub(crate) enum JsonCell<'a> {
    /// NULL.
    Null,
    /// A boolean literal.
    Bool(bool),
    /// A string.
    Text(&'a str),
    /// Text written as it is: the JSON text of a `json` or `jsonb` column, or the digits of a safe
    /// `number` cell.
    Raw(&'a RawValue),
}

impl Serialize for JsonCell<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Null => serializer.serialize_unit(),
            Self::Bool(value) => serializer.serialize_bool(*value),
            Self::Text(text) => serializer.serialize_str(text),
            Self::Raw(raw) => raw.serialize(serializer),
        }
    }
}

/// The JSON form of a cell: null and booleans as literals, `json` cells as their own JSON text, safe
/// `number` cells as their PostgreSQL digits (so `numeric` keeps its scale and precision), and
/// everything else as a string. PostgreSQL only stores valid JSON in `json` and `jsonb` columns;
/// text that is not valid JSON is written as a string.
pub(crate) fn json_cell(cell: &Cell, kind: ValueKind) -> JsonCell<'_> {
    let text = match cell {
        Cell::Null => return JsonCell::Null,
        Cell::Bool(value) => return JsonCell::Bool(*value),
        Cell::Text(text) => text,
    };
    let raw = match kind {
        ValueKind::Json => serde_json::from_str(text).ok(),
        ValueKind::Number => safe_number(text),
        _ => None,
    };
    raw.map_or(JsonCell::Text(text), JsonCell::Raw)
}

/// Renders a cell as a SQL value: NULL, TRUE or FALSE, a bare number for a `number` cell that is a
/// [`number`], and a quoted literal otherwise.
pub(crate) fn sql_value(cell: &Cell, kind: ValueKind) -> String {
    match cell {
        Cell::Null => "NULL".to_owned(),
        Cell::Bool(true) => "TRUE".to_owned(),
        Cell::Bool(false) => "FALSE".to_owned(),
        Cell::Text(value) => {
            if kind == ValueKind::Number && number(value).is_some() {
                value.clone()
            } else {
                quote_literal(value)
            }
        }
    }
}

/// A JSON object for one row, with the members in column order.
pub(crate) fn row_object_text(fields: &[ExportField], row: &[Cell]) -> String {
    /// The members of one row object, in column order.
    struct RowObject<'a> {
        fields: &'a [ExportField],
        row: &'a [Cell],
    }

    impl Serialize for RowObject<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            use serde::ser::SerializeMap as _;
            let mut map = serializer.serialize_map(Some(self.fields.len()))?;
            for (field, cell) in self.fields.iter().zip(self.row) {
                map.serialize_entry(&field.name, &json_cell(cell, field.kind))?;
            }
            map.end()
        }
    }

    serde_json::to_string(&RowObject { fields, row })
        .expect("string keys and JSON cells always serialize")
}

/// A file name from the table name: no path separators, quotes or other odd characters (see
/// [`safe_file_stem`]). A name with nothing left is `export`.
pub fn export_file_name(table: &str, ext: &str) -> String {
    format!("{}.{ext}", safe_file_stem(table, "export"))
}

/// A whole-table export: the relation, format and grid view (filters, WHERE, search, sort). The
/// pool already selects the connection and database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableExportRequest {
    /// Schema of the relation.
    pub schema: String,
    /// Table or view name.
    pub table: String,
    /// Output format.
    pub format: TableExportFormat,
    /// Filters, raw condition, search and sort, as in the data grid.
    pub view: TableView,
}

/// A table, or a view of it, that is written as a file piece by piece.
#[derive(Debug)]
pub struct TableExport {
    /// The rows still to read. `None` once they are all read and the connection is back.
    rows: Option<Rows>,
    format: TableExportFormat,
    target: ExportTarget,
    /// How many rows the pieces so far hold.
    written: usize,
}

/// Starts an export of a table or a view.
///
/// Nothing is read yet except the columns: the first piece comes from [`TableExport::next_chunk`].
///
/// # Errors
/// [`ViewError`] when the relation or a column does not exist, or PostgreSQL refuses the query.
pub async fn export_table(
    pool: &Pool,
    request: &TableExportRequest,
) -> Result<TableExport, ViewError> {
    let mut connection = pool.get().await?;
    let (sql, target) = match describe(&mut connection, request).await {
        Ok(described) => described,
        Err(error) => {
            connection.release();
            return Err(error);
        }
    };
    // `stream` gives the connection back itself when the query is refused.
    let rows = connection.stream(&sql).await?;
    Ok(TableExport {
        rows: Some(rows),
        format: request.format,
        target,
        written: 0,
    })
}

/// Opens the read-only transaction, and finds the statement and the columns of the export.
async fn describe(
    connection: &mut Connection,
    request: &TableExportRequest,
) -> Result<(String, ExportTarget), ViewError> {
    connection
        .batch("BEGIN READ ONLY; SET LOCAL statement_timeout = 0")
        .await?;
    let shape = relation_shape(connection, &request.schema, &request.table).await?;
    let sql = view_query(
        &request.schema,
        &request.table,
        &shape,
        &request.view,
        ViewPurpose::Export,
    )?;
    let columns = connection.prepare(&sql).await?.columns().to_vec();
    let fields = result_fields(connection, &columns)
        .await?
        .into_iter()
        .map(|field| ExportField {
            name: field.name,
            kind: field.kind,
        })
        .collect();
    let target = ExportTarget {
        table: qualified_name(&request.schema, &request.table),
        fields,
    };
    Ok((sql, target))
}

/// What a row adds to a piece: its texts, with one byte more for each value and one for the row, so
/// that rows of NULLs count too.
fn row_size(row: &[Cell]) -> usize {
    1 + row
        .iter()
        .map(|cell| cell_to_text(cell).len() + 1)
        .sum::<usize>()
}

impl TableExport {
    /// The next piece of the file, or `None` at its end. An empty piece is `None` too, which only
    /// happens for `ndjson` without rows. PostgreSQL waits while no piece is taken.
    ///
    /// # Errors
    /// [`PgError`] when the statement fails after its first rows, or the connection breaks.
    pub async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, PgError> {
        let Some(rows) = self.rows.as_mut() else {
            return Ok(None);
        };
        let mut batch = Vec::new();
        let mut size = 0;
        let mut ended = false;
        while size < PIECE_BYTES {
            let Some(row) = rows.next().await? else {
                ended = true;
                break;
            };
            size += row_size(&row);
            batch.push(row);
        }
        if ended && let Some(rows) = self.rows.take() {
            // The statement is at its end, so the connection goes back to the pool.
            rows.release();
        }

        let mut piece = Vec::new();
        if self.written == 0 {
            piece.extend(self.format.head(&self.target));
        }
        piece.extend(self.format.rows(&self.target, &batch, self.written));
        self.written += batch.len();
        if ended {
            piece.extend(self.format.foot(self.written));
        }
        Ok((!piece.is_empty()).then_some(piece))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The JSON text of a cell.
    fn json_literal(cell: &Cell, kind: ValueKind) -> String {
        serde_json::to_string(&json_cell(cell, kind)).expect("a JSON cell always serializes")
    }

    /// The JSON text of a string.
    fn quoted(value: &str) -> String {
        serde_json::Value::String(value.to_owned()).to_string()
    }

    fn field(name: &str, kind: ValueKind) -> ExportField {
        ExportField {
            name: name.to_owned(),
            kind,
        }
    }

    fn target(fields: Vec<ExportField>) -> ExportTarget {
        ExportTarget {
            table: "\"public\".\"t\"".to_owned(),
            fields,
        }
    }

    /// The whole body, as the pieces would send it: head, batches with offsets, foot.
    fn body(
        format: TableExportFormat,
        target: &ExportTarget,
        batches: &[Vec<Vec<Cell>>],
    ) -> String {
        let mut offset = 0;
        let mut out = format.head(target);
        for batch in batches {
            out.extend(format.rows(target, batch, offset));
            offset += batch.len();
        }
        out.extend(format.foot(offset));
        String::from_utf8(out).expect("the export is UTF-8")
    }

    fn text(value: &str) -> Cell {
        Cell::Text(value.to_owned())
    }

    /// The text of the rows of a batch, for the encoders that work on one batch.
    fn rows_text(format: TableExportFormat, target: &ExportTarget, rows: &[Vec<Cell>]) -> String {
        String::from_utf8(format.rows(target, rows, 0)).expect("UTF-8")
    }

    #[test]
    fn csv_quotes_header_values_nulls_and_booleans() {
        let fields = vec![
            field("id", ValueKind::Number),
            field("label", ValueKind::Text),
            field("note", ValueKind::Text),
            field("ok", ValueKind::Boolean),
        ];
        let rows = vec![
            vec![text("1"), text("plain"), Cell::Null, Cell::Bool(true)],
            vec![
                text("2"),
                text("a,b"),
                text("say \"hi\""),
                Cell::Bool(false),
            ],
        ];
        assert_eq!(
            body(TableExportFormat::Csv, &target(fields), &[rows]),
            "id,label,note,ok\r\n1,plain,,true\r\n2,\"a,b\",\"say \"\"hi\"\"\",false\r\n"
        );
    }

    #[test]
    fn csv_quotes_newlines_and_passes_unicode_through() {
        let fields = vec![
            field("id", ValueKind::Number),
            field("label", ValueKind::Text),
            field("note", ValueKind::Text),
            field("ok", ValueKind::Text),
        ];
        let rows = vec![vec![
            text("3"),
            text("line one\nline two"),
            text("cr\rhere"),
            text("ünï 😀 中文"),
        ]];
        assert_eq!(
            body(TableExportFormat::Csv, &target(fields), &[rows]),
            "id,label,note,ok\r\n3,\"line one\nline two\",\"cr\rhere\",ünï 😀 中文\r\n"
        );
    }

    #[test]
    fn csv_writes_empty_strings_and_nulls_as_bare_empty_fields() {
        let fields = vec![
            field("id", ValueKind::Number),
            field("label", ValueKind::Text),
            field("note", ValueKind::Text),
            field("ok", ValueKind::Text),
        ];
        assert_eq!(
            rows_text(
                TableExportFormat::Csv,
                &target(fields),
                &[vec![text("4"), text(""), Cell::Null, Cell::Null]],
            ),
            "4,,,\r\n"
        );
    }

    #[test]
    fn csv_quotes_a_record_that_is_one_empty_field() {
        let target = target(vec![field("only", ValueKind::Text)]);
        assert_eq!(
            rows_text(
                TableExportFormat::Csv,
                &target,
                &[vec![text("")], vec![Cell::Null], vec![text("x")]],
            ),
            "\"\"\r\n\"\"\r\nx\r\n"
        );
    }

    #[test]
    fn csv_escapes_column_names_in_the_header() {
        let target = target(vec![
            field("weird,name", ValueKind::Text),
            field("say \"x\"", ValueKind::Text),
        ]);
        assert_eq!(
            String::from_utf8(TableExportFormat::Csv.head(&target)).expect("UTF-8"),
            "\"weird,name\",\"say \"\"x\"\"\"\r\n"
        );
    }

    #[test]
    fn csv_with_no_rows_is_just_the_header() {
        let fields = vec![
            field("id", ValueKind::Number),
            field("label", ValueKind::Text),
        ];
        assert_eq!(
            body(TableExportFormat::Csv, &target(fields), &[]),
            "id,label\r\n"
        );
    }

    #[test]
    fn csv_batches_concatenate_without_a_separator() {
        let fields = vec![
            field("id", ValueKind::Number),
            field("label", ValueKind::Text),
            field("note", ValueKind::Text),
            field("ok", ValueKind::Boolean),
        ];
        let target = target(fields);
        let first = vec![vec![text("1"), text("x"), Cell::Null, Cell::Bool(true)]];
        let second = vec![vec![text("2"), text("y"), Cell::Null, Cell::Bool(false)]];
        assert_eq!(
            body(TableExportFormat::Csv, &target, &[first, second]),
            "id,label,note,ok\r\n1,x,,true\r\n2,y,,false\r\n"
        );
    }

    fn json_fields() -> Vec<ExportField> {
        vec![
            field("id", ValueKind::Number),
            field("big", ValueKind::Number),
            field("ok", ValueKind::Boolean),
            field("data", ValueKind::Json),
            field("broken", ValueKind::Json),
            field("name", ValueKind::Text),
            field("note", ValueKind::Text),
        ]
    }

    fn json_row(i: i64) -> Vec<Cell> {
        vec![
            text(&i.to_string()),
            text("9007199254740993"),
            Cell::Bool(i % 2 == 0),
            text("{\"a\":[1,2]}"),
            text("{not json"),
            text("ünï 😀 \"q\"\nline"),
            Cell::Null,
        ]
    }

    #[test]
    fn json_array_stays_valid_across_batches() {
        let target = target(json_fields());
        let text = body(
            TableExportFormat::Json,
            &target,
            &[vec![json_row(1), json_row(2)], vec![json_row(3)]],
        );
        let parsed: Vec<serde_json::Value> = serde_json::from_str(&text).expect("valid JSON");
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0]["id"], serde_json::Value::from(1));
        assert_eq!(
            parsed[0]["big"],
            serde_json::Value::from("9007199254740993")
        );
        assert_eq!(parsed[0]["ok"], serde_json::Value::from(false));
        assert_eq!(parsed[0]["data"]["a"][1], serde_json::Value::from(2));
        assert_eq!(parsed[0]["broken"], serde_json::Value::from("{not json"));
        assert_eq!(
            parsed[0]["name"],
            serde_json::Value::from("ünï 😀 \"q\"\nline")
        );
        assert_eq!(parsed[0]["note"], serde_json::Value::Null);
        assert_eq!(parsed[1]["ok"], serde_json::Value::from(true));
        assert_eq!(parsed[2]["id"], serde_json::Value::from(3));
    }

    #[test]
    fn json_writes_exact_bytes() {
        let target = target(vec![
            field("id", ValueKind::Number),
            field("name", ValueKind::Text),
        ]);
        assert_eq!(
            body(
                TableExportFormat::Json,
                &target,
                &[vec![
                    vec![text("1"), text("a")],
                    vec![text("2"), Cell::Null],
                ]]
            ),
            "[\n{\"id\":1,\"name\":\"a\"},\n{\"id\":2,\"name\":null}\n]\n"
        );
    }

    #[test]
    fn json_with_no_rows_is_an_empty_array() {
        let target = target(json_fields());
        let text = body(TableExportFormat::Json, &target, &[]);
        assert_eq!(text, "[\n]\n");
        assert_eq!(
            serde_json::from_str::<Vec<serde_json::Value>>(&text).expect("valid JSON"),
            Vec::<serde_json::Value>::new()
        );
    }

    #[test]
    fn ndjson_writes_one_object_per_line() {
        let target = target(json_fields());
        let text = body(
            TableExportFormat::Ndjson,
            &target,
            &[vec![json_row(1), json_row(2)], vec![json_row(3)]],
        );
        let mut lines = text.split('\n').collect::<Vec<_>>();
        assert_eq!(lines.pop(), Some(""));
        assert_eq!(lines.len(), 3);
        let first: serde_json::Value = serde_json::from_str(lines[0]).expect("valid JSON");
        assert_eq!(first["id"], serde_json::Value::from(1));
        assert_eq!(first["name"], serde_json::Value::from("ünï 😀 \"q\"\nline"));
    }

    #[test]
    fn a_line_break_inside_a_json_value_does_not_end_an_ndjson_line() {
        let target = target(vec![field("doc", ValueKind::Json)]);
        let rows = [vec![text("{\r\n  \"a\": \"x\\ny\"\n}")]];
        assert_eq!(
            rows_text(TableExportFormat::Ndjson, &target, &rows),
            "{\"doc\":{    \"a\": \"x\\ny\" }}\n"
        );
    }

    #[test]
    fn ndjson_with_no_rows_is_empty() {
        let target = target(json_fields());
        assert_eq!(body(TableExportFormat::Ndjson, &target, &[]), "");
    }

    #[test]
    fn row_objects_take_the_column_names_and_typed_values() {
        let text = row_object_text(
            &[field("a", ValueKind::Number), field("b", ValueKind::Text)],
            &[text("7"), text("x")],
        );
        assert_eq!(text, r#"{"a":7,"b":"x"}"#);
    }

    #[test]
    fn numbers_follow_the_safe_integer_gate() {
        // Safe numbers are written as the PostgreSQL text, digit for digit.
        for value in [
            "1",
            "-0",
            "-12",
            "1.0",
            "1.50",
            "10.00",
            "0.000001",
            "0.0000001",
            "0.30000000000000004",
            "123.456",
            "9007199254740991",
            "1e3",
            "1E3",
            "1.5e-7",
            "1e+10",
        ] {
            assert_eq!(json_literal(&text(value), ValueKind::Number), value);
        }
        // Unsafe or non-matching text stays a string.
        for value in [
            "9007199254740992",
            "9007199254740993",
            "123456789012345678901234567890.5",
            "1e999",
            "",
            "+5",
            "5.",
            ".5",
            "007",
            "nan",
            "inf",
            "NaN",
            "Infinity",
            "-Infinity",
            "$1.00",
            "1_000",
            "0x10",
            "--5",
            "abc",
        ] {
            assert_eq!(
                json_literal(&text(value), ValueKind::Number),
                quoted(value),
                "{value}"
            );
        }
        // The kind decides: the same text as `text` stays quoted.
        assert_eq!(json_literal(&text("007"), ValueKind::Text), "\"007\"");
    }

    #[test]
    fn numeric_text_round_trips_exactly() {
        // A numeric(30,20) value keeps every digit and its scale.
        let value = "1234567890.12345678901234567890";
        let literal = json_literal(&text(value), ValueKind::Number);
        assert_eq!(literal, value);
        let parsed: serde_json::Value = serde_json::from_str(&literal).expect("valid JSON");
        assert!(parsed.is_number());
        // JSON has no literal for NaN, so it is written as a string.
        assert_eq!(json_literal(&text("NaN"), ValueKind::Number), "\"NaN\"");
    }

    #[test]
    fn embedded_json_is_written_as_postgresql_returns_it() {
        for (value, literal) in [
            ("{\"a\":[1,2]}", "{\"a\":[1,2]}"),
            ("[1,\"two\",null,true]", "[1,\"two\",null,true]"),
            ("1", "1"),
            ("1.0", "1.0"),
            ("1e3", "1e3"),
            ("0.0000010", "0.0000010"),
            ("\"plain\"", "\"plain\""),
            ("null", "null"),
            ("  {\"b\": 1}  ", "{\"b\": 1}"),
            ("{\"big\": 9007199254740993}", "{\"big\": 9007199254740993}"),
            ("1e999", "1e999"),
            ("\"\\ud800\"", "\"\\ud800\""),
        ] {
            assert_eq!(
                json_literal(&text(value), ValueKind::Json),
                literal,
                "{value}"
            );
        }
        // Text that is not JSON is written as a string.
        for value in ["{not json", "", "01", "1e", "'", "undefined"] {
            assert_eq!(
                json_literal(&text(value), ValueKind::Json),
                quoted(value),
                "{value}"
            );
        }
    }

    #[test]
    fn deeply_nested_json_is_written_as_it_is() {
        for depth in [127, 128, 5000] {
            let doc = format!("{}1{}", "[".repeat(depth), "]".repeat(depth));
            assert_eq!(
                json_literal(&text(&doc), ValueKind::Json),
                doc,
                "depth {depth}"
            );
        }
    }

    #[test]
    fn object_members_keep_source_order() {
        assert_eq!(
            json_literal(
                &text("{\"b\":1,\"0\":null,\"2\":2,\"a\":4}"),
                ValueKind::Json
            ),
            "{\"b\":1,\"0\":null,\"2\":2,\"a\":4}"
        );
        let fields = vec![field("b", ValueKind::Text), field("0", ValueKind::Text)];
        assert_eq!(
            row_object_text(&fields, &[text("x"), text("y")]),
            "{\"b\":\"x\",\"0\":\"y\"}"
        );
    }

    #[test]
    fn json_strings_escape_quotes_backslashes_and_controls() {
        for (value, literal) in [
            ("a\"b", "\"a\\\"b\""),
            ("a\\b", "\"a\\\\b\""),
            ("a\nb", "\"a\\nb\""),
            ("a\rb", "\"a\\rb\""),
            ("a\tb", "\"a\\tb\""),
            ("a\u{08}b", "\"a\\bb\""),
            ("a\u{0C}b", "\"a\\fb\""),
            ("a\u{01}b", "\"a\\u0001b\""),
            ("a\u{1F}b", "\"a\\u001fb\""),
            ("a\u{7F}b", "\"a\u{7F}b\""),
            ("ünï 😀 中文", "\"ünï 😀 中文\""),
            ("/'<> Ed\u{2028}\u{2029}", "\"/'<> Ed\u{2028}\u{2029}\""),
        ] {
            assert_eq!(quoted(value), literal, "{value:?}");
            assert_eq!(
                json_literal(&text(value), ValueKind::Text),
                literal,
                "{value:?}"
            );
        }
    }

    fn sql_fields() -> Vec<ExportField> {
        vec![
            field("id", ValueKind::Number),
            field("name", ValueKind::Text),
            field("path", ValueKind::Text),
            field("memo", ValueKind::Text),
            field("ok", ValueKind::Boolean),
            field("amount", ValueKind::Number),
            field("data", ValueKind::Json),
            field("Mixed Case", ValueKind::Text),
        ]
    }

    #[test]
    fn sql_escapes_and_types_literals() {
        let target = ExportTarget {
            table: "\"analytics\".\"t\"".to_owned(),
            fields: sql_fields(),
        };
        let rows = vec![
            vec![
                text("1"),
                text("O'Brien"),
                text("C:\\new"),
                Cell::Null,
                Cell::Bool(true),
                text("1.5e3"),
                text("{\"a\": 1}"),
                text("x"),
            ],
            vec![
                text("2"),
                text("multi\nline & whitespace\ttab"),
                text(""),
                text("unicode & emoji 😀 ünï"),
                Cell::Bool(false),
                text("-12.75"),
                text("[1,\"two\"]"),
                text("y"),
            ],
        ];
        assert_eq!(
            rows_text(TableExportFormat::Sql, &target, &rows),
            "INSERT INTO \"analytics\".\"t\" (id, name, path, memo, ok, amount, data, \"Mixed Case\") VALUES (1, 'O''Brien', E'C:\\\\new', NULL, TRUE, 1.5e3, '{\"a\": 1}', 'x');\n\
             INSERT INTO \"analytics\".\"t\" (id, name, path, memo, ok, amount, data, \"Mixed Case\") VALUES (2, 'multi\nline & whitespace\ttab', '', 'unicode & emoji 😀 ünï', FALSE, -12.75, '[1,\"two\"]', 'y');\n"
        );
    }

    #[test]
    fn sql_quotes_a_number_text_that_is_not_a_number() {
        let target = ExportTarget {
            table: "\"public\".\"c\"".to_owned(),
            fields: vec![
                field("code", ValueKind::Text),
                field("n", ValueKind::Number),
                field("money", ValueKind::Number),
                field("float", ValueKind::Number),
            ],
        };
        assert_eq!(
            rows_text(
                TableExportFormat::Sql,
                &target,
                &[vec![text("007"), text("007"), text("$1.00"), text("NaN")]],
            ),
            "INSERT INTO \"public\".\"c\" (code, n, money, float) VALUES ('007', '007', '$1.00', 'NaN');\n"
        );
    }

    #[test]
    fn sql_with_no_rows_writes_a_comment() {
        let target = target(sql_fields());
        assert_eq!(body(TableExportFormat::Sql, &target, &[]), "-- no rows\n");
    }

    #[test]
    fn sql_statements_of_several_batches_follow_each_other() {
        let target = ExportTarget {
            table: "\"public\".\"n\"".to_owned(),
            fields: vec![field("id", ValueKind::Number)],
        };
        assert_eq!(
            body(
                TableExportFormat::Sql,
                &target,
                &[vec![vec![text("1")]], vec![vec![text("2")]]]
            ),
            "INSERT INTO \"public\".\"n\" (id) VALUES (1);\nINSERT INTO \"public\".\"n\" (id) VALUES (2);\n"
        );
    }

    #[test]
    fn sql_numbers_are_written_unquoted() {
        for value in [
            "1", "-1", "-0", "1.5", "-12.75", "1.5e3", "1.5E-3", "1e+10", "1E10", "1e-07",
        ] {
            assert_eq!(sql_value(&text(value), ValueKind::Number), value, "{value}");
        }
        for value in [
            "", "1e", "e10", "0x10", "1_0", "nan", "1.5.2", "--1", "007", "$1.00",
        ] {
            assert_eq!(
                sql_value(&text(value), ValueKind::Number),
                quote_literal(value),
                "{value}"
            );
        }
        assert_eq!(sql_value(&Cell::Null, ValueKind::Number), "NULL");
        assert_eq!(sql_value(&Cell::Bool(true), ValueKind::Boolean), "TRUE");
        assert_eq!(sql_value(&Cell::Bool(false), ValueKind::Boolean), "FALSE");
    }

    #[test]
    fn file_names_sanitize_and_default() {
        assert_eq!(export_file_name("page_views", "csv"), "page_views.csv");
        assert_eq!(
            export_file_name("../../etc/passwd", "json"),
            "_.._etc_passwd.json"
        );
        assert_eq!(export_file_name("a\"b c", "sql"), "a_b_c.sql");
        assert_eq!(export_file_name("", "csv"), "export.csv");
        assert_eq!(export_file_name("...", "csv"), "export.csv");
        assert_eq!(export_file_name("..hidden", "csv"), "hidden.csv");
        assert_eq!(export_file_name("ünï", "csv"), "n.csv");
        assert_eq!(export_file_name("_table_", "csv"), "_table_.csv");
        let long = "a".repeat(200);
        assert_eq!(
            export_file_name(&long, "csv"),
            format!("{}.csv", "a".repeat(120))
        );
    }

    #[test]
    fn formats_parse_and_report() {
        for (text, format) in [
            ("csv", TableExportFormat::Csv),
            ("json", TableExportFormat::Json),
            ("ndjson", TableExportFormat::Ndjson),
            ("sql", TableExportFormat::Sql),
        ] {
            let parsed: TableExportFormat =
                serde_json::from_value(serde_json::Value::String(text.to_owned()))
                    .expect("a wire value parses");
            assert_eq!(parsed, format);
        }
        for text in ["xlsx", "CSV"] {
            assert!(
                serde_json::from_value::<TableExportFormat>(serde_json::Value::String(
                    text.to_owned()
                ))
                .is_err(),
                "{text}"
            );
        }
        assert_eq!(
            TableExportFormat::Csv.content_type(),
            "text/csv; charset=utf-8"
        );
        assert_eq!(TableExportFormat::Json.content_type(), "application/json");
        assert_eq!(
            TableExportFormat::Ndjson.content_type(),
            "application/x-ndjson"
        );
        assert_eq!(TableExportFormat::Sql.content_type(), "application/sql");
        assert_eq!(TableExportFormat::Csv.ext(), "csv");
        assert_eq!(
            serde_json::to_string(&TableExportFormat::Ndjson).expect("serializes"),
            "\"ndjson\""
        );
    }
}
