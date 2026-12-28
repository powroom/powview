//! The AI access audit log.
//!
//! One JSON line per agent query is appended to `$POWVIEW_DATA_DIR/audit.jsonl` (mode 0600). When
//! the file reaches 5 MB it is moved to `audit.1.jsonl`, replacing the previous rotation. Reads
//! return the newest entries first and skip lines that do not parse.
//!
//! [`AuditLog`] is the one way to append to or read the log. Its appends and reads hold one lock,
//! so a rotation never races another append or a read. A failed write is logged and never fails the
//! query it describes.

use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::json_file::{create_dir_0700, run_locked};
use crate::time::Timestamp;

/// The rotation threshold: 5 MB.
const MAX_BYTES: u64 = 5 * 1024 * 1024;

/// SQL is stored up to this many Unicode scalar values (`char`s).
const MAX_SQL: usize = 5000;

/// Who made the audited request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuditSource {
    /// An MCP tool call.
    Mcp,
    /// The REST API, which the CLI uses too.
    Api,
}

/// The access an agent used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuditAccess {
    /// Read-only access.
    Read,
    /// Write access.
    Write,
}

/// One audit log entry; the client's `AuditEntry` in `src/lib/types.ts` must match.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditEntry {
    /// Time of the request.
    pub at: Timestamp,
    /// Where the request came from.
    pub source: AuditSource,
    /// Token name, `local CLI`, the admin username, or `local` when the sign-in is off.
    pub actor: String,
    /// The token id, for agent requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_id: Option<String>,
    /// Connection id.
    pub connection_id: String,
    /// Connection name.
    pub connection_name: String,
    /// Database name.
    pub database: String,
    /// Access used.
    pub access: AuditAccess,
    /// The SQL text, truncated to 5000 characters.
    pub sql: String,
    /// Whether the query succeeded.
    pub ok: bool,
    /// The error message, when it failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Row count, when known. It is always written, as a number or `null`. A line without the key
    /// reads as `None`.
    #[serde(default)]
    pub row_count: Option<u64>,
    /// Duration in whole milliseconds.
    pub duration_ms: u64,
}

/// Reading the audit log failed.
#[derive(Debug)]
pub struct AuditError {
    /// The file that could not be read or written.
    pub path: PathBuf,
    /// The underlying OS error.
    pub error: std::io::Error,
}

impl std::fmt::Display for AuditError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.path.display(), self.error)
    }
}

impl std::error::Error for AuditError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

impl AuditError {
    fn new(path: PathBuf, error: std::io::Error) -> Self {
        Self { path, error }
    }
}

/// The current and rotated files in the data directory.
fn files(directory: &Path) -> (PathBuf, PathBuf) {
    (
        directory.join("audit.jsonl"),
        directory.join("audit.1.jsonl"),
    )
}

/// The audit log of one data folder.
///
/// Clones share the lock. Use one log per folder: two logs for the same folder hold separate locks.
#[derive(Debug, Clone)]
pub struct AuditLog {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    directory: PathBuf,
    /// Held by each append and each read from its first file step to its last.
    lock: Arc<Mutex<()>>,
}

impl AuditLog {
    /// The log in `data_dir`. Nothing is read or written until the first call.
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            inner: Arc::new(Inner {
                directory: data_dir,
                lock: Arc::new(Mutex::new(())),
            }),
        }
    }

    /// Appends one entry.
    ///
    /// Never fails: a failed write is logged, and must not fail the query it
    /// describes. The SQL text is truncated to 5000 characters first.
    pub async fn append(&self, mut entry: AuditEntry) {
        entry.sql = truncate_chars(&entry.sql, MAX_SQL).to_owned();
        let line = match serde_json::to_string(&entry) {
            Ok(line) => format!("{line}\n"),
            Err(error) => {
                tracing::warn!("[powview] audit log write failed: {error}");
                return;
            }
        };
        let inner = Arc::clone(&self.inner);
        let written = run_locked(Arc::clone(&self.inner.lock), move || {
            write_line(&inner.directory, &line)
        })
        .await;
        match written {
            Some(Ok(())) => {}
            Some(Err(error)) => tracing::warn!("[powview] audit log write failed: {error}"),
            None => tracing::warn!(
                "[powview] audit log write failed: the write was stopped by a shutdown"
            ),
        }
    }

    /// Reads the newest audit entries, newest first.
    ///
    /// Lines that do not parse are skipped. A line can be cut short by a power cut, or edited by
    /// hand, and such a line is not an entry. A missing file is an empty log; other OS errors are
    /// returned.
    ///
    /// # Errors
    /// [`AuditError`] when a file cannot be read, or when the read was stopped by a shutdown.
    pub async fn read(&self, limit: usize) -> Result<Vec<AuditEntry>, AuditError> {
        let inner = Arc::clone(&self.inner);
        let read = run_locked(Arc::clone(&self.inner.lock), move || {
            read_entries(&inner.directory, limit)
        })
        .await;
        match read {
            Some(entries) => entries,
            None => Err(AuditError::new(
                self.inner.directory.clone(),
                std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "the read was stopped by a shutdown",
                ),
            )),
        }
    }
}

