//! Whole-table export: row encoders and the streaming core.
//!
//! Port of the pure parts of `src/server/export.server.ts` (`ExportTarget`,
//! the `csv`/`json`/`ndjson`/`sql` encoders, `rowObject`, `exportFileName`),
//! `src/lib/export.ts` (`csvEscape`, `jsonValue`, `sqlValue`, `uniqueNames`),
//! `src/lib/table-export.ts` (`TableExportFormat`) and the `cellToText` half
//! of `src/lib/format.ts`. The HTTP handler (authentication, query parsing,
//! `Response` streaming) stays with the HTTP phase.
//!
//! What was already ported is reused, not re-ported: [`Cell`] from
//! [`crate::rows`], [`ValueKind`] from [`crate::pg_types`],
//! [`quote_literal`]/[`qualified_name`] from [`crate::literal`] (whose new
//! [`display_ident`] covers the SQL column list), the view query from
//! [`crate::data`], and the cursor SQL builders from [`crate::cursor`].
//!
//! [`export_table`] streams cursor batches into a generic async writer without
//! ever holding the table in memory. It drives `DECLARE`/`FETCH`/`CLOSE`
//! itself instead of using [`crate::cursor::read_in_batches`], because an
//! async write cannot cross that helper's synchronous batch callback; the
//! transaction handling mirrors `streamTable` exactly (one `READ ONLY`
//! transaction, no statement timeout, the first batch read before the first
//! byte is written).

use serde::{Deserialize, Serialize};
use sqlx::{AssertSqlSafe, PgConnection, PgPool, raw_sql};
use tokio::io::AsyncWriteExt;

use crate::apply::ShapeError;
use crate::apply::relation_shape;
use crate::cursor::{close_sql, declare_sql, fetch_sql, new_cursor_name};
use crate::data::{DataError, TableView, build_view_query};
use crate::execute::{QueryError, describe_fields};
use crate::literal::{display_ident, qualified_name, quote_literal};
use crate::pg_error::to_error_message;
use crate::pg_types::ValueKind;
use crate::rows::{Cell, cells_of};

/// Rows per cursor fetch, like `EXPORT_BATCH_ROWS`.
pub const EXPORT_BATCH_ROWS: i64 = 1000;

/// Line ending of the CSV encoder (`\r\n`, RFC 4180).
const CSV_EOL: &str = "\r\n";

/// One export column: name and value kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportField {
    /// Column name.
    pub name: String,
    /// Value kind, used by the JSON and SQL encoders.
    pub kind: ValueKind,
}

/// What an encoder needs to know about the export. `table` is the qualified
/// SQL name (`"schema"."table"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportTarget {
    /// Qualified SQL table name.
    pub table: String,
    /// Export columns.
    pub fields: Vec<ExportField>,
}

/// Whole-table export formats, like `TableExportFormat`.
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
    /// Parses a `format` query value. `None` means the HTTP layer reports its
    /// `format must be csv, json, ndjson or sql.` error.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "csv" => Some(Self::Csv),
            "json" => Some(Self::Json),
            "ndjson" => Some(Self::Ndjson),
            "sql" => Some(Self::Sql),
            _ => None,
        }
    }

    /// The wire value (`csv`, `json`, `ndjson`, `sql`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Json => "json",
            Self::Ndjson => "ndjson",
            Self::Sql => "sql",
        }
    }

    /// The response content type, like the reference's `contentType`.
    pub fn content_type(self) -> &'static str {
        match self {
            Self::Csv => "text/csv; charset=utf-8",
            Self::Json => "application/json",
            Self::Ndjson => "application/x-ndjson",
            Self::Sql => "application/sql",
        }
    }

    /// The file extension, like the reference's `ext`.
    pub fn ext(self) -> &'static str {
        self.as_str()
    }

    /// Written once, before the first batch.
    pub fn head(self, target: &ExportTarget) -> String {
        match self {
            Self::Csv => {
                let mut out = target
                    .fields
                    .iter()
                    .map(|field| csv_escape(&field.name))
                    .collect::<Vec<_>>()
                    .join(",");
                out.push_str(CSV_EOL);
                out
            }
            Self::Json => "[".to_owned(),
            Self::Ndjson | Self::Sql => String::new(),
        }
    }

    /// One batch of rows; `offset` is how many rows came before it.
    pub fn rows(self, target: &ExportTarget, rows: &[Vec<Cell>], offset: usize) -> String {
        match self {
            Self::Csv => {
                let mut out = String::new();
                for row in rows {
                    out.push_str(
                        &row.iter()
                            .map(|cell| csv_escape(cell_to_text(cell)))
                            .collect::<Vec<_>>()
                            .join(","),
                    );
                    out.push_str(CSV_EOL);
                }
                out
            }
            Self::Json => {
                let names = unique_names(&target.fields);
                let mut out = String::new();
                for (index, row) in rows.iter().enumerate() {
                    if offset + index > 0 {
                        out.push(',');
                    }
                    out.push('\n');
                    out.push_str(&row_object_text(&names, &target.fields, row));
                }
                out
            }
            Self::Ndjson => {
                let names = unique_names(&target.fields);
                let mut out = String::new();
                for row in rows {
                    out.push_str(&row_object_text(&names, &target.fields, row));
                    out.push('\n');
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
                    let values = row
                        .iter()
                        .enumerate()
                        .map(|(index, cell)| sql_value(cell, target.fields[index].kind))
                        .collect::<Vec<_>>()
                        .join(", ");
                    out.push_str(&format!(
                        "INSERT INTO {} ({columns}) VALUES ({values});\n",
                        target.table
                    ));
                }
                out
            }
        }
    }

    /// Written once, after the last batch. `count` is the total number of rows.
    pub fn foot(self, count: usize) -> String {
        match self {
            Self::Csv | Self::Ndjson => String::new(),
            Self::Json => "\n]\n".to_owned(),
            Self::Sql => {
                if count == 0 {
                    "-- no rows\n".to_owned()
                } else {
                    String::new()
                }
            }
        }
    }
}

