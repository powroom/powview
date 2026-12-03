//! Output shaping shared by the commands.
//!
//! This is a direct port of the reference's `print`, `printFields`,
//! `renderTable`, `cleanLine`, `cell`, `formatBytes`, `shortTime` and `yesNo`
//! helpers. JavaScript measures strings in UTF-16 code units and `toFixed`
//! rounds halves away from zero, so the few places where that matters have
//! explicit helpers instead of relying on Rust's Unicode scalar counts.

use std::fmt::Write as _;
use std::io::Write as _;
#[cfg(test)]
use std::sync::{Arc, Mutex};

use serde_json::Value;

/// A line length in JavaScript string units (UTF-16 code units).
pub(crate) fn js_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `text.slice(0, end)` for a non-negative UTF-16 index.
///
/// A cut that falls inside a surrogate pair yields the replacement character,
/// which is what a JavaScript string with a lone surrogate becomes when Bun
/// writes it as UTF-8.
pub(crate) fn js_slice(text: &str, end: usize) -> String {
    let mut units = 0;
    let mut out = String::new();
    for ch in text.chars() {
        let width = ch.len_utf16();
        if units + width <= end {
            out.push(ch);
            units += width;
        } else {
            if units < end {
                out.push('\u{fffd}');
            }
            break;
        }
    }
    out
}

/// `text.padEnd(width)`: pads with spaces to `width` UTF-16 units.
fn pad_end(text: &str, width: usize) -> String {
    let mut out = text.to_owned();
    let len = js_len(text);
    if len < width {
        out.push_str(&" ".repeat(width - len));
    }
    out
}

/// Replaces Unicode control characters (`\p{Cc}`) with a space.
pub(crate) fn clean_line(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

/// One table cell: control characters removed and at most 60 units.
pub(crate) fn cell(text: &str) -> String {
    let clean = clean_line(text);
    if js_len(&clean) > 60 {
        format!("{}...", js_slice(&clean, 57))
    } else {
        clean
    }
}

/// The `renderTable` helper: two spaces between columns, no padding on the
/// last column, one line per row.
pub(crate) fn render_table(headers: &[String], rows: &[Vec<String>]) -> String {
    let mut all: Vec<Vec<String>> = Vec::with_capacity(rows.len() + 1);
    all.push(headers.iter().map(|value| cell(value)).collect());
    all.extend(
        rows.iter()
            .map(|row| row.iter().map(|value| cell(value)).collect()),
    );

    let widths: Vec<usize> = (0..headers.len())
        .map(|index| {
            all.iter()
                .map(|row| row.get(index).map_or(0, |value| js_len(value)))
                .max()
                .unwrap_or(0)
        })
        .collect();

    all.iter()
        .map(|row| {
            let last = row.len().saturating_sub(1);
            row.iter()
                .enumerate()
                .map(|(index, value)| {
                    if index == last {
                        value.clone()
                    } else {
                        pad_end(value, widths.get(index).copied().unwrap_or(0))
                    }
                })
                .collect::<Vec<_>>()
                .join("  ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `value.yesNo()`: `yes` or `no`.
pub(crate) fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

/// `iso.slice(0, 19)`.
pub(crate) fn short_time(iso: &str) -> String {
    js_slice(iso, 19)
}

/// `formatBytes`: B, then one decimal in KB/MB/GB/TB.
pub(crate) fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let units = ["KB", "MB", "GB", "TB"];
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < units.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{} {}", to_fixed_1(value), units[unit])
}

/// JavaScript `Number.prototype.toFixed(1)` for a non-negative number.
fn to_fixed_1(value: f64) -> String {
    // The spec picks the integer `n` closest to `value * 10`, and the larger
    // one on a tie. All our values are finite and non-negative.
    let scaled = value * 10.0;
    let rounded = if scaled.fract() == 0.5 {
        scaled + 0.5
    } else {
        scaled.round()
    };
    format!("{:.1}", rounded / 10.0)
}

/// A JSON number the way `JSON.stringify` writes a JavaScript number: an
/// integral value stays an integer (`16`, not `16.0`).
pub(crate) fn js_json_number(value: f64) -> Option<serde_json::Number> {
    if value.is_finite()
        && value.fract() == 0.0
        && value >= i64::MIN as f64
        && value <= i64::MAX as f64
    {
        Some(serde_json::Number::from(value as i64))
    } else {
        serde_json::Number::from_f64(value)
    }
}

/// `String(number)` for the numbers the API sends.
pub(crate) fn js_number(value: f64) -> String {
    if value == 0.0 {
        "0".to_owned()
    } else if value.is_finite() && value.fract() == 0.0 && value.abs() < 1e21 {
        format!("{value:.0}")
    } else {
        // serde_json uses the shortest round-tripping form, like JavaScript.
        serde_json::Number::from_f64(value)
            .map(|number| number.to_string())
            .unwrap_or_else(|| "null".to_owned())
    }
}

/// `String(value)` for a JSON scalar, as the table printing uses it.
pub(crate) fn js_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number
            .as_f64()
            .map(js_number)
            .unwrap_or_else(|| number.to_string()),
        Value::Bool(value) => value.to_string(),
        Value::Null => "null".to_owned(),
        other => other.to_string(),
    }
}

/// `JSON.stringify(value, null, 2)`.
pub(crate) fn pretty_json(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| "null".to_owned())
}

/// Writes `pairs` as `LABEL<pad>value` lines, the `printFields` helper.
pub(crate) fn fields(pairs: &[(String, String)]) -> String {
    let width = pairs
        .iter()
        .map(|(label, _)| js_len(label))
        .max()
        .unwrap_or(0)
        + 2;
    let mut out = String::new();
    for (label, value) in pairs {
        let _ = writeln!(out, "{}{}", pad_end(label, width), value);
    }
    out
}

/// The plural helper used by expiry and job messages.
pub(crate) fn plural(count: i64, word: &str) -> String {
    format!("{count} {word}{}", if count == 1 { "" } else { "s" })
}

/// The reference's `expiryStatus` for an ISO timestamp. `None` means never.
pub(crate) fn expiry_status(expires_at: Option<&str>, now_ms: i64) -> String {
    const DAY_MS: i64 = 86_400_000;
    let Some(expires_at) = expires_at else {
        return "never".to_owned();
    };
    let Some(left) = parse_iso_ms(expires_at).map(|then| then - now_ms) else {
        // Date.parse returns NaN; every comparison below is false and the
        // reference falls through to its last branch.
        return "in NaN years".to_owned();
    };
    if left <= 0 {
        return "expired".to_owned();
    }
    let days = left / DAY_MS;
    if days < 1 {
        return "in less than a day".to_owned();
    }
    if days < 60 {
        return format!("in {}", plural(days, "day"));
    }
    let months = (days as f64 / 30.0).round() as i64;
    if months < 24 {
        return format!("in {}", plural(months, "month"));
    }
    format!(
        "in {}",
        plural((months as f64 / 12.0).round() as i64, "year")
    )
}

fn parse_iso_ms(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|time| time.timestamp_millis())
}

