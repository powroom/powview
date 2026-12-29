//! Saved baselines of the query statistics.
//!
//! A baseline is what the statistics of a database were at one time. Each one is a JSON file in the
//! folder `baselines` of the data directory, named by a hash of its connection, database and name.
//! A file is written with the `version` key, and a file that cannot be used is refused and never
//! overwritten. The folder keeps at most [`MAX_BASELINES`] baselines, for all connections.
//!
//! [`compare`] takes the difference between a baseline and the statistics of now.

use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write as _};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::admin::query_stats::{Statement, Statements, TableStats};
use crate::json_file::{FileError, read_json_file, run_locked, write_json_file};
use crate::saved::{FileVersion, NameError, check_name};
use crate::text::with_separators;
use crate::time::Timestamp;

/// The most baselines that the folder keeps, for all connections and databases.
pub const MAX_BASELINES: usize = 50;

/// Longest baseline name, counted in characters.
pub const BASELINE_NAME_MAX: usize = 80;

/// The folder of the baselines, inside the data directory.
const FOLDER: &str = "baselines";

/// The fewest calls since a baseline that can make a statement slower or faster. Fewer calls say
/// little about the mean.
const MIN_CALLS_SINCE: i64 = 5;
/// A statement is slower or faster when its mean differs by this factor from the mean in the
/// baseline.
const MEAN_FACTOR: f64 = 1.5;
/// The mean must also differ by this many milliseconds, so that tiny statements are not reported.
const MEAN_DIFFERENCE_MS: f64 = 0.5;
/// A table is reported when its size changed by at least this share of its size in the baseline.
const SIZE_SHARE: i64 = 10;
/// A table is reported when its size changed by at least this many bytes (1 MB).
const SIZE_BYTES: i64 = 1024 * 1024;

/// The last digits of a total time are not exact: PostgreSQL adds up the times of several users in any
/// order, and the baseline was written to a file as decimal text. A difference below one microsecond,
/// in milliseconds, is no difference.
const ROUNDING_MS: f64 = 0.001;

/// One statement of a baseline: query id, calls and total time in milliseconds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatementPoint(
    /// The query id.
    pub i64,
    /// The calls.
    pub i64,
    /// The total time in milliseconds.
    pub f64,
);

/// One user table of a baseline: schema, name, estimated rows or `null`, size in bytes and sequential
/// scans.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TablePoint(
    /// The schema.
    pub String,
    /// The name.
    pub String,
    /// The estimated rows, or `null` when the table was never analyzed.
    pub Option<i64>,
    /// The size in bytes.
    pub i64,
    /// The sequential scans.
    pub i64,
);

/// What the statistics of a database were at one time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Baseline {
    /// The name, 1 to 80 characters.
    pub name: String,
    /// The connection that the statistics belong to.
    pub connection_id: String,
    /// The database that the statistics belong to.
    pub database: String,
    /// When the baseline was saved.
    pub taken_at: Timestamp,
    /// When the statistics were last reset at that time, or `None` when it was not known.
    pub stats_since: Option<Timestamp>,
    /// Every statement of the database.
    pub statements: Vec<StatementPoint>,
    /// Every user table of the database.
    pub tables: Vec<TablePoint>,
}

impl Baseline {
    /// The baseline of the statistics `statements` and `tables`, saved at `taken_at`.
    #[must_use]
    pub fn capture(
        name: &str,
        connection_id: &str,
        taken_at: Timestamp,
        statements: &Statements,
        tables: &[TableStats],
    ) -> Self {
        Self {
            name: name.to_owned(),
            connection_id: connection_id.to_owned(),
            database: statements.database.clone(),
            taken_at,
            stats_since: statements.since,
            statements: statements
                .statements
                .iter()
                .map(|statement| {
                    StatementPoint(statement.query_id, statement.calls, statement.total_ms)
                })
                .collect(),
            tables: tables
                .iter()
                .map(|table| {
                    TablePoint(
                        table.schema.clone(),
                        table.name.clone(),
                        table.estimated_rows,
                        table.bytes,
                        table.seq_scans,
                    )
                })
                .collect(),
        }
    }
}

/// The file of a baseline. It has the `version` key, which is always [`FileVersion`].
#[derive(Debug, Serialize, Deserialize)]
struct BaselineFile {
    #[serde(default)]
    version: FileVersion,
    #[serde(flatten)]
    baseline: Baseline,
}

/// Why a baseline cannot be saved or read.
#[derive(Debug)]
pub enum BaselineError {
    /// The name is blank.
    NameRequired,
    /// The name is longer than [`BASELINE_NAME_MAX`].
    NameTooLong,
    /// The name has a line break or another control character.
    NameControl,
    /// The folder is full. `names` are the baselines of this connection and database.
    Full {
        /// The names of the baselines of this connection and database, sorted.
        names: Vec<String>,
    },
    /// The file cannot be read or written, or it cannot be used.
    File(FileError),
}

