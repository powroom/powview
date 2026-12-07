//! JavaScript string semantics shared by the API and CLI.
//!
//! Several reference behaviors depend on JavaScript's `String` model: `trim` removes a fixed
//! whitespace set and `length` counts UTF-16 code units. They live here so every module trims and
//! counts identically.

/// Trims exactly the characters JavaScript's `trim()` removes.
pub fn javascript_trim(value: &str) -> &str {
    value.trim_matches(is_javascript_whitespace)
}

/// Trims leading characters exactly like JavaScript's `trimStart()`.
pub fn javascript_trim_start(value: &str) -> &str {
    value.trim_start_matches(is_javascript_whitespace)
}

/// Trims trailing characters exactly like JavaScript's `trimEnd()`.
pub fn javascript_trim_end(value: &str) -> &str {
    value.trim_end_matches(is_javascript_whitespace)
}

/// JavaScript's `String.length`: UTF-16 code units, not Unicode scalar values.
pub fn javascript_length(value: &str) -> usize {
    value.encode_utf16().count()
}

/// Whether a character is JavaScript `trim()` whitespace (the set above).
pub fn is_javascript_space(character: char) -> bool {
    is_javascript_whitespace(character)
}

/// `Some` without empty strings: missing and empty count the same, like the
/// reference's truthiness checks on optional settings.
pub fn non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|value| !value.is_empty())
}

/// The ECMAScript `WhiteSpace` and `LineTerminator` set used by `String.trim`.
fn is_javascript_whitespace(character: char) -> bool {
    const SINGLE: [char; 14] = [
        '\u{0009}', '\u{000A}', '\u{000B}', '\u{000C}', '\u{000D}', '\u{0020}', '\u{00A0}',
        '\u{1680}', '\u{2028}', '\u{2029}', '\u{202F}', '\u{205F}', '\u{3000}', '\u{FEFF}',
    ];
    SINGLE.contains(&character) || ('\u{2000}'..='\u{200A}').contains(&character)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn length_counts_utf16_code_units() {
        assert_eq!(javascript_length("abc"), 3);
        assert_eq!(javascript_length("é"), 1);
        assert_eq!(javascript_length("😀"), 2);
        assert_eq!(javascript_length("a😀b"), 4);
        assert_eq!(javascript_length("😀😀😀😀"), 8);
    }

    #[test]
    fn trim_matches_javascript_whitespace() {
        assert_eq!(javascript_trim("  admin  "), "admin");
        assert_eq!(javascript_trim(" admin "), "admin");
        // U+FEFF trims, U+0085 does not.
        assert_eq!(javascript_trim("﻿admin﻿"), "admin");
        assert_eq!(
            javascript_trim(
                "
admin"
            ),
            "
admin"
        );
        assert_eq!(javascript_trim_start("  admin  "), "admin  ");
        assert_eq!(javascript_trim_end("  admin  "), "  admin");
    }
}
