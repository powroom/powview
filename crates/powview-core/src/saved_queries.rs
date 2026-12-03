//! Saved SQL queries.
//!
//! Port of `src/server/saved-queries.server.ts`. A saved query belongs to one
//! connection or to every connection (`connectionId: null`), optionally notes
//! the database it was written for, and keeps an SQL text of up to 1 MB. All
//! queries live in `saved-queries.json` in the data directory:
//!
//! ```json
//! { "version": 1, "queries": [ { "id": "...", "name": "...", ... } ] }
//! ```
//!
//! A missing or blank file is an empty list. A file that cannot be parsed is
//! reported and never overwritten, so a typo cannot wipe the saved queries.
//! The text is read and decoded like `Bun.file(...).text()` (invalid UTF-8
//! becomes replacement characters) and parsed by [`parse_file`]; writes go
//! through the shared atomic [`crate::json_file::write_json_file`].
//!
//! The functions that end in `_in` take an explicit data directory; the
//! wrappers without the suffix resolve [`crate::dirs::data_dir()`], like the
//! reference's `dataDir()`. Reads see the file as it is on disk (the reference
//! caches nothing either). Writes are serialized through one process-wide
//! mutex, matching the reference's promise chain, so two quick saves cannot
//! lose each other's change.
//!
//! Ids are 8 lower-case hex characters, the same shape as
//! `crypto.randomUUID().slice(0, 8)` in the reference. Timestamps are ISO 8601
//! UTC with milliseconds, the format `Date.prototype.toISOString` writes.
//!
//! Accepted divergences, all only reachable by hand-editing the file: unknown
//! keys are dropped when the file is rewritten (typed parse, like
//! `connections.json`), and a record that does not match the shape is reported
//! as an unexpected format instead of failing later with a JavaScript type
//! error.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use chrono::SecondsFormat;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::dirs;
use crate::json_file::{self, FileError};
use crate::text::{javascript_length, javascript_trim};

/// Longest saved-query name, counted in JavaScript string units.
pub const SAVED_QUERY_NAME_MAX: usize = 120;

/// Longest saved SQL text, counted in JavaScript string units (1 MB).
pub const SAVED_QUERY_SQL_MAX: usize = 1_000_000;

/// Message for an id that no saved query uses.
const SAVED_QUERY_NOT_FOUND: &str = "Saved query not found.";

/// The file that holds the queries.
const SAVED_QUERIES_FILE: &str = "saved-queries.json";

/// A saved query, like `SavedQuery` in `src/lib/types.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedQuery {
    /// Eight lower-case hex characters.
    pub id: String,
    /// Trimmed, 1-120 JavaScript characters.
    pub name: String,
    /// The SQL text, up to 1 MB.
    pub sql: String,
    /// The connection the query belongs to; `null` means every connection.
    pub connection_id: Option<String>,
    /// The database the query was written for, or `null`.
    pub database: Option<String>,
    /// ISO 8601 creation time.
    pub created_at: String,
    /// ISO 8601 time of the last change.
    pub updated_at: String,
}

/// The `createSavedQuery` request, like `SavedQueryCreate` in the reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedQueryCreate {
    /// The name to store; trimmed and checked.
    pub name: String,
    /// The SQL text; checked against [`SAVED_QUERY_SQL_MAX`].
    pub sql: String,
    /// The connection, or `null` for every connection.
    #[serde(default)]
    pub connection_id: Option<String>,
    /// The database, or `null`.
    #[serde(default)]
    pub database: Option<String>,
}

/// A partial update of a saved query, like `SavedQueryPatch`.
///
/// An absent field keeps its value. `connectionId` and `database` are double
/// options because `null` is a value (clear the scope) while an absent field
/// means "keep".
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedQueryPatch {
    /// The new name, or absent to keep it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The new SQL text, or absent to keep it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sql: Option<String>,
    /// `null` clears the scope, a string sets it, absent keeps it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub connection_id: Option<Option<String>>,
    /// `null` clears the database, a string sets it, absent keeps it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub database: Option<Option<String>>,
}

/// The `listSavedQueries` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListSavedQueriesRequest {
    /// The connection whose queries are wanted.
    pub connection_id: String,
}

/// The `updateSavedQuery` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateSavedQueryRequest {
    /// The query to change.
    pub id: String,
    /// The fields to change.
    pub patch: SavedQueryPatch,
}

/// The `deleteSavedQuery` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteSavedQueryRequest {
    /// The query to delete.
    pub id: String,
}

