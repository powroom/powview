//! Quoting for SQL text.
//!
//! [`quote_ident`] writes an identifier: always in double quotes, with the double quotes inside it
//! doubled. [`quote_literal`] writes a text value: in single quotes, and in the `E'...'` form when it
//! holds a backslash, so it means the same whatever `standard_conforming_strings` is. A value is a
//! literal only in a statement that people read and copy, and where PostgreSQL takes no parameter.
//! Every other value goes as a parameter (see [`crate::postgres::Query`]).
//!
//! [`display_ident`] quotes an identifier only when it needs quotes, for SQL that people read.
//! [`escape_like`] escapes the wildcards of a `LIKE` pattern.

use postgres_protocol::escape::{escape_identifier, escape_literal};

/// Quotes an identifier: always quoted, embedded quotes doubled. The client's `quoteIdent` in
/// `src/lib/sql.ts` must quote the same way.
///
/// A name with a NUL character has no valid form. [`crate::postgres`] refuses to send it.
pub fn quote_ident(name: &str) -> String {
    escape_identifier(name)
}

/// Quotes a schema and a name as `"schema"."name"` (the client's `qualifiedName`).
pub(crate) fn qualified_name(schema: &str, name: &str) -> String {
    format!("{}.{}", quote_ident(schema), quote_ident(name))
}

/// PostgreSQL's reserved words: every keyword that PostgreSQL 14 to 19 marks as reserved or as
/// reserved for a type or a function name. The client has the same list in `src/lib/sql.ts`. The
/// tests of both compare it with `tests/fixtures/reserved-words.json`, and an integration test
/// compares it with the server.
pub const RESERVED_WORDS: &[&str] = &[
    "all",
    "analyse",
    "analyze",
    "and",
    "any",
    "array",
    "as",
    "asc",
    "asymmetric",
    "authorization",
    "binary",
    "both",
    "case",
    "cast",
    "check",
    "collate",
    "collation",
    "column",
    "concurrently",
    "constraint",
    "create",
    "cross",
    "current_catalog",
    "current_date",
    "current_role",
    "current_schema",
    "current_time",
    "current_timestamp",
    "current_user",
    "default",
    "deferrable",
    "desc",
    "distinct",
    "do",
    "else",
    "end",
    "except",
    "false",
    "fetch",
    "for",
    "foreign",
    "freeze",
    "from",
    "full",
    "grant",
    "group",
    "having",
    "ilike",
    "in",
    "initially",
    "inner",
    "intersect",
    "into",
    "is",
    "isnull",
    "join",
    "lateral",
    "leading",
    "left",
    "like",
    "limit",
    "localtime",
    "localtimestamp",
    "natural",
    "not",
    "notnull",
    "null",
    "offset",
    "on",
    "only",
    "or",
    "order",
    "outer",
    "overlaps",
    "placing",
    "primary",
    "references",
    "returning",
    "right",
    "select",
    "session_user",
    "similar",
    "some",
    "symmetric",
    "system_user",
    "table",
    "tablesample",
    "then",
    "to",
    "trailing",
    "true",
    "union",
    "unique",
    "user",
    "using",
    "variadic",
    "verbose",
    "when",
    "where",
    "window",
    "with",
];

/// An identifier for display and generated SQL: only quoted when needed.
///
/// A name that matches `^[a-z_][a-z0-9_$]*$` and is not reserved stays bare,
/// everything else goes through [`quote_ident`]. The client's `displayIdent`
/// in `src/lib/sql.ts` must agree.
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
        && !RESERVED_WORDS.contains(&name);
    if bare {
        name.to_owned()
    } else {
        quote_ident(name)
    }
}

/// A schema and a name for display, as `schema.name`: each part is only quoted when needed.
pub fn display_name(schema: &str, name: &str) -> String {
    format!("{}.{}", display_ident(schema), display_ident(name))
}

/// Quotes a text value as a SQL literal. The client's `quoteLiteral` in `src/lib/sql.ts` must
/// quote the same way.
///
/// Single quotes are doubled. A value that contains a backslash uses the `E'...'` form with the
/// backslashes doubled as well, so the literal does not depend on `standard_conforming_strings`.
pub(crate) fn quote_literal(value: &str) -> String {
    // libpq's rule puts a space in front of `E'...'`, for a caller that writes the literal right
    // after a word. The statements here have their own space.
    escape_literal(value).trim_start().to_owned()
}

/// Escapes a `LIKE` pattern: backslash, percent and underscore gain a
/// backslash. Used by grid filters and the foreign-key lookup search.
pub(crate) fn escape_like(value: &str) -> String {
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

    /// The reserved words of the shared fixture, as the tests read them.
    fn fixture_words() -> Vec<String> {
        let fixture = include_str!("../../tests/fixtures/reserved-words.json");
        serde_json::from_str(fixture).expect("the fixture is a JSON list of words")
    }

    #[test]
    fn the_reserved_words_are_the_fixture() {
        let fixture = fixture_words();
        assert!(
            fixture.windows(2).all(|pair| pair[0] < pair[1]),
            "sorted, without repeats"
        );
        let list: Vec<String> = RESERVED_WORDS
            .iter()
            .map(|word| (*word).to_owned())
            .collect();
        assert_eq!(list, fixture);
    }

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
    fn quote_literal_doubles_quotes_and_escapes_backslashes() {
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
}