/// Makes column names unique, like `uniqueNames`: the first keeps its name,
/// later ones gain `_2`, `_3`, ...
pub fn unique_names(fields: &[ExportField]) -> Vec<String> {
    use std::collections::HashMap;
    let mut seen: HashMap<&str, usize> = HashMap::new();
    fields
        .iter()
        .map(|field| {
            let count = seen.get(field.name.as_str()).copied().unwrap_or(0);
            seen.insert(field.name.as_str(), count + 1);
            if count == 0 {
                field.name.clone()
            } else {
                format!("{}_{}", field.name, count + 1)
            }
        })
        .collect()
}

/// Quotes one CSV field, like `csvEscape`.
pub fn csv_escape(value: &str) -> String {
    if value
        .bytes()
        .any(|byte| byte == b'"' || byte == b',' || byte == b'\n' || byte == b'\r')
    {
        let mut out = String::with_capacity(value.len() + 2);
        out.push('"');
        for character in value.chars() {
            if character == '"' {
                out.push('"');
            }
            out.push(character);
        }
        out.push('"');
        out
    } else {
        value.to_owned()
    }
}

/// Text representation of a cell (for export), like `cellToText`.
pub fn cell_to_text(cell: &Cell) -> &str {
    match cell {
        Cell::Null => "",
        Cell::Bool(true) => "true",
        Cell::Bool(false) => "false",
        Cell::Text(value) => value,
    }
}

/// Whether the text is a JSON `number` without exponent, like
/// `/^-?\d+(\.\d+)?$/` in `jsonValue`.
fn is_json_number_text(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut index = 0;
    if bytes.first() == Some(&b'-') {
        index = 1;
    }
    let int_start = index;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        index += 1;
    }
    if index == int_start {
        return false;
    }
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        let frac_start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if index == frac_start {
            return false;
        }
    }
    index == bytes.len()
}

/// The largest integer JavaScript keeps exact (`Number.MAX_SAFE_INTEGER`).
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// The number `jsonValue` returns for a `number` cell, or `None` when it stays
/// a string: the text must match `/^-?\d+(\.\d+)?$/` and its truncation must be
/// a safe integer, exactly like the reference.
fn number_value(value: &str) -> Option<f64> {
    if !is_json_number_text(value) {
        return None;
    }
    // The grammar above always parses (a huge digit run parses to infinity).
    let number: f64 = value.parse().ok()?;
    if number.trunc().abs() <= MAX_SAFE_INTEGER {
        Some(number)
    } else {
        None
    }
}

/// Formats a finite `f64` the way `JSON.stringify` (ECMA-262 `Number::toString`)
/// does.
///
/// The shortest digits come from ryu (whose halfway ties match the reference,
/// unlike `Display`'s); this applies the specification's exponent rules to
/// those digits. Non-finite values become `null`, like `JSON.stringify`.
fn js_number_string(value: f64) -> String {
    if !value.is_finite() {
        return "null".to_owned();
    }
    if value == 0.0 {
        // Covers -0: JSON.stringify(-0) is "0".
        return "0".to_owned();
    }
    let mut buffer = ryu::Buffer::new();
    let text = buffer.format(value);
    let (negative, digits_text) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let (mantissa, exponent) = match digits_text.split_once('e') {
        Some((mantissa, exponent)) => (
            mantissa,
            exponent
                .parse::<i64>()
                .expect("ryu exponents are decimal integers"),
        ),
        None => (digits_text, 0),
    };
    let (int_part, frac_part) = match mantissa.split_once('.') {
        Some((int, frac)) => (int, frac),
        None => (mantissa, ""),
    };
    let mut digits = format!("{int_part}{frac_part}");
    // `point` is the decimal point position: value = digits × 10^(point - len).
    let mut point = int_part.len() as i64 + exponent;
    let leading = digits.bytes().take_while(|byte| *byte == b'0').count();
    digits.drain(..leading);
    point -= leading as i64;
    while digits.ends_with('0') {
        digits.pop();
    }
    // The value is not zero, so a nonzero digit remains.
    debug_assert!(!digits.is_empty());
    let len = digits.len() as i64;
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    if len <= point && point <= 21 {
        out.push_str(&digits);
        out.push_str(&"0".repeat((point - len) as usize));
    } else if 0 < point && point <= 21 {
        let at = point as usize;
        out.push_str(&digits[..at]);
        out.push('.');
        out.push_str(&digits[at..]);
    } else if -6 < point && point <= 0 {
        out.push_str("0.");
        out.push_str(&"0".repeat((-point) as usize));
        out.push_str(&digits);
    } else {
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        out.push_str(&format!("{:+}", point - 1));
    }
    out
}

/// Quotes a string exactly like `JSON.stringify`.
///
/// Verified byte for byte against Node: `"` and `\` are backslash-escaped,
/// `\n \r \t \b \f` use short escapes, other controls become lowercase
/// `\u00xx`, and everything else (including `/`, DEL, U+2028/2029 and
/// non-ASCII) passes through. Lone surrogates cannot occur in a Rust `&str`.
fn escape_json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            character if (character as u32) < 0x20 => {
                out.push_str(&format!("\\u00{:02x}", character as u32));
            }
            character => out.push(character),
        }
    }
    out.push('"');
    out
}

/// One fragment of a parsed JSON string: a character, or a lone surrogate
/// (`\uD800`–`\uDFFF` without its pair), which `JSON.parse` accepts but a Rust
/// `String` cannot hold. Fragments compare by value, so duplicate object keys
/// still collapse the way `JSON.parse` collapses them.
#[derive(Debug, Clone, PartialEq, Eq)]
enum StrFrag {
    Char(char),
    Lone(u16),
}

