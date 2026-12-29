//! Saved SQL queries.
//!
//! A saved query belongs to one connection or to every connection (`connectionId: null`),
//! optionally notes the database it was written for, and keeps an SQL text of up to 1,000,000
//! characters. All queries live in `saved-queries.json` in the data directory:
//!
//! ```json
//! { "version": 1, "queries": [ { "id": "...", "name": "...", ... } ] }
//! ```
//!
//! A missing or blank file is an empty list. A file that cannot be used is refused with a message
//! that names it, and it is never overwritten, so a typo cannot wipe the saved queries. A file with
//! a `version` other than 1 is refused in the same way. Reads and changes go through
//! [`SavedQueries`], which holds the lock of the file and writes atomically.
//!
//! Ids are 8 lower-case hex characters from [`crate::id`]. Timestamps are ISO 8601 UTC with
//! milliseconds, from [`crate::time`].
//!
//! Unknown keys are dropped when the file is rewritten, because the records are parsed into typed
//! structs. A record that does not match the expected shape is refused when the file is read.

use std::cmp::Ordering;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::id::new_id;
use crate::json_file::{FileError, JsonStore};
use crate::saved::{FileVersion, NameError, check_name};
use crate::text::with_separators;
use crate::time::Timestamp;

/// Longest saved-query name, counted in characters.
pub const SAVED_QUERY_NAME_MAX: usize = 120;

/// Longest saved SQL text, counted in characters.
pub(crate) const SAVED_QUERY_SQL_MAX: usize = 1_000_000;

/// Message for an id that no saved query uses.
const SAVED_QUERY_NOT_FOUND: &str = "Saved query not found.";

/// The file that holds the queries.
const SAVED_QUERIES_FILE: &str = "saved-queries.json";

/// A saved query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedQuery {
    /// Eight lower-case hex characters.
    pub id: String,
    /// 1-120 characters. The route trims it before it is stored.
    pub name: String,
    /// The SQL text, up to 1,000,000 characters.
    pub sql: String,
    /// The connection the query belongs to; `null` means every connection.
    pub connection_id: Option<String>,
    /// The database the query was written for, or `null`.
    pub database: Option<String>,
    /// Whether the query is a check: a query that should return no rows. A file without the
    /// field reads as `false`.
    #[serde(default)]
    pub check: bool,
    /// Creation time.
    pub created_at: Timestamp,
    /// Time of the last change.
    pub updated_at: Timestamp,
}

/// The input for creating a saved query. The route builds it from the request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedQueryCreate {
    /// The name to store; checked, then stored as given. The route trims it.
    pub name: String,
    /// The SQL text; checked against [`SAVED_QUERY_SQL_MAX`].
    pub sql: String,
    /// The connection id, or `None` for every connection. Stored as given.
    pub connection_id: Option<String>,
    /// The database name, or `None`. Stored as given.
    pub database: Option<String>,
    /// Whether the query is a check.
    pub check: bool,
}

/// A partial update of a saved query.
///
/// An absent field keeps its value. `connection_id` and `database` are double
/// options because `None` clears the scope while an absent field, the outer `None`,
/// means "keep".
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SavedQueryPatch {
    /// The new name, or absent to keep it.
    pub name: Option<String>,
    /// The new SQL text, or absent to keep it.
    pub sql: Option<String>,
    /// `Some(None)` clears the connection, `Some(Some(id))` sets it, `None` keeps it.
    pub connection_id: Option<Option<String>>,
    /// `Some(None)` clears the database, `Some(Some(name))` sets it, `None` keeps it.
    pub database: Option<Option<String>>,
    /// Whether the query is a check, or absent to keep it.
    pub check: Option<bool>,
}