/// Returns the first `max` characters of `value`, cut on a char boundary.
fn truncate_chars(value: &str, max: usize) -> &str {
    value
        .char_indices()
        .nth(max)
        .map_or(value, |(index, _)| &value[..index])
}

/// Rotates when needed, then appends one line.
fn write_line(directory: &Path, line: &str) -> Result<(), AuditError> {
    let (current, rotated) = files(directory);
    create_dir_0700(directory).map_err(|error| AuditError::new(directory.to_path_buf(), error))?;

    match std::fs::metadata(&current) {
        Ok(metadata) if metadata.len() >= MAX_BYTES => {
            std::fs::rename(&current, &rotated)
                .map_err(|error| AuditError::new(current.clone(), error))?;
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(AuditError::new(current, error)),
    }

    let mut options = std::fs::OpenOptions::new();
    options.create(true).read(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(&current)
        .and_then(|mut file| append_line(&mut file, line))
        .map_err(|error| AuditError::new(current, error))
}

/// Writes one line at the end of the file. A full disk or a power cut can leave half a line there.
/// The new line then starts after a line end of its own, so that only the entry that was cut is lost.
fn append_line(file: &mut File, line: &str) -> std::io::Result<()> {
    if file.seek(SeekFrom::End(0))? > 0 {
        let mut last = [0];
        file.seek(SeekFrom::End(-1))?;
        file.read_exact(&mut last)?;
        if last != *b"\n" {
            file.write_all(b"\n")?;
        }
    }
    file.write_all(line.as_bytes())
}

/// The newest `limit` entries of both files, newest first. Runs under the log's lock.
fn read_entries(directory: &Path, limit: usize) -> Result<Vec<AuditEntry>, AuditError> {
    let (current, rotated) = files(directory);
    // The current file holds the newer lines, so it is read first.
    let current_bytes = read_file(&current)?;
    let rotated_bytes = read_file(&rotated)?;

    let mut entries = Vec::new();
    for bytes in [&current_bytes, &rotated_bytes] {
        for line in bytes.split(|byte| *byte == b'\n').rev() {
            if entries.len() >= limit {
                return Ok(entries);
            }
            // A line that is not valid JSON, or not valid UTF-8, is skipped.
            if let Ok(entry) = serde_json::from_slice::<AuditEntry>(line) {
                entries.push(entry);
            }
        }
    }
    Ok(entries)
}

/// The bytes of a file. A missing file is empty.
fn read_file(path: &Path) -> Result<Vec<u8>, AuditError> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(AuditError::new(path.to_path_buf(), error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_sql_to_a_char_count_on_a_char_boundary() {
        let ascii = "a".repeat(5001);
        assert_eq!(truncate_chars(&ascii, MAX_SQL).len(), MAX_SQL);
        assert_eq!(truncate_chars(&ascii, MAX_SQL), "a".repeat(MAX_SQL));

        // 4999 ASCII characters plus one emoji is 5000 characters: it fits, and
        // the emoji is kept whole even though it is four bytes.
        let emoji = format!("{}😀x", "a".repeat(MAX_SQL - 1));
        assert_eq!(
            truncate_chars(&emoji, MAX_SQL),
            format!("{}😀", "a".repeat(MAX_SQL - 1))
        );

        // Exactly at the limit fits unchanged.
        let fits = format!("{}😀", "a".repeat(MAX_SQL - 1));
        assert_eq!(truncate_chars(&fits, MAX_SQL), fits);
    }

    #[test]
    fn row_count_is_written_as_a_number_or_null_and_a_missing_key_reads_as_none() {
        let base = AuditEntry {
            at: "2026-12-02T00:00:00.000Z".parse().expect("a time"),
            source: AuditSource::Mcp,
            actor: "token".to_owned(),
            token_id: None,
            connection_id: "c1".to_owned(),
            connection_name: "shop".to_owned(),
            database: "shop".to_owned(),
            access: AuditAccess::Read,
            sql: "SELECT 1".to_owned(),
            ok: true,
            error: None,
            row_count: None,
            duration_ms: 2,
        };
        let parse = |text: &str| serde_json::from_str::<AuditEntry>(text).expect("parses");

        let null = serde_json::to_string(&base).expect("serializes");
        assert!(null.contains("\"rowCount\":null,"), "{null}");
        assert_eq!(parse(&null).row_count, None);

        let mut value = base.clone();
        value.row_count = Some(7);
        let text = serde_json::to_string(&value).expect("serializes");
        assert!(text.contains("\"rowCount\":7,"), "{text}");
        assert_eq!(parse(&text).row_count, Some(7));

        let without_key = null.replace("\"rowCount\":null,", "");
        assert!(!without_key.contains("rowCount"), "{without_key}");
        assert_eq!(parse(&without_key).row_count, None);
    }
}