/// A saved-query operation failed.
#[derive(Debug)]
pub enum SavedQueryError {
    /// The name is empty after trimming.
    NameRequired,
    /// The name is longer than [`SAVED_QUERY_NAME_MAX`].
    NameTooLong,
    /// The SQL text is longer than [`SAVED_QUERY_SQL_MAX`].
    SqlTooLong,
    /// No saved query has the requested id.
    NotFound,
    /// `saved-queries.json` is not valid JSON.
    NotJson,
    /// `saved-queries.json` does not have the expected shape.
    UnexpectedFormat,
    /// The file could not be read or written.
    File(FileError),
    /// The operating system did not provide random bytes for a new id.
    Random(getrandom::Error),
}

impl std::fmt::Display for SavedQueryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NameRequired => formatter.write_str("Name is required."),
            Self::NameTooLong => write!(
                formatter,
                "Name must be {SAVED_QUERY_NAME_MAX} characters or fewer."
            ),
            Self::SqlTooLong => formatter.write_str("SQL is too long (max 1 MB)."),
            Self::NotFound => formatter.write_str(SAVED_QUERY_NOT_FOUND),
            Self::NotJson => write!(
                formatter,
                "{SAVED_QUERIES_FILE} is not valid JSON. Fix or remove the file."
            ),
            Self::UnexpectedFormat => write!(
                formatter,
                "{SAVED_QUERIES_FILE} has an unexpected format. Fix or remove the file."
            ),
            Self::File(error) => error.fmt(formatter),
            Self::Random(error) => write!(formatter, "could not generate random bytes: {error}"),
        }
    }
}

impl std::error::Error for SavedQueryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::File(error) => Some(error),
            Self::Random(error) => Some(error),
            Self::NameRequired
            | Self::NameTooLong
            | Self::SqlTooLong
            | Self::NotFound
            | Self::NotJson
            | Self::UnexpectedFormat => None,
        }
    }
}

/// The on-disk file: a version marker the reference always writes as 1 and
/// never validates on read, plus the queries.
#[derive(Serialize)]
struct SavedQueryFile<'a> {
    version: u8,
    queries: &'a [SavedQuery],
}

/// Trims and checks a name, like `cleanName`.
///
/// # Errors
/// [`SavedQueryError::NameRequired`] for a blank name and
/// [`SavedQueryError::NameTooLong`] above [`SAVED_QUERY_NAME_MAX`].
pub fn clean_name(name: &str) -> Result<String, SavedQueryError> {
    let trimmed = javascript_trim(name);
    if trimmed.is_empty() {
        return Err(SavedQueryError::NameRequired);
    }
    if javascript_length(trimmed) > SAVED_QUERY_NAME_MAX {
        return Err(SavedQueryError::NameTooLong);
    }
    Ok(trimmed.to_owned())
}

/// Checks an SQL text, like `checkSql`.
///
/// # Errors
/// [`SavedQueryError::SqlTooLong`] above [`SAVED_QUERY_SQL_MAX`].
pub fn check_sql(sql: &str) -> Result<String, SavedQueryError> {
    if javascript_length(sql) > SAVED_QUERY_SQL_MAX {
        return Err(SavedQueryError::SqlTooLong);
    }
    Ok(sql.to_owned())
}

/// A query is listed for a connection when it belongs to it or to every
/// connection, like `isVisibleFor`.
pub fn is_visible_for(query: &SavedQuery, connection_id: &str) -> bool {
    query.connection_id.is_none() || query.connection_id.as_deref() == Some(connection_id)
}

/// Newest update first, then by id, like `sortNewestFirst`. Returns a new list.
pub fn sort_newest_first(queries: &[SavedQuery]) -> Vec<SavedQuery> {
    let mut sorted = queries.to_vec();
    sorted.sort_by(newest_first);
    sorted
}

/// The queries visible for a connection, newest update first, like
/// `visibleQueries`.
pub fn visible_queries(queries: &[SavedQuery], connection_id: &str) -> Vec<SavedQuery> {
    let mut visible: Vec<SavedQuery> = queries
        .iter()
        .filter(|query| is_visible_for(query, connection_id))
        .cloned()
        .collect();
    visible.sort_by(newest_first);
    visible
}

/// Builds a new record from validated input, like `newQueryRecord`.
///
/// # Errors
/// The name and SQL checks of [`clean_name`] and [`check_sql`].
pub fn new_query_record(
    input: &SavedQueryCreate,
    id: String,
    now: String,
) -> Result<SavedQuery, SavedQueryError> {
    Ok(SavedQuery {
        id,
        name: clean_name(&input.name)?,
        sql: check_sql(&input.sql)?,
        connection_id: input.connection_id.clone().filter(|id| !id.is_empty()),
        database: clean_database(input.database.as_deref()),
        created_at: now.clone(),
        updated_at: now,
    })
}