/// Writes string fragments the way `JSON.stringify` writes the string: lone
/// surrogates go back out as lowercase `\uXXXX` escapes.
fn write_fragments(fragments: &[StrFrag], out: &mut String) {
    out.push('"');
    for fragment in fragments {
        match fragment {
            StrFrag::Char(character) => match character {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\u{08}' => out.push_str("\\b"),
                '\u{0C}' => out.push_str("\\f"),
                character if (*character as u32) < 0x20 => {
                    out.push_str(&format!("\\u00{:02x}", *character as u32));
                }
                character => out.push(*character),
            },
            StrFrag::Lone(unit) => out.push_str(&format!("\\u{unit:04x}")),
        }
    }
    out.push('"');
}

/// A parsed JSON value. Numbers are stored in canonical `JSON.stringify`
/// form, never as floats, so no decimal-to-float conversion can round them.
enum JsonVal {
    Null,
    Bool(bool),
    /// Canonical number text, or `None` for overflow (rendered `null`).
    Num(Option<String>),
    Str(Vec<StrFrag>),
    Arr(Vec<JsonVal>),
    /// Keys in first-seen order; duplicates keep the last value, like `JSON.parse`.
    Obj(Vec<(Vec<StrFrag>, JsonVal)>),
}

/// The integer index of an object key, like JavaScript's
/// `OrdinaryOwnPropertyKeys`: a canonical uint32 string below 2³²−1
/// (`"0"`–`"4294967294"`, no leading zeros). `JSON.stringify` writes those
/// keys first, in numeric order; every other key follows in insertion order.
fn integer_index(key: &str) -> Option<u32> {
    if key.is_empty() || key.len() > 10 || !key.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if key.len() > 1 && key.starts_with('0') {
        return None;
    }
    let index: u64 = key.parse().ok()?;
    if index >= 4_294_967_295 {
        return None;
    }
    u32::try_from(index).ok()
}

/// Member positions in `JSON.stringify` order: integer indices numerically
/// first, then the rest in insertion order. Both halves are stable. Shared
/// with the agent result records, which stringify the same way.
pub(crate) fn json_member_order(names: &[String]) -> Vec<usize> {
    let mut indexed: Vec<(u32, usize)> = Vec::new();
    let mut named: Vec<usize> = Vec::new();
    for (index, name) in names.iter().enumerate() {
        match integer_index(name) {
            Some(position) => indexed.push((position, index)),
            None => named.push(index),
        }
    }
    indexed.sort_by_key(|(position, _)| *position);
    let mut order: Vec<usize> = indexed.into_iter().map(|(_, index)| index).collect();
    order.extend(named);
    order
}

/// The decoded text of fragments, or `None` when a lone surrogate makes it
/// unrepresentable (such a key is never an integer index).
fn fragments_text(fragments: &[StrFrag]) -> Option<String> {
    let mut out = String::new();
    for fragment in fragments {
        match fragment {
            StrFrag::Char(character) => out.push(*character),
            StrFrag::Lone(_) => return None,
        }
    }
    Some(out)
}

/// Object members in `JSON.stringify` order: integer indices numerically
/// first, then the rest in insertion order. Both halves are stable.
fn ordered_members(members: &[(Vec<StrFrag>, JsonVal)]) -> Vec<&(Vec<StrFrag>, JsonVal)> {
    let mut indexed: Vec<(u32, &(Vec<StrFrag>, JsonVal))> = Vec::new();
    let mut named: Vec<&(Vec<StrFrag>, JsonVal)> = Vec::new();
    for member in members {
        let index = fragments_text(&member.0).and_then(|text| integer_index(&text));
        match index {
            Some(index) => indexed.push((index, member)),
            None => named.push(member),
        }
    }
    indexed.sort_by_key(|(index, _)| *index);
    indexed
        .into_iter()
        .map(|(_, member)| member)
        .chain(named)
        .collect()
}

impl JsonVal {
    /// Renders the value the way `JSON.stringify` does.
    fn write(&self, out: &mut String) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(true) => out.push_str("true"),
            Self::Bool(false) => out.push_str("false"),
            Self::Num(Some(number)) => out.push_str(number),
            Self::Num(None) => out.push_str("null"),
            Self::Str(fragments) => write_fragments(fragments, out),
            Self::Arr(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    item.write(out);
                }
                out.push(']');
            }
            Self::Obj(object) => {
                out.push('{');
                for (index, (key, item)) in ordered_members(object).iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    write_fragments(key, out);
                    out.push(':');
                    item.write(out);
                }
                out.push('}');
            }
        }
    }
}

/// Deepest nesting the JSON parser accepts. `JSON.parse` allows thousands of
/// levels; beyond this the cell falls back to a string (like serde's own
/// depth limit, but higher).
const JSON_MAX_DEPTH: usize = 1000;

/// A strict `JSON.parse` for `json` cells.
///
/// serde cannot be used here: its decimal-to-float conversion is not correctly
/// rounded (it parses `123456789012345678901234567890123456789` one ulp away
/// from `JSON.parse`, and mis-rounds some 17-digit shortest forms too). This
/// parser converts every number literal with Rust's correctly-rounded `f64`
/// parse and stores the canonical text, so values round exactly the way
/// `JSON.parse` rounds them. Anything it rejects falls back to a plain string,
/// like the reference's `catch` branch.
struct JsonParser<'a> {
    bytes: &'a [u8],
    index: usize,
}

