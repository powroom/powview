//! SQL literals for the simple-protocol query path.
//!
//! Phase 1 runs dynamic result sets through `sqlx::raw_sql`, which cannot take
//! bind parameters. The grid builder in `src/server/data.server.ts` needs the
//! same values inlined. This module is the only place that turns values into
//! SQL text, so every rule can be tested adversarially.
//!
//! Identifier quoting is a direct port of `quoteIdent` in `src/lib/sql.ts`:
//! always double quotes, embedded quotes doubled. Strings are always
//! dollar-quoted; the tag is chosen so that it cannot occur in the value. That
//! keeps backslashes (the `standard_conforming_strings` setting), quotes,
//! newlines and unicode exactly as they are, with no escape processing.
//!
//! The grid filters (`buildWhere` in `src/server/data.server.ts`) need these
//! literal kinds:
//!
//! - identifiers: schema, table, filter column, sort column, search columns;
//! - text: every filter value and the LIKE pattern of `contains`,
//!   `not_contains`, `starts_with`, `ends_with` and the search box;
//! - text arrays: the `in` operator (`col::text = ANY($1::text[])`);
//! - integers: `LIMIT` and `OFFSET` (page size and page);
//! - booleans and NULL: row edit values and primary keys use `Cell`, which is
//!   `string | boolean | null` (the SQL editor does not; it passes user SQL).
//!
//! Dates and timestamps are not special: the reference sends every filter
//! value as a text parameter, so a date filter is a text literal that
//! PostgreSQL coerces to the column type. The `where` fragment is user-written
//! SQL and is inserted verbatim by the query builder, not encoded here.

/// A value cannot be written as a SQL literal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiteralError {
    /// The value contains a NUL byte. The simple query protocol is a
    /// NUL-terminated string, so this cannot be represented at all.
    NulByte,
}

impl std::fmt::Display for LiteralError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NulByte => write!(formatter, "a SQL literal cannot contain a NUL byte"),
        }
    }
}

impl std::error::Error for LiteralError {}

/// The SQL keyword for a missing value.
pub const NULL_LITERAL: &str = "NULL";

/// Quotes an identifier like `quoteIdent`: always quoted, embedded quotes
/// doubled.
///
/// This is infallible on purpose, matching the reference. A NUL byte is not a
/// valid PostgreSQL identifier either, so a caller that has one gets the
/// server's error when the statement runs.
pub fn quote_ident(name: &str) -> String {
    let mut quoted = String::with_capacity(name.len() + 2);
    quoted.push('"');
    for character in name.chars() {
        if character == '"' {
            quoted.push('"');
        }
        quoted.push(character);
    }
    quoted.push('"');
    quoted
}

/// Quotes a schema and a name like `qualifiedName`: `"schema"."name"`.
pub fn qualified_name(schema: &str, name: &str) -> String {
    format!("{}.{}", quote_ident(schema), quote_ident(name))
}

/// PostgreSQL reserved words, the `RESERVED` set in `src/lib/sql.ts`.
const RESERVED: &str = " all analyse analyze and any array as asc asymmetric authorization binary both case cast check collate collation column concurrently constraint create cross current_catalog current_date current_role current_schema current_time current_timestamp current_user default deferrable desc distinct do else end except false fetch for foreign freeze from full grant group having ilike in initially inner intersect into is isnull join lateral leading left like limit localtime localtimestamp natural not notnull null offset on only or order outer overlaps placing primary references returning right select session_user similar some symmetric system_user table tablesample then to trailing true union unique user using variadic verbose when where window with ";

fn is_reserved(name: &str) -> bool {
    RESERVED.split(' ').any(|word| word == name)
}

/// An identifier for display and generated SQL: only quoted when needed.
///
/// Like `displayIdent`: a name that matches `^[a-z_][a-z0-9_$]*$` and is not
/// reserved stays bare, everything else goes through [`quote_ident`].
pub fn display_ident(name: &str) -> String {
    let mut characters = name.chars();
    let bare = characters
        .next()
        .is_some_and(|first| first.is_ascii_lowercase() || first == '_')
        && characters.all(|character| {
            character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || character == '_'
                || character == '$'
        })
        && !is_reserved(name);
    if bare {
        name.to_owned()
    } else {
        quote_ident(name)
    }
}

/// Quotes a string as a SQL literal like `quoteLiteral` in `src/lib/sql.ts`.
///
/// Single quotes are doubled. A value that contains a backslash uses the
/// `E'...'` form with backslashes doubled as well, so the literal does not
/// depend on `standard_conforming_strings`. This is the reference's preview and
/// generated-script form; it is not used for dynamic query values (those go
/// through [`string_literal`]).
pub fn quote_literal(value: &str) -> String {
    let mut literal = String::with_capacity(value.len() + 2);
    let escaped = value.contains('\\');
    if escaped {
        literal.push_str("E'");
    } else {
        literal.push('\'');
    }
    for character in value.chars() {
        match character {
            '\\' if escaped => literal.push_str("\\\\"),
            '\'' => literal.push_str("''"),
            _ => literal.push(character),
        }
    }
    literal.push('\'');
    literal
}