/// Returns the query with the patch applied, like `applyPatch`.
///
/// Fields left absent keep their value; `connectionId: null` and
/// `database: null` clear the scope; an empty `connectionId` clears it too.
/// `updatedAt` becomes `now`, `createdAt` is unchanged.
///
/// # Errors
/// The name and SQL checks of [`clean_name`] and [`check_sql`].
pub fn apply_patch(
    query: &SavedQuery,
    patch: &SavedQueryPatch,
    now: String,
) -> Result<SavedQuery, SavedQueryError> {
    let name = match &patch.name {
        Some(name) => clean_name(name)?,
        None => query.name.clone(),
    };
    let sql = match &patch.sql {
        Some(sql) => check_sql(sql)?,
        None => query.sql.clone(),
    };
    let connection_id = match &patch.connection_id {
        Some(connection_id) => connection_id.clone().filter(|id| !id.is_empty()),
        None => query.connection_id.clone(),
    };
    let database = match &patch.database {
        Some(database) => clean_database(database.as_deref()),
        None => query.database.clone(),
    };
    Ok(SavedQuery {
        name,
        sql,
        connection_id,
        database,
        updated_at: now,
        ..query.clone()
    })
}

/// A new id that is not used by any query yet, like `newId`.
///
/// The id is 8 lower-case hex characters: the first 8 characters of a random
/// UUID, which is what the reference takes.
///
/// # Errors
/// The system random source failed.
pub fn new_id(taken: &HashSet<String>) -> Result<String, getrandom::Error> {
    loop {
        let mut bytes = [0_u8; 4];
        getrandom::fill(&mut bytes)?;
        let mut id = String::with_capacity(8);
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for byte in bytes {
            id.push(HEX[usize::from(byte >> 4)] as char);
            id.push(HEX[usize::from(byte & 0x0f)] as char);
        }
        if !taken.contains(&id) {
            return Ok(id);
        }
    }
}

/// Reads file contents, like `parseFile`.
///
/// A missing or blank text is an empty list. A file that cannot be parsed
/// throws instead of being treated as empty, so the next save cannot wipe it.
///
/// # Errors
/// [`SavedQueryError::NotJson`] for invalid JSON and
/// [`SavedQueryError::UnexpectedFormat`] for a wrong shape.
pub fn parse_file(raw: Option<&str>) -> Result<Vec<SavedQuery>, SavedQueryError> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    if javascript_trim(raw).is_empty() {
        return Ok(Vec::new());
    }
    let value: Value = serde_json::from_str(raw).map_err(|_| SavedQueryError::NotJson)?;
    parse_value(&value)
}

/// Every saved query visible for a connection, newest update first.
///
/// Uses [`dirs::data_dir()`].
///
/// # Errors
/// Reading or parsing `saved-queries.json` failed.
pub fn list_saved_queries(connection_id: &str) -> Result<Vec<SavedQuery>, SavedQueryError> {
    list_saved_queries_in(&dirs::data_dir(), connection_id)
}

/// Adds a saved query and returns it as stored.
///
/// Uses [`dirs::data_dir()`].
///
/// # Errors
/// Reading or writing the file failed, the input is not valid, or no id could
/// be generated.
pub fn create_saved_query(input: SavedQueryCreate) -> Result<SavedQuery, SavedQueryError> {
    create_saved_query_in(&dirs::data_dir(), input)
}

/// Changes a saved query and returns it as stored.
///
/// Uses [`dirs::data_dir()`].
///
/// # Errors
/// [`SavedQueryError::NotFound`], an invalid patch, or file access failed.
pub fn update_saved_query(id: &str, patch: SavedQueryPatch) -> Result<SavedQuery, SavedQueryError> {
    update_saved_query_in(&dirs::data_dir(), id, patch)
}

/// Deletes a saved query.
///
/// Uses [`dirs::data_dir()`].
///
/// # Errors
/// [`SavedQueryError::NotFound`] or file access failed.
pub fn delete_saved_query(id: &str) -> Result<(), SavedQueryError> {
    delete_saved_query_in(&dirs::data_dir(), id)
}

/// Every saved query visible for a connection, newest update first, read from
/// `data_dir`.
///
/// # Errors
/// Reading or parsing `saved-queries.json` failed.
pub fn list_saved_queries_in(
    data_dir: &Path,
    connection_id: &str,
) -> Result<Vec<SavedQuery>, SavedQueryError> {
    Ok(visible_queries(&read_queries(data_dir)?, connection_id))
}