impl fmt::Display for BaselineError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NameRequired => formatter.write_str("Name is required."),
            Self::NameTooLong => write!(
                formatter,
                "Name must be {} characters or fewer.",
                with_separators(BASELINE_NAME_MAX)
            ),
            Self::NameControl => {
                formatter.write_str("Name cannot contain a line break or a control character.")
            }
            Self::Full { names } if names.is_empty() => write!(
                formatter,
                "There are already {} baselines, the most that can be kept, and none of them is for this connection and database. An admin can remove one from the {FOLDER} folder of the data folder.",
                with_separators(MAX_BASELINES)
            ),
            Self::Full { names } => write!(
                formatter,
                "There are already {} baselines, the most that can be kept. Save under the name of one of this connection's baselines instead: {}.",
                with_separators(MAX_BASELINES),
                names
                    .iter()
                    .map(|name| format!("\"{name}\""))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::File(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for BaselineError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::File(error) => Some(error),
            Self::NameRequired | Self::NameTooLong | Self::NameControl | Self::Full { .. } => None,
        }
    }
}

impl From<FileError> for BaselineError {
    fn from(error: FileError) -> Self {
        Self::File(error)
    }
}

/// The baselines of one data directory. Clones share the lock of the folder, so a save that counts
/// the files and writes one cannot race with another save.
#[derive(Debug, Clone)]
pub struct Baselines {
    folder: Arc<PathBuf>,
    lock: Arc<Mutex<()>>,
}

impl Baselines {
    /// The baselines of the data directory `data_dir`. Nothing is read until the first call.
    pub fn new(data_dir: &Path) -> Self {
        Self {
            folder: Arc::new(data_dir.join(FOLDER)),
            lock: Arc::new(Mutex::new(())),
        }
    }

    /// Saves a baseline. A baseline with the same connection, database and name is replaced.
    ///
    /// # Errors
    /// [`BaselineError`] when the name is not valid, the folder is full, or the file cannot be
    /// written. A file of the same name that cannot be used is refused and kept.
    pub async fn save(&self, baseline: Baseline) -> Result<(), BaselineError> {
        check_baseline_name(&baseline.name)?;
        let folder = Arc::clone(&self.folder);
        self.run(move || write(&folder, baseline)).await
    }

    /// The baseline with this name, or `None` when there is none.
    ///
    /// # Errors
    /// [`BaselineError::File`] when the file exists and cannot be used.
    pub async fn load(
        &self,
        connection_id: &str,
        database: &str,
        name: &str,
    ) -> Result<Option<Baseline>, BaselineError> {
        let path = file_path(&self.folder, connection_id, database, name);
        self.run(move || match read_json_file::<BaselineFile>(&path) {
            Ok(file) => Ok(Some(file.baseline)),
            Err(FileError::Io { error, .. }) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        })
        .await
    }

    /// The names and times of the baselines of a connection and database, sorted by name.
    ///
    /// # Errors
    /// [`BaselineError::File`] when a file of the folder cannot be used.
    pub async fn list(
        &self,
        connection_id: &str,
        database: &str,
    ) -> Result<Vec<(String, Timestamp)>, BaselineError> {
        let folder = Arc::clone(&self.folder);
        let connection_id = connection_id.to_owned();
        let database = database.to_owned();
        self.run(move || {
            let mut listed: Vec<(String, Timestamp)> = read_all(&folder)?
                .into_iter()
                .filter(|baseline| {
                    baseline.connection_id == connection_id && baseline.database == database
                })
                .map(|baseline| (baseline.name, baseline.taken_at))
                .collect();
            listed.sort_by(|left, right| left.0.cmp(&right.0));
            Ok(listed)
        })
        .await
    }

    /// Runs `work` on a blocking thread while the lock of the folder is held.
    async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> Result<T, BaselineError> + Send + 'static,
    ) -> Result<T, BaselineError> {
        let stopped = BaselineError::File(FileError::Io {
            file: self.folder.to_string_lossy().into_owned(),
            error: std::io::Error::new(
                ErrorKind::Interrupted,
                "the operation was stopped by a shutdown",
            ),
        });
        run_locked(Arc::clone(&self.lock), work)
            .await
            .unwrap_or(Err(stopped))
    }
}