/// A saved-query operation failed.
#[derive(Debug)]
pub enum SavedQueryError {
    /// The name is blank.
    NameRequired,
    /// The name is longer than [`SAVED_QUERY_NAME_MAX`].
    NameTooLong,
    /// The SQL text is longer than [`SAVED_QUERY_SQL_MAX`].
    SqlTooLong,
    /// No saved query has the requested id.
    NotFound,
    /// The file could not be read or written, or it cannot be used.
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
                "Name must be {} characters or fewer.",
                with_separators(SAVED_QUERY_NAME_MAX)
            ),
            Self::SqlTooLong => write!(
                formatter,
                "SQL is too long (max {} characters).",
                with_separators(SAVED_QUERY_SQL_MAX)
            ),
            Self::NotFound => formatter.write_str(SAVED_QUERY_NOT_FOUND),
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
            Self::NameRequired | Self::NameTooLong | Self::SqlTooLong | Self::NotFound => None,
        }
    }
}

impl From<FileError> for SavedQueryError {
    fn from(error: FileError) -> Self {
        Self::File(error)
    }
}

impl From<NameError> for SavedQueryError {
    fn from(error: NameError) -> Self {
        match error {
            NameError::Blank => Self::NameRequired,
            NameError::TooLong => Self::NameTooLong,
        }
    }
}

/// The on-disk file. A missing `version` reads as 1; any other version is refused.
#[derive(Debug, Default, Serialize, Deserialize)]
struct SavedQueriesFile {
    #[serde(default)]
    version: FileVersion,
    queries: Vec<SavedQuery>,
}

/// The saved queries of one data folder.
///
/// Clones share the lock of the file. Reads see the file as it is on disk, with no cache.
/// Changes run one after the other, so two quick saves cannot lose each other's change.
#[derive(Debug, Clone)]
pub struct SavedQueries {
    store: JsonStore<SavedQueriesFile>,
}

impl SavedQueries {
    /// The saved queries of the data folder `data_dir`. Nothing is read until the first call.
    pub fn new(data_dir: &Path) -> Self {
        Self {
            store: JsonStore::new(data_dir.join(SAVED_QUERIES_FILE)),
        }
    }

    /// The queries visible for a connection, newest update first.
    ///
    /// # Errors
    /// [`SavedQueryError::File`] when the file cannot be read or is not usable.
    pub async fn list(&self, connection_id: &str) -> Result<Vec<SavedQuery>, SavedQueryError> {
        let connection_id = connection_id.to_owned();
        Ok(self
            .store
            .read(move |file| visible_queries(file.queries, &connection_id))
            .await?)
    }

    /// Adds a saved query and returns it as stored.
    ///
    /// # Errors
    /// The input is not valid, the file cannot be read or written, or no id could be generated.
    pub async fn create(&self, input: SavedQueryCreate) -> Result<SavedQuery, SavedQueryError> {
        self.store
            .change(move |file| {
                let id = new_id(|candidate: &str| {
                    file.queries.iter().any(|query| query.id == candidate)
                })
                .map_err(SavedQueryError::Random)?;
                let query = new_query_record(input, id, Timestamp::now())?;
                file.queries.push(query.clone());
                Ok(query)
            })
            .await
    }

    /// Changes a saved query and returns it as stored.
    ///
    /// # Errors
    /// [`SavedQueryError::NotFound`], an invalid patch, or the file cannot be read or written.
    pub async fn update(
        &self,
        id: &str,
        patch: SavedQueryPatch,
    ) -> Result<SavedQuery, SavedQueryError> {
        let id = id.to_owned();
        self.store
            .change(move |file| {
                let index = file
                    .queries
                    .iter()
                    .position(|query| query.id == id)
                    .ok_or(SavedQueryError::NotFound)?;
                let query = &mut file.queries[index];
                apply_patch(query, patch, Timestamp::now())?;
                Ok(query.clone())
            })
            .await
    }

