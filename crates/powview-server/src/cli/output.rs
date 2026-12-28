//! Output shaping shared by the commands.
//!
//! Printing, field lists, tables and table cells, byte sizes, short times,
//! expiry wording and yes/no values. Column widths and cuts are measured in
//! terminal display columns with the `unicode-width` crate, so a wide
//! character takes two columns and a cut never splits a character.

use std::cell::Cell;
use std::fmt::Write as _;
use std::io::Write as _;
#[cfg(test)]
use std::sync::{Arc, Mutex};

use chrono::{DateTime, TimeDelta, Utc};
use powview_core::time::Timestamp;
use serde::Serialize;
use serde_json::Value;
use serde_json::value::RawValue;
use unicode_width::UnicodeWidthStr as _;

use crate::cli::error::Error;

/// The bytes a test buffer collects, shared with the test that reads them.
#[cfg(test)]
type Capture = Arc<Mutex<Vec<u8>>>;

/// The number of terminal columns `text` occupies.
pub(crate) fn display_width(text: &str) -> usize {
    text.width()
}

/// The longest prefix of `text` that occupies at most `max_width` columns.
///
/// The cut falls between characters, so the result is always valid text and
/// never wider than `max_width`. A wide character that would cross the limit
/// is left out, not split.
pub(crate) fn truncate_to_width(text: &str, max_width: usize) -> &str {
    let mut end = 0;
    for (index, ch) in text.char_indices() {
        let next = index + ch.len_utf8();
        if display_width(&text[..next]) > max_width {
            break;
        }
        end = next;
    }
    &text[..end]
}

/// Pads `text` with spaces on the right to `width` columns.
fn pad_to_width(text: &str, width: usize) -> String {
    let mut out = text.to_owned();
    let current = display_width(text);
    if current < width {
        out.push_str(&" ".repeat(width - current));
    }
    out
}