/// Where one output stream goes.
#[derive(Clone)]
pub(crate) enum Target {
    /// The process stream.
    Process,
    /// An in-memory buffer, for unit tests.
    #[cfg(test)]
    Buffer(Arc<Mutex<Vec<u8>>>),
}

impl Target {
    fn write(&self, bytes: &[u8]) {
        match self {
            Self::Process => {
                let mut stream = std::io::stdout().lock();
                let _ = stream.write_all(bytes);
                let _ = stream.flush();
            }
            #[cfg(test)]
            #[cfg(test)]
            Self::Buffer(buffer) => {
                if let Ok(mut buffer) = buffer.lock() {
                    buffer.extend_from_slice(bytes);
                }
            }
        }
    }

    fn write_error(&self, bytes: &[u8]) {
        match self {
            Self::Process => {
                let mut stream = std::io::stderr().lock();
                let _ = stream.write_all(bytes);
                let _ = stream.flush();
            }
            #[cfg(test)]
            #[cfg(test)]
            Self::Buffer(buffer) => {
                if let Ok(mut buffer) = buffer.lock() {
                    buffer.extend_from_slice(bytes);
                }
            }
        }
    }
}

/// The two output streams. Production commands write straight to the process
/// streams; tests capture the bytes.
pub(crate) struct Output {
    stdout: Target,
    stderr: Target,
    stderr_is_terminal: bool,
}

impl Output {
    /// An output that writes to the real process streams.
    pub(crate) fn process() -> Self {
        Self {
            stdout: Target::Process,
            stderr: Target::Process,
            stderr_is_terminal: std::io::IsTerminal::is_terminal(&std::io::stderr()),
        }
    }