impl<'a> JsonParser<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            bytes: text.as_bytes(),
            index: 0,
        }
    }

    fn parse(mut self) -> Option<JsonVal> {
        self.skip_whitespace();
        let value = self.value(0)?;
        self.skip_whitespace();
        (self.index == self.bytes.len()).then_some(value)
    }

    fn skip_whitespace(&mut self) {
        while matches!(
            self.bytes.get(self.index),
            Some(b' ' | b'\t' | b'\n' | b'\r')
        ) {
            self.index += 1;
        }
    }

    fn value(&mut self, depth: usize) -> Option<JsonVal> {
        if depth > JSON_MAX_DEPTH {
            return None;
        }
        match self.bytes.get(self.index)? {
            b'n' => self.literal("null").map(|()| JsonVal::Null),
            b't' => self.literal("true").map(|()| JsonVal::Bool(true)),
            b'f' => self.literal("false").map(|()| JsonVal::Bool(false)),
            b'"' => self.string().map(JsonVal::Str),
            b'[' => self.array(depth),
            b'{' => self.object(depth),
            b'-' | b'0'..=b'9' => self.number(),
            _ => None,
        }
    }

    fn literal(&mut self, word: &str) -> Option<()> {
        if self.bytes[self.index..].starts_with(word.as_bytes()) {
            self.index += word.len();
            Some(())
        } else {
            None
        }
    }

    fn number(&mut self) -> Option<JsonVal> {
        let end = match_json_number(self.bytes, self.index)?;
        let token = std::str::from_utf8(&self.bytes[self.index..end]).ok()?;
        // A grammar-valid token always parses (possibly to infinity).
        let number: f64 = token.parse().ok()?;
        self.index = end;
        Some(if number.is_finite() {
            JsonVal::Num(Some(js_number_string(number)))
        } else {
            JsonVal::Num(None)
        })
    }

    fn hex4(&mut self) -> Option<u32> {
        let mut value = 0_u32;
        for _ in 0..4 {
            let byte = *self.bytes.get(self.index)?;
            let digit = (byte as char).to_digit(16)?;
            value = value * 16 + digit;
            self.index += 1;
        }
        Some(value)
    }

    fn push_char(out: &mut Vec<StrFrag>, character: char) {
        out.push(StrFrag::Char(character));
    }

    fn string(&mut self) -> Option<Vec<StrFrag>> {
        // The opening quote.
        self.index += 1;
        let mut out: Vec<StrFrag> = Vec::new();
        loop {
            let byte = *self.bytes.get(self.index)?;
            match byte {
                b'"' => {
                    self.index += 1;
                    return Some(out);
                }
                b'\\' => {
                    self.index += 1;
                    match self.bytes.get(self.index)? {
                        b'"' => Self::push_char(&mut out, '"'),
                        b'\\' => Self::push_char(&mut out, '\\'),
                        b'/' => Self::push_char(&mut out, '/'),
                        b'b' => Self::push_char(&mut out, '\u{08}'),
                        b'f' => Self::push_char(&mut out, '\u{0C}'),
                        b'n' => Self::push_char(&mut out, '\n'),
                        b'r' => Self::push_char(&mut out, '\r'),
                        b't' => Self::push_char(&mut out, '\t'),
                        b'u' => {
                            self.index += 1;
                            let high = self.hex4()?;
                            if (0xD800..0xDC00).contains(&high)
                                && self.bytes.get(self.index) == Some(&b'\\')
                                && self.bytes.get(self.index + 1) == Some(&b'u')
                            {
                                let saved = self.index;
                                self.index += 2;
                                if let Some(low) = self.hex4()
                                    && (0xDC00..0xE000).contains(&low)
                                {
                                    let scalar =
                                        0x1_0000 + ((high - 0xD800) << 10) + (low - 0xDC00);
                                    Self::push_char(&mut out, char::from_u32(scalar)?);
                                    continue;
                                }
                                self.index = saved;
                            }
                            if (0xD800..0xE000).contains(&high) {
                                // A lone surrogate: kept as a fragment, so it
                                // renders back as its `\uXXXX` escape.
                                let unit = u16::try_from(high).ok()?;
                                out.push(StrFrag::Lone(unit));
                            } else {
                                Self::push_char(&mut out, char::from_u32(high)?);
                            }
                            continue;
                        }
                        _ => return None,
                    }
                    self.index += 1;
                }
                0x00..=0x1F => return None,
                _ => {
                    // A literal UTF-8 character. Multi-byte sequences are
                    // copied whole; the input is valid UTF-8.
                    let rest = std::str::from_utf8(&self.bytes[self.index..]).ok()?;
                    let character = rest.chars().next()?;
                    Self::push_char(&mut out, character);
                    self.index += character.len_utf8();
                }
            }
        }
    }

    fn array(&mut self, depth: usize) -> Option<JsonVal> {
        self.index += 1;
        let mut items = Vec::new();
        self.skip_whitespace();
        if self.bytes.get(self.index) == Some(&b']') {
            self.index += 1;
            return Some(JsonVal::Arr(items));
        }
        loop {
            self.skip_whitespace();
            items.push(self.value(depth + 1)?);
            self.skip_whitespace();
            match self.bytes.get(self.index)? {
                b',' => self.index += 1,
                b']' => {
                    self.index += 1;
                    return Some(JsonVal::Arr(items));
                }
                _ => return None,
            }
        }
    }

    fn object(&mut self, depth: usize) -> Option<JsonVal> {
        self.index += 1;
        let mut members: Vec<(Vec<StrFrag>, JsonVal)> = Vec::new();
        self.skip_whitespace();
        if self.bytes.get(self.index) == Some(&b'}') {
            self.index += 1;
            return Some(JsonVal::Obj(members));
        }
        loop {
            self.skip_whitespace();
            if self.bytes.get(self.index) != Some(&b'"') {
                return None;
            }
            let key = self.string()?;
            self.skip_whitespace();
            if self.bytes.get(self.index) != Some(&b':') {
                return None;
            }
            self.index += 1;
            self.skip_whitespace();
            let item = self.value(depth + 1)?;
            match members.iter_mut().find(|(known, _)| *known == key) {
                Some(known) => known.1 = item,
                None => members.push((key, item)),
            }
            self.skip_whitespace();
            match self.bytes.get(self.index)? {
                b',' => self.index += 1,
                b'}' => {
                    self.index += 1;
                    return Some(JsonVal::Obj(members));
                }
                _ => return None,
            }
        }
    }
}

