//! The AI access audit log.
//!
//! Port of `src/server/audit.server.ts`. One JSON line per agent query is
//! appended to `$POWVIEW_DATA_DIR/audit.jsonl` (mode 0600). When the file
//! reaches 5 MB it is moved to `audit.1.jsonl`, replacing the previous
//! rotation. Reads return the newest entries first and skip lines that do not
//! parse.
//!
//! Writes go through one queue so a rotation never races an append. A failed
//! write is logged and never fails the query it describes.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::dirs;
use crate::json_file::create_dir_0700;

/// The rotation threshold: 5 MB.
const MAX_BYTES: u64 = 5 * 1024 * 1024;

/// SQL is stored up to this many JavaScript string units.
const MAX_SQL: usize = 5000;

/// Who made the audited request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuditSource {
    /// An MCP tool call.
    Mcp,
    /// The REST API.
    Api,
    /// The local CLI.
    Cli,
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

/// The `rowCount` field of an audit entry.
///
/// The reference distinguishes an absent field (`undefined`) from an explicit
/// `null`; both survive a write and a read here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RowCount {
    /// The property was not present.
    #[default]
    Absent,
    /// The property was `null`.
    Null,
    /// The property was a number.
    Value(i64),
}

impl RowCount {
    /// Whether the property is absent (and therefore omitted from JSON).
    fn is_absent(&self) -> bool {
        matches!(self, Self::Absent)
    }
}

impl Serialize for RowCount {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Absent | Self::Null => serializer.serialize_none(),
            Self::Value(value) => serializer.serialize_i64(*value),
        }
    }
}

impl<'de> Deserialize<'de> for RowCount {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct RowCountVisitor;

        impl<'de> Visitor<'de> for RowCountVisitor {
            type Value = RowCount;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("null or an integer row count")
            }

            fn visit_none<E>(self) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(RowCount::Null)
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(RowCount::Null)
            }

            fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
            where
                D: Deserializer<'de>,
            {
                i64::deserialize(deserializer).map(RowCount::Value)
            }
        }

        deserializer.deserialize_option(RowCountVisitor)
    }
}

/// One audit log entry, shaped like `AuditEntry` in `src/lib/types.ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditEntry {
    /// ISO time of the request.
    pub at: String,
    /// Where the request came from.
    pub source: AuditSource,
    /// Token name, `local CLI`, or the admin username.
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
    /// The SQL text, truncated to 5000 JavaScript string units.
    pub sql: String,
    /// Whether the query succeeded.
    pub ok: bool,
    /// The error message, when it failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Row count, when known.
    #[serde(default, skip_serializing_if = "RowCount::is_absent")]
    pub row_count: RowCount,
    /// Duration in milliseconds.
    pub duration_ms: f64,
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
fn files() -> (PathBuf, PathBuf) {
    let directory = dirs::data_dir();
    (
        directory.join("audit.jsonl"),
        directory.join("audit.1.jsonl"),
    )
}

/// The process-wide write queue.
fn chain() -> &'static tokio::sync::Mutex<()> {
    static CHAIN: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    CHAIN.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Truncates a string to at most `max` JavaScript string units.
///
/// `String.prototype.slice` counts UTF-16 code units and can cut a surrogate
/// pair in half. A Rust string cannot hold a lone surrogate, so this stops
/// before a character that would cross the limit. For all text without astral
/// characters at the boundary the result is identical.
fn truncate_javascript(value: &str, max: usize) -> &str {
    let mut units = 0;
    for (index, character) in value.char_indices() {
        let width = character.len_utf16();
        if units + width > max {
            return &value[..index];
        }
        units += width;
    }
    value
}

/// Appends one entry to the audit log.
///
/// Never fails: a failed write is logged, and must not fail the query it
/// describes. The SQL text is truncated to 5000 JavaScript string units first.
pub async fn append_audit(entry: &AuditEntry) {
    let mut entry = entry.clone();
    entry.sql = truncate_javascript(&entry.sql, MAX_SQL).to_owned();
    let line = match serde_json::to_string(&entry) {
        Ok(line) => format!("{line}\n"),
        Err(error) => {
            tracing::warn!("[powview] audit log write failed: {error}");
            return;
        }
    };
    let result = {
        let _guard = chain().lock().await;
        tokio::task::spawn_blocking(move || write_line(&line)).await
    };
    match result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::warn!("[powview] audit log write failed: {error}"),
        Err(error) => tracing::warn!("[powview] audit log write failed: {error}"),
    }
}

