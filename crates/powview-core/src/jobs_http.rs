//! Transport-independent parts of the jobs HTTP routes.
//!
//! Port of the pure helpers in `src/server/jobs-http.server.ts`. The axum
//! handlers live in the HTTP phase; this module keeps the byte-range parsing
//! and its exact edge cases ready for them.

use crate::text::javascript_trim;

/// One byte range of a download, as a `Range: bytes=` header asks for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    /// The first byte to send, counted from zero.
    pub start: u64,
    /// The last byte to send, inclusive.
    pub end: u64,
}

/// The result of parsing a `Range` header, like `parseRange`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeResult {
    /// No header: send the whole file with 200.
    None,
    /// A header that cannot be served: 416 with `Content-Range: bytes */<size>`.
    Invalid,
    /// One satisfiable range: 206 with the range.
    Satisfiable(ByteRange),
}

/// Parses one byte range, as a download manager sends when it resumes. Only
/// a single range is accepted; multi-range requests are refused, like the
/// reference's regex.
///
/// `size` is the file size in bytes. The returned [`ByteRange`] is inclusive
/// and clamped to the file, so `end` is at most `size - 1`.
pub fn parse_range(header: Option<&str>, size: u64) -> RangeResult {
    let Some(header) = header else {
        return RangeResult::None;
    };
    let text = javascript_trim(header);
    let Some(rest) = text.strip_prefix("bytes=") else {
        return RangeResult::Invalid;
    };
    // `^bytes=(\d*)-(\d*)$`: exactly one dash, digits only on both sides.
    let Some((start_text, end_text)) = rest.split_once('-') else {
        return RangeResult::Invalid;
    };
    if !digits_or_empty(start_text) || !digits_or_empty(end_text) {
        return RangeResult::Invalid;
    }
    if start_text.is_empty() && end_text.is_empty() {
        return RangeResult::Invalid;
    }
    if size == 0 {
        return RangeResult::Invalid;
    }
    let size = size as f64;
    if start_text.is_empty() {
        // A suffix range: the last N bytes.
        let suffix = number(end_text);
        if !is_integer(suffix) || suffix <= 0.0 {
            return RangeResult::Invalid;
        }
        let start = (size - suffix).max(0.0);
        return satisfiable(start, size - 1.0, size);
    }
    let start = number(start_text);
    let end = if end_text.is_empty() {
        size - 1.0
    } else {
        number(end_text)
    };
    if !is_integer(start) || !is_integer(end) {
        return RangeResult::Invalid;
    }
    satisfiable(start, end, size)
}

/// `Number(text)` for a non-empty digit string. Huge values become a large
/// float, like JavaScript's number.
fn number(text: &str) -> f64 {
    text.parse::<f64>().unwrap_or(f64::INFINITY)
}

/// `Number.isInteger`: finite and without a fractional part.
fn is_integer(value: f64) -> bool {
    value.is_finite() && value.fract() == 0.0
}

fn digits_or_empty(text: &str) -> bool {
    text.bytes().all(|byte| byte.is_ascii_digit())
}

fn satisfiable(start: f64, end: f64, size: f64) -> RangeResult {
    if start < 0.0 || start >= size || end < start {
        return RangeResult::Invalid;
    }
    RangeResult::Satisfiable(ByteRange {
        start: start as u64,
        end: end.min(size - 1.0) as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_byte_ranges_a_download_manager_sends() {
        assert_eq!(parse_range(None, 100), RangeResult::None);
        assert_eq!(
            parse_range(Some("bytes=0-9"), 100),
            RangeResult::Satisfiable(ByteRange { start: 0, end: 9 })
        );
        assert_eq!(
            parse_range(Some("bytes=10-"), 100),
            RangeResult::Satisfiable(ByteRange { start: 10, end: 99 })
        );
        assert_eq!(
            parse_range(Some("bytes=-10"), 100),
            RangeResult::Satisfiable(ByteRange { start: 90, end: 99 })
        );
        assert_eq!(
            parse_range(Some("bytes=0-999"), 100),
            RangeResult::Satisfiable(ByteRange { start: 0, end: 99 })
        );
    }

    #[test]
    fn refuses_a_range_that_cannot_be_served() {
        assert_eq!(parse_range(Some("bytes=100-"), 100), RangeResult::Invalid);
        assert_eq!(parse_range(Some("bytes=5-4"), 100), RangeResult::Invalid);
        assert_eq!(
            parse_range(Some("bytes=0-1,3-4"), 100),
            RangeResult::Invalid
        );
        assert_eq!(parse_range(Some("bytes=-0"), 100), RangeResult::Invalid);
        assert_eq!(parse_range(Some("bytes=0-"), 0), RangeResult::Invalid);
        assert_eq!(parse_range(Some("items=0-1"), 100), RangeResult::Invalid);
        assert_eq!(parse_range(Some("bytes="), 100), RangeResult::Invalid);
        assert_eq!(parse_range(Some("bytes=-"), 100), RangeResult::Invalid);
        assert_eq!(parse_range(Some("bytes=+1-2"), 100), RangeResult::Invalid);
        assert_eq!(parse_range(Some("bytes=1-2-3"), 100), RangeResult::Invalid);
    }

    #[test]
    fn trims_like_javascript_and_clamps_suffixes() {
        assert_eq!(
            parse_range(Some("  bytes=0-9  "), 100),
            RangeResult::Satisfiable(ByteRange { start: 0, end: 9 })
        );
        assert_eq!(
            parse_range(Some("bytes=-1000"), 100),
            RangeResult::Satisfiable(ByteRange { start: 0, end: 99 })
        );
        assert_eq!(
            parse_range(Some("bytes=0-999999999999999999999999"), 100),
            RangeResult::Satisfiable(ByteRange { start: 0, end: 99 })
        );
        assert_eq!(
            parse_range(Some("bytes=099-099"), 100),
            RangeResult::Satisfiable(ByteRange { start: 99, end: 99 })
        );
        assert_eq!(parse_range(Some("bytes=1--2"), 100), RangeResult::Invalid);
    }
}