/// Checks a name of a baseline: not blank, at most [`BASELINE_NAME_MAX`] characters, and no line
/// break or control character. A line break in a name would split the text of a status line.
///
/// # Errors
/// [`BaselineError::NameRequired`], [`BaselineError::NameTooLong`] or
/// [`BaselineError::NameControl`].
fn check_baseline_name(name: &str) -> Result<(), BaselineError> {
    check_name(name, BASELINE_NAME_MAX).map_err(|error| match error {
        NameError::Blank => BaselineError::NameRequired,
        NameError::TooLong => BaselineError::NameTooLong,
    })?;
    // The line and the paragraph separator of Unicode are line breaks, but not control characters.
    if name
        .chars()
        .any(|character| character.is_control() || matches!(character, '\u{2028}' | '\u{2029}'))
    {
        return Err(BaselineError::NameControl);
    }
    Ok(())
}

/// Writes a baseline. A new file is refused when the folder is full. A file of the same name is
/// read first, so one that cannot be used is never replaced.
fn write(folder: &Path, baseline: Baseline) -> Result<(), BaselineError> {
    let path = file_path(
        folder,
        &baseline.connection_id,
        &baseline.database,
        &baseline.name,
    );
    match read_json_file::<BaselineFile>(&path) {
        Ok(_) => {}
        Err(FileError::Io { error, .. }) if error.kind() == ErrorKind::NotFound => {
            if count_files(folder)? >= MAX_BASELINES {
                let mut names: Vec<String> = read_all(folder)?
                    .into_iter()
                    .filter(|other| {
                        other.connection_id == baseline.connection_id
                            && other.database == baseline.database
                    })
                    .map(|other| other.name)
                    .collect();
                names.sort();
                return Err(BaselineError::Full { names });
            }
        }
        Err(error) => return Err(error.into()),
    }
    write_json_file(
        &path,
        &BaselineFile {
            version: FileVersion,
            baseline,
        },
    )?;
    Ok(())
}

/// The number of baseline files in the folder. A folder that does not exist has none.
fn count_files(folder: &Path) -> Result<usize, BaselineError> {
    Ok(json_paths(folder)?.len())
}

/// Every baseline of the folder.
fn read_all(folder: &Path) -> Result<Vec<Baseline>, BaselineError> {
    json_paths(folder)?
        .iter()
        .map(|path| Ok(read_json_file::<BaselineFile>(path)?.baseline))
        .collect()
}

/// The paths of the JSON files of the folder. A folder that does not exist has none.
fn json_paths(folder: &Path) -> Result<Vec<PathBuf>, BaselineError> {
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(BaselineError::File(FileError::Io {
                file: folder.to_string_lossy().into_owned(),
                error,
            }));
        }
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            BaselineError::File(FileError::Io {
                file: folder.to_string_lossy().into_owned(),
                error,
            })
        })?;
        let path = entry.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            paths.push(path);
        }
    }
    Ok(paths)
}

/// The path of the file of a baseline: the first 32 hex characters of the SHA-256 of its connection,
/// database and name. Each part is written with its length in front, so two different triples never
/// give the same text.
fn file_path(folder: &Path, connection_id: &str, database: &str, name: &str) -> PathBuf {
    let mut text = String::new();
    for part in [connection_id, database, name] {
        let _ = write!(text, "{}:{part}", part.len());
    }
    let digest = Sha256::digest(text.as_bytes());
    let mut hex = String::with_capacity(32);
    for byte in &digest[..16] {
        let _ = write!(hex, "{byte:02x}");
    }
    folder.join(format!("{hex}.json"))
}

/// What changed in the statements and tables since a baseline. Built by [`compare`].
#[derive(Debug, Clone, PartialEq)]
pub struct Comparison {
    /// When the baseline was saved.
    pub taken_at: Timestamp,
    /// Whether PostgreSQL counts from zero again since the baseline.
    pub reset: Reset,
    /// The calls since the baseline, of every statement.
    pub calls: i64,
    /// The time since the baseline, in milliseconds, of every statement.
    pub total_ms: f64,
    /// The statements that became slower, the one that cost the most time first.
    pub slower: Vec<Change>,
    /// The statements that became faster, the one that saved the most time first.
    pub faster: Vec<Change>,
    /// The statements that the baseline does not have, the most total time first.
    pub new: Vec<Change>,
    /// The statements that were compared and did not change enough to be listed.
    pub unchanged: usize,
    /// The tables that grew or shrank, and the new and dropped tables, by schema and name.
    pub tables: Vec<TableChange>,
    /// The tables that are in both and did not change enough to be listed.
    pub unchanged_tables: usize,
}