/// The end of the JSON number starting at `start`, or `None` when no valid
/// number starts there.
fn match_json_number(bytes: &[u8], start: usize) -> Option<usize> {
    let mut index = start;
    if bytes.get(index) == Some(&b'-') {
        index += 1;
    }
    match bytes.get(index) {
        Some(b'0') => index += 1,
        Some(b'1'..=b'9') => {
            while matches!(bytes.get(index), Some(b'0'..=b'9')) {
                index += 1;
            }
        }
        _ => return None,
    }
    if bytes.get(index) == Some(&b'.') {
        if !matches!(bytes.get(index + 1), Some(b'0'..=b'9')) {
            return None;
        }
        index += 2;
        while matches!(bytes.get(index), Some(b'0'..=b'9')) {
            index += 1;
        }
    }
    if matches!(bytes.get(index), Some(b'e' | b'E')) {
        let mut end = index + 1;
        if matches!(bytes.get(end), Some(b'+' | b'-')) {
            end += 1;
        }
        if !matches!(bytes.get(end), Some(b'0'..=b'9')) {
            return None;
        }
        end += 1;
        while matches!(bytes.get(end), Some(b'0'..=b'9')) {
            end += 1;
        }
        index = end;
    }
    Some(index)
}

/// Parses a `json` cell the way `JSON.parse` does and renders it the way
/// `JSON.stringify` does, or `None` when the reference would keep the text as
/// a string.
fn embedded_json_text(value: &str) -> Option<String> {
    let parsed = JsonParser::new(value).parse()?;
    let mut out = String::new();
    parsed.write(&mut out);
    Some(out)
}

/// Renders `jsonValue` as JSON text: null and booleans as literals, `json`
/// cells parsed (unparseable text stays a string), safe `number` cells as
/// numbers, everything else as a string.
pub fn json_literal(cell: &Cell, kind: ValueKind) -> String {
    match cell {
        Cell::Null => "null".to_owned(),
        Cell::Bool(true) => "true".to_owned(),
        Cell::Bool(false) => "false".to_owned(),
        Cell::Text(value) => {
            if kind == ValueKind::Json {
                if let Some(rendered) = embedded_json_text(value) {
                    return rendered;
                }
            } else if kind == ValueKind::Number
                && let Some(number) = number_value(value)
            {
                return js_number_string(number);
            }
            escape_json_string(value)
        }
    }
}

/// Whether the text is a SQL number literal, like
/// `/^-?\d+(\.\d+)?(e[+-]?\d+)?$/i` in `sqlValue`.
fn is_sql_number(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut index = 0;
    if bytes.first() == Some(&b'-') {
        index = 1;
    }
    let int_start = index;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        index += 1;
    }
    if index == int_start {
        return false;
    }
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        let frac_start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if index == frac_start {
            return false;
        }
    }
    if matches!(bytes.get(index), Some(b'e' | b'E')) {
        index += 1;
        if matches!(bytes.get(index), Some(b'+' | b'-')) {
            index += 1;
        }
        let exp_start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if index == exp_start {
            return false;
        }
    }
    index == bytes.len()
}

/// Renders a cell as a SQL value, like `sqlValue`: NULL, TRUE/FALSE, bare
/// number literals for `number` cells, quoted literals otherwise.
pub fn sql_value(cell: &Cell, kind: ValueKind) -> String {
    match cell {
        Cell::Null => "NULL".to_owned(),
        Cell::Bool(true) => "TRUE".to_owned(),
        Cell::Bool(false) => "FALSE".to_owned(),
        Cell::Text(value) => {
            if kind == ValueKind::Number && is_sql_number(value) {
                value.clone()
            } else {
                quote_literal(value)
            }
        }
    }
}

/// A JSON object for one row, like `rowObject`: unique names, typed values.
/// A column named `__proto__` is an ordinary key. Members follow
/// `JSON.stringify` order, so integer-like column names come first.
pub fn row_object_text(names: &[String], fields: &[ExportField], row: &[Cell]) -> String {
    let mut out = String::from("{");
    for (written, index) in json_member_order(names).into_iter().enumerate() {
        write_row_member(&mut out, written > 0, names, fields, row, index);
    }
    out.push('}');
    out
}

fn write_row_member(
    out: &mut String,
    comma: bool,
    names: &[String],
    fields: &[ExportField],
    row: &[Cell],
    index: usize,
) {
    if comma {
        out.push(',');
    }
    out.push_str(&escape_json_string(&names[index]));
    out.push(':');
    // `names` comes from `unique_names(fields)`, so the field exists; a
    // short row reads missing cells as null, like `row[i] ?? null`.
    let kind = fields[index].kind;
    let cell = row.get(index).unwrap_or(&Cell::Null);
    out.push_str(&json_literal(cell, kind));
}

/// A file name from the table name: no path separators, quotes or other odd
/// characters. Like `exportFileName`.
pub fn export_file_name(table: &str, ext: &str) -> String {
    let mut base = String::new();
    let mut underscore = false;
    for character in table.chars() {
        if character.is_ascii_alphanumeric()
            || character == '.'
            || character == '_'
            || character == '-'
        {
            base.push(character);
            underscore = false;
        } else if !underscore {
            // One underscore per run of odd characters (`+` in the reference).
            base.push('_');
            underscore = true;
        }
    }
    let base: String = base.trim_start_matches('.').chars().take(120).collect();
    // Every non-ASCII character became `_`, so the base is ASCII and the
    // 120-character cut matches the reference's 120-unit slice exactly.
    let base = if base.is_empty() { "export" } else { &base };
    format!("{base}.{ext}")
}

/// A whole-table export: the relation, format and grid view (filters, WHERE,
/// search, sort). The pool already selects the connection and database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableExportRequest {
    /// Schema of the relation.
    pub schema: String,
    /// Table or view name.
    pub table: String,
    /// Output format.
    pub format: TableExportFormat,
    /// Filters, raw WHERE, search and sort, like the grid's.
    pub view: TableView,
}

