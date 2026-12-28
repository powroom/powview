//! The end of a child process's stderr, shared by the dump and restore runners.
//!
//! A [`StderrTally`] collects stderr as it streams in: it counts error lines, keeps the end of the
//! text for the log, and remembers the last line, which tells the UI what the tool is doing. The
//! text is capped, so a tool that prints without end cannot grow it.
//!
//! Decoding is streaming UTF-8: a chunk may end inside a multi-byte character (those bytes are
//! held for the next chunk), and invalid bytes become U+FFFD, one per maximal invalid part.

use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use regex::Regex;
use tokio::io::AsyncReadExt;
use tokio::process::ChildStderr;
use tracing::warn;

/// Lines returned in a job's log.
pub(crate) const LOG_LINES: usize = 60;
/// Stderr kept in memory, in bytes; the end is kept.
pub(crate) const STDERR_CAP: usize = 200_000;

/// A tally shared between a runner and a reader, such as the jobs panel.
/// The lock is only held for short in-memory updates, never across `.await`.
pub type SharedTally = Arc<Mutex<StderrTally>>;

/// A new, empty [`SharedTally`].
pub fn new_shared_tally() -> SharedTally {
    Arc::new(Mutex::new(StderrTally::new()))
}

/// Locks a tally. A panic in another holder leaves the text as it was, so the
/// lock is taken anyway.
pub(crate) fn lock_tally(tally: &SharedTally) -> MutexGuard<'_, StderrTally> {
    tally.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A line that `pg_dump`, `pg_restore` or `psql` prints for an error. `psql` puts `psql:<file>:<line>: `
/// in front of `ERROR:`, and the prefix is optional. A line that starts with `ERROR:`, or with
/// `pg_dump: error:`, `pg_restore: error:` or `psql: error:`, counts too. The line number is ASCII
/// digits, as `psql` prints them.
static ERROR_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:psql:.*?:[0-9]+: )?ERROR:|^(?:pg_dump|pg_restore|psql): error:")
        .expect("the pattern is a literal, and the tests compile it")
});

/// Whether `line` is an error line of a PostgreSQL tool (see [`ERROR_LINE`]).
pub(crate) fn is_error_line(line: &str) -> bool {
    ERROR_LINE.is_match(line)
}

/// The last `count` lines of `text`. Trailing whitespace is trimmed, and an
/// empty remainder means no log.
fn last_lines(text: &str, count: usize) -> String {
    let trimmed = text.trim_end();
    if trimmed.is_empty() {
        return String::new();
    }
    let lines: Vec<&str> = trimmed.split('\n').collect();
    let start = lines.len().saturating_sub(count);
    lines[start..].join("\n")
}

/// Keeps the last [`STDERR_CAP`] bytes of `text`. The cut moves forward to a character boundary, so
/// the text may be a few bytes shorter than the cap.
fn keep_tail(text: &mut String) {
    let start = text.ceil_char_boundary(text.len().saturating_sub(STDERR_CAP));
    text.drain(..start);
}

/// Appends `part` to an unfinished line, which keeps its first [`STDERR_CAP`] bytes: the start of a
/// line says whether it is an error.
fn extend_line(line: &mut String, part: &str) {
    let room = STDERR_CAP.saturating_sub(line.len());
    line.push_str(&part[..part.floor_char_boundary(room)]);
}

/// Per-stream decode state for [`StderrTally::feed`]. Each stream being read
/// keeps its own, so two streams read at once never merge their lines or
/// split characters.
#[derive(Debug, Default)]
pub struct StderrFeed {
    /// Trailing bytes of the previous chunk that may complete a character.
    pending: Vec<u8>,
    /// The current line without its newline yet, at most its first [`STDERR_CAP`] bytes.
    partial: String,
}

impl StderrFeed {
    /// Empty decode state for a new stream.
    pub fn new() -> Self {
        Self::default()
    }
}

/// Splits `buffer` into a decodable prefix and bytes to hold back: the returned
/// prefix never ends inside a character.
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
#[derive(Debug, Default)]
pub struct StderrTally {
    /// How many error lines arrived.
    pub errors: u64,
    /// The first error line that arrived, as it was written.
    pub first_error: Option<String>,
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
    /// stream's [`StderrFeed`].
    pub fn feed(&mut self, feed: &mut StderrFeed, chunk: &[u8]) {
        let mut buffer = std::mem::take(&mut feed.pending);
        buffer.extend_from_slice(chunk);
        let (complete, rest) = split_complete(&buffer);
        feed.pending.extend_from_slice(rest);
        let decoded = String::from_utf8_lossy(complete);
        let mut parts = decoded.as_ref();
        while let Some(end) = parts.find('\n') {
            extend_line(&mut feed.partial, &parts[..end]);
            let line = std::mem::take(&mut feed.partial);
            self.add_line(&line);
            parts = &parts[end + 1..];
        }
        extend_line(&mut feed.partial, parts);
        keep_tail(&mut self.text);
    }