/// Whether PostgreSQL counts from zero again since the baseline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reset {
    /// The counters went on.
    No,
    /// All statistics were reset at this time. Only the time after it counts.
    On(Timestamp),
    /// The counters of this many statements are smaller than in the baseline, so they started again
    /// at zero. PostgreSQL does that to a statement that it dropped to make room for others, and
    /// that ran again later.
    Statements(usize),
}

/// One statement that changed, or is new.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    /// The query id.
    pub query_id: i64,
    /// The text of the statement.
    pub sql: String,
    /// The calls since the baseline.
    pub calls: i64,
    /// The mean time in the baseline, or `None` for a new statement.
    pub before_ms: Option<f64>,
    /// The mean time since the baseline, in milliseconds.
    pub mean_ms: f64,
    /// The time that the statement cost (positive) or saved (negative) compared with the mean in
    /// the baseline, in milliseconds. For a new statement, its total time.
    pub extra_ms: f64,
}

/// One table that changed size, or is new or dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableChange {
    /// The schema.
    pub schema: String,
    /// The name.
    pub name: String,
    /// The size in the baseline, or `None` for a new table.
    pub before_bytes: Option<i64>,
    /// The size now, or `None` for a dropped table.
    pub now_bytes: Option<i64>,
    /// The change of the estimated rows, when both are known and differ.
    pub rows_change: Option<i64>,
    /// The sequential scans since the baseline.
    pub full_reads: i64,
}

/// The difference between a baseline and the statistics of now.
///
/// A statement whose counters started again at zero after the baseline is compared with its numbers
/// of now alone. A statement with no calls since the baseline is unchanged. A statement is slower or
/// faster when it had at least [`MIN_CALLS_SINCE`] calls since, and its mean differs by
/// [`MEAN_FACTOR`] or more and by at least [`MEAN_DIFFERENCE_MS`].
#[must_use]
pub fn compare(baseline: &Baseline, now: &Statements, tables: &[TableStats]) -> Comparison {
    let before: HashMap<i64, &StatementPoint> = baseline
        .statements
        .iter()
        .map(|point| (point.0, point))
        .collect();
    let reset = reset_of(baseline, &before, now);
    let mut comparison = Comparison {
        taken_at: baseline.taken_at,
        reset,
        calls: 0,
        total_ms: 0.0,
        slower: Vec::new(),
        faster: Vec::new(),
        new: Vec::new(),
        unchanged: 0,
        tables: Vec::new(),
        unchanged_tables: 0,
    };
    for statement in &now.statements {
        let Some(point) = before.get(&statement.query_id) else {
            comparison.calls += statement.calls;
            comparison.total_ms += statement.total_ms;
            comparison
                .new
                .push(change(statement, None, statement.calls, statement.total_ms));
            continue;
        };
        let from_zero = matches!(reset, Reset::On(_)) || is_smaller(statement, point);
        let (calls, total_ms) = if from_zero {
            (statement.calls, statement.total_ms)
        } else {
            (statement.calls - point.1, statement.total_ms - point.2)
        };
        if calls == 0 {
            comparison.unchanged += 1;
            continue;
        }
        comparison.calls += calls;
        comparison.total_ms += total_ms;
        // A statement of the baseline without calls has no mean to compare.
        if point.1 == 0 {
            comparison.unchanged += 1;
            continue;
        }
        let before_ms = point.2 / point.1 as f64;
        let mean_ms = total_ms / calls as f64;
        let difference = mean_ms - before_ms;
        let slower = calls >= MIN_CALLS_SINCE
            && mean_ms >= MEAN_FACTOR * before_ms
            && difference >= MEAN_DIFFERENCE_MS;
        let faster = calls >= MIN_CALLS_SINCE
            && before_ms >= MEAN_FACTOR * mean_ms
            && -difference >= MEAN_DIFFERENCE_MS;
        if slower {
            comparison
                .slower
                .push(change(statement, Some(before_ms), calls, total_ms));
        } else if faster {
            comparison
                .faster
                .push(change(statement, Some(before_ms), calls, total_ms));
        } else {
            comparison.unchanged += 1;
        }
    }
    comparison.slower.sort_by(|left, right| {
        right
            .extra_ms
            .total_cmp(&left.extra_ms)
            .then(left.query_id.cmp(&right.query_id))
    });
    comparison.faster.sort_by(|left, right| {
        left.extra_ms
            .total_cmp(&right.extra_ms)
            .then(left.query_id.cmp(&right.query_id))
    });
    comparison.new.sort_by(|left, right| {
        right
            .extra_ms
            .total_cmp(&left.extra_ms)
            .then(left.query_id.cmp(&right.query_id))
    });
    compare_tables(baseline, tables, &mut comparison);
    comparison
}

