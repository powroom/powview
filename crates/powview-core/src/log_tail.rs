//! The end of a child process's stderr, shared by the dump and restore runners.
//!
//! Port of `src/server/log-tail.server.ts`. A [`StderrTally`] collects stderr
//! as it streams in: it counts error lines, keeps the end of the text for the
//! log, and remembers the last line, which tells the UI what the tool is
//! doing. The text is capped, so a tool that prints without end cannot grow
//! it.
//!
//! Decoding matches the reference's `TextDecoder('utf-8')` in streaming mode:
//! a chunk may end inside a multi-byte character (those bytes are held for the
//! next chunk) and invalid bytes become U+FFFD, one per maximal invalid part.
//! The mapping was checked against Node's `TextDecoder` and Rust's
//! `String::from_utf8_lossy`, which agree on every probed vector.

use std::sync::{Arc, Mutex};

use tokio::io::{AsyncRead, AsyncReadExt};

use crate::text::{javascript_trim, javascript_trim_end};

/// Lines returned in a job's log, matching `LOG_LINES`.
pub const LOG_LINES: usize = 60;
/// Stderr kept in memory, matching `STDERR_CAP`; the end is kept.
pub const STDERR_CAP: usize = 200_000;

/// A tally shared between a runner and a reader, such as the jobs panel.
/// The lock is only held for short in-memory updates, never across `.await`.
pub type SharedTally = Arc<Mutex<StderrTally>>;

/// A stderr line callback shared between a runner and its stderr readers.
pub type SharedLineCallback = Arc<Mutex<dyn FnMut(&str) + Send>>;

/// A line `psql` or `pg_restore` prints for an error. `psql` puts
/// `psql:<file>:<line>: ` in front of `ERROR:`.
///
/// This is `isErrorLine` in `src/server/log-tail.server.ts`, whose `ERROR_LINE`
/// regex is `/^(?:psql:[^\n]*?:\d+: )?ERROR:|^pg_restore: error:|^psql:
/// error:/`. The optional `psql:...:N: ` prefix is matched like the regex
/// engine: after `psql:`, the first `:<digits>: ` (with a literal space)
/// that is directly followed by `ERROR:` wins.
pub fn is_error_line(line: &str) -> bool {
    if line.starts_with("ERROR:")
        || line.starts_with("pg_restore: error:")
        || line.starts_with("psql: error:")
    {
        return true;
    }
    let Some(rest) = line.strip_prefix("psql:") else {
        return false;
    };
    // `rest` starts after `psql:`. The lazy `[^\n]*?` plus backtracking is a
    // scan for the first ':' whose tail is `<digits>: ERROR:`.
    let bytes = rest.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b':' && digits_then_error(&bytes[index + 1..]) {
            return true;
        }
        index += 1;
    }
    false
}

/// Whether `tail` is one or more ASCII digits, then `: ERROR:`,
/// like the regex's `:\d+: ERROR:`.
fn digits_then_error(tail: &[u8]) -> bool {
    let mut index = 0;
    while index < tail.len() && tail[index].is_ascii_digit() {
        index += 1;
    }
    index >= 1 && tail[index..].starts_with(b": ERROR:")
}

/// The last `count` lines of `text`, matching `lastLines`: trailing
/// JavaScript whitespace is trimmed, and an empty remainder means no log.
fn last_lines(text: &str, count: usize) -> String {
    let trimmed = javascript_trim_end(text);
    if trimmed.is_empty() {
        return String::new();
    }
    let lines: Vec<&str> = trimmed.split('\n').collect();
    let start = lines.len().saturating_sub(count);
    lines[start..].join("\n")
}

/// Keeps the last `STDERR_CAP` UTF-16 code units of `text`, like the
/// reference's `slice(-STDERR_CAP)`.
///
/// One bounded deviation: when the cut falls inside an astral character, the
/// reference keeps a lone surrogate half, which Rust strings cannot hold, so
/// the whole character is dropped instead.
fn cap_tail(text: &str) -> String {
    let total: usize = text.encode_utf16().count();
    if total <= STDERR_CAP {
        return text.to_owned();
    }
    let mut units = 0;
    let mut start = text.len();
    for (index, character) in text.char_indices().rev() {
        units += character.len_utf16();
        if units > STDERR_CAP {
            break;
        }
        start = index;
    }
    text[start..].to_owned()
}