/// Adds a saved query to `data_dir` and returns it as stored.
///
/// # Errors
/// Reading or writing the file failed, the input is not valid, or no id could
/// be generated.
pub fn create_saved_query_in(
    data_dir: &Path,
    input: SavedQueryCreate,
) -> Result<SavedQuery, SavedQueryError> {
    exclusive(|| {
        let mut queries = read_queries(data_dir)?;
        let now = now_iso();
        let taken: HashSet<String> = queries.iter().map(|query| query.id.clone()).collect();
        let id = new_id(&taken).map_err(SavedQueryError::Random)?;
        let query = new_query_record(&input, id, now)?;
        queries.push(query.clone());
        write_queries(data_dir, &queries)?;
        Ok(query)
    })
}

/// Changes a saved query in `data_dir` and returns it as stored.
///
/// # Errors
/// [`SavedQueryError::NotFound`], an invalid patch, or file access failed.
pub fn update_saved_query_in(
    data_dir: &Path,
    id: &str,
    patch: SavedQueryPatch,
) -> Result<SavedQuery, SavedQueryError> {
    exclusive(|| {
        let mut queries = read_queries(data_dir)?;
        let index = queries
            .iter()
            .position(|query| query.id == id)
            .ok_or(SavedQueryError::NotFound)?;
        let next = apply_patch(&queries[index], &patch, now_iso())?;
        queries[index] = next.clone();
        write_queries(data_dir, &queries)?;
        Ok(next)
    })
}

/// Deletes a saved query from `data_dir`.
///
/// # Errors
/// [`SavedQueryError::NotFound`] or file access failed.
pub fn delete_saved_query_in(data_dir: &Path, id: &str) -> Result<(), SavedQueryError> {
    exclusive(|| {
        let mut queries = read_queries(data_dir)?;
        if !queries.iter().any(|query| query.id == id) {
            return Err(SavedQueryError::NotFound);
        }
        queries.retain(|query| query.id != id);
        write_queries(data_dir, &queries)
    })
}

/// The serialized write queue, matching the reference's promise chain.
fn chain() -> &'static Mutex<()> {
    static CHAIN: OnceLock<Mutex<()>> = OnceLock::new();
    CHAIN.get_or_init(|| Mutex::new(()))
}

/// Runs one read-modify-write under the write lock. A panic in an earlier task
/// does not block later writes, like the reference's recovered chain.
fn exclusive<T>(task: impl FnOnce() -> Result<T, SavedQueryError>) -> Result<T, SavedQueryError> {
    let _guard = chain()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    task()
}

/// The path of the queries file in a data directory.
fn saved_queries_file(data_dir: &Path) -> PathBuf {
    data_dir.join(SAVED_QUERIES_FILE)
}

/// Reads the queries, treating a missing or blank file as empty.
fn read_queries(data_dir: &Path) -> Result<Vec<SavedQuery>, SavedQueryError> {
    let file = saved_queries_file(data_dir);
    match std::fs::read(&file) {
        // `Bun.file(...).text()` decodes UTF-8 with replacement characters.
        Ok(bytes) => parse_file(Some(&String::from_utf8_lossy(&bytes))),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(SavedQueryError::File(FileError::Io {
            file: file.to_string_lossy().into_owned(),
            error,
        })),
    }
}

/// Writes the queries through the shared atomic JSON writer.
fn write_queries(data_dir: &Path, queries: &[SavedQuery]) -> Result<(), SavedQueryError> {
    json_file::write_json_file(
        &saved_queries_file(data_dir),
        &SavedQueryFile {
            version: 1,
            queries,
        },
    )
    .map_err(SavedQueryError::File)
}

/// Parses a JSON value that should be `{ version, queries }`.
fn parse_value(value: &Value) -> Result<Vec<SavedQuery>, SavedQueryError> {
    let Some(queries) = value.get("queries").and_then(Value::as_array) else {
        return Err(SavedQueryError::UnexpectedFormat);
    };
    queries
        .iter()
        .map(|query| SavedQuery::deserialize(query).map_err(|_| SavedQueryError::UnexpectedFormat))
        .collect()
}

/// `database?.trim() || null`, like `cleanDatabase`.
fn clean_database(database: Option<&str>) -> Option<String> {
    database
        .map(javascript_trim)
        .filter(|database| !database.is_empty())
        .map(str::to_owned)
}