/// Whether the counters of a statement are smaller than in the baseline, so that they started again
/// at zero.
fn is_smaller(statement: &Statement, point: &StatementPoint) -> bool {
    statement.calls < point.1 || point.2 - statement.total_ms >= ROUNDING_MS
}

/// What PostgreSQL counts from zero again since the baseline.
fn reset_of(
    baseline: &Baseline,
    before: &HashMap<i64, &StatementPoint>,
    now: &Statements,
) -> Reset {
    if let (Some(then), Some(since)) = (baseline.stats_since, now.since)
        && since > then
    {
        return Reset::On(since);
    }
    let smaller = now
        .statements
        .iter()
        .filter(|statement| {
            before
                .get(&statement.query_id)
                .is_some_and(|point| is_smaller(statement, point))
        })
        .count();
    if smaller == 0 {
        Reset::No
    } else {
        Reset::Statements(smaller)
    }
}

/// One change of a statement, with the time that it cost or saved.
fn change(statement: &Statement, before_ms: Option<f64>, calls: i64, total_ms: f64) -> Change {
    let mean_ms = total_ms / calls as f64;
    let extra_ms = match before_ms {
        Some(before_ms) => (mean_ms - before_ms) * calls as f64,
        None => total_ms,
    };
    Change {
        query_id: statement.query_id,
        sql: statement.sql.clone(),
        calls,
        before_ms,
        mean_ms,
        extra_ms,
    }
}