/// Encodes a string as a dollar-quoted SQL literal.
///
/// The tag starts at `pv` and grows (`pv1`, `pv2`, ...) until its closing
/// delimiter does not occur in the value, so the value can never end the
/// literal early. Backslashes, single quotes, newlines and unicode are kept
/// byte for byte; dollar-quoted strings have no escape sequences.
pub fn string_literal(value: &str) -> Result<String, LiteralError> {
    if value.contains('\0') {
        return Err(LiteralError::NulByte);
    }
    let tag = dollar_tag(value);
    let mut literal = String::with_capacity(value.len() + tag.len() * 2 + 4);
    literal.push('$');
    literal.push_str(&tag);
    literal.push('$');
    literal.push_str(value);
    literal.push('$');
    literal.push_str(&tag);
    literal.push('$');
    Ok(literal)
}

/// The tag of a dollar-quoted literal that does not occur in `value`.
fn dollar_tag(value: &str) -> String {
    let mut suffix = 0_u64;
    loop {
        let tag = if suffix == 0 {
            "pv".to_owned()
        } else {
            format!("pv{suffix}")
        };
        let delimiter = format!("${tag}$");
        if !value.contains(&delimiter) {
            return tag;
        }
        suffix += 1;
    }
}

/// Encodes a list of strings as a `text[]` literal with an explicit
/// `::text[]` cast, ready for `col::text = ANY(...)`.
///
/// Every element is double-quoted and backslashes and double quotes inside it
/// are backslash-escaped, which is valid for every element, including empty
/// strings, `NULL`, braces, commas, whitespace and newlines. Empty arrays are
/// allowed (`{}`); the grid emits `false` for an empty `in` filter instead.
pub fn text_array_literal<S: AsRef<str>>(values: &[S]) -> Result<String, LiteralError> {
    let mut body = String::from("{");
    for (index, value) in values.iter().enumerate() {
        let value = value.as_ref();
        if value.contains('\0') {
            return Err(LiteralError::NulByte);
        }
        if index > 0 {
            body.push(',');
        }
        body.push('"');
        for character in value.chars() {
            if character == '"' || character == '\\' {
                body.push('\\');
            }
            body.push(character);
        }
        body.push('"');
    }
    body.push('}');
    let mut literal = string_literal(&body)?;
    literal.push_str("::text[]");
    Ok(literal)
}

/// The SQL keyword for a boolean.
pub fn boolean_literal(value: bool) -> &'static str {
    if value { "TRUE" } else { "FALSE" }
}

/// Emits a signed integer. Every `i64` has an exact decimal representation.
pub fn integer_literal(value: i64) -> String {
    value.to_string()
}