/// Replaces Unicode control characters (`\p{Cc}`) with a space.
pub(crate) fn replace_control_chars(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

/// One table cell: control characters replaced by spaces, and a cell wider
/// than 60 columns cut to 57 columns followed by `...`.
pub(crate) fn table_cell(text: &str) -> String {
    let clean = replace_control_chars(text);
    if display_width(&clean) > 60 {
        format!("{}...", truncate_to_width(&clean, 57))
    } else {
        clean
    }
}

/// The `render_table` helper: two spaces between columns, no padding on the
/// last column, one line per row.
pub(crate) fn render_table(headers: &[String], rows: &[Vec<String>]) -> String {
    let mut all: Vec<Vec<String>> = Vec::with_capacity(rows.len() + 1);
    all.push(headers.iter().map(|value| table_cell(value)).collect());
    all.extend(
        rows.iter()
            .map(|row| row.iter().map(|value| table_cell(value)).collect()),
    );

    let widths: Vec<usize> = (0..headers.len())
        .map(|index| {
            all.iter()
                .map(|row| row.get(index).map_or(0, |value| display_width(value)))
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
                        pad_to_width(value, widths.get(index).copied().unwrap_or(0))
                    }
                })
                .collect::<Vec<_>>()
                .join("  ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `yes` or `no` for a boolean.
pub(crate) fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

/// The first 19 columns of an ISO timestamp, `YYYY-MM-DDTHH:MM:SS`.
pub(crate) fn short_time(time: Timestamp) -> String {
    truncate_to_width(&time.to_string(), 19).to_owned()
}

/// Byte counts: `B` below 1024, otherwise one decimal in KB, MB, GB or TB.
/// Rust rounds an exact tie to the even digit, so 1280 bytes is `1.2 KB`.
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
    format!("{value:.1} {}", units[unit])
}

/// Two-space indented JSON for `--json` output.
pub(crate) fn pretty_json(value: &Value) -> String {
    serde_json::to_string_pretty(value).expect("a serde_json::Value always serializes")
}

/// The text of a server answer for `--json`: the same content as the server
/// sent, with every field, indented as [`pretty_json`] indents.
///
/// # Errors
/// [`Error::NotJson`] when the text is not a JSON value (cannot happen for an
/// answer that was read).
pub(crate) fn pretty_raw(raw: &RawValue) -> Result<String, Error> {
    let value: Value = serde_json::from_str(raw.get()).map_err(|_| Error::NotJson)?;
    Ok(pretty_json(&value))
}

/// The name that a serde enum has on the wire, such as `read` or `r`.
///
/// # Errors
/// [`Error::message`] when the value does not serialize to a text, which the
/// server's enums never do.
pub(crate) fn wire_name<T: Serialize>(value: &T) -> Result<String, Error> {
    match serde_json::to_value(value)? {
        Value::String(name) => Ok(name),
        _ => Err(Error::message("A value of the answer has no text name.")),
    }
}

/// Writes `pairs` as `LABEL<pad>value` lines.
pub(crate) fn fields(pairs: &[(String, String)]) -> String {
    let width = pairs
        .iter()
        .map(|(label, _)| display_width(label))
        .max()
        .unwrap_or(0)
        + 2;
    let mut out = String::new();
    for (label, value) in pairs {
        let _ = writeln!(out, "{}{}", pad_to_width(label, width), value);
    }
    out
}

/// The count and the word, with an `s` unless the count is 1.
fn plural(count: i64, word: &str) -> String {
    format!("{count} {word}{}", if count == 1 { "" } else { "s" })
}

/// How long until a token expires, in words. `None` means never.
pub(crate) fn expiry_status(expires_at: Option<Timestamp>, now: DateTime<Utc>) -> String {
    let Some(expires_at) = expires_at else {
        return "never".to_owned();
    };
    let left = expires_at.as_datetime().signed_duration_since(now);
    if left <= TimeDelta::zero() {
        return "expired".to_owned();
    }
    let days = left.num_days();
    if days < 1 {
        return "in less than a day".to_owned();
    }
    if days < 60 {
        return format!("in {}", plural(days, "day"));
    }
    // Integer division of `n + half` rounds half up for positive `n`.
    let months = (days + 15) / 30;
    if months < 24 {
        return format!("in {}", plural(months, "month"));
    }
    format!("in {}", plural((months + 6) / 12, "year"))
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
    /// Writes to stdout. A failure is returned, so a cut-off export is not
    /// reported as a success.
    fn write(&self, bytes: &[u8]) -> Result<(), Error> {
        match self {
            Self::Process => {
                let mut stream = std::io::stdout().lock();
                stream
                    .write_all(bytes)
                    .and_then(|()| stream.flush())
                    .map_err(|error| Error::Write {
                        target: "the output".to_owned(),
                        error,
                    })
            }
            #[cfg(test)]
            Self::Buffer(buffer) => {
                buffer
                    .lock()
                    .expect("the test buffer is not poisoned")
                    .extend_from_slice(bytes);
                Ok(())
            }
        }
    }

    /// Writes to stderr. A failure is dropped: stderr is the last place a
    /// message could go, so there is nowhere left to report it.
    fn write_error(&self, bytes: &[u8]) {
        match self {
            Self::Process => {
                let mut stream = std::io::stderr().lock();
                let _ = stream.write_all(bytes);
                let _ = stream.flush();
            }
            #[cfg(test)]
            Self::Buffer(buffer) => {
                buffer
                    .lock()
                    .expect("the test buffer is not poisoned")
                    .extend_from_slice(bytes);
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
    /// The display width of the open progress line, so a shorter line can
    /// blank the rest of the longer one that it replaces. 0 when no progress
    /// line is open.
    progress_width: Cell<usize>,
}

impl Output {
    /// An output that writes to the real process streams.
    pub(crate) fn process() -> Self {
        Self {
            stdout: Target::Process,
            stderr: Target::Process,
            stderr_is_terminal: std::io::IsTerminal::is_terminal(&std::io::stderr()),
            progress_width: Cell::new(0),
        }
    }

    /// Two buffers and their handles, for tests.
    #[cfg(test)]
    pub(crate) fn buffered() -> (Self, Capture, Capture) {
        let stdout = Arc::new(Mutex::new(Vec::new()));
        let stderr = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                stdout: Target::Buffer(stdout.clone()),
                stderr: Target::Buffer(stderr.clone()),
                stderr_is_terminal: false,
                progress_width: Cell::new(0),
            },
            stdout,
            stderr,
        )
    }

    /// Writes one line to stdout.
    ///
    /// # Errors
    /// [`Error::Write`] when stdout cannot take the bytes.
    pub(crate) fn line(&self, line: &str) -> Result<(), Error> {
        self.stdout.write(line.as_bytes())?;
        self.stdout.write(b"\n")
    }

    /// Writes text to stdout with no added newline.
    ///
    /// # Errors
    /// [`Error::Write`] when stdout cannot take the bytes.
    pub(crate) fn text(&self, text: &str) -> Result<(), Error> {
        self.stdout.write(text.as_bytes())
    }

    /// Writes bytes to stdout (a downloaded file with `--output -`).
    ///
    /// # Errors
    /// [`Error::Write`] when stdout cannot take the bytes.
    pub(crate) fn bytes(&self, bytes: &[u8]) -> Result<(), Error> {
        self.stdout.write(bytes)
    }

    /// Writes one line to stderr, below an open progress line. A failure is dropped; see
    /// [`Target::write_error`].
    pub(crate) fn error_line(&self, line: &str) {
        self.progress_done();
        self.stderr.write_error(line.as_bytes());
        self.stderr.write_error(b"\n");
    }

    /// Whether stderr is a terminal (job progress updates in place there).
    pub(crate) fn stderr_is_terminal(&self) -> bool {
        self.stderr_is_terminal
    }

    /// Replaces the job-progress line on a terminal. The previous text is
    /// blanked with spaces, so no characters of a longer line remain.
    pub(crate) fn progress(&self, text: &str) {
        let width = display_width(text);
        let previous = self.progress_width.replace(width);
        let blank = " ".repeat(previous.saturating_sub(width));
        self.stderr
            .write_error(format!("\r{text}{blank}").as_bytes());
    }

    /// Ends the progress line when one is open.
    pub(crate) fn progress_done(&self) {
        if self.progress_width.replace(0) > 0 {
            self.stderr.write_error(b"\n");
        }
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn an_error_starts_below_an_open_progress_line() {
        let (output, _, stderr) = Output::buffered();
        output.progress("Backing up shop: running");
        output.error_line("Stopped before the command was finished.");
        output.progress_done();
        output.error_line("Second line");
        assert_eq!(
            String::from_utf8_lossy(&stderr.lock().expect("the buffer is readable")),
            "\rBacking up shop: running\nStopped before the command was finished.\nSecond line\n"
        );
    }

    #[test]
    fn table_columns_are_padded_to_the_widest_cell() {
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
    fn table_columns_pad_by_display_columns() {
        // A CJK ideograph is two columns wide and an emoji is two columns wide,
        // so both cells below are four columns and line up with "abcd".
        let headers = vec!["K".to_owned(), "V".to_owned()];
        let rows = vec![
            vec!["漢字".to_owned(), "x".to_owned()],
            vec!["😀😀".to_owned(), "y".to_owned()],
            vec!["abcd".to_owned(), "z".to_owned()],
        ];
        assert_eq!(
            render_table(&headers, &rows),
            "K     V\n漢字  x\n😀😀  y\nabcd  z"
        );
        assert_eq!(display_width("漢字"), 4);
        assert_eq!(display_width("😀😀"), 4);
    }

    #[test]
    fn table_cells_are_cleaned_and_cut_at_sixty_columns() {
        assert_eq!(replace_control_chars("a\u{1}b\u{7f}c"), "a b c");
        let long = "é".repeat(61);
        assert_eq!(table_cell(&long), format!("{}...", "é".repeat(57)));
        assert_eq!(table_cell("plain"), "plain");
    }

    #[test]
    fn cuts_count_display_columns_and_never_split_a_character() {
        // 31 ideographs are 62 columns, so the cell is cut to 28 of them
        // (56 columns); the 29th would reach 58, past the 57-column limit.
        let cjk = "漢".repeat(31);
        assert_eq!(table_cell(&cjk), format!("{}...", "漢".repeat(28)));
        assert_eq!(display_width(&table_cell(&cjk)), 59);

        let emoji = "😀".repeat(31);
        assert_eq!(table_cell(&emoji), format!("{}...", "😀".repeat(28)));

        assert_eq!(truncate_to_width("😀😀", 3), "😀");
        assert_eq!(truncate_to_width("漢字", 3), "漢");
        assert_eq!(truncate_to_width("abc", 10), "abc");
        assert_eq!(truncate_to_width("abc", 0), "");
        for width in 0..8 {
            let cut = truncate_to_width("a漢😀é", width);
            assert!(display_width(cut) <= width, "{cut:?} is wider than {width}");
        }
    }

    #[test]
    fn short_times_keep_the_first_nineteen_columns() {
        assert_eq!(
            short_time("2026-12-18T10:20:30.123Z".parse().expect("a time")),
            "2026-12-18T10:20:30"
        );
    }

    #[test]
    fn byte_sizes_use_one_decimal_place() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.0 KB");
        assert_eq!(format_bytes(1280), "1.2 KB");
        assert_eq!(format_bytes(1300), "1.3 KB");
        assert_eq!(format_bytes(1024 * 1024), "1.0 MB");
        assert_eq!(format_bytes(1024_u64.pow(4)), "1.0 TB");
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
        let now = DateTime::<Utc>::from_timestamp_millis(1_700_000_000_000).expect("in range");
        assert_eq!(expiry_status(None, now), "never");
        let at = |offset: TimeDelta| Some(Timestamp::from(now + offset));
        assert_eq!(expiry_status(at(TimeDelta::zero()), now), "expired");
        let text = expiry_status(at(TimeDelta::hours(12)), now);
        assert_eq!(text, "in less than a day");
        let text = expiry_status(at(TimeDelta::days(23)), now);
        assert_eq!(text, "in 23 days");
        let text = expiry_status(at(TimeDelta::days(365)), now);
        assert_eq!(text, "in 12 months");
        let text = expiry_status(at(TimeDelta::days(730)), now);
        assert_eq!(text, "in 2 years");
    }

    #[test]
    fn expiry_rounds_months_and_years_half_up() {
        let now = DateTime::<Utc>::from_timestamp_millis(1_700_000_000_000).expect("in range");
        let at = |days: i64| Some(Timestamp::from(now + TimeDelta::days(days)));
        // 74 / 30 = 2.47 rounds down; 75 / 30 = 2.5 rounds up.
        assert_eq!(expiry_status(at(74), now), "in 2 months");
        assert_eq!(expiry_status(at(75), now), "in 3 months");
        assert_eq!(expiry_status(at(59), now), "in 59 days");
        // 23.5 months rounds up to 24, which reads as years.
        assert_eq!(expiry_status(at(705), now), "in 2 years");
    }

    #[test]
    fn output_buffers_capture_both_streams() {
        let (out, stdout, stderr) = Output::buffered();
        out.line("hello").unwrap();
        out.error_line("bad");
        assert_eq!(stdout.lock().unwrap().as_slice(), b"hello\n");
        assert_eq!(stderr.lock().unwrap().as_slice(), b"bad\n");
    }
}