    /// Deletes a saved query.
    ///
    /// # Errors
    /// [`SavedQueryError::NotFound`], or the file cannot be read or written.
    pub async fn delete(&self, id: &str) -> Result<(), SavedQueryError> {
        let id = id.to_owned();
        self.store
            .change(move |file| {
                if !file.queries.iter().any(|query| query.id == id) {
                    return Err(SavedQueryError::NotFound);
                }
                file.queries.retain(|query| query.id != id);
                Ok(())
            })
            .await
    }
}

/// Checks an SQL text.
///
/// # Errors
/// [`SavedQueryError::SqlTooLong`] above [`SAVED_QUERY_SQL_MAX`].
fn check_sql(sql: &str) -> Result<(), SavedQueryError> {
    if sql.chars().count() > SAVED_QUERY_SQL_MAX {
        return Err(SavedQueryError::SqlTooLong);
    }
    Ok(())
}

/// A query is listed for a connection when it belongs to it or to every connection.
fn is_visible_for(query: &SavedQuery, connection_id: &str) -> bool {
    query.connection_id.is_none() || query.connection_id.as_deref() == Some(connection_id)
}

/// The queries visible for a connection, newest update first.
fn visible_queries(queries: Vec<SavedQuery>, connection_id: &str) -> Vec<SavedQuery> {
    let mut visible: Vec<SavedQuery> = queries
        .into_iter()
        .filter(|query| is_visible_for(query, connection_id))
        .collect();
    visible.sort_by(newest_first);
    visible
}

/// Builds a new record from validated input.
///
/// # Errors
/// The name and SQL checks of [`check_name`] and [`check_sql`].
fn new_query_record(
    input: SavedQueryCreate,
    id: String,
    now: Timestamp,
) -> Result<SavedQuery, SavedQueryError> {
    check_name(&input.name, SAVED_QUERY_NAME_MAX)?;
    check_sql(&input.sql)?;
    Ok(SavedQuery {
        id,
        name: input.name,
        sql: input.sql,
        connection_id: input.connection_id,
        database: input.database,
        check: input.check,
        created_at: now,
        updated_at: now,
    })
}

/// Applies a patch to a query and sets its `updated_at` to `now`. `createdAt` is unchanged.
///
/// Fields left absent keep their value; `connectionId: null` and `database: null` clear the
/// scope. Every check runs before the first field changes, so a refused patch leaves the query as
/// it was.
///
/// # Errors
/// The name and SQL checks of [`check_name`] and [`check_sql`].
fn apply_patch(
    query: &mut SavedQuery,
    patch: SavedQueryPatch,
    now: Timestamp,
) -> Result<(), SavedQueryError> {
    if let Some(name) = &patch.name {
        check_name(name, SAVED_QUERY_NAME_MAX)?;
    }
    if let Some(sql) = &patch.sql {
        check_sql(sql)?;
    }
    if let Some(name) = patch.name {
        query.name = name;
    }
    if let Some(sql) = patch.sql {
        query.sql = sql;
    }
    if let Some(connection_id) = patch.connection_id {
        query.connection_id = connection_id;
    }
    if let Some(database) = patch.database {
        query.database = database;
    }
    if let Some(check) = patch.check {
        query.check = check;
    }
    query.updated_at = now;
    Ok(())
}