    /// Two buffers and their handles, for tests.
    #[cfg(test)]
    #[allow(clippy::type_complexity)]
    pub(crate) fn buffered() -> (Self, Arc<Mutex<Vec<u8>>>, Arc<Mutex<Vec<u8>>>) {
        let stdout = Arc::new(Mutex::new(Vec::new()));
        let stderr = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                stdout: Target::Buffer(stdout.clone()),
                stderr: Target::Buffer(stderr.clone()),
                stderr_is_terminal: false,
            },
            stdout,
            stderr,
        )
    }

    /// Writes one line to stdout.
    pub(crate) fn line(&self, line: &str) {
        self.stdout.write(line.as_bytes());
        self.stdout.write(b"\n");
    }

    /// Writes text to stdout with no added newline.
    pub(crate) fn text(&self, text: &str) {
        self.stdout.write(text.as_bytes());
    }

    /// Writes bytes to stdout (a downloaded file with `--output -`).
    pub(crate) fn bytes(&self, bytes: &[u8]) {
        self.stdout.write(bytes);
    }

    /// Writes one line to stderr.
    pub(crate) fn error_line(&self, line: &str) {
        self.stderr.write_error(line.as_bytes());
        self.stderr.write_error(b"\n");
    }

    /// Writes a JSON value the way `JSON.stringify(value, null, 2)` does.
    pub(crate) fn json(&self, value: &Value) {
        self.line(&pretty_json(value));
    }

    /// Whether stderr is a terminal (job progress updates in place there).
    pub(crate) fn stderr_is_terminal(&self) -> bool {
        self.stderr_is_terminal
    }

    /// Replaces the job-progress line on a terminal.
    pub(crate) fn progress(&self, text: &str) {
        self.stderr
            .write_error(format!("\r{text}\x1b[K").as_bytes());
    }

    /// Ends a progress line on a terminal.
    pub(crate) fn progress_done(&self) {
        self.stderr.write_error(b"\n");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_matches_the_reference_layout() {
        let headers = vec!["ID".to_owned(), "NAME".to_owned(), "NOTE".to_owned()];
        let rows = vec![
            vec!["a".to_owned(), "Shop".to_owned(), "x".to_owned()],
            vec!["bb".to_owned(), "Longer".to_owned(), "".to_owned()],
        ];
        assert_eq!(
            render_table(&headers, &rows),
            "ID  NAME    NOTE\na   Shop    x\nbb  Longer  "
        );
    }

    #[test]
    fn cells_are_cleaned_and_cut_at_sixty_units() {
        assert_eq!(clean_line("a\u{1}b\u{7f}c"), "a b c");
        let long = "é".repeat(61);
        assert_eq!(cell(&long), format!("{}...", "é".repeat(57)));
        assert_eq!(cell("plain"), "plain");
    }

    #[test]
    fn bytes_and_numbers_follow_javascript() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.0 KB");
        assert_eq!(format_bytes(1280), "1.3 KB");
        assert_eq!(format_bytes(1024 * 1024), "1.0 MB");
        assert_eq!(format_bytes(1024_u64.pow(4)), "1.0 TB");
        assert_eq!(js_number(1000.0), "1000");
        assert_eq!(js_number(1.5), "1.5");
    }

    #[test]
    fn fields_pad_labels_like_print_fields() {
        assert_eq!(
            fields(&[
                ("ID".to_owned(), "abc".to_owned()),
                ("Connections".to_owned(), "all".to_owned()),
            ]),
            "ID           abc\nConnections  all\n"
        );
    }

    #[test]
    fn expiry_text_uses_days_months_and_years() {
        let now = 1_700_000_000_000;
        assert_eq!(expiry_status(None, now), "never");
        assert_eq!(expiry_status(Some("bad"), now), "in NaN years");
        let day = 86_400_000_i64;
        let iso = |ms: i64| {
            chrono::DateTime::from_timestamp_millis(now + ms)
                .unwrap()
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        };
        assert_eq!(expiry_status(Some(&iso(0)), now), "expired");
        let text = expiry_status(Some(&iso(day / 2)), now);
        assert_eq!(text, "in less than a day");
        let text = expiry_status(Some(&iso(day * 23)), now);
        assert_eq!(text, "in 23 days");
        let text = expiry_status(Some(&iso(day * 365)), now);
        assert_eq!(text, "in 12 months");
    }

    #[test]
    fn output_buffers_capture_both_streams() {
        let (out, stdout, stderr) = Output::buffered();
        out.line("hello");
        out.error_line("bad");
        assert_eq!(stdout.lock().unwrap().as_slice(), b"hello\n");
        assert_eq!(stderr.lock().unwrap().as_slice(), b"bad\n");
    }
}