/// Per-stream decode state for [`StderrTally::feed`]. Each stream being read
/// keeps its own, so two streams read at once never merge their lines or
/// split characters.
#[derive(Debug, Default)]
pub struct StderrFeed {
    /// Trailing bytes of the previous chunk that may complete a character.
    pending: Vec<u8>,
    /// The current line without its newline yet.
    partial: String,
}

impl StderrFeed {
    /// Empty decode state for a new stream.
    pub fn new() -> Self {
        Self::default()
    }
}

/// Splits `buffer` into a decodable prefix and bytes to hold back, matching
/// streaming `TextDecoder`: the returned prefix never ends inside a character.
///
/// A trailing byte sequence that is a strict prefix of a valid UTF-8 sequence
/// is incomplete and held back, even when an earlier invalid sequence makes
/// `from_utf8` report a complete error first.
fn split_complete(buffer: &[u8]) -> (&[u8], &[u8]) {
    match std::str::from_utf8(buffer) {
        Ok(_) => (buffer, &[]),
        Err(error) => match error.error_len() {
            None => {
                let at = error.valid_up_to();
                (&buffer[..at], &buffer[at..])
            }
            Some(_) => {
                // The first error is a complete invalid sequence, but the tail
                // may still hold an incomplete one; it starts in the last
                // three bytes at most.
                let start = buffer.len().saturating_sub(3);
                for at in start..buffer.len() {
                    if let Err(tail) = std::str::from_utf8(&buffer[at..])
                        && tail.error_len().is_none()
                    {
                        return (&buffer[..at], &buffer[at..]);
                    }
                }
                (buffer, &[])
            }
        },
    }
}

/// Collects stderr as it streams in: counts error lines, keeps the end of the
/// text for the log and remembers the last line.
///
/// Port of `StderrTally` in `src/server/log-tail.server.ts`.
#[derive(Debug, Default)]
pub struct StderrTally {
    /// How many error lines arrived.
    pub errors: u64,
    /// The last non-blank line, telling the UI what the tool is doing.
    pub last_line: Option<String>,
    text: String,
}

impl StderrTally {
    /// An empty tally.
    pub fn new() -> Self {
        Self::default()
    }

    /// The log: the last [`LOG_LINES`] lines of the kept text.
    pub fn log(&self) -> String {
        last_lines(&self.text, LOG_LINES)
    }

    /// Feeds one stderr chunk of a stream into the tally, decoding it with the
    /// stream's [`StderrFeed`]. `on_line` runs for every completed line,
    /// including blank ones, like the reference.
    pub fn feed(&mut self, feed: &mut StderrFeed, chunk: &[u8], on_line: &mut impl FnMut(&str)) {
        let mut buffer = std::mem::take(&mut feed.pending);
        buffer.extend_from_slice(chunk);
        let (complete, rest) = split_complete(&buffer);
        feed.pending.extend_from_slice(rest);
        let text = format!("{}{}", feed.partial, String::from_utf8_lossy(complete));
        let mut parts: Vec<&str> = text.split('\n').collect();
        feed.partial = parts.pop().unwrap_or_default().to_owned();
        self.add(&parts, on_line);
    }

    /// Ends a stream: its unfinished last line counts when it is not empty,
    /// like the reference's final `decode()` without `{ stream: true }`.
    pub fn finish(&mut self, feed: StderrFeed, on_line: &mut impl FnMut(&str)) {
        let last = format!("{}{}", feed.partial, String::from_utf8_lossy(&feed.pending));
        if !last.is_empty() {
            self.add(std::slice::from_ref(&last.as_str()), on_line);
        }
    }

    /// Reads one stderr stream to the end, like `tally.read(reader, onLine)`.
    pub async fn read<R>(
        &mut self,
        reader: &mut R,
        mut on_line: impl FnMut(&str),
    ) -> std::io::Result<()>
    where
        R: AsyncRead + Unpin,
    {
        let mut feed = StderrFeed::new();
        let mut chunk = vec![0_u8; 8 * 1024];
        loop {
            let read = reader.read(&mut chunk).await?;
            if read == 0 {
                break;
            }
            self.feed(&mut feed, &chunk[..read], &mut on_line);
        }
        self.finish(feed, &mut on_line);
        Ok(())
    }