/// A whole-table export failed.
#[derive(Debug)]
pub enum ExportError {
    /// The relation, columns or literals were rejected before reading.
    Data(DataError),
    /// The database or the row reads failed.
    Query(QueryError),
    /// The writer failed.
    Io(std::io::Error),
}

impl ExportError {
    /// The message the reference reports: the database message (with detail
    /// and hint) for query failures, the local message otherwise.
    pub fn message(&self) -> String {
        match self {
            Self::Data(error) => error.message(),
            Self::Query(QueryError::Sql(error)) => to_error_message(error),
            Self::Query(error) => error.to_string(),
            Self::Io(error) => error.to_string(),
        }
    }

    /// Whether PostgreSQL reported this error.
    pub fn is_pg_error(&self) -> bool {
        match self {
            Self::Data(error) => error.is_pg_error(),
            Self::Query(error) => error.is_pg(),
            Self::Io(_) => false,
        }
    }
}

impl std::fmt::Display for ExportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message())
    }
}

impl std::error::Error for ExportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Data(error) => Some(error),
            Self::Query(error) => Some(error),
            Self::Io(error) => Some(error),
        }
    }
}

impl From<DataError> for ExportError {
    fn from(error: DataError) -> Self {
        Self::Data(error)
    }
}

impl From<QueryError> for ExportError {
    fn from(error: QueryError) -> Self {
        Self::Query(error)
    }
}

impl From<sqlx::Error> for ExportError {
    fn from(error: sqlx::Error) -> Self {
        Self::Query(QueryError::from(error))
    }
}

impl From<crate::rows::RowsError> for ExportError {
    fn from(error: crate::rows::RowsError) -> Self {
        Self::Query(QueryError::from(error))
    }
}

impl From<std::io::Error> for ExportError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

fn map_shape(error: ShapeError) -> ExportError {
    match error {
        ShapeError::NotFound(message) => ExportError::Data(DataError::RelationNotFound(message)),
        ShapeError::Sql(error) => ExportError::Query(QueryError::Sql(error)),
    }
}

/// Streams one table view into the writer: head, one chunk per cursor batch,
/// foot. Returns the rows written. Nothing is written when the query itself
/// fails: the first batch is read before the head, like the reference.
///
/// The whole export runs in one `READ ONLY` transaction with no statement
/// timeout. A clean end rolls back and returns the connection to the pool;
/// anything else destroys it.
pub async fn export_table<W>(
    pool: &PgPool,
    request: &TableExportRequest,
    writer: &mut W,
) -> Result<u64, ExportError>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut connection = pool.acquire().await?;
    match run_export(&mut connection, request, writer).await {
        Ok((rows, reusable)) => {
            if !reusable {
                connection.close_on_drop();
            }
            Ok(rows)
        }
        Err(error) => {
            // A half-read cursor cannot be closed safely; the connection is dropped.
            connection.close_on_drop();
            Err(error)
        }
    }
}