/// Newest update first, then by id.
fn newest_first(left: &SavedQuery, right: &SavedQuery) -> Ordering {
    right
        .updated_at
        .cmp(&left.updated_at)
        .then_with(|| left.id.cmp(&right.id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::saved::test_support::{refused, scratch};
    use std::collections::HashSet;
    use std::path::PathBuf;

    const NOW: &str = "2026-01-01T00:00:00.000Z";
    const LATER: &str = "2026-02-01T00:00:00.000Z";

    fn time(text: &str) -> Timestamp {
        text.parse().expect("a time in RFC 3339 form")
    }

    fn saved_queries_file(dir: &Path) -> PathBuf {
        dir.join(SAVED_QUERIES_FILE)
    }

    fn query(over: impl FnOnce(&mut SavedQuery)) -> SavedQuery {
        let mut query = SavedQuery {
            id: "a".to_owned(),
            name: "Query".to_owned(),
            sql: "select 1".to_owned(),
            connection_id: Some("c1".to_owned()),
            database: Some("shop".to_owned()),
            check: false,
            created_at: time(NOW),
            updated_at: time(NOW),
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
            check: false,
        }
    }

    #[test]
    fn names_are_refused_when_blank_or_longer_than_the_limit() {
        let name = |name: &str| new_query_record(create(name), "abc12345".to_owned(), time(NOW));
        assert_eq!(
            name("  Monthly sales  ").expect("valid").name,
            "  Monthly sales  "
        );
        assert_eq!(
            name("   ").expect_err("blank").to_string(),
            "Name is required."
        );
        assert_eq!(
            name(&"x".repeat(121)).expect_err("too long").to_string(),
            "Name must be 120 characters or fewer."
        );
        assert!(name(&"x".repeat(120)).is_ok());
        // Length counts characters: an emoji is one character.
        assert!(name(&"😀".repeat(120)).is_ok());
        assert!(name(&"😀".repeat(121)).is_err());
    }

    #[test]
    fn check_sql_rejects_more_than_one_million_characters() {
        assert_eq!(
            check_sql(&"x".repeat(SAVED_QUERY_SQL_MAX + 1))
                .expect_err("too long")
                .to_string(),
            "SQL is too long (max 1,000,000 characters)."
        );
        assert!(check_sql("select 1").is_ok());
        assert!(check_sql(&"x".repeat(SAVED_QUERY_SQL_MAX)).is_ok());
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

        let mut ids: Vec<String> = visible_queries(vec![other, own, shared], "c1")
            .into_iter()
            .map(|query| query.id)
            .collect();
        ids.sort();
        assert_eq!(ids, ["all", "own"]);
    }

    #[test]
    fn new_query_record_keeps_the_text_as_given() {
        let record = new_query_record(
            SavedQueryCreate {
                name: " Sales ".to_owned(),
                sql: "select 1".to_owned(),
                connection_id: Some("c1".to_owned()),
                database: Some("  ".to_owned()),
                check: false,
            },
            "abc12345".to_owned(),
            time(NOW),
        )
        .expect("valid");

        assert_eq!(
            record,
            SavedQuery {
                id: "abc12345".to_owned(),
                name: " Sales ".to_owned(),
                sql: "select 1".to_owned(),
                connection_id: Some("c1".to_owned()),
                database: Some("  ".to_owned()),
                check: false,
                created_at: time(NOW),
                updated_at: time(NOW),
            }
        );
    }

    #[test]
    fn apply_patch_keeps_untouched_fields_and_bumps_updated_at() {
        let base = query(|_| {});
        let mut next = base.clone();
        apply_patch(
            &mut next,
            SavedQueryPatch {
                sql: Some("select 2".to_owned()),
                ..SavedQueryPatch::default()
            },
            time(LATER),
        )
        .expect("valid");
        assert_eq!(next.sql, "select 2");
        assert_eq!(next.name, "Query");
        assert_eq!(next.connection_id.as_deref(), Some("c1"));
        assert_eq!(next.updated_at, time(LATER));
        assert_eq!(next.created_at, base.created_at);

        let mut shared = base.clone();
        apply_patch(
            &mut shared,
            SavedQueryPatch {
                connection_id: Some(None),
                database: Some(None),
                ..SavedQueryPatch::default()
            },
            time(LATER),
        )
        .expect("valid");
        assert_eq!(shared.connection_id, None);
        assert_eq!(shared.database, None);

        // A text sets the scope as given, spaces included.
        let mut set = base.clone();
        apply_patch(
            &mut set,
            SavedQueryPatch {
                connection_id: Some(Some("c2".to_owned())),
                database: Some(Some("  ".to_owned())),
                ..SavedQueryPatch::default()
            },
            time(LATER),
        )
        .expect("valid");
        assert_eq!(set.connection_id.as_deref(), Some("c2"));
        assert_eq!(set.database.as_deref(), Some("  "));

        let mut refused = base.clone();
        let error = apply_patch(
            &mut refused,
            SavedQueryPatch {
                name: Some(String::new()),
                sql: Some("select 9".to_owned()),
                ..SavedQueryPatch::default()
            },
            time(LATER),
        )
        .expect_err("blank name");
        assert_eq!(error.to_string(), "Name is required.");
        assert_eq!(refused, base, "a refused patch changes nothing");
    }

    #[test]
    fn the_check_mark_is_set_and_kept_by_patches() {
        let base = query(|_| {});
        assert!(!base.check);

        let mut marked = base.clone();
        apply_patch(
            &mut marked,
            SavedQueryPatch {
                check: Some(true),
                ..SavedQueryPatch::default()
            },
            time(LATER),
        )
        .expect("valid");
        assert!(marked.check);

        apply_patch(
            &mut marked,
            SavedQueryPatch {
                sql: Some("select 3".to_owned()),
                ..SavedQueryPatch::default()
            },
            time(LATER),
        )
        .expect("valid");
        assert!(marked.check, "an absent check keeps the mark");

        apply_patch(
            &mut marked,
            SavedQueryPatch {
                check: Some(false),
                ..SavedQueryPatch::default()
            },
            time(LATER),
        )
        .expect("valid");
        assert!(!marked.check);
    }

    #[tokio::test]
    async fn a_file_without_the_check_field_reads_as_not_a_check() {
        let dir = scratch("saved-queries", "no-check-field");
        std::fs::create_dir_all(&dir).expect("the folder can be made");
        std::fs::write(
            saved_queries_file(&dir),
            r#"{"version":1,"queries":[{"id":"abc12345","name":"Old","sql":"select 1","connectionId":null,"database":null,"createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}]}"#,
        )
        .expect("write works");

        let queries = SavedQueries::new(&dir);
        let listed = queries.list("c1").await.expect("list works");
        assert_eq!(listed.len(), 1);
        assert!(!listed[0].check);
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[tokio::test]
    async fn create_list_update_delete_through_a_temp_data_dir() {
        let dir = scratch("saved-queries", "crud");
        let queries = SavedQueries::new(&dir);

        let mine = queries
            .create(SavedQueryCreate {
                name: "Mine".to_owned(),
                sql: "select 1".to_owned(),
                connection_id: Some("c1".to_owned()),
                database: Some("shop".to_owned()),
                check: false,
            })
            .await
            .expect("create works");
        let shared = queries
            .create(SavedQueryCreate {
                name: "Shared".to_owned(),
                sql: "select 2".to_owned(),
                connection_id: None,
                database: None,
                check: false,
            })
            .await
            .expect("create works");
        let theirs = queries
            .create(SavedQueryCreate {
                name: "Theirs".to_owned(),
                sql: "select 3".to_owned(),
                connection_id: Some("c2".to_owned()),
                database: Some("x".to_owned()),
                check: false,
            })
            .await
            .expect("create works");
        assert_eq!(mine.id.len(), 8);

        let mut on_c1: Vec<String> = queries
            .list("c1")
            .await
            .expect("list works")
            .into_iter()
            .map(|query| query.name)
            .collect();
        on_c1.sort();
        assert_eq!(on_c1, ["Mine", "Shared"]);

        let mut on_c2: Vec<String> = queries
            .list("c2")
            .await
            .expect("list works")
            .into_iter()
            .map(|query| query.id)
            .collect();
        on_c2.sort();
        let mut expected = vec![shared.id.clone(), theirs.id.clone()];
        expected.sort();
        assert_eq!(on_c2, expected);

        let renamed = queries
            .update(
                &mine.id,
                SavedQueryPatch {
                    name: Some("  Renamed ".to_owned()),
                    ..SavedQueryPatch::default()
                },
            )
            .await
            .expect("update works");
        assert_eq!(renamed.name, "  Renamed ", "stored as given");
        assert_eq!(renamed.sql, "select 1");

        queries
            .update(
                &mine.id,
                SavedQueryPatch {
                    connection_id: Some(None),
                    ..SavedQueryPatch::default()
                },
            )
            .await
            .expect("update works");
        assert!(
            queries
                .list("c2")
                .await
                .expect("list works")
                .iter()
                .any(|query| query.id == mine.id)
        );

        queries.delete(&shared.id).await.expect("delete works");
        let remaining: Vec<String> = queries
            .list("c1")
            .await
            .expect("list works")
            .into_iter()
            .map(|query| query.id)
            .collect();
        assert_eq!(remaining, [mine.id]);

        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[tokio::test]
    async fn unknown_ids_report_not_found() {
        let dir = scratch("saved-queries", "not-found");
        std::fs::create_dir_all(&dir).expect("mkdir works");
        let queries = SavedQueries::new(&dir);
        let error = queries
            .update(
                "nope0000",
                SavedQueryPatch {
                    sql: Some("x".to_owned()),
                    ..SavedQueryPatch::default()
                },
            )
            .await
            .expect_err("missing id");
        assert_eq!(error.to_string(), "Saved query not found.");

        let error = queries.delete("nope0000").await.expect_err("missing id");
        assert_eq!(error.to_string(), "Saved query not found.");

        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[tokio::test]
    async fn invalid_input_writes_nothing() {
        let dir = scratch("saved-queries", "invalid");
        let queries = SavedQueries::new(&dir);
        let error = queries
            .create(SavedQueryCreate {
                name: "   ".to_owned(),
                sql: "select 1".to_owned(),
                connection_id: None,
                database: None,
                check: false,
            })
            .await
            .expect_err("blank name");
        assert_eq!(error.to_string(), "Name is required.");
        assert!(!saved_queries_file(&dir).exists(), "no file is written");
    }

    #[tokio::test]
    async fn duplicate_names_are_allowed() {
        let dir = scratch("saved-queries", "duplicates");
        let queries = SavedQueries::new(&dir);
        let first = queries.create(create("Same")).await.expect("create works");
        let second = queries.create(create("Same")).await.expect("create works");
        assert_ne!(first.id, second.id);
        assert_eq!(queries.list("c1").await.expect("list works").len(), 2);
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_saves_do_not_lose_each_other() {
        let dir = scratch("saved-queries", "concurrent");
        let queries = SavedQueries::new(&dir);
        let mut tasks = Vec::new();
        for index in 0..25 {
            let queries = queries.clone();
            tasks.push(tokio::spawn(async move {
                queries
                    .create(SavedQueryCreate {
                        name: format!("Q{index}"),
                        sql: format!("select {index}"),
                        connection_id: None,
                        database: None,
                        check: false,
                    })
                    .await
                    .expect("create works");
            }));
        }
        for task in tasks {
            task.await.expect("task does not panic");
        }

        let all = queries.list("any").await.expect("list works");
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

    #[tokio::test]
    async fn dropped_creates_leave_whole_queries_in_the_file() {
        use futures_util::FutureExt;

        let dir = scratch("saved-queries", "dropped");
        let queries = SavedQueries::new(&dir);
        // Each future is polled once, which starts its write, and then dropped. The write itself
        // runs to its end on the blocking thread.
        for name in ["First", "Second"] {
            let pending = queries.create(create(name)).now_or_never();
            assert!(pending.is_none(), "the write is still running");
        }

        // Every read parses the file, and both queries arrive in the end.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            // The first write may not have created the file yet. Once it exists it is whole JSON.
            match std::fs::read_to_string(saved_queries_file(&dir)) {
                Ok(raw) => {
                    serde_json::from_str::<serde_json::Value>(&raw)
                        .expect("the file is whole JSON");
                }
                Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::NotFound, "{error}"),
            }
            if queries.list("c1").await.expect("list works").len() == 2 {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "both writes arrive");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[tokio::test]
    async fn the_file_has_the_expected_shape() {
        let dir = scratch("saved-queries", "shape");
        let queries = SavedQueries::new(&dir);
        let created = queries.create(create("Shape")).await.expect("create works");

        let raw = std::fs::read_to_string(saved_queries_file(&dir)).expect("read works");
        assert!(raw.contains("\n  \"version\": 1"), "{raw}");
        assert!(raw.contains("\"connectionId\": null"), "{raw}");
        assert!(raw.contains("\"database\": null"), "{raw}");
        assert!(raw.contains("\"createdAt\""), "{raw}");
        assert!(raw.contains("\"updatedAt\""), "{raw}");

        let value: serde_json::Value = serde_json::from_str(&raw).expect("valid JSON");
        assert_eq!(value["version"], 1);
        assert_eq!(value["queries"][0]["id"], created.id);
        assert_eq!(value["queries"][0]["name"], "Shape");
        assert_eq!(value["queries"][0]["connectionId"], serde_json::Value::Null);
        assert_eq!(value["queries"][0]["database"], serde_json::Value::Null);

        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[tokio::test]
    async fn a_file_without_a_version_is_read_as_version_one() {
        let dir = scratch("saved-queries", "no-version");
        std::fs::create_dir_all(&dir).expect("mkdir works");
        std::fs::write(
            saved_queries_file(&dir),
            r#"{"unknown":true,"queries":[{"id":"abcd1234","name":"Hand","sql":"select 1","connectionId":"c1","database":null,"createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}]}"#,
        )
        .expect("write works");

        let listed = SavedQueries::new(&dir)
            .list("c1")
            .await
            .expect("the file is read");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "Hand");

        // The next change rewrites the file with version 1 and drops the unknown key.
        SavedQueries::new(&dir)
            .delete("abcd1234")
            .await
            .expect("delete works");
        let raw = std::fs::read_to_string(saved_queries_file(&dir)).expect("read works");
        assert!(raw.contains("\"version\": 1"), "{raw}");
        assert!(!raw.contains("unknown"), "{raw}");
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[tokio::test]
    async fn a_file_of_another_version_is_refused_and_not_overwritten() {
        let dir = scratch("saved-queries", "other-version");
        std::fs::create_dir_all(&dir).expect("mkdir works");
        let file = saved_queries_file(&dir);
        let queries = SavedQueries::new(&dir);

        for (raw, reason) in [
            (
                r#"{"version":2,"queries":[]}"#,
                "version: invalid value, expected version 1",
            ),
            (
                r#"{"version":"1","queries":[]}"#,
                "version: invalid value, expected u8",
            ),
        ] {
            std::fs::write(&file, raw).expect("write works");
            let error = queries.list("c1").await.expect_err("unknown version");
            assert_eq!(error.to_string(), refused(&file, reason), "for {raw}");

            let error = queries.create(create("New")).await.expect_err("refused");
            assert_eq!(error.to_string(), refused(&file, reason), "for {raw}");
            assert_eq!(std::fs::read_to_string(&file).expect("read works"), raw);
        }
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[tokio::test]
    async fn a_file_with_spaces_around_a_name_or_a_database_loads_as_written() {
        let dir = scratch("saved-queries", "spaced-file");
        std::fs::create_dir_all(&dir).expect("mkdir works");
        std::fs::write(
            saved_queries_file(&dir),
            r#"{"version":1,"queries":[{"id":"abcd1234","name":"  Spaced  ","sql":"select 1","connectionId":"c1","database":" shop ","createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}]}"#,
        )
        .expect("write works");

        let listed = SavedQueries::new(&dir)
            .list("c1")
            .await
            .expect("the file is read");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "  Spaced  ");
        assert_eq!(listed[0].database.as_deref(), Some(" shop "));
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[tokio::test]
    async fn timestamps_are_iso_utc_with_milliseconds() {
        let dir = scratch("saved-queries", "timestamps");
        let queries = SavedQueries::new(&dir);
        let created = queries.create(create("Time")).await.expect("create works");
        let text = created.created_at.to_string();
        assert!(text.ends_with('Z'), "{text}");
        assert_eq!(text.len(), 24, "{text}");
        assert_eq!(
            text.parse::<Timestamp>().expect("RFC 3339"),
            created.created_at
        );
        assert_eq!(created.created_at, created.updated_at);
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[tokio::test]
    async fn a_corrupt_file_is_reported_and_not_overwritten() {
        let dir = scratch("saved-queries", "corrupt");
        std::fs::create_dir_all(&dir).expect("mkdir works");
        let file = saved_queries_file(&dir);
        std::fs::write(&file, "{broken").expect("write works");
        let queries = SavedQueries::new(&dir);

        let error = queries.create(create("X")).await.expect_err("corrupt file");
        assert_eq!(
            error.to_string(),
            refused(&file, "the file is not valid JSON")
        );
        assert_eq!(
            std::fs::read_to_string(&file).expect("read works"),
            "{broken"
        );
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[tokio::test]
    async fn a_file_of_the_wrong_shape_is_reported_and_not_overwritten() {
        let dir = scratch("saved-queries", "shape-errors");
        std::fs::create_dir_all(&dir).expect("mkdir works");
        let file = saved_queries_file(&dir);
        let queries = SavedQueries::new(&dir);

        for (raw, message) in [
            (r#"{"version":1}"#, "missing field `queries`"),
            (
                r#"{"version":1,"queries":{}}"#,
                "queries: invalid value, expected a sequence",
            ),
            (
                r#"{"version":1,"queries":[{"id":"a"}]}"#,
                "queries.0: missing field `name`",
            ),
        ] {
            std::fs::write(&file, raw).expect("write works");
            let error = queries.list("c1").await.expect_err("wrong shape");
            assert_eq!(error.to_string(), refused(&file, message), "for {raw}");
            assert_eq!(std::fs::read_to_string(&file).expect("read works"), raw);
        }
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[tokio::test]
    async fn a_file_that_is_not_utf_8_is_refused_and_unchanged_by_a_create() {
        let dir = scratch("saved-queries", "not-utf8");
        std::fs::create_dir_all(&dir).expect("mkdir works");
        let file = saved_queries_file(&dir);
        let bytes = b"{\"version\":1,\"queries\":[{\"id\":\"abcd1234\",\"name\":\"caf\xe9\"}]}";
        std::fs::write(&file, bytes).expect("write works");
        let queries = SavedQueries::new(&dir);

        let error = queries.list("c1").await.expect_err("invalid UTF-8");
        assert_eq!(
            error.to_string(),
            refused(&file, "the file is not UTF-8 text"),
        );

        let error = queries
            .create(create("New"))
            .await
            .expect_err("the create is refused");
        assert!(matches!(error, SavedQueryError::File(_)), "{error}");
        assert_eq!(std::fs::read(&file).expect("read works"), bytes);
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[tokio::test]
    async fn a_missing_file_lists_empty_and_a_blank_file_is_empty() {
        let dir = scratch("saved-queries", "blank");
        let queries = SavedQueries::new(&dir);
        assert!(
            queries
                .list("c1")
                .await
                .expect("missing is empty")
                .is_empty()
        );
        std::fs::create_dir_all(&dir).expect("mkdir works");
        std::fs::write(saved_queries_file(&dir), " \n\t").expect("write works");
        assert!(queries.list("c1").await.expect("blank is empty").is_empty());
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }
}