/// Escapes a `LIKE` pattern the reference's way: backslash, percent and
/// underscore gain a backslash. Used by grid filters and reference search.
pub fn escape_like(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        if matches!(character, '\\' | '%' | '_') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_identifiers_always_and_doubles_quotes() {
        assert_eq!(quote_ident("orders"), "\"orders\"");
        assert_eq!(quote_ident(""), "\"\"");
        assert_eq!(quote_ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(quote_ident("a\"\"b"), "\"a\"\"\"\"b\"");
        assert_eq!(quote_ident("select"), "\"select\"");
        assert_eq!(quote_ident("with space"), "\"with space\"");
        assert_eq!(quote_ident("new\nline"), "\"new\nline\"");
        assert_eq!(quote_ident("héllo😀"), "\"héllo😀\"");
        assert_eq!(
            qualified_name("public", "my\"table"),
            "\"public\".\"my\"\"table\""
        );
    }

    #[test]
    fn display_quotes_only_when_needed() {
        assert_eq!(display_ident("orders"), "orders");
        assert_eq!(display_ident("_private"), "_private");
        assert_eq!(display_ident("a1$"), "a1$");
        assert_eq!(display_ident("select"), "\"select\"");
        assert_eq!(display_ident("table"), "\"table\"");
        assert_eq!(display_ident("user"), "\"user\"");
        assert_eq!(display_ident("Mixed Case"), "\"Mixed Case\"");
        assert_eq!(display_ident("Orders"), "\"Orders\"");
        assert_eq!(display_ident("9lives"), "\"9lives\"");
        assert_eq!(display_ident(""), "\"\"");
        assert_eq!(display_ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(display_ident("with space"), "\"with space\"");
        assert_eq!(display_ident("héllo"), "\"héllo\"");
        assert_eq!(display_ident("selection"), "selection");
    }

    #[test]
    fn dollar_quotes_strings_without_escape_processing() {
        assert_eq!(string_literal("").expect("valid"), "$pv$$pv$");
        assert_eq!(string_literal("hello").expect("valid"), "$pv$hello$pv$");
        assert_eq!(
            string_literal("it's a \"test\" \\ backslash\nline").expect("valid"),
            "$pv$it's a \"test\" \\ backslash\nline$pv$"
        );
        assert_eq!(string_literal("$$").expect("valid"), "$pv$$$$pv$");
        assert_eq!(
            string_literal("-- not a comment;").expect("valid"),
            "$pv$-- not a comment;$pv$"
        );
    }

    #[test]
    fn picks_a_tag_that_cannot_close_the_literal_early() {
        assert_eq!(
            string_literal("a $pv$ b").expect("valid"),
            "$pv1$a $pv$ b$pv1$"
        );
        assert_eq!(
            string_literal("$pv$ and $pv1$ and $pv2$").expect("valid"),
            "$pv3$$pv$ and $pv1$ and $pv2$$pv3$"
        );
        // A near miss of a later tag does not force a longer tag.
        assert_eq!(
            string_literal("$pv1$ only").expect("valid"),
            "$pv$$pv1$ only$pv$"
        );
    }

    #[test]
    fn keeps_unicode_and_control_characters() {
        for value in [
            "héllo 😀",
            "line\r\nline\ttab",
            "\u{1F600}\u{200D}\u{1F5E8}\u{FE0F}",
            "\u{0001}\u{007F}",
        ] {
            let literal = string_literal(value).expect("valid");
            assert!(literal.starts_with("$pv$"), "{literal}");
            assert!(literal.ends_with("$pv$"), "{literal}");
            assert_eq!(&literal[4..literal.len() - 4], value);
        }
    }

    #[test]
    fn rejects_nul_in_strings_and_arrays() {
        assert_eq!(string_literal("a\0b"), Err(LiteralError::NulByte));
        let values = ["ok", "a\0b"];
        assert_eq!(text_array_literal(&values), Err(LiteralError::NulByte));
    }

    #[test]
    fn quotes_literals_like_the_reference() {
        assert_eq!(quote_literal(""), "''");
        assert_eq!(quote_literal("plain"), "'plain'");
        assert_eq!(quote_literal("it's"), "'it''s'");
        assert_eq!(quote_literal("''"), "''''''");
        assert_eq!(quote_literal("line\nbreak"), "'line\nbreak'");
        assert_eq!(quote_literal("é😀"), "'é😀'");
        assert_eq!(quote_literal("$$"), "'$$'");
        assert_eq!(quote_literal("back\\slash"), "E'back\\\\slash'");
        assert_eq!(
            quote_literal("both\\ and ' quote"),
            "E'both\\\\ and '' quote'"
        );
        assert_eq!(quote_literal("a\\'b"), "E'a\\\\''b'");
        assert_eq!(quote_literal("\\"), "E'\\\\'");
        assert_eq!(quote_literal("\u{0}x"), "'\u{0}x'");
    }

    #[test]
    fn builds_text_arrays_with_quoted_elements() {
        assert_eq!(
            text_array_literal(&["a", "b"]).expect("valid"),
            "$pv${\"a\",\"b\"}$pv$::text[]"
        );
        assert_eq!(
            text_array_literal(&["a,b", "c\"d", "e\\f", "NULL", "", " 12 "]).expect("valid"),
            "$pv${\"a,b\",\"c\\\"d\",\"e\\\\f\",\"NULL\",\"\",\" 12 \"}$pv$::text[]"
        );
        assert_eq!(
            text_array_literal::<&str>(&[]).expect("valid"),
            "$pv${}$pv$::text[]"
        );
        assert_eq!(
            text_array_literal(&["{brace}", "new\nline", "héllo😀"]).expect("valid"),
            "$pv${\"{brace}\",\"new\nline\",\"héllo😀\"}$pv$::text[]"
        );
        // The array body needs a longer tag when it contains the plain one.
        assert_eq!(
            text_array_literal(&["$pv$"]).expect("valid"),
            "$pv1${\"$pv$\"}$pv1$::text[]"
        );
    }

    #[test]
    fn emits_integers_and_booleans() {
        assert_eq!(integer_literal(0), "0");
        assert_eq!(integer_literal(42), "42");
        assert_eq!(integer_literal(-1), "-1");
        assert_eq!(integer_literal(i64::MIN), "-9223372036854775808");
        assert_eq!(integer_literal(i64::MAX), "9223372036854775807");
        assert_eq!(boolean_literal(true), "TRUE");
        assert_eq!(boolean_literal(false), "FALSE");
        assert_eq!(NULL_LITERAL, "NULL");
    }

    #[test]
    fn errors_have_messages() {
        assert_eq!(
            LiteralError::NulByte.to_string(),
            "a SQL literal cannot contain a NUL byte"
        );
    }
}