/// The rows written and whether the connection may return to the pool.
async fn run_export<W>(
    connection: &mut PgConnection,
    request: &TableExportRequest,
    writer: &mut W,
) -> Result<(u64, bool), ExportError>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    // One read-only transaction for the whole export. No statement timeout: a
    // big table may take a while.
    raw_sql("BEGIN READ ONLY").execute(&mut *connection).await?;
    raw_sql("SET LOCAL statement_timeout = 0")
        .execute(&mut *connection)
        .await?;
    let shape = relation_shape(connection, &request.schema, &request.table)
        .await
        .map_err(map_shape)?;
    let view_sql = build_view_query(
        &request.schema,
        &request.table,
        &shape,
        &request.view,
        false,
    )?;
    // LIMIT 0 plans the query and reports its columns (types included) without
    // reading a row.
    let probe_sql = format!("{view_sql} LIMIT 0");
    raw_sql(AssertSqlSafe(probe_sql.as_str()))
        .fetch_all(&mut *connection)
        .await?;
    // The simple protocol yields no metadata for the empty probe result, so the
    // columns come from a describe (the reference gets them from pg's extended
    // protocol instead).
    let raw_fields = crate::cursor::describe_columns(connection, &probe_sql)
        .await
        .unwrap_or_default();
    let target = ExportTarget {
        table: qualified_name(&request.schema, &request.table),
        fields: describe_fields(connection, &raw_fields)
            .await
            .into_iter()
            .map(|field| ExportField {
                name: field.name,
                kind: field.kind,
            })
            .collect(),
    };

    let cursor = new_cursor_name().map_err(QueryError::Random)?;
    raw_sql(AssertSqlSafe(declare_sql(&cursor, &view_sql)))
        .execute(&mut *connection)
        .await?;

    let encoding = request.format;
    let mut head_sent = false;
    let mut written: u64 = 0;
    loop {
        let fetched = raw_sql(AssertSqlSafe(fetch_sql(&cursor, EXPORT_BATCH_ROWS)))
            .fetch_all(&mut *connection)
            .await?;
        let rows = fetched
            .iter()
            .map(cells_of)
            .collect::<Result<Vec<_>, _>>()?;
        if !head_sent {
            // The first batch is read before the head is written, so a bad
            // query still fails before the first byte.
            head_sent = true;
            writer.write_all(encoding.head(&target).as_bytes()).await?;
        }
        if rows.is_empty() {
            break;
        }
        let chunk = encoding.rows(&target, &rows, written as usize);
        writer.write_all(chunk.as_bytes()).await?;
        written += rows.len() as u64;
        if (rows.len() as i64) < EXPORT_BATCH_ROWS {
            break;
        }
    }
    writer
        .write_all(encoding.foot(written as usize).as_bytes())
        .await?;

    // Normal end: close the cursor and roll back, then give the connection
    // back to the pool. Either step failing destroys it instead.
    let closed = raw_sql(AssertSqlSafe(close_sql(&cursor)))
        .execute(&mut *connection)
        .await
        .is_ok();
    let rolled_back = closed && raw_sql("ROLLBACK").execute(&mut *connection).await.is_ok();
    Ok((written, rolled_back))
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// The whole body, as the stream would send it: head, batches with
    /// offsets, foot. Mirrors the reference test helper.
    fn body(
        format: TableExportFormat,
        target: &ExportTarget,
        batches: &[Vec<Vec<Cell>>],
    ) -> String {
        let mut offset = 0;
        let mut out = format.head(target);
        for batch in batches {
            out.push_str(&format.rows(target, batch, offset));
            offset += batch.len();
        }
        out.push_str(&format.foot(offset));
        out
    }

    fn text(value: &str) -> Cell {
        Cell::Text(value.to_owned())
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
            TableExportFormat::Csv.rows(
                &target(fields),
                &[vec![text("4"), text(""), Cell::Null, Cell::Null]],
                0
            ),
            "4,,,\r\n"
        );
    }

    #[test]
    fn csv_escapes_column_names_in_the_header() {
        let target = target(vec![
            field("weird,name", ValueKind::Text),
            field("say \"x\"", ValueKind::Text),
        ]);
        assert_eq!(
            TableExportFormat::Csv.head(&target),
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
            field("__proto__", ValueKind::Text),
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
            text(&format!("proto-{i}")),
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
    fn json_keeps_proto_columns_as_ordinary_keys() {
        let target = target(json_fields());
        let text = body(TableExportFormat::Json, &target, &[vec![json_row(1)]]);
        let parsed: Vec<serde_json::Value> = serde_json::from_str(&text).expect("valid JSON");
        assert!(
            parsed[0]
                .as_object()
                .expect("object")
                .contains_key("__proto__")
        );
        assert_eq!(parsed[0]["__proto__"], serde_json::Value::from("proto-1"));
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
    fn ndjson_with_no_rows_is_empty() {
        let target = target(json_fields());
        assert_eq!(body(TableExportFormat::Ndjson, &target, &[]), "");
    }

    #[test]
    fn row_objects_keep_names_unique_and_values_typed() {
        let text = row_object_text(
            &["a".to_owned(), "a_2".to_owned()],
            &[field("a", ValueKind::Number), field("a", ValueKind::Text)],
            &[text("7"), text("x")],
        );
        assert_eq!(text, r#"{"a":7,"a_2":"x"}"#);
    }

    #[test]
    fn unique_names_suffixes_repeats() {
        let fields = vec![
            field("a", ValueKind::Text),
            field("b", ValueKind::Text),
            field("a", ValueKind::Text),
            field("a", ValueKind::Text),
        ];
        assert_eq!(unique_names(&fields), ["a", "b", "a_2", "a_3"]);
    }

    #[test]
    fn numbers_follow_the_reference_gate() {
        // (text, JSON literal)
        for (value, literal) in [
            ("1", "1"),
            ("007", "7"),
            ("-0", "0"),
            ("-12", "-12"),
            ("1.0", "1"),
            ("1.50", "1.5"),
            ("10.00", "10"),
            ("0.000001", "0.000001"),
            ("0.0000001", "1e-7"),
            ("0.30000000000000004", "0.30000000000000004"),
            ("123.456", "123.456"),
            ("9007199254740991", "9007199254740991"),
        ] {
            assert_eq!(
                json_literal(&text(value), ValueKind::Number),
                literal,
                "{value}"
            );
        }
        // Unsafe or non-matching text stays a string.
        for value in [
            "9007199254740992",
            "9007199254740993",
            "123456789012345678901234567890.5",
            "1e3",
            "1E3",
            "1.5e-7",
            "",
            " 5",
            "5 ",
            "+5",
            "5.",
            ".5",
            "NaN",
            "Infinity",
            "1_000",
            "0x10",
            "--5",
            "abc",
        ] {
            assert_eq!(
                json_literal(&text(value), ValueKind::Number),
                escape_json_string(value),
                "{value}"
            );
        }
        // The kind decides: the same text as `text` stays quoted.
        assert_eq!(json_literal(&text("007"), ValueKind::Text), "\"007\"");
    }

    #[test]
    fn embedded_json_is_parsed_and_reserialized() {
        for (value, literal) in [
            ("{\"a\":[1,2]}", "{\"a\":[1,2]}"),
            ("[1,\"two\",null,true]", "[1,\"two\",null,true]"),
            ("1", "1"),
            ("1.0", "1"),
            ("1e3", "1000"),
            ("0.0000010", "0.000001"),
            ("\"plain\"", "\"plain\""),
            ("null", "null"),
            ("  {\"b\": 1}  ", "{\"b\":1}"),
            ("{\"big\": 9007199254740993}", "{\"big\":9007199254740992}"),
            ("{\"f\": [1e999, -1e999]}", "{\"f\":[null,null]}"),
            ("1e999", "null"),
        ] {
            assert_eq!(
                json_literal(&text(value), ValueKind::Json),
                literal,
                "{value}"
            );
        }
        for value in ["{not json", "", "01", "1e", "'", "undefined"] {
            assert_eq!(
                json_literal(&text(value), ValueKind::Json),
                escape_json_string(value),
                "{value}"
            );
        }
    }

    #[test]
    fn halfway_floats_round_to_even_like_stringify() {
        // Exactly 1084736168971511.25, halfway between two shortest
        // candidates; the reference picks the even one (verified against Node).
        let halfway = f64::from_bits(0x430e_d47e_9036_67ba);
        assert_eq!(js_number_string(halfway), "1084736168971511.2");
    }

    #[test]
    fn integer_like_keys_come_first_in_json_objects() {
        assert_eq!(
            json_literal(
                &text("{\"b\":1,\"0\":null,\"2\":2,\"10\":3,\"a\":4}"),
                ValueKind::Json
            ),
            "{\"0\":null,\"2\":2,\"10\":3,\"b\":1,\"a\":4}"
        );
        // Not canonical indices: insertion order kept.
        assert_eq!(
            json_literal(
                &text("{\"b\":1,\"007\":2,\"4294967295\":3,\"00\":4}"),
                ValueKind::Json
            ),
            "{\"b\":1,\"007\":2,\"4294967295\":3,\"00\":4}"
        );
        // Row objects follow the same order.
        let fields = vec![field("b", ValueKind::Text), field("0", ValueKind::Text)];
        let names = unique_names(&fields);
        assert_eq!(
            row_object_text(&names, &fields, &[text("x"), text("y")]),
            "{\"0\":\"y\",\"b\":\"x\"}"
        );
    }

    #[test]
    fn lone_surrogates_round_trip_as_escapes() {
        for (value, literal) in [
            ("\"\\ud800\"", "\"\\ud800\""),
            ("\"\\uD800\"", "\"\\ud800\""),
            ("\"\\udc00\"", "\"\\udc00\""),
            ("\"a\\ud800b\"", "\"a\\ud800b\""),
            ("{\"a\":\"\\ud800\"}", "{\"a\":\"\\ud800\"}"),
            ("[\"\\udc00\"]", "[\"\\udc00\"]"),
            ("\"\\ud83d\\ude00\"", "\"😀\""),
            ("\"\\ud800\\u0041\"", "\"\\ud800A\""),
        ] {
            assert_eq!(
                json_literal(&text(value), ValueKind::Json),
                literal,
                "{value}"
            );
        }
    }

    #[test]
    fn nesting_parses_to_the_cap_and_falls_back_beyond_it() {
        for depth in [999, 1000] {
            let doc = format!("{}1{}", "[".repeat(depth), "]".repeat(depth));
            assert_eq!(
                json_literal(&text(&doc), ValueKind::Json),
                doc,
                "depth {depth}"
            );
        }
        // Beyond the cap the cell stays a string. The reference parses deeper
        // (up to its own stack limit), then falls back the same way.
        let doc = format!("{}1{}", "[".repeat(1001), "]".repeat(1001));
        assert_eq!(
            json_literal(&text(&doc), ValueKind::Json),
            escape_json_string(&doc)
        );
    }

    #[test]
    fn json_strings_escape_like_stringify() {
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
            assert_eq!(escape_json_string(value), literal, "{value:?}");
            assert_eq!(
                json_literal(&text(value), ValueKind::Text),
                literal,
                "{value:?}"
            );
        }
    }

    #[test]
    fn json_numbers_format_like_stringify() {
        for (value, literal) in [
            (1000.0, "1000"),
            (1.0, "1"),
            (0.1, "0.1"),
            (1e-6, "0.000001"),
            (1e-7, "1e-7"),
            (1.5e-7, "1.5e-7"),
            (1e21, "1e+21"),
            (1e22, "1e+22"),
            (1.234_567_890_123_456_7, "1.2345678901234567"),
            (0.300_000_000_000_000_04, "0.30000000000000004"),
            (-0.0, "0"),
            (123.456, "123.456"),
            (-12.75, "-12.75"),
            (1.797_693_134_862_315_7e308, "1.7976931348623157e+308"),
            (5e-324, "5e-324"),
            (
                f64::from_bits(0x4424_0000_0000_0000),
                "184467440737095500000",
            ),
        ] {
            assert_eq!(js_number_string(value), literal, "{value:?}");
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
            TableExportFormat::Sql.rows(&target, &rows, 0),
            "INSERT INTO \"analytics\".\"t\" (id, name, path, memo, ok, amount, data, \"Mixed Case\") VALUES (1, 'O''Brien', E'C:\\\\new', NULL, TRUE, 1.5e3, '{\"a\": 1}', 'x');\n\
             INSERT INTO \"analytics\".\"t\" (id, name, path, memo, ok, amount, data, \"Mixed Case\") VALUES (2, 'multi\nline & whitespace\ttab', '', 'unicode & emoji 😀 ünï', FALSE, -12.75, '[1,\"two\"]', 'y');\n"
        );
    }

    #[test]
    fn sql_keeps_text_numbers_quoted() {
        let target = ExportTarget {
            table: "\"public\".\"c\"".to_owned(),
            fields: vec![
                field("code", ValueKind::Text),
                field("n", ValueKind::Number),
            ],
        };
        assert_eq!(
            TableExportFormat::Sql.rows(&target, &[vec![text("007"), text("007")]], 0),
            "INSERT INTO \"public\".\"c\" (code, n) VALUES ('007', 007);\n"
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
    fn sql_numbers_follow_the_reference_pattern() {
        for value in [
            "1", "-1", "007", "1.5", "-12.75", "1.5e3", "1.5E-3", "1e+10", "1E10",
        ] {
            assert_eq!(sql_value(&text(value), ValueKind::Number), value, "{value}");
        }
        for value in [
            "", " 1", "1 ", "1e", "e10", "0x10", "1_0", "NaN", "1.5.2", "--1",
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
        assert_eq!(export_file_name("ünï", "csv"), "_n_.csv");
        let long = "a".repeat(200);
        assert_eq!(
            export_file_name(&long, "csv"),
            format!("{}.csv", "a".repeat(120))
        );
    }

    #[test]
    fn formats_parse_and_report() {
        assert_eq!(
            TableExportFormat::parse("csv"),
            Some(TableExportFormat::Csv)
        );
        assert_eq!(
            TableExportFormat::parse("json"),
            Some(TableExportFormat::Json)
        );
        assert_eq!(
            TableExportFormat::parse("ndjson"),
            Some(TableExportFormat::Ndjson)
        );
        assert_eq!(
            TableExportFormat::parse("sql"),
            Some(TableExportFormat::Sql)
        );
        assert_eq!(TableExportFormat::parse("xlsx"), None);
        assert_eq!(TableExportFormat::parse("CSV"), None);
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