    fn add(&mut self, lines: &[&str], on_line: &mut impl FnMut(&str)) {
        for line in lines {
            if is_error_line(line) {
                self.errors += 1;
            }
            if !javascript_trim(line).is_empty() {
                self.last_line = Some((*line).to_owned());
            }
            on_line(line);
        }
        let mut block = String::new();
        for line in lines {
            block.push_str(line);
            block.push('\n');
        }
        let combined = format!("{}{}", self.text, block);
        self.text = cap_tail(&combined);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_error_lines_like_the_regex() {
        for line in [
            "ERROR:  relation \"t\" already exists",
            "psql:/tmp/powview-restore-x/dump.sql:12: ERROR:  syntax error",
            "pg_restore: error: could not execute query: ERROR:  boom",
            "psql: error: connection failed",
            "ERROR:",
            "psql::1: ERROR: x",
            "psql:/a:b.sql:12: ERROR: x",
            "psql: error:",
            "pg_restore: error:",
        ] {
            assert!(is_error_line(line), "{line:?}");
        }
        for line in [
            "NOTICE:  table \"t\" does not exist, skipping",
            "pg_restore: warning: errors ignored on restore: 1",
            "  got ERROR: in the middle",
            "psql:/tmp/x.sql:3: NOTICE: ERROR: not an error line",
            "ERROR",
            "psql:ERROR:",
            "psql:/a.sql:3:ERROR: x",
            "PSQL:/a.sql:1: ERROR: x",
            "psql:/a.sql:1:",
            "pg_restore: ERROR: x",
            "",
            "psql:",
        ] {
            assert!(!is_error_line(line), "{line:?}");
        }
    }

    #[test]
    fn counts_across_chunk_boundaries_and_an_unterminated_last_line() {
        let mut tally = StderrTally::new();
        let mut feed = StderrFeed::new();
        let mut noop = |_line: &str| {};
        tally.feed(&mut feed, b"NOTICE: fine\nERR", &mut noop);
        tally.feed(
            &mut feed,
            b"OR:  first problem\npsql:/tmp/x.sql:4: ERR",
            &mut noop,
        );
        tally.feed(
            &mut feed,
            b"OR:  second problem\npg_restore: error: third",
            &mut noop,
        );
        tally.finish(feed, &mut noop);
        assert_eq!(tally.errors, 3);
        assert_eq!(tally.last_line.as_deref(), Some("pg_restore: error: third"));
    }

    #[test]
    fn two_feeds_do_not_merge_their_lines() {
        let mut tally = StderrTally::new();
        let mut noop = |_line: &str| {};
        let mut first = StderrFeed::new();
        let mut second = StderrFeed::new();
        tally.feed(&mut first, b"ERR", &mut noop);
        tally.feed(&mut second, b"NOTICE: b\n", &mut noop);
        tally.feed(&mut first, b"OR:  from a\n", &mut noop);
        tally.feed(&mut second, b"pg_restore: error: from b\n", &mut noop);
        tally.finish(first, &mut noop);
        tally.finish(second, &mut noop);
        assert_eq!(tally.errors, 2);
        assert!(tally.log().contains("ERROR:  from a"));
    }

    #[test]
    fn holds_a_split_multi_byte_character_across_chunks() {
        // 😀 is F0 9F 98 80; é is C3 A9.
        let mut tally = StderrTally::new();
        let mut lines = Vec::new();
        let mut feed = StderrFeed::new();
        tally.feed(&mut feed, b"caf\xc3", &mut |line| {
            lines.push(line.to_owned())
        });
        tally.feed(&mut feed, &[0xa9, b'\n', 0xf0, 0x9f], &mut |line| {
            lines.push(line.to_owned())
        });
        tally.feed(&mut feed, &[0x98, 0x80, b'\n'], &mut |line| {
            lines.push(line.to_owned())
        });
        tally.finish(feed, &mut |line| lines.push(line.to_owned()));
        assert_eq!(lines, vec!["café".to_owned(), "😀".to_owned()]);
        assert_eq!(tally.errors, 0);
        assert_eq!(tally.log(), "café\n😀");
    }

    #[test]
    fn replaces_invalid_bytes_like_text_decoder() {
        let mut tally = StderrTally::new();
        let mut lines = Vec::new();
        let mut feed = StderrFeed::new();
        // E2 82 held, then '(' breaks the sequence: one U+FFFD, like Node.
        tally.feed(&mut feed, &[0xe2, 0x82], &mut |line| {
            lines.push(line.to_owned())
        });
        assert!(lines.is_empty());
        tally.feed(&mut feed, &[0x28, b'\n'], &mut |line| {
            lines.push(line.to_owned())
        });
        // An incomplete tail at the end flushes to one U+FFFD.
        tally.feed(&mut feed, b"A\xe2\x82", &mut |line| {
            lines.push(line.to_owned())
        });
        tally.finish(feed, &mut |line| lines.push(line.to_owned()));
        assert_eq!(lines, vec!["�(".to_owned(), "A�".to_owned()]);
    }

    #[test]
    fn one_byte_chunks_match_whole_writes() {
        let text = "café 😀\nERROR: boom\nplain\n";
        let mut whole = StderrTally::new();
        let mut feed = StderrFeed::new();
        let mut noop = |_line: &str| {};
        whole.feed(&mut feed, text.as_bytes(), &mut noop);
        whole.finish(feed, &mut noop);
        let mut split = StderrTally::new();
        let mut feed = StderrFeed::new();
        for byte in text.as_bytes() {
            split.feed(&mut feed, &[*byte], &mut noop);
        }
        split.finish(feed, &mut noop);
        assert_eq!(split.log(), whole.log());
        assert_eq!(split.errors, whole.errors);
        assert_eq!(split.last_line, whole.last_line);
    }

    #[test]
    fn log_holds_the_last_60_lines() {
        let mut tally = StderrTally::new();
        let mut feed = StderrFeed::new();
        let mut noop = |_line: &str| {};
        let lines: Vec<String> = (1..=100).map(|index| format!("line {index}")).collect();
        tally.feed(&mut feed, lines.join("\n").as_bytes(), &mut noop);
        tally.feed(&mut feed, b"\n", &mut noop);
        tally.finish(feed, &mut noop);
        let text = tally.log();
        let log: Vec<&str> = text.split('\n').collect();
        assert_eq!(log.len(), 60);
        assert_eq!(log[0], "line 41");
        assert_eq!(log[59], "line 100");
    }

    #[test]
    fn empty_stderr_gives_an_empty_log() {
        let mut tally = StderrTally::new();
        let mut noop = |_line: &str| {};
        tally.finish(StderrFeed::new(), &mut noop);
        assert_eq!(tally.log(), "");
        assert_eq!(tally.errors, 0);
        assert_eq!(tally.last_line, None);
    }

    #[test]
    fn blank_lines_do_not_become_the_last_line_but_reach_on_line() {
        let mut tally = StderrTally::new();
        let mut seen = Vec::new();
        let mut feed = StderrFeed::new();
        tally.feed(&mut feed, b"ERROR: x\n   \n\t\n", &mut |line| {
            seen.push(line.to_owned())
        });
        tally.finish(feed, &mut |line| seen.push(line.to_owned()));
        assert_eq!(tally.last_line.as_deref(), Some("ERROR: x"));
        assert_eq!(
            seen,
            vec!["ERROR: x".to_owned(), "   ".to_owned(), "\t".to_owned()]
        );
        // Trailing whitespace is trimmed from the log, like lastLines.
        assert_eq!(tally.log(), "ERROR: x");
    }

    #[test]
    fn text_is_capped_keeping_the_end() {
        let mut tally = StderrTally::new();
        let mut feed = StderrFeed::new();
        let mut noop = |_line: &str| {};
        tally.feed(&mut feed, &vec![b'a'; STDERR_CAP + 1000], &mut noop);
        tally.feed(&mut feed, b"END\n", &mut noop);
        tally.finish(feed, &mut noop);
        let log = tally.log();
        assert!(log.ends_with("END"));
        assert!(log.len() <= STDERR_CAP + 100);
        assert_eq!(tally.text.len(), STDERR_CAP);
    }

    #[tokio::test]
    async fn read_consumes_a_stream_to_the_end() {
        let mut tally = StderrTally::new();
        let mut seen = Vec::new();
        let mut stream: &[u8] = b"NOTICE: ok\nERROR: bad\ntail without newline";
        tally
            .read(&mut stream, |line| seen.push(line.to_owned()))
            .await
            .expect("reads");
        assert_eq!(tally.errors, 1);
        assert_eq!(tally.last_line.as_deref(), Some("tail without newline"));
        assert_eq!(
            seen,
            vec![
                "NOTICE: ok".to_owned(),
                "ERROR: bad".to_owned(),
                "tail without newline".to_owned()
            ]
        );
    }
}