/// Rotates when needed, then appends one line.
fn write_line(line: &str) -> Result<(), AuditError> {
    let (current, rotated) = files();
    let directory = dirs::data_dir();
    create_dir_0700(&directory).map_err(|error| AuditError::new(directory.clone(), error))?;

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
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&current)
        .map_err(|error| AuditError::new(current.clone(), error))?;
    file.write_all(line.as_bytes())
        .map_err(|error| AuditError::new(current, error))
}

/// Reads the newest audit entries, newest first.
///
/// Lines that do not parse are skipped. A missing file is an empty log; other
/// OS errors are returned.
pub async fn read_audit(limit: usize) -> Result<Vec<AuditEntry>, AuditError> {
    let (current, rotated) = files();
    let mut lines = read_lines(&rotated).await?;
    lines.extend(read_lines(&current).await?);

    let mut entries = Vec::new();
    for line in lines.iter().rev() {
        if entries.len() >= limit {
            break;
        }
        if let Ok(entry) = serde_json::from_str::<AuditEntry>(line) {
            entries.push(entry);
        }
    }
    Ok(entries)
}

/// Reads a file's non-empty lines. A missing file is empty.
///
/// Bytes are decoded like Bun's `Bun.file(...).text()`: invalid UTF-8 becomes
/// replacement characters. Such a line then fails to parse as JSON and is
/// skipped, just like any other torn line.
async fn read_lines(path: &Path) -> Result<Vec<String>, AuditError> {
    match tokio::fs::read(path).await {
        Ok(bytes) => Ok(String::from_utf8_lossy(&bytes)
            .split('\n')
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(AuditError::new(path.to_path_buf(), error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_sql_by_javascript_string_units() {
        let ascii = "a".repeat(5001);
        assert_eq!(truncate_javascript(&ascii, MAX_SQL).len(), MAX_SQL);
        assert_eq!(truncate_javascript(&ascii, MAX_SQL), "a".repeat(MAX_SQL));

        // 4999 ASCII units plus one astral character (2 units) is 5001 units;
        // the character is dropped rather than split.
        let emoji = format!("{}😀", "a".repeat(MAX_SQL - 1));
        assert_eq!(
            truncate_javascript(&emoji, MAX_SQL),
            "a".repeat(MAX_SQL - 1)
        );

        // Exactly at the limit fits.
        let fits = format!("{}😀", "a".repeat(MAX_SQL - 2));
        assert_eq!(truncate_javascript(&fits, MAX_SQL), fits);
    }

    #[test]
    fn row_count_distinguishes_absent_null_and_number() {
        let base = AuditEntry {
            at: "2026-12-02T00:00:00.000Z".to_owned(),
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
            row_count: RowCount::Absent,
            duration_ms: 1.5,
        };

        let absent = serde_json::to_string(&base).expect("serializes");
        assert!(!absent.contains("rowCount"), "{absent}");
        assert!(!absent.contains("tokenId"), "{absent}");

        let mut null = base.clone();
        null.row_count = RowCount::Null;
        let text = serde_json::to_string(&null).expect("serializes");
        assert!(text.contains("\"rowCount\":null"), "{text}");
        assert_eq!(
            serde_json::from_str::<AuditEntry>(&text)
                .expect("parses")
                .row_count,
            RowCount::Null
        );

        let mut value = base.clone();
        value.row_count = RowCount::Value(7);
        let text = serde_json::to_string(&value).expect("serializes");
        assert!(text.contains("\"rowCount\":7"), "{text}");
        assert_eq!(
            serde_json::from_str::<AuditEntry>(&text)
                .expect("parses")
                .row_count,
            RowCount::Value(7)
        );

        assert_eq!(
            serde_json::from_str::<AuditEntry>(&absent)
                .expect("parses")
                .row_count,
            RowCount::Absent
        );
    }
}