    /// Ends a stream: its unfinished last line counts when it is not empty, and
    /// any incomplete bytes left at the end become U+FFFD.
    pub fn finish(&mut self, feed: StderrFeed) {
        let StderrFeed {
            mut partial,
            pending,
        } = feed;
        extend_line(&mut partial, &String::from_utf8_lossy(&pending));
        if !partial.is_empty() {
            self.add_line(&partial);
            keep_tail(&mut self.text);
        }
    }

    /// Counts and remembers one complete line, and appends it to the text. The caller keeps the
    /// text capped.
    fn add_line(&mut self, line: &str) {
        if is_error_line(line) {
            self.errors += 1;
            if self.first_error.is_none() {
                self.first_error = Some(line.to_owned());
            }
        }
        if !line.trim().is_empty() {
            self.last_line = Some(line.to_owned());
        }
        self.text.push_str(line);
        self.text.push('\n');
    }
}

/// Reads a child's stderr into `tally` until the stream ends. A read error is
/// logged and ends the stream; the text read so far stays in the tally.
pub(crate) async fn drain_stderr(mut stderr: ChildStderr, tally: SharedTally) {
    let mut feed = StderrFeed::new();
    let mut chunk = vec![0_u8; 8 * 1024];
    loop {
        match stderr.read(&mut chunk).await {
            Ok(0) => break,
            Ok(read) => lock_tally(&tally).feed(&mut feed, &chunk[..read]),
            Err(error) => {
                warn!("[powview] could not read the stderr of a PostgreSQL tool: {error}");
                break;
            }
        }
    }
    lock_tally(&tally).finish(feed);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_the_error_lines_of_the_postgres_tools() {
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
            "pg_dump: error: connection to server failed",
            "pg_dump: error:",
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
            "pg_dump: warning: there is nothing to dump",
            "pg_dump: ERROR: x",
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
        tally.feed(&mut feed, b"NOTICE: fine\nERR");
        tally.feed(&mut feed, b"OR:  first problem\npsql:/tmp/x.sql:4: ERR");
        tally.feed(&mut feed, b"OR:  second problem\npg_restore: error: third");
        tally.finish(feed);
        assert_eq!(tally.errors, 3);
        assert_eq!(tally.last_line.as_deref(), Some("pg_restore: error: third"));
    }

    #[test]
    fn keeps_the_first_error_line_even_after_the_text_is_capped() {
        let mut tally = StderrTally::new();
        let mut feed = StderrFeed::new();
        tally.feed(
            &mut feed,
            b"pg_dump: error: first problem\nNOTICE: filler\n",
        );
        tally.feed(&mut feed, &vec![b'a'; STDERR_CAP + 10]);
        tally.feed(&mut feed, b"\npsql:/tmp/x.sql:9: ERROR:  later\n");
        tally.finish(feed);
        assert_eq!(tally.errors, 2);
        assert_eq!(
            tally.first_error.as_deref(),
            Some("pg_dump: error: first problem")
        );
        assert!(!tally.log().contains("first problem"));
        let mut quiet = StderrTally::new();
        quiet.finish(StderrFeed::new());
        assert_eq!(quiet.first_error, None);
    }

    #[test]
    fn two_feeds_do_not_merge_their_lines() {
        let mut tally = StderrTally::new();
        let mut first = StderrFeed::new();
        let mut second = StderrFeed::new();
        tally.feed(&mut first, b"ERR");
        tally.feed(&mut second, b"NOTICE: b\n");
        tally.feed(&mut first, b"OR:  from a\n");
        tally.feed(&mut second, b"pg_restore: error: from b\n");
        tally.finish(first);
        tally.finish(second);
        assert_eq!(tally.errors, 2);
        assert!(tally.log().contains("ERROR:  from a"));
    }

    #[test]
    fn holds_a_split_multi_byte_character_across_chunks() {
        // 😀 is F0 9F 98 80; é is C3 A9.
        let mut tally = StderrTally::new();
        let mut feed = StderrFeed::new();
        tally.feed(&mut feed, b"caf\xc3");
        tally.feed(&mut feed, &[0xa9, b'\n', 0xf0, 0x9f]);
        tally.feed(&mut feed, &[0x98, 0x80, b'\n']);
        tally.finish(feed);
        assert_eq!(tally.errors, 0);
        assert_eq!(tally.log(), "café\n😀");
    }

    #[test]
    fn replaces_invalid_bytes_like_text_decoder() {
        let mut tally = StderrTally::new();
        let mut feed = StderrFeed::new();
        // E2 82 held, then '(' breaks the sequence: one U+FFFD.
        tally.feed(&mut feed, &[0xe2, 0x82]);
        assert_eq!(tally.log(), "");
        tally.feed(&mut feed, &[0x28, b'\n']);
        // An incomplete tail at the end flushes to one U+FFFD.
        tally.feed(&mut feed, b"A\xe2\x82");
        tally.finish(feed);
        assert_eq!(tally.log(), "�(\nA�");
    }

    #[test]
    fn one_byte_chunks_match_whole_writes() {
        let text = "café 😀\nERROR: boom\nplain\n";
        let mut whole = StderrTally::new();
        let mut feed = StderrFeed::new();
        whole.feed(&mut feed, text.as_bytes());
        whole.finish(feed);
        let mut split = StderrTally::new();
        let mut feed = StderrFeed::new();
        for byte in text.as_bytes() {
            split.feed(&mut feed, &[*byte]);
        }
        split.finish(feed);
        assert_eq!(split.log(), whole.log());
        assert_eq!(split.errors, whole.errors);
        assert_eq!(split.last_line, whole.last_line);
    }

    #[test]
    fn log_holds_the_last_60_lines() {
        let mut tally = StderrTally::new();
        let mut feed = StderrFeed::new();
        let lines: Vec<String> = (1..=100).map(|index| format!("line {index}")).collect();
        tally.feed(&mut feed, lines.join("\n").as_bytes());
        tally.feed(&mut feed, b"\n");
        tally.finish(feed);
        let text = tally.log();
        let log: Vec<&str> = text.split('\n').collect();
        assert_eq!(log.len(), 60);
        assert_eq!(log[0], "line 41");
        assert_eq!(log[59], "line 100");
    }

    #[test]
    fn empty_stderr_gives_an_empty_log() {
        let mut tally = StderrTally::new();
        tally.finish(StderrFeed::new());
        assert_eq!(tally.log(), "");
        assert_eq!(tally.errors, 0);
        assert_eq!(tally.last_line, None);
    }

    #[test]
    fn blank_lines_do_not_become_the_last_line() {
        let mut tally = StderrTally::new();
        let mut feed = StderrFeed::new();
        tally.feed(&mut feed, b"ERROR: x\n   \n\t\n");
        tally.finish(feed);
        assert_eq!(tally.last_line.as_deref(), Some("ERROR: x"));
        // Trailing whitespace is trimmed from the log.
        assert_eq!(tally.log(), "ERROR: x");
    }

    #[test]
    fn text_is_capped_keeping_the_end() {
        let mut tally = StderrTally::new();
        let mut feed = StderrFeed::new();
        tally.feed(&mut feed, "one line\n".repeat(STDERR_CAP / 8).as_bytes());
        tally.feed(&mut feed, b"END\n");
        tally.finish(feed);
        assert_eq!(tally.text.len(), STDERR_CAP);
        assert!(tally.text.ends_with("one line\nEND\n"));
    }

    #[test]
    fn an_unfinished_line_stays_capped_and_still_counts_as_an_error() {
        let mut tally = StderrTally::new();
        let mut feed = StderrFeed::new();
        tally.feed(&mut feed, b"ERROR:  ");
        let chunk = vec![b'x'; 8 * 1024];
        for round in 0..200 {
            tally.feed(&mut feed, &chunk);
            assert!(feed.partial.len() <= STDERR_CAP, "after chunk {round}");
        }
        assert_eq!(feed.partial.len(), STDERR_CAP);
        tally.feed(&mut feed, b"\nnext\n");
        tally.finish(feed);
        assert_eq!(tally.errors, 1);
        assert_eq!(tally.text.len(), STDERR_CAP);
        assert!(tally.log().ends_with("next"));
    }

    #[test]
    fn a_long_unfinished_line_is_cut_on_a_character_boundary() {
        let mut feed = StderrFeed::new();
        // "€" is three bytes, and STDERR_CAP is not a multiple of three.
        StderrTally::new().feed(&mut feed, "€".repeat(STDERR_CAP).as_bytes());
        assert!(feed.partial.len() <= STDERR_CAP);
        assert!(feed.partial.len() > STDERR_CAP - 3);
        assert!(feed.partial.chars().all(|character| character == '€'));
    }

    #[tokio::test]
    async fn drain_reads_a_child_stderr_to_the_end() {
        let tally = new_shared_tally();
        let mut child = tokio::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("printf 'NOTICE: ok\\nERROR: bad\\ntail without newline' 1>&2")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("sh runs");
        let stderr = child.stderr.take().expect("stderr is piped");
        drain_stderr(stderr, tally.clone()).await;
        child.wait().await.expect("sh ends");
        let tally = lock_tally(&tally);
        assert_eq!(tally.errors, 1);
        assert_eq!(tally.last_line.as_deref(), Some("tail without newline"));
        assert_eq!(tally.log(), "NOTICE: ok\nERROR: bad\ntail without newline");
    }
}