/// Newest update first, then by id.
fn newest_first(left: &SavedQuery, right: &SavedQuery) -> Ordering {
    right
        .updated_at
        .cmp(&left.updated_at)
        .then_with(|| left.id.cmp(&right.id))
}

/// Deserializes an absent-or-null field into the double option a patch needs.
fn deserialize_double_option<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}

/// The current time as an ISO 8601 UTC string with milliseconds, like
/// `new Date().toISOString()`.
fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: &str = "2026-01-01T00:00:00.000Z";

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "powview-saved-queries-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn query(over: impl FnOnce(&mut SavedQuery)) -> SavedQuery {
        let mut query = SavedQuery {
            id: "a".to_owned(),
            name: "Query".to_owned(),
            sql: "select 1".to_owned(),
            connection_id: Some("c1".to_owned()),
            database: Some("shop".to_owned()),
            created_at: NOW.to_owned(),
            updated_at: NOW.to_owned(),
        };
        over(&mut query);
        query
    }

    fn create(name: &str) -> SavedQueryCreate {
        SavedQueryCreate {
            name: name.to_owned(),
            sql: "select 1".to_owned(),
            connection_id: None,
            database: None,
        }
    }

    #[test]
    fn clean_name_trims_and_rejects_empty_or_too_long_names() {
        assert_eq!(
            clean_name("  Monthly sales  ").expect("valid"),
            "Monthly sales"
        );
        assert_eq!(
            clean_name("   ").expect_err("blank").to_string(),
            "Name is required."
        );
        assert!(
            clean_name(&"x".repeat(121))
                .expect_err("too long")
                .to_string()
                .contains("120 characters")
        );
        assert_eq!(clean_name(&"x".repeat(120)).expect("fits").len(), 120);
        // JavaScript `String.length` counts UTF-16 units: 60 emoji are 120.
        assert_eq!(
            clean_name(&"😀".repeat(60)).expect("fits").chars().count(),
            60
        );
        assert!(clean_name(&"😀".repeat(61)).is_err());
    }

    #[test]
    fn check_sql_rejects_more_than_one_megabyte() {
        assert!(
            check_sql(&"x".repeat(SAVED_QUERY_SQL_MAX + 1))
                .expect_err("too long")
                .to_string()
                .contains("max 1 MB")
        );
        assert_eq!(check_sql("select 1").expect("valid"), "select 1");
    }

    #[test]
    fn visibility_is_own_connection_and_all_connections_only() {
        let all = query(|query| query.id = "all".to_owned());
        let mut shared = all.clone();
        shared.connection_id = None;
        let own = query(|query| query.id = "own".to_owned());
        let other = query(|query| {
            query.id = "other".to_owned();
            query.connection_id = Some("c2".to_owned());
        });

        assert!(is_visible_for(&shared, "c1"));
        assert!(is_visible_for(&own, "c1"));
        assert!(!is_visible_for(&other, "c1"));

        let mut ids: Vec<String> = visible_queries(&[other, own, shared], "c1")
            .into_iter()
            .map(|query| query.id)
            .collect();
        ids.sort();
        assert_eq!(ids, ["all", "own"]);
    }

    #[test]
    fn sorting_puts_the_newest_update_first_without_mutating_the_input() {
        let list = vec![
            query(|query| {
                query.id = "old".to_owned();
                query.updated_at = "2026-01-01T00:00:00.000Z".to_owned();
            }),
            query(|query| {
                query.id = "new".to_owned();
                query.updated_at = "2026-03-01T00:00:00.000Z".to_owned();
            }),
            query(|query| {
                query.id = "mid".to_owned();
                query.updated_at = "2026-02-01T00:00:00.000Z".to_owned();
            }),
        ];
        let ids: Vec<String> = sort_newest_first(&list)
            .into_iter()
            .map(|query| query.id)
            .collect();
        assert_eq!(ids, ["new", "mid", "old"]);
        assert_eq!(list[0].id, "old");
    }

    #[test]
    fn new_query_record_normalizes_the_input() {
        let record = new_query_record(
            &SavedQueryCreate {
                name: " Sales ".to_owned(),
                sql: "select 1".to_owned(),
                connection_id: Some(String::new()),
                database: Some("  ".to_owned()),
            },
            "abc12345".to_owned(),
            "now".to_owned(),
        )
        .expect("valid");

        assert_eq!(
            record,
            SavedQuery {
                id: "abc12345".to_owned(),
                name: "Sales".to_owned(),
                sql: "select 1".to_owned(),
                connection_id: None,
                database: None,
                created_at: "now".to_owned(),
                updated_at: "now".to_owned(),
            }
        );

        // Only an empty connection id is cleared; whitespace is kept, like `|| null`.
        let whitespace = new_query_record(
            &SavedQueryCreate {
                name: "Q".to_owned(),
                sql: "select 1".to_owned(),
                connection_id: Some("  ".to_owned()),
                database: None,
            },
            "id".to_owned(),
            "now".to_owned(),
        )
        .expect("valid");
        assert_eq!(whitespace.connection_id.as_deref(), Some("  "));
    }

    #[test]
    fn apply_patch_keeps_untouched_fields_and_bumps_updated_at() {
        let base = query(|_| {});
        let next = apply_patch(
            &base,
            &SavedQueryPatch {
                sql: Some("select 2".to_owned()),
                ..SavedQueryPatch::default()
            },
            "later".to_owned(),
        )
        .expect("valid");
        assert_eq!(next.sql, "select 2");
        assert_eq!(next.name, "Query");
        assert_eq!(next.connection_id.as_deref(), Some("c1"));
        assert_eq!(next.updated_at, "later");
        assert_eq!(next.created_at, base.created_at);

        let shared = apply_patch(
            &base,
            &SavedQueryPatch {
                connection_id: Some(None),
                database: Some(None),
                ..SavedQueryPatch::default()
            },
            "later".to_owned(),
        )
        .expect("valid");
        assert_eq!(shared.connection_id, None);
        assert_eq!(shared.database, None);

        let cleared = apply_patch(
            &base,
            &SavedQueryPatch {
                connection_id: Some(Some(String::new())),
                database: Some(Some("  ".to_owned())),
                ..SavedQueryPatch::default()
            },
            "later".to_owned(),
        )
        .expect("valid");
        assert_eq!(cleared.connection_id, None);
        assert_eq!(cleared.database, None);

        let error = apply_patch(
            &base,
            &SavedQueryPatch {
                name: Some(String::new()),
                ..SavedQueryPatch::default()
            },
            "later".to_owned(),
        )
        .expect_err("blank name");
        assert_eq!(error.to_string(), "Name is required.");
    }

    #[test]
    fn new_id_avoids_taken_ids_and_has_the_reference_shape() {
        let mut taken = HashSet::new();
        taken.insert("x".to_owned());
        let id = new_id(&taken).expect("random works");
        assert_eq!(id.len(), 8);
        assert_ne!(id, "x");
        assert!(id.bytes().all(|byte| byte.is_ascii_hexdigit()));

        // Generated ids are not reused while they stay in the taken set.
        let mut seen = HashSet::new();
        for _ in 0..100 {
            let id = new_id(&seen).expect("random works");
            assert!(seen.insert(id));
        }
    }

    #[test]
    fn parse_file_treats_missing_or_empty_as_empty_and_garbage_as_an_error() {
        assert_eq!(parse_file(None).expect("missing is empty"), Vec::new());
        assert_eq!(parse_file(Some("   ")).expect("blank is empty"), Vec::new());
        assert_eq!(
            parse_file(Some(
                &serde_json::to_string(&serde_json::json!({
                    "version": 1,
                    "queries": [query(|_| {})],
                }))
                .expect("serializes")
            ))
            .expect("parses")
            .len(),
            1
        );

        let error = parse_file(Some("{not json")).expect_err("invalid JSON");
        assert_eq!(
            error.to_string(),
            "saved-queries.json is not valid JSON. Fix or remove the file."
        );

        let error = parse_file(Some(r#"{"version":1}"#)).expect_err("missing queries");
        assert_eq!(
            error.to_string(),
            "saved-queries.json has an unexpected format. Fix or remove the file."
        );

        let error = parse_file(Some(r#"{"version":1,"queries":{}}"#)).expect_err("not an array");
        assert_eq!(
            error.to_string(),
            "saved-queries.json has an unexpected format. Fix or remove the file."
        );

        let error =
            parse_file(Some(r#"{"version":1,"queries":[{"id":"a"}]}"#)).expect_err("record shape");
        assert_eq!(
            error.to_string(),
            "saved-queries.json has an unexpected format. Fix or remove the file."
        );
    }

    #[test]
    fn request_shapes_match_the_validators() {
        let create: SavedQueryCreate = serde_json::from_str(
            r#"{"name":"Mine","sql":"select 1","connectionId":null,"database":null}"#,
        )
        .expect("create parses");
        assert_eq!(create.connection_id, None);
        assert_eq!(create.database, None);

        let absent: SavedQueryPatch =
            serde_json::from_str(r#"{"sql":"select 2"}"#).expect("patch parses");
        assert_eq!(absent.connection_id, None);
        assert_eq!(absent.database, None);

        let null: SavedQueryPatch =
            serde_json::from_str(r#"{"connectionId":null,"database":null}"#).expect("patch parses");
        assert_eq!(null.connection_id, Some(None));
        assert_eq!(null.database, Some(None));

        let set: SavedQueryPatch =
            serde_json::from_str(r#"{"connectionId":"c1","database":"shop"}"#)
                .expect("patch parses");
        assert_eq!(set.connection_id, Some(Some("c1".to_owned())));
        assert_eq!(set.database, Some(Some("shop".to_owned())));

        let update: UpdateSavedQueryRequest = serde_json::from_str(
            r#"{"id":"abc12345","patch":{"name":"Renamed","connectionId":null}}"#,
        )
        .expect("update parses");
        assert_eq!(update.id, "abc12345");
        assert_eq!(update.patch.name.as_deref(), Some("Renamed"));
        assert_eq!(update.patch.connection_id, Some(None));

        let list: ListSavedQueriesRequest =
            serde_json::from_str(r#"{"connectionId":"c1"}"#).expect("list parses");
        assert_eq!(list.connection_id, "c1");

        let delete: DeleteSavedQueryRequest =
            serde_json::from_str(r#"{"id":"abc12345"}"#).expect("delete parses");
        assert_eq!(delete.id, "abc12345");
    }

    #[test]
    fn create_list_update_delete_through_a_temp_data_dir() {
        let dir = scratch("crud");

        let mine = create_saved_query_in(
            &dir,
            SavedQueryCreate {
                name: "Mine".to_owned(),
                sql: "select 1".to_owned(),
                connection_id: Some("c1".to_owned()),
                database: Some("shop".to_owned()),
            },
        )
        .expect("create works");
        let shared = create_saved_query_in(
            &dir,
            SavedQueryCreate {
                name: "Shared".to_owned(),
                sql: "select 2".to_owned(),
                connection_id: None,
                database: None,
            },
        )
        .expect("create works");
        let theirs = create_saved_query_in(
            &dir,
            SavedQueryCreate {
                name: "Theirs".to_owned(),
                sql: "select 3".to_owned(),
                connection_id: Some("c2".to_owned()),
                database: Some("x".to_owned()),
            },
        )
        .expect("create works");
        assert_eq!(mine.id.len(), 8);

        let mut on_c1: Vec<String> = list_saved_queries_in(&dir, "c1")
            .expect("list works")
            .into_iter()
            .map(|query| query.name)
            .collect();
        on_c1.sort();
        assert_eq!(on_c1, ["Mine", "Shared"]);

        let mut on_c2: Vec<String> = list_saved_queries_in(&dir, "c2")
            .expect("list works")
            .into_iter()
            .map(|query| query.id)
            .collect();
        on_c2.sort();
        let mut expected = vec![shared.id.clone(), theirs.id.clone()];
        expected.sort();
        assert_eq!(on_c2, expected);

        let renamed = update_saved_query_in(
            &dir,
            &mine.id,
            SavedQueryPatch {
                name: Some("  Renamed ".to_owned()),
                ..SavedQueryPatch::default()
            },
        )
        .expect("update works");
        assert_eq!(renamed.name, "Renamed");
        assert_eq!(renamed.sql, "select 1");

        update_saved_query_in(
            &dir,
            &mine.id,
            SavedQueryPatch {
                connection_id: Some(None),
                ..SavedQueryPatch::default()
            },
        )
        .expect("update works");
        assert!(
            list_saved_queries_in(&dir, "c2")
                .expect("list works")
                .iter()
                .any(|query| query.id == mine.id)
        );

        delete_saved_query_in(&dir, &shared.id).expect("delete works");
        let remaining: Vec<String> = list_saved_queries_in(&dir, "c1")
            .expect("list works")
            .into_iter()
            .map(|query| query.id)
            .collect();
        assert_eq!(remaining, [mine.id]);

        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[test]
    fn unknown_ids_use_the_reference_message() {
        let dir = scratch("not-found");
        std::fs::create_dir_all(&dir).expect("mkdir works");
        let error = update_saved_query_in(
            &dir,
            "nope0000",
            SavedQueryPatch {
                sql: Some("x".to_owned()),
                ..SavedQueryPatch::default()
            },
        )
        .expect_err("missing id");
        assert_eq!(error.to_string(), "Saved query not found.");

        let error = delete_saved_query_in(&dir, "nope0000").expect_err("missing id");
        assert_eq!(error.to_string(), "Saved query not found.");

        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[test]
    fn invalid_input_writes_nothing() {
        let dir = scratch("invalid");
        let error = create_saved_query_in(
            &dir,
            SavedQueryCreate {
                name: "   ".to_owned(),
                sql: "select 1".to_owned(),
                connection_id: None,
                database: None,
            },
        )
        .expect_err("blank name");
        assert_eq!(error.to_string(), "Name is required.");
        assert!(!saved_queries_file(&dir).exists(), "no file is written");

        std::fs::create_dir_all(&dir).expect("mkdir works");
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[test]
    fn duplicate_names_are_allowed() {
        let dir = scratch("duplicates");
        let first = create_saved_query_in(&dir, create("Same")).expect("create works");
        let second = create_saved_query_in(&dir, create("Same")).expect("create works");
        assert_ne!(first.id, second.id);
        assert_eq!(
            list_saved_queries_in(&dir, "c1").expect("list works").len(),
            2
        );
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[test]
    fn concurrent_saves_do_not_lose_each_other() {
        let dir = scratch("concurrent");
        std::thread::scope(|scope| {
            for index in 0..25 {
                let dir = dir.clone();
                scope.spawn(move || {
                    create_saved_query_in(
                        &dir,
                        SavedQueryCreate {
                            name: format!("Q{index}"),
                            sql: format!("select {index}"),
                            connection_id: None,
                            database: None,
                        },
                    )
                    .expect("create works");
                });
            }
        });

        let all = list_saved_queries_in(&dir, "any").expect("list works");
        assert_eq!(all.len(), 25);
        assert_eq!(
            all.iter()
                .map(|query| &query.id)
                .collect::<HashSet<_>>()
                .len(),
            25
        );
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[test]
    fn the_file_has_the_reference_shape() {
        let dir = scratch("shape");
        let created = create_saved_query_in(&dir, create("Shape")).expect("create works");

        let raw = std::fs::read_to_string(saved_queries_file(&dir)).expect("read works");
        assert!(raw.contains("\n  \"version\": 1"), "{raw}");
        assert!(raw.contains("\"connectionId\": null"), "{raw}");
        assert!(raw.contains("\"database\": null"), "{raw}");
        assert!(raw.contains("\"createdAt\""), "{raw}");
        assert!(raw.contains("\"updatedAt\""), "{raw}");

        let value: Value = serde_json::from_str(&raw).expect("valid JSON");
        assert_eq!(value["version"], 1);
        assert_eq!(value["queries"][0]["id"], created.id);
        assert_eq!(value["queries"][0]["name"], "Shape");
        assert_eq!(value["queries"][0]["connectionId"], Value::Null);
        assert_eq!(value["queries"][0]["database"], Value::Null);

        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[test]
    fn timestamps_are_iso_utc_with_milliseconds() {
        let dir = scratch("timestamps");
        let created = create_saved_query_in(&dir, create("Time")).expect("create works");
        let parsed = chrono::DateTime::parse_from_rfc3339(&created.created_at)
            .expect("createdAt is ISO 8601");
        assert_eq!(parsed.offset().local_minus_utc(), 0);
        assert!(created.created_at.ends_with('Z'));
        assert_eq!(created.created_at.len(), 24, "{}", created.created_at);
        assert_eq!(created.created_at, created.updated_at);
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[test]
    fn a_corrupt_file_is_reported_and_not_overwritten() {
        let dir = scratch("corrupt");
        std::fs::create_dir_all(&dir).expect("mkdir works");
        let file = saved_queries_file(&dir);
        std::fs::write(&file, "{broken").expect("write works");

        let error = create_saved_query_in(&dir, create("X")).expect_err("corrupt file");
        assert_eq!(
            error.to_string(),
            "saved-queries.json is not valid JSON. Fix or remove the file."
        );
        assert_eq!(
            std::fs::read_to_string(&file).expect("read works"),
            "{broken"
        );
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[test]
    fn a_missing_file_lists_empty_and_a_blank_file_is_empty() {
        let dir = scratch("blank");
        assert!(
            list_saved_queries_in(&dir, "c1")
                .expect("missing is empty")
                .is_empty()
        );
        std::fs::create_dir_all(&dir).expect("mkdir works");
        std::fs::write(saved_queries_file(&dir), " \n\t").expect("write works");
        assert!(
            list_saved_queries_in(&dir, "c1")
                .expect("blank is empty")
                .is_empty()
        );
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }
}