/// Adds the tables that changed to the comparison, and counts the others.
fn compare_tables(baseline: &Baseline, tables: &[TableStats], comparison: &mut Comparison) {
    let before: HashMap<(&str, &str), &TablePoint> = baseline
        .tables
        .iter()
        .map(|point| ((point.0.as_str(), point.1.as_str()), point))
        .collect();
    let mut seen: HashSet<(&str, &str)> = HashSet::with_capacity(tables.len());
    for table in tables {
        let key = (table.schema.as_str(), table.name.as_str());
        seen.insert(key);
        let Some(point) = before.get(&key) else {
            comparison.tables.push(TableChange {
                schema: table.schema.clone(),
                name: table.name.clone(),
                before_bytes: None,
                now_bytes: Some(table.bytes),
                rows_change: None,
                full_reads: table.seq_scans,
            });
            continue;
        };
        let difference = table.bytes - point.3;
        // The change is at least a tenth of the size in the baseline.
        let changed = difference.abs() >= SIZE_BYTES && difference.abs() * SIZE_SHARE >= point.3;
        if !changed {
            comparison.unchanged_tables += 1;
            continue;
        }
        let rows_change = match (point.2, table.estimated_rows) {
            (Some(then), Some(now)) if then != now => Some(now - then),
            _ => None,
        };
        // A counter that is smaller than before was reset, so it counts from zero.
        let full_reads = if table.seq_scans < point.4 {
            table.seq_scans
        } else {
            table.seq_scans - point.4
        };
        comparison.tables.push(TableChange {
            schema: table.schema.clone(),
            name: table.name.clone(),
            before_bytes: Some(point.3),
            now_bytes: Some(table.bytes),
            rows_change,
            full_reads,
        });
    }
    for point in &baseline.tables {
        if !seen.contains(&(point.0.as_str(), point.1.as_str())) {
            comparison.tables.push(TableChange {
                schema: point.0.clone(),
                name: point.1.clone(),
                before_bytes: Some(point.3),
                now_bytes: None,
                rows_change: None,
                full_reads: 0,
            });
        }
    }
    comparison
        .tables
        .sort_by(|left, right| (&left.schema, &left.name).cmp(&(&right.schema, &right.name)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::query_stats::{Statement, Statements, TableStats};
    use crate::saved::test_support::scratch;

    fn time(text: &str) -> Timestamp {
        text.parse().expect("a time")
    }

    fn statement(query_id: i64, calls: i64, total_ms: f64) -> Statement {
        Statement {
            query_id,
            sql: format!("SELECT {query_id}"),
            calls,
            total_ms,
            mean_ms: total_ms / calls as f64,
            max_ms: total_ms,
            spread_ms: 0.0,
            rows: calls,
            is_select: true,
        }
    }

    fn table(
        schema: &str,
        name: &str,
        rows: Option<i64>,
        bytes: i64,
        seq_scans: i64,
    ) -> TableStats {
        TableStats {
            schema: schema.to_owned(),
            name: name.to_owned(),
            estimated_rows: rows,
            bytes,
            seq_scans,
        }
    }

    fn stats(since: Option<&str>, statements: Vec<Statement>) -> Statements {
        Statements {
            database: "shop".to_owned(),
            statements,
            hidden: 0,
            since: since.map(time),
        }
    }

    fn point(query_id: i64, calls: i64, total_ms: f64) -> StatementPoint {
        StatementPoint(query_id, calls, total_ms)
    }

    #[test]
    fn a_comparison_names_what_became_slower_faster_new_and_what_changed_in_size() {
        let baseline = Baseline {
            name: "before".to_owned(),
            connection_id: "c1".to_owned(),
            database: "shop".to_owned(),
            taken_at: time("2026-12-20T10:15:00.000Z"),
            stats_since: Some(time("2026-12-01T00:00:00.000Z")),
            statements: vec![
                point(1, 10, 100.0),   // mean 10 ms
                point(2, 10, 500.0),   // mean 50 ms
                point(3, 10, 10.0),    // mean 1 ms
                point(6, 100, 1000.0), // mean 10 ms
                point(7, 4, 40.0),     // dropped from the statistics: not listed
            ],
            tables: vec![
                TablePoint("public".into(), "sized".into(), Some(1_000), 10 * MB, 100),
                TablePoint("public".into(), "small".into(), Some(10), 100_000, 1),
                TablePoint("public".into(), "gone".into(), None, 3 * MB, 0),
            ],
        };
        let now = stats(
            Some("2026-12-01T00:00:00.000Z"),
            vec![
                statement(1, 30, 700.0),   // 20 calls since, mean 30 ms
                statement(2, 20, 600.0),   // 10 calls since, mean 10 ms
                statement(3, 20, 20.0),    // 10 calls since, mean 1 ms
                statement(4, 3, 9.0),      // new
                statement(6, 106, 1240.0), // 6 calls since, mean 40 ms
            ],
        );
        let tables = vec![
            table("public", "sized", Some(5_000), 12 * MB, 220),
            table("public", "small", Some(10), 150_000, 1),
            table("public", "new_one", None, 2 * MB, 4),
        ];
        let comparison = compare(&baseline, &now, &tables);

        assert_eq!(comparison.reset, Reset::No);
        assert_eq!(comparison.calls, 20 + 10 + 10 + 3 + 6);
        assert!((comparison.total_ms - (600.0 + 100.0 + 10.0 + 9.0 + 240.0)).abs() < 1e-9);
        assert_eq!(comparison.slower.len(), 2);
        assert_eq!(comparison.slower[0].query_id, 1);
        assert!((comparison.slower[0].extra_ms - 400.0).abs() < 1e-9);
        assert_eq!(comparison.slower[1].query_id, 6);
        assert!((comparison.slower[1].extra_ms - 180.0).abs() < 1e-9);
        assert_eq!(comparison.faster.len(), 1);
        assert_eq!(comparison.faster[0].query_id, 2);
        assert!((comparison.faster[0].extra_ms + 400.0).abs() < 1e-9);
        assert_eq!(comparison.new.len(), 1);
        assert_eq!(comparison.new[0].query_id, 4);
        assert_eq!(comparison.new[0].before_ms, None);
        assert_eq!(comparison.unchanged, 1);

        let names: Vec<&str> = comparison
            .tables
            .iter()
            .map(|table| table.name.as_str())
            .collect();
        assert_eq!(names, ["gone", "new_one", "sized"]);
        let sized = comparison
            .tables
            .iter()
            .find(|table| table.name == "sized")
            .expect("listed");
        assert_eq!(sized.rows_change, Some(4_000));
        assert_eq!(sized.full_reads, 120);
        assert_eq!(comparison.unchanged_tables, 1);
    }

    #[test]
    fn statistics_reset_after_the_baseline_count_from_the_reset_on() {
        let baseline = Baseline {
            name: "b".to_owned(),
            connection_id: "c1".to_owned(),
            database: "shop".to_owned(),
            taken_at: time("2026-12-20T10:15:00.000Z"),
            stats_since: Some(time("2026-12-01T00:00:00.000Z")),
            statements: vec![point(1, 100, 1000.0), point(2, 10, 100.0)],
            tables: Vec::new(),
        };
        let reset = stats(
            Some("2026-12-22T09:00:00.000Z"),
            vec![statement(1, 20, 400.0), statement(2, 15, 450.0)],
        );
        let comparison = compare(&baseline, &reset, &[]);
        assert_eq!(
            comparison.reset,
            Reset::On(time("2026-12-22T09:00:00.000Z"))
        );
        // Only the numbers of now count, also when a statement ran more often than before the
        // baseline: 15 calls with a mean of 30 ms, and 20 calls with a mean of 20 ms.
        assert_eq!(comparison.calls, 35);
        let slower: Vec<(i64, i64)> = comparison
            .slower
            .iter()
            .map(|change| (change.query_id, change.calls))
            .collect();
        assert_eq!(slower, [(2, 15), (1, 20)]);
    }

    #[test]
    fn a_statement_that_was_dropped_and_ran_again_counts_from_zero() {
        let since = Some("2026-12-01T00:00:00.000Z");
        let baseline = Baseline {
            name: "b".to_owned(),
            connection_id: "c1".to_owned(),
            database: "shop".to_owned(),
            taken_at: time("2026-12-20T10:15:00.000Z"),
            stats_since: since.map(time),
            statements: vec![point(1, 100, 1000.0), point(2, 10, 100.0)],
            tables: Vec::new(),
        };
        let now = stats(
            since,
            vec![statement(1, 20, 400.0), statement(2, 15, 150.0)],
        );
        let comparison = compare(&baseline, &now, &[]);
        assert_eq!(comparison.reset, Reset::Statements(1));
        // All 20 calls of the first statement, and the 5 calls since of the second one.
        assert_eq!(comparison.calls, 25);
        assert_eq!(comparison.slower.len(), 1);
        assert_eq!(comparison.slower[0].calls, 20);
    }

    #[test]
    fn the_last_digits_of_a_total_time_are_no_difference() {
        let since = Some("2026-12-01T00:00:00.000Z");
        let baseline = Baseline {
            name: "b".to_owned(),
            connection_id: "c1".to_owned(),
            database: "shop".to_owned(),
            taken_at: time("2026-12-20T10:15:00.000Z"),
            stats_since: since.map(time),
            statements: vec![point(1, 10, 0.1 + 0.2)],
            tables: Vec::new(),
        };
        let comparison = compare(&baseline, &stats(since, vec![statement(1, 10, 0.3)]), &[]);
        assert_eq!(comparison.reset, Reset::No);
        assert_eq!((comparison.calls, comparison.unchanged), (0, 1));
        assert!(comparison.total_ms.abs() < f64::EPSILON);
    }

    #[test]
    fn a_statement_with_too_few_calls_or_a_small_difference_is_unchanged() {
        let baseline = Baseline {
            name: "b".to_owned(),
            connection_id: "c1".to_owned(),
            database: "shop".to_owned(),
            taken_at: time("2026-12-20T10:15:00.000Z"),
            stats_since: None,
            statements: vec![point(1, 10, 10.0), point(2, 10, 1.0)],
            tables: Vec::new(),
        };
        // Four calls since, a mean of 10 ms against 1 ms: too few calls.
        let few = stats(None, vec![statement(1, 14, 50.0)]);
        assert!(compare(&baseline, &few, &[]).slower.is_empty());
        // Ten calls since, a mean of 0.2 ms against 0.1 ms: twice as slow, but by less than 0.5 ms.
        let small = stats(None, vec![statement(2, 20, 3.0)]);
        assert!(compare(&baseline, &small, &[]).slower.is_empty());
    }

    #[test]
    fn a_table_changes_only_by_a_tenth_and_a_megabyte() {
        let baseline = Baseline {
            name: "b".to_owned(),
            connection_id: "c1".to_owned(),
            database: "shop".to_owned(),
            taken_at: time("2026-12-20T10:15:00.000Z"),
            stats_since: None,
            statements: Vec::new(),
            tables: vec![TablePoint("public".into(), "big".into(), None, 100 * MB, 0)],
        };
        // Ten per cent and more than one megabyte: listed.
        let grown = vec![table("public", "big", None, 110 * MB, 0)];
        assert_eq!(
            compare(&baseline, &stats(None, Vec::new()), &grown)
                .tables
                .len(),
            1
        );
        // One megabyte, but less than ten per cent of 100 MB: not listed.
        // A table of 100 kB that doubles is not listed either, because it is less than one megabyte.
        let steady = vec![
            table("public", "big", None, 101 * MB, 0),
            table("public", "tiny", None, 200_000, 0),
        ];
        let baseline = Baseline {
            tables: vec![
                TablePoint("public".into(), "big".into(), None, 100 * MB, 0),
                TablePoint("public".into(), "tiny".into(), None, 100_000, 0),
            ],
            ..baseline
        };
        assert!(
            compare(&baseline, &stats(None, Vec::new()), &steady)
                .tables
                .is_empty()
        );
    }

    const MB: i64 = 1024 * 1024;

    #[test]
    fn the_file_name_is_a_hash_of_length_prefixed_parts() {
        let folder = Path::new("/data/baselines");
        let first = file_path(folder, "c1", "shop", "before");
        assert_eq!(first, file_path(folder, "c1", "shop", "before"));
        // Without the lengths in front, these two triples would give the same text.
        assert_ne!(
            file_path(folder, "ab", "c", "d"),
            file_path(folder, "a", "bc", "d")
        );
        let name = first
            .file_name()
            .expect("a name")
            .to_string_lossy()
            .into_owned();
        assert_eq!(name.len(), 32 + ".json".len());
        assert!(name.ends_with(".json"));
    }

    #[test]
    fn a_name_is_not_blank_not_long_and_has_no_line_break() {
        assert!(matches!(
            check_baseline_name("  "),
            Err(BaselineError::NameRequired)
        ));
        assert!(matches!(
            check_baseline_name(&"n".repeat(81)),
            Err(BaselineError::NameTooLong)
        ));
        assert!(matches!(
            check_baseline_name("before\nthe index"),
            Err(BaselineError::NameControl)
        ));
        assert!(check_baseline_name(&"n".repeat(80)).is_ok());
    }

    fn sample(name: &str, connection_id: &str) -> Baseline {
        Baseline {
            name: name.to_owned(),
            connection_id: connection_id.to_owned(),
            database: "shop".to_owned(),
            taken_at: time("2026-12-20T10:15:00.000Z"),
            stats_since: Some(time("2026-12-01T00:00:00.000Z")),
            statements: vec![point(1, 2, 3.5)],
            tables: vec![TablePoint(
                "public".into(),
                "orders".into(),
                Some(7),
                8192,
                1,
            )],
        }
    }

    #[tokio::test]
    async fn a_baseline_is_saved_loaded_listed_and_replaced_by_its_name() {
        let dir = scratch("baselines", "round_trip");
        let baselines = Baselines::new(&dir);
        baselines.save(sample("before", "c1")).await.expect("saved");
        baselines.save(sample("after", "c1")).await.expect("saved");
        baselines.save(sample("other", "c2")).await.expect("saved");

        let loaded = baselines
            .load("c1", "shop", "before")
            .await
            .expect("read")
            .expect("found");
        assert_eq!(loaded, sample("before", "c1"));
        assert_eq!(
            baselines.load("c1", "shop", "missing").await.expect("read"),
            None
        );

        let listed = baselines.list("c1", "shop").await.expect("listed");
        let names: Vec<&str> = listed.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["after", "before"]);

        let mut replaced = sample("before", "c1");
        replaced.taken_at = time("2026-12-21T10:15:00.000Z");
        baselines.save(replaced.clone()).await.expect("replaced");
        assert_eq!(baselines.list("c1", "shop").await.expect("listed").len(), 2);
        assert_eq!(
            baselines.load("c1", "shop", "before").await.expect("read"),
            Some(replaced)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn only_the_user_of_the_server_can_read_a_baseline() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("baselines", "owner");
        let baselines = Baselines::new(&dir);
        baselines.save(sample("before", "c1")).await.expect("saved");
        let mode = |path: &Path| {
            let metadata = std::fs::metadata(path).expect("it exists");
            metadata.permissions().mode() & 0o777
        };
        let folder = dir.join(FOLDER);
        assert_eq!(mode(&folder), 0o700);
        assert_eq!(mode(&file_path(&folder, "c1", "shop", "before")), 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_file_that_cannot_be_used_is_refused_and_kept() {
        let dir = scratch("baselines", "refused");
        let baselines = Baselines::new(&dir);
        std::fs::create_dir_all(dir.join(FOLDER)).expect("the folder");
        let path = file_path(&dir.join(FOLDER), "c1", "shop", "before");
        std::fs::write(&path, "{ not json").expect("written");

        assert!(matches!(
            baselines.save(sample("before", "c1")).await,
            Err(BaselineError::File(_))
        ));
        assert!(matches!(
            baselines.load("c1", "shop", "before").await,
            Err(BaselineError::File(_))
        ));
        assert_eq!(std::fs::read_to_string(&path).expect("kept"), "{ not json");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_folder_keeps_fifty_baselines_and_names_those_of_the_connection() {
        let dir = scratch("baselines", "limit");
        let baselines = Baselines::new(&dir);
        for index in 0..MAX_BASELINES {
            let connection = if index < 3 { "c1" } else { "c2" };
            baselines
                .save(sample(&format!("b{index:02}"), connection))
                .await
                .expect("saved");
        }
        // Replacing one of them is not a new file.
        baselines.save(sample("b00", "c1")).await.expect("replaced");

        match baselines.save(sample("extra", "c1")).await {
            Err(BaselineError::Full { names }) => assert_eq!(names, ["b00", "b01", "b02"]),
            other => panic!("expected a full folder, got {other:?}"),
        }
        match baselines.save(sample("extra", "c3")).await {
            Err(BaselineError::Full { names }) => assert!(names.is_empty()),
            other => panic!("expected a full folder, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
