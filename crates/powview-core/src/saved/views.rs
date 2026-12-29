//! Saved table views.
//!
//! A view stores the filters, sort, raw SQL condition, search text and hidden columns of one table
//! of one connection and database under a name. At most 50 views belong to a table and names are
//! unique per table, ignoring case. All views live in `saved-views.json` in the data directory:
//!
//! ```json
//! { "version": 1, "views": [ { "id": "...", "name": "...", ... } ] }
//! ```
//!
//! A missing or blank file is an empty list. A file that cannot be used is refused with a message
//! that names it, and it is never overwritten, so a typo cannot wipe the saved views. A file with
//! a `version` other than 1 is refused in the same way. Reads and changes go through
//! [`SavedViews`], which holds the lock of the file and writes atomically.
//!
//! Ids come from [`crate::id`] and timestamps from [`crate::time`].
//!
//! Unknown keys are dropped when the file is rewritten, because the records are parsed into typed
//! structs. A record that does not match the expected shape is refused when the file is read.
//! Names are compared ignoring case, by their lower-case code points rather than by locale
//! collation. Two names that differ only in accents or punctuation can therefore come out in a
//! different order than a locale-aware sort would give.

use std::collections::HashSet;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::id::new_id;
use crate::json_file::{FileError, JsonStore};
use crate::query::view::{Filter, Sort};
use crate::saved::{FileVersion, NameError, check_name};
use crate::text::with_separators;
use crate::time::Timestamp;

/// Longest view name, counted in characters.
pub const SAVED_VIEW_NAME_MAX: usize = 80;

/// Longest SQL condition and search text, counted in characters.
pub(crate) const SAVED_VIEW_TEXT_MAX: usize = 10_000;

/// Most views one table may hold.
pub const SAVED_VIEW_MAX_PER_TABLE: usize = 50;

/// Most sort columns one view may hold.
pub(crate) const SAVED_VIEW_MAX_SORTS: usize = 20;

/// Most filters one view may hold.
pub(crate) const SAVED_VIEW_MAX_FILTERS: usize = 50;

/// Most hidden columns one view may hold.
pub(crate) const SAVED_VIEW_MAX_HIDDEN: usize = 2000;

/// Message for an id that no saved view uses.
const SAVED_VIEW_NOT_FOUND: &str = "Saved view not found.";

/// The file that holds the views.
const SAVED_VIEWS_FILE: &str = "saved-views.json";

/// The table a view belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedViewTarget {
    /// Connection id.
    pub connection_id: String,
    /// Database name.
    pub database: String,
    /// Schema name.
    pub schema: String,
    /// Table or view name.
    pub table: String,
}

/// A connection and database. Views of every table in it match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedViewDatabaseTarget {
    /// Connection id.
    pub connection_id: String,
    /// Database name.
    pub database: String,
}

/// The table view state that a saved view keeps.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedViewState {
    /// Sort columns, in order.
    pub sort: Vec<Sort>,
    /// Filters, combined with `AND`.
    pub filters: Vec<Filter>,
    /// Raw SQL condition; `null` when there is none.
    #[serde(rename = "where", default)]
    pub where_clause: Option<String>,
    /// Search text; `null` when there is none.
    #[serde(default)]
    pub q: Option<String>,
    /// Hidden column names, without duplicates.
    pub hidden_columns: Vec<String>,
}

/// A saved view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedView {
    /// Eight lower-case hex characters.
    pub id: String,
    /// 1-80 characters. The route trims it before it is stored.
    pub name: String,
    /// The table the view belongs to. Its four fields are stored at the top level of the record.
    #[serde(flatten)]
    pub target: SavedViewTarget,
    /// The stored state.
    pub state: SavedViewState,
    /// Creation time.
    pub created_at: Timestamp,
    /// Time of the last change.
    pub updated_at: Timestamp,
}

/// The input for creating a saved view. The route builds it from the request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedViewCreate {
    /// The table the view belongs to.
    pub target: SavedViewTarget,
    /// The name to store; checked, then stored as given. The route trims it.
    pub name: String,
    /// The state to store; checked and normalized.
    pub state: SavedViewState,
}

/// A partial update of a saved view.
///
/// An absent field keeps its value.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SavedViewPatch {
    /// The new name, or absent to keep it.
    pub name: Option<String>,
    /// The new state, or absent to keep it.
    pub state: Option<SavedViewState>,
}

/// A saved-view operation failed.
#[derive(Debug)]
pub enum SavedViewError {
    /// The name is blank.
    NameRequired,
    /// The name is longer than [`SAVED_VIEW_NAME_MAX`].
    NameTooLong,
    /// The state has more than [`SAVED_VIEW_MAX_SORTS`] sort columns.
    TooManySorts,
    /// The state has more than [`SAVED_VIEW_MAX_FILTERS`] filters.
    TooManyFilters,
    /// The state's SQL condition is longer than [`SAVED_VIEW_TEXT_MAX`].
    SqlConditionTooLong,
    /// The state's search text is longer than [`SAVED_VIEW_TEXT_MAX`].
    SearchTextTooLong,
    /// The state has more than [`SAVED_VIEW_MAX_HIDDEN`] hidden columns.
    TooManyHiddenColumns,
    /// The table already has [`SAVED_VIEW_MAX_PER_TABLE`] views.
    TooManyViews,
    /// Another view of the same table uses the name, ignoring case.
    DuplicateName(String),
    /// No saved view has the requested id.
    NotFound,
    /// The file could not be read or written, or it cannot be used.
    File(FileError),
    /// The operating system did not provide random bytes for a new id.
    Random(getrandom::Error),
}

impl std::fmt::Display for SavedViewError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NameRequired => formatter.write_str("Name is required."),
            Self::NameTooLong => write!(
                formatter,
                "Name must be {} characters or fewer.",
                with_separators(SAVED_VIEW_NAME_MAX)
            ),
            Self::TooManySorts => write!(
                formatter,
                "Too many sort columns (max {}).",
                with_separators(SAVED_VIEW_MAX_SORTS)
            ),
            Self::TooManyFilters => write!(
                formatter,
                "Too many filters (max {}).",
                with_separators(SAVED_VIEW_MAX_FILTERS)
            ),
            Self::SqlConditionTooLong => write!(
                formatter,
                "The SQL condition is too long (max {} characters).",
                with_separators(SAVED_VIEW_TEXT_MAX)
            ),
            Self::SearchTextTooLong => write!(
                formatter,
                "The search text is too long (max {} characters).",
                with_separators(SAVED_VIEW_TEXT_MAX)
            ),
            Self::TooManyHiddenColumns => write!(
                formatter,
                "Too many hidden columns (max {}).",
                with_separators(SAVED_VIEW_MAX_HIDDEN)
            ),
            Self::TooManyViews => write!(
                formatter,
                "This table already has {} saved views. Delete one first.",
                with_separators(SAVED_VIEW_MAX_PER_TABLE)
            ),
            Self::DuplicateName(name) => write!(
                formatter,
                "A view named \"{name}\" already exists for this table."
            ),
            Self::NotFound => formatter.write_str(SAVED_VIEW_NOT_FOUND),
            Self::File(error) => error.fmt(formatter),
            Self::Random(error) => write!(formatter, "could not generate random bytes: {error}"),
        }
    }
}

impl std::error::Error for SavedViewError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::File(error) => Some(error),
            Self::Random(error) => Some(error),
            Self::NameRequired
            | Self::NameTooLong
            | Self::TooManySorts
            | Self::TooManyFilters
            | Self::SqlConditionTooLong
            | Self::SearchTextTooLong
            | Self::TooManyHiddenColumns
            | Self::TooManyViews
            | Self::DuplicateName(_)
            | Self::NotFound => None,
        }
    }
}

impl From<FileError> for SavedViewError {
    fn from(error: FileError) -> Self {
        Self::File(error)
    }
}

impl From<NameError> for SavedViewError {
    fn from(error: NameError) -> Self {
        match error {
            NameError::Blank => Self::NameRequired,
            NameError::TooLong => Self::NameTooLong,
        }
    }
}

/// The on-disk file. A missing `version` reads as 1; any other version is refused.
#[derive(Debug, Default, Serialize, Deserialize)]
struct SavedViewsFile {
    #[serde(default)]
    version: FileVersion,
    views: Vec<SavedView>,
}

/// The saved table views of one data folder.
///
/// Clones share the lock of the file. Reads see the file as it is on disk, with no cache.
/// Changes run one after the other, so two quick saves cannot lose each other's change.
#[derive(Debug, Clone)]
pub struct SavedViews {
    store: JsonStore<SavedViewsFile>,
}

impl SavedViews {
    /// The saved views of the data folder `data_dir`. Nothing is read until the first call.
    pub fn new(data_dir: &Path) -> Self {
        Self {
            store: JsonStore::new(data_dir.join(SAVED_VIEWS_FILE)),
        }
    }

    /// The views of one table, sorted by name ignoring case.
    ///
    /// # Errors
    /// [`SavedViewError::File`] when the file cannot be read or is not usable.
    pub async fn list(&self, target: SavedViewTarget) -> Result<Vec<SavedView>, SavedViewError> {
        Ok(self
            .store
            .read(move |file| table_views(file.views, &target))
            .await?)
    }

    /// The views of every table in one database, sorted by schema, table and view name.
    ///
    /// # Errors
    /// [`SavedViewError::File`] when the file cannot be read or is not usable.
    pub async fn list_for_database(
        &self,
        target: SavedViewDatabaseTarget,
    ) -> Result<Vec<SavedView>, SavedViewError> {
        Ok(self
            .store
            .read(move |file| database_views(file.views, &target))
            .await?)
    }

    /// Adds a saved view and returns it as stored.
    ///
    /// # Errors
    /// Reading or writing the file failed, the input is not valid, the name is taken, the table is
    /// full, or no id could be generated. A failed create writes nothing.
    pub async fn create(&self, input: SavedViewCreate) -> Result<SavedView, SavedViewError> {
        self.store
            .change(move |file| {
                assert_room(&file.views, &input.target)?;
                let id =
                    new_id(|candidate: &str| file.views.iter().any(|view| view.id == candidate))
                        .map_err(SavedViewError::Random)?;
                let view = new_view_record(input, id, Timestamp::now())?;
                assert_unique_name(&file.views, &view.target, &view.name, None)?;
                file.views.push(view.clone());
                Ok(view)
            })
            .await
    }

    /// Changes a saved view and returns it as stored.
    ///
    /// # Errors
    /// [`SavedViewError::NotFound`], an invalid patch, a taken name, or the file cannot be read or
    /// written. A failed update writes nothing.
    pub async fn update(
        &self,
        id: &str,
        patch: SavedViewPatch,
    ) -> Result<SavedView, SavedViewError> {
        let id = id.to_owned();
        self.store
            .change(move |file| {
                let index = file
                    .views
                    .iter()
                    .position(|view| view.id == id)
                    .ok_or(SavedViewError::NotFound)?;
                let renamed = patch.name.is_some();
                apply_view_patch(&mut file.views[index], patch, Timestamp::now())?;
                if renamed {
                    let view = &file.views[index];
                    assert_unique_name(&file.views, &view.target, &view.name, Some(id.as_str()))?;
                }
                Ok(file.views[index].clone())
            })
            .await
    }

    /// Deletes a saved view.
    ///
    /// # Errors
    /// [`SavedViewError::NotFound`], or the file cannot be read or written.
    pub async fn delete(&self, id: &str) -> Result<(), SavedViewError> {
        let id = id.to_owned();
        self.store
            .change(move |file| {
                if !file.views.iter().any(|view| view.id == id) {
                    return Err(SavedViewError::NotFound);
                }
                file.views.retain(|view| view.id != id);
                Ok(())
            })
            .await
    }
}

/// Checks the limits of a view state, except the hidden columns, which [`clean_state`] counts.
///
/// # Errors
/// The matching [`SavedViewError`] for the first limit that is passed.
fn check_state(state: &SavedViewState) -> Result<(), SavedViewError> {
    if state.sort.len() > SAVED_VIEW_MAX_SORTS {
        return Err(SavedViewError::TooManySorts);
    }
    if state.filters.len() > SAVED_VIEW_MAX_FILTERS {
        return Err(SavedViewError::TooManyFilters);
    }
    if state
        .where_clause
        .as_deref()
        .map_or(0, |text| text.chars().count())
        > SAVED_VIEW_TEXT_MAX
    {
        return Err(SavedViewError::SqlConditionTooLong);
    }
    if state.q.as_deref().map_or(0, |text| text.chars().count()) > SAVED_VIEW_TEXT_MAX {
        return Err(SavedViewError::SearchTextTooLong);
    }
    Ok(())
}

/// Checks the limits of a view state and returns it in its stored form.
///
/// Blank `where`/`q` become `null`; non-blank text keeps its whitespace.
/// Hidden columns are deduplicated in first-seen order, and the limit of [`SAVED_VIEW_MAX_HIDDEN`]
/// applies to the columns that remain: a repeated column is stored once.
///
/// # Errors
/// The matching [`SavedViewError`] for the first limit that is passed.
pub(crate) fn clean_state(state: SavedViewState) -> Result<SavedViewState, SavedViewError> {
    check_state(&state)?;
    let mut hidden_columns = state.hidden_columns;
    let mut seen = HashSet::new();
    hidden_columns.retain(|column| seen.insert(column.clone()));
    if hidden_columns.len() > SAVED_VIEW_MAX_HIDDEN {
        return Err(SavedViewError::TooManyHiddenColumns);
    }
    Ok(SavedViewState {
        sort: state.sort,
        filters: state.filters,
        where_clause: state.where_clause.filter(|text| !text.trim().is_empty()),
        q: state.q.filter(|text| !text.trim().is_empty()),
        hidden_columns,
    })
}

/// The views of one table, sorted by name case-insensitively, then by id.
fn table_views(views: Vec<SavedView>, target: &SavedViewTarget) -> Vec<SavedView> {
    let mut matching: Vec<SavedView> = views
        .into_iter()
        .filter(|view| view.target == *target)
        .collect();
    matching.sort_by_cached_key(|view| (view.name.to_lowercase(), view.id.clone()));
    matching
}

/// The views of one database, sorted by schema, table and view name, all
/// case-insensitively, then by id.
fn database_views(views: Vec<SavedView>, target: &SavedViewDatabaseTarget) -> Vec<SavedView> {
    let mut matching: Vec<SavedView> = views
        .into_iter()
        .filter(|view| {
            view.target.connection_id == target.connection_id
                && view.target.database == target.database
        })
        .collect();
    matching.sort_by_cached_key(|view| {
        (
            view.target.schema.to_lowercase(),
            view.target.table.to_lowercase(),
            view.name.to_lowercase(),
            view.id.clone(),
        )
    });
    matching
}

/// Fails when the table already has [`SAVED_VIEW_MAX_PER_TABLE`] views.
///
/// # Errors
/// [`SavedViewError::TooManyViews`].
fn assert_room(views: &[SavedView], target: &SavedViewTarget) -> Result<(), SavedViewError> {
    let count = views.iter().filter(|view| view.target == *target).count();
    if count >= SAVED_VIEW_MAX_PER_TABLE {
        return Err(SavedViewError::TooManyViews);
    }
    Ok(())
}

/// Fails when another view of the same table has this name (ignoring case).
/// `except_id` is the view being renamed, which may keep its own name.
///
/// # Errors
/// [`SavedViewError::DuplicateName`] with the name as given.
fn assert_unique_name(
    views: &[SavedView],
    target: &SavedViewTarget,
    name: &str,
    except_id: Option<&str>,
) -> Result<(), SavedViewError> {
    let wanted = name.to_lowercase();
    let taken = views.iter().any(|view| {
        view.target == *target
            && Some(view.id.as_str()) != except_id
            && view.name.to_lowercase() == wanted
    });
    if taken {
        return Err(SavedViewError::DuplicateName(name.to_owned()));
    }
    Ok(())
}

/// Builds a new record from validated input. The name and the state are checked here, once.
///
/// # Errors
/// The name check of [`check_name`] and the state check of [`clean_state`].
fn new_view_record(
    input: SavedViewCreate,
    id: String,
    now: Timestamp,
) -> Result<SavedView, SavedViewError> {
    check_name(&input.name, SAVED_VIEW_NAME_MAX)?;
    let state = clean_state(input.state)?;
    Ok(SavedView {
        id,
        name: input.name,
        target: input.target,
        state,
        created_at: now,
        updated_at: now,
    })
}

/// Applies a patch to a view and sets its `updated_at` to `now`. `createdAt` is unchanged. The
/// name and the state are checked here, once.
///
/// Fields left absent keep their value. Every check runs before the first field changes, so a
/// refused patch leaves the view as it was.
///
/// # Errors
/// The name check of [`check_name`] and the state check of [`clean_state`].
fn apply_view_patch(
    view: &mut SavedView,
    patch: SavedViewPatch,
    now: Timestamp,
) -> Result<(), SavedViewError> {
    if let Some(name) = &patch.name {
        check_name(name, SAVED_VIEW_NAME_MAX)?;
    }
    let state = patch.state.map(clean_state).transpose()?;
    if let Some(name) = patch.name {
        view.name = name;
    }
    if let Some(state) = state {
        view.state = state;
    }
    view.updated_at = now;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::view::{FilterOperator, SortDirection};
    use crate::saved::test_support::{refused, scratch};
    use std::path::PathBuf;

    const NOW: &str = "2026-01-01T00:00:00.000Z";
    const LATER: &str = "2026-02-01T00:00:00.000Z";

    fn time(text: &str) -> Timestamp {
        text.parse().expect("a time in RFC 3339 form")
    }

    fn saved_views_file(dir: &Path) -> PathBuf {
        dir.join(SAVED_VIEWS_FILE)
    }

    fn target() -> SavedViewTarget {
        SavedViewTarget {
            connection_id: "c1".to_owned(),
            database: "shop".to_owned(),
            schema: "public".to_owned(),
            table: "orders".to_owned(),
        }
    }

    fn empty_state() -> SavedViewState {
        SavedViewState::default()
    }

    fn view(over: impl FnOnce(&mut SavedView)) -> SavedView {
        let mut view = SavedView {
            id: "a".to_owned(),
            name: "View".to_owned(),
            target: target(),
            state: empty_state(),
            created_at: time(NOW),
            updated_at: time(NOW),
        };
        over(&mut view);
        view
    }

    fn create(name: &str) -> SavedViewCreate {
        SavedViewCreate {
            target: target(),
            name: name.to_owned(),
            state: empty_state(),
        }
    }

    #[test]
    fn names_are_refused_when_blank_or_longer_than_the_limit() {
        let name = |name: &str| new_view_record(create(name), "abc12345".to_owned(), time(NOW));
        assert_eq!(
            name("  Open orders  ").expect("valid").name,
            "  Open orders  "
        );
        assert_eq!(
            name("   ").expect_err("blank").to_string(),
            "Name is required."
        );
        assert_eq!(
            name(&"x".repeat(81)).expect_err("too long").to_string(),
            "Name must be 80 characters or fewer."
        );
        assert!(name(&"x".repeat(80)).is_ok());
        // Length counts characters: an emoji is one character.
        assert!(name(&"😀".repeat(80)).is_ok());
        assert!(name(&"😀".repeat(81)).is_err());
    }

    #[tokio::test]
    async fn a_table_name_with_a_leading_space_is_its_own_table() {
        let dir = scratch("saved-views", "space-table");
        let views = SavedViews::new(&dir);
        let spaced = SavedViewTarget {
            table: " t".to_owned(),
            ..target()
        };
        let plain = SavedViewTarget {
            table: "t".to_owned(),
            ..target()
        };
        let for_spaced = views
            .create(SavedViewCreate {
                target: spaced.clone(),
                ..create("Same")
            })
            .await
            .expect("create works");
        let for_plain = views
            .create(SavedViewCreate {
                target: plain.clone(),
                ..create("Same")
            })
            .await
            .expect("create works");

        let listed = views.list(spaced).await.expect("list works");
        assert_eq!(listed, vec![for_spaced]);
        let listed = views.list(plain).await.expect("list works");
        assert_eq!(listed, vec![for_plain]);
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[tokio::test]
    async fn a_file_with_spaces_around_a_view_name_loads_as_written() {
        let dir = scratch("saved-views", "spaced-view-file");
        std::fs::create_dir_all(&dir).expect("mkdir works");
        std::fs::write(
            saved_views_file(&dir),
            r#"{"version":1,"views":[{"id":"abcd1234","name":" Open ","connectionId":"c1","database":"shop","schema":"public","table":"orders","state":{"sort":[],"filters":[],"where":null,"q":null,"hiddenColumns":[]},"createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}]}"#,
        )
        .expect("write works");

        let listed = SavedViews::new(&dir)
            .list(target())
            .await
            .expect("the file is read");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, " Open ");
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[test]
    fn clean_state_enforces_the_limits() {
        let sorts = |count: usize| {
            (0..count)
                .map(|_| Sort {
                    column: "a".to_owned(),
                    direction: SortDirection::Asc,
                })
                .collect::<Vec<_>>()
        };
        let filters = |count: usize| {
            (0..count)
                .map(|_| Filter {
                    column: "a".to_owned(),
                    op: FilterOperator::IsNull,
                    value: None,
                })
                .collect::<Vec<_>>()
        };
        let hidden = |count: usize| (0..count).map(|index| format!("col{index}")).collect();

        let error = clean_state(SavedViewState {
            hidden_columns: hidden(2001),
            ..empty_state()
        })
        .expect_err("too many hidden");
        assert_eq!(error.to_string(), "Too many hidden columns (max 2,000).");

        let error = clean_state(SavedViewState {
            sort: sorts(21),
            ..empty_state()
        })
        .expect_err("too many sorts");
        assert!(error.to_string().contains("max 20"), "{error}");

        let error = clean_state(SavedViewState {
            filters: filters(51),
            ..empty_state()
        })
        .expect_err("too many filters");
        assert!(error.to_string().contains("max 50"), "{error}");

        let error = clean_state(SavedViewState {
            where_clause: Some("x".repeat(10_001)),
            ..empty_state()
        })
        .expect_err("where too long");
        assert!(error.to_string().contains("SQL condition"), "{error}");

        let error = clean_state(SavedViewState {
            q: Some("x".repeat(10_001)),
            ..empty_state()
        })
        .expect_err("q too long");
        assert!(error.to_string().contains("search text"), "{error}");

        assert_eq!(
            clean_state(SavedViewState {
                where_clause: Some("x".repeat(10_000)),
                ..empty_state()
            })
            .expect("fits")
            .where_clause
            .expect("kept")
            .len(),
            10_000
        );
    }

    #[test]
    fn the_limit_messages_show_the_limits_with_separators() {
        assert_eq!(
            SavedViewError::SqlConditionTooLong.to_string(),
            "The SQL condition is too long (max 10,000 characters)."
        );
        assert_eq!(
            SavedViewError::SearchTextTooLong.to_string(),
            "The search text is too long (max 10,000 characters)."
        );
    }

    #[test]
    fn hidden_columns_are_counted_after_duplicates_are_removed() {
        let column = |name: &str| name.to_owned();
        let repeated = clean_state(SavedViewState {
            hidden_columns: vec![column("a"); 2001],
            ..empty_state()
        })
        .expect("one column, repeated, is within the limit");
        assert_eq!(repeated.hidden_columns, ["a"]);

        let distinct = (0..SAVED_VIEW_MAX_HIDDEN).map(|index| format!("col{index}"));
        let with_repeats: Vec<String> = distinct.clone().chain(distinct).collect();
        let kept = clean_state(SavedViewState {
            hidden_columns: with_repeats,
            ..empty_state()
        })
        .expect("2000 distinct columns are within the limit");
        assert_eq!(kept.hidden_columns.len(), SAVED_VIEW_MAX_HIDDEN);

        let error = clean_state(SavedViewState {
            hidden_columns: (0..=SAVED_VIEW_MAX_HIDDEN)
                .map(|index| format!("col{index}"))
                .collect(),
            ..empty_state()
        })
        .expect_err("2001 distinct columns are too many");
        assert_eq!(error.to_string(), "Too many hidden columns (max 2,000).");
    }

    #[test]
    fn clean_state_nulls_blank_text_and_deduplicates_hidden_columns() {
        let clean = clean_state(SavedViewState {
            sort: vec![Sort {
                column: "id".to_owned(),
                direction: SortDirection::Desc,
            }],
            filters: vec![Filter {
                column: "name".to_owned(),
                op: FilterOperator::IsNull,
                value: None,
            }],
            where_clause: Some("   ".to_owned()),
            q: Some(String::new()),
            hidden_columns: vec!["a".to_owned(), "b".to_owned(), "a".to_owned()],
        })
        .expect("valid");

        assert_eq!(clean.where_clause, None);
        assert_eq!(clean.q, None);
        assert_eq!(clean.hidden_columns, ["a", "b"]);
        assert_eq!(
            clean.filters,
            [Filter {
                column: "name".to_owned(),
                op: FilterOperator::IsNull,
                value: None,
            }]
        );

        // Non-blank text keeps its whitespace; it is only tested for blankness.
        let kept = clean_state(SavedViewState {
            where_clause: Some(" a > 1 ".to_owned()),
            q: Some(" hello ".to_owned()),
            ..empty_state()
        })
        .expect("valid");
        assert_eq!(kept.where_clause.as_deref(), Some(" a > 1 "));
        assert_eq!(kept.q.as_deref(), Some(" hello "));
    }

    #[test]
    fn a_target_matches_only_when_all_four_parts_are_equal() {
        let target = target();
        assert!(view(|_| {}).target == target);
        assert!(view(|view| view.target.table = "users".to_owned()).target != target);
        assert!(view(|view| view.target.schema = "sales".to_owned()).target != target);
        assert!(view(|view| view.target.database = "other".to_owned()).target != target);
        assert!(view(|view| view.target.connection_id = "c2".to_owned()).target != target);
    }

    #[test]
    fn table_views_keeps_one_table_and_sorts_by_name_ignoring_case() {
        let list = vec![
            view(|view| {
                view.id = "1".to_owned();
                view.name = "banana".to_owned();
            }),
            view(|view| {
                view.id = "2".to_owned();
                view.name = "Apple".to_owned();
            }),
            view(|view| {
                view.id = "3".to_owned();
                view.name = "cherry".to_owned();
                view.target.table = "users".to_owned();
            }),
            view(|view| {
                view.id = "4".to_owned();
                view.name = "apple2".to_owned();
            }),
        ];
        let ids: Vec<String> = table_views(list.clone(), &target())
            .into_iter()
            .map(|view| view.id)
            .collect();
        assert_eq!(ids, ["2", "4", "1"]);
        assert_eq!(list[0].id, "1");
    }

    #[test]
    fn database_views_keeps_one_database_and_sorts_by_table_then_name() {
        let list = vec![
            view(|view| {
                view.id = "1".to_owned();
                view.name = "zeta".to_owned();
            }),
            view(|view| {
                view.id = "2".to_owned();
                view.name = "Alpha".to_owned();
                view.target.table = "users".to_owned();
            }),
            view(|view| {
                view.id = "3".to_owned();
                view.name = "beta".to_owned();
            }),
            view(|view| {
                view.id = "4".to_owned();
                view.name = "gamma".to_owned();
                view.target.schema = "archive".to_owned();
            }),
            view(|view| {
                view.id = "5".to_owned();
                view.name = "delta".to_owned();
                view.target.table = "Accounts".to_owned();
            }),
            view(|view| {
                view.id = "6".to_owned();
                view.name = "other db".to_owned();
                view.target.database = "other".to_owned();
            }),
            view(|view| {
                view.id = "7".to_owned();
                view.name = "other conn".to_owned();
                view.target.connection_id = "c2".to_owned();
                view.target.table = "accounts".to_owned();
            }),
        ];
        let target = SavedViewDatabaseTarget {
            connection_id: "c1".to_owned(),
            database: "shop".to_owned(),
        };
        // archive.orders, public.Accounts, public.orders (beta before zeta), public.users
        let ids: Vec<String> = database_views(list.clone(), &target)
            .into_iter()
            .map(|view| view.id)
            .collect();
        assert_eq!(ids, ["4", "5", "3", "1", "2"]);
        assert_eq!(list[0].id, "1");
    }

    #[test]
    fn assert_unique_name_rejects_another_view_with_the_same_name_ignoring_case() {
        let list = vec![view(|view| {
            view.id = "1".to_owned();
            view.name = "Open orders".to_owned();
        })];
        let error =
            assert_unique_name(&list, &target(), "open ORDERS", None).expect_err("name taken");
        assert_eq!(
            error.to_string(),
            "A view named \"open ORDERS\" already exists for this table."
        );

        let mut other_table = target();
        other_table.table = "users".to_owned();
        assert!(assert_unique_name(&list, &other_table, "Open orders", None).is_ok());
        assert!(assert_unique_name(&list, &target(), "Open orders", Some("1")).is_ok());
    }

    #[test]
    fn assert_room_allows_fifty_views_per_table() {
        let fifty: Vec<SavedView> = (0..50)
            .map(|index| {
                view(|view| {
                    view.id = format!("v{index}");
                    view.name = format!("V{index}");
                })
            })
            .collect();

        assert!(assert_room(&fifty[..49], &target()).is_ok());
        let error = assert_room(&fifty, &target()).expect_err("full");
        assert_eq!(
            error.to_string(),
            "This table already has 50 saved views. Delete one first."
        );

        let other_table: Vec<SavedView> = fifty
            .iter()
            .map(|view| {
                let mut view = view.clone();
                view.target.table = "users".to_owned();
                view
            })
            .collect();
        assert!(assert_room(&other_table, &target()).is_ok());
    }

    #[test]
    fn new_view_record_keeps_the_name_as_given() {
        let record =
            new_view_record(create(" Open "), "abc12345".to_owned(), time(NOW)).expect("valid");
        assert_eq!(
            record,
            SavedView {
                id: "abc12345".to_owned(),
                name: " Open ".to_owned(),
                target: target(),
                state: empty_state(),
                created_at: time(NOW),
                updated_at: time(NOW),
            }
        );
    }

    #[test]
    fn apply_view_patch_keeps_untouched_fields_and_bumps_updated_at() {
        let base = view(|view| {
            view.state.q = Some("x".to_owned());
        });

        let mut renamed = base.clone();
        apply_view_patch(
            &mut renamed,
            SavedViewPatch {
                name: Some(" New ".to_owned()),
                ..SavedViewPatch::default()
            },
            time(LATER),
        )
        .expect("valid");
        assert_eq!(renamed.name, " New ", "stored as given");
        assert_eq!(renamed.state, base.state);
        assert_eq!(renamed.updated_at, time(LATER));
        assert_eq!(renamed.created_at, base.created_at);

        let mut restated = base.clone();
        apply_view_patch(
            &mut restated,
            SavedViewPatch {
                state: Some(SavedViewState {
                    where_clause: Some("a > 1".to_owned()),
                    ..empty_state()
                }),
                ..SavedViewPatch::default()
            },
            time(LATER),
        )
        .expect("valid");
        assert_eq!(restated.name, "View");
        assert_eq!(restated.state.where_clause.as_deref(), Some("a > 1"));

        let mut refused = base.clone();
        let error = apply_view_patch(
            &mut refused,
            SavedViewPatch {
                name: Some(String::new()),
                state: Some(SavedViewState {
                    where_clause: Some("a > 1".to_owned()),
                    ..empty_state()
                }),
            },
            time(LATER),
        )
        .expect_err("blank name");
        assert_eq!(error.to_string(), "Name is required.");
        assert_eq!(refused, base, "a refused patch changes nothing");
    }

    #[tokio::test]
    async fn the_file_of_a_view_keeps_the_target_at_the_top_level_of_the_record() {
        let record = view(|view| {
            view.state.q = Some("hello".to_owned());
        });
        // The flattened target sits between `name` and `state`.
        assert_eq!(
            serde_json::to_string(&record).expect("serializes"),
            format!(
                "{{\"id\":\"a\",\"name\":\"View\",\"connectionId\":\"c1\",\"database\":\"shop\",\
                 \"schema\":\"public\",\"table\":\"orders\",\
                 \"state\":{{\"sort\":[],\"filters\":[],\"where\":null,\"q\":\"hello\",\
                 \"hiddenColumns\":[]}},\"createdAt\":\"{NOW}\",\"updatedAt\":\"{NOW}\"}}"
            )
        );

        let dir = scratch("saved-views", "flattened");
        std::fs::create_dir_all(&dir).expect("mkdir works");
        std::fs::write(
            saved_views_file(&dir),
            format!(
                "{{\"version\":1,\"views\":[{}]}}",
                serde_json::to_string(&record).expect("serializes")
            ),
        )
        .expect("write works");
        let listed = SavedViews::new(&dir)
            .list(target())
            .await
            .expect("the file is read");
        assert_eq!(listed, [record]);
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[test]
    fn the_state_keeps_the_stored_shape() {
        let state: SavedViewState = serde_json::from_str(
            r#"{
                "sort": [{"column": "id", "direction": "desc"}],
                "filters": [{"column": "name", "op": "is_null"}, {"column": "x", "op": "eq", "value": ""}],
                "where": null,
                "q": "hello",
                "hiddenColumns": ["a"]
            }"#,
        )
        .expect("state parses");
        assert_eq!(state.where_clause, None);
        assert_eq!(state.q.as_deref(), Some("hello"));
        assert_eq!(state.hidden_columns, ["a"]);
        assert_eq!(state.sort[0].direction, SortDirection::Desc);
        assert_eq!(state.filters[0].value, None);
        assert_eq!(state.filters[1].value.as_deref(), Some(""));

        let text = serde_json::to_string(&state).expect("state serializes");
        assert!(text.contains("\"where\":null"), "{text}");
        assert!(text.contains("\"hiddenColumns\":[\"a\"]"), "{text}");
        assert!(!text.contains("whereClause"), "{text}");
        assert!(!text.contains("where_clause"), "{text}");
    }

    #[tokio::test]
    async fn create_list_update_delete_through_a_temp_data_dir() {
        let dir = scratch("saved-views", "crud");
        let views = SavedViews::new(&dir);

        let open = views
            .create(SavedViewCreate {
                state: SavedViewState {
                    q: Some("a".to_owned()),
                    ..empty_state()
                },
                ..create("Open")
            })
            .await
            .expect("create works");
        let users = views
            .create(SavedViewCreate {
                target: SavedViewTarget {
                    table: "users".to_owned(),
                    ..target()
                },
                ..create("Active")
            })
            .await
            .expect("create works");
        assert_eq!(open.id.len(), 8);

        let listed: Vec<String> = views
            .list(target())
            .await
            .expect("list works")
            .into_iter()
            .map(|view| view.name)
            .collect();
        assert_eq!(listed, ["Open"]);
        assert_eq!(
            views
                .list(SavedViewTarget {
                    table: "users".to_owned(),
                    ..target()
                })
                .await
                .expect("list works")
                .iter()
                .map(|view| view.id.clone())
                .collect::<Vec<_>>(),
            std::slice::from_ref(&users.id)
        );

        let renamed = views
            .update(
                &open.id,
                SavedViewPatch {
                    name: Some("Open orders".to_owned()),
                    ..SavedViewPatch::default()
                },
            )
            .await
            .expect("update works");
        assert_eq!(renamed.name, "Open orders");
        assert_eq!(renamed.state.q.as_deref(), Some("a"));

        let restated = views
            .update(
                &open.id,
                SavedViewPatch {
                    state: Some(SavedViewState {
                        hidden_columns: vec!["id".to_owned()],
                        ..empty_state()
                    }),
                    ..SavedViewPatch::default()
                },
            )
            .await
            .expect("update works");
        assert_eq!(restated.state.hidden_columns, ["id"]);

        views.delete(&open.id).await.expect("delete works");
        assert!(views.list(target()).await.expect("list works").is_empty());
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[tokio::test]
    async fn names_are_unique_per_table_ignoring_case_and_a_view_may_keep_its_own_name() {
        let dir = scratch("saved-views", "unique");
        let views = SavedViews::new(&dir);
        let first = views.create(create("Open")).await.expect("create works");

        let error = views.create(create("OPEN")).await.expect_err("taken");
        assert!(error.to_string().contains("already exists for this table"));

        // The same name on another table is fine.
        views
            .create(SavedViewCreate {
                target: SavedViewTarget {
                    table: "users".to_owned(),
                    ..target()
                },
                ..create("Open")
            })
            .await
            .expect("create works");

        let kept = views
            .update(
                &first.id,
                SavedViewPatch {
                    name: Some("open".to_owned()),
                    ..SavedViewPatch::default()
                },
            )
            .await
            .expect("own name is allowed");
        assert_eq!(kept.name, "open");

        let second = views.create(create("Other")).await.expect("create works");
        let error = views
            .update(
                &second.id,
                SavedViewPatch {
                    name: Some("Open".to_owned()),
                    ..SavedViewPatch::default()
                },
            )
            .await
            .expect_err("taken");
        assert!(error.to_string().contains("already exists for this table"));

        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[tokio::test]
    async fn invalid_input_writes_nothing() {
        let dir = scratch("saved-views", "invalid");
        let error = SavedViews::new(&dir)
            .create(SavedViewCreate {
                name: "   ".to_owned(),
                ..create("unused")
            })
            .await
            .expect_err("blank name");
        assert_eq!(error.to_string(), "Name is required.");
        assert!(!saved_views_file(&dir).exists(), "no file is written");
    }

    #[tokio::test]
    async fn a_table_holds_at_most_fifty_views() {
        let dir = scratch("saved-views", "room");
        let views = SavedViews::new(&dir);
        for index in 0..50 {
            views
                .create(create(&format!("V{index}")))
                .await
                .expect("create works");
        }
        let error = views.create(create("One more")).await.expect_err("full");
        assert!(error.to_string().contains("already has 50 saved views"));
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[tokio::test]
    async fn list_for_database_returns_every_table_in_the_database() {
        let dir = scratch("saved-views", "database");
        let views = SavedViews::new(&dir);
        let orders = views.create(create("Open")).await.expect("create works");
        let users = views
            .create(SavedViewCreate {
                target: SavedViewTarget {
                    table: "users".to_owned(),
                    ..target()
                },
                ..create("Active")
            })
            .await
            .expect("create works");
        views
            .create(SavedViewCreate {
                target: SavedViewTarget {
                    database: "other".to_owned(),
                    ..target()
                },
                ..create("Elsewhere")
            })
            .await
            .expect("create works");

        let listed = views
            .list_for_database(SavedViewDatabaseTarget {
                connection_id: "c1".to_owned(),
                database: "shop".to_owned(),
            })
            .await
            .expect("list works");
        let ids: Vec<&str> = listed.iter().map(|view| view.id.as_str()).collect();
        assert_eq!(ids, [orders.id.as_str(), users.id.as_str()]);
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[tokio::test]
    async fn unknown_ids_report_not_found() {
        let dir = scratch("saved-views", "not-found");
        std::fs::create_dir_all(&dir).expect("mkdir works");
        let views = SavedViews::new(&dir);
        let error = views
            .update(
                "nope0000",
                SavedViewPatch {
                    name: Some("x".to_owned()),
                    ..SavedViewPatch::default()
                },
            )
            .await
            .expect_err("missing id");
        assert_eq!(error.to_string(), "Saved view not found.");

        let error = views.delete("nope0000").await.expect_err("missing id");
        assert_eq!(error.to_string(), "Saved view not found.");

        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_saves_do_not_lose_each_other() {
        let dir = scratch("saved-views", "concurrent");
        let views = SavedViews::new(&dir);
        let mut tasks = Vec::new();
        for index in 0..25 {
            let views = views.clone();
            tasks.push(tokio::spawn(async move {
                views
                    .create(create(&format!("V{index}")))
                    .await
                    .expect("create works");
            }));
        }
        for task in tasks {
            task.await.expect("task does not panic");
        }

        let all = views.list(target()).await.expect("list works");
        assert_eq!(all.len(), 25);
        assert_eq!(
            all.iter()
                .map(|view| &view.id)
                .collect::<HashSet<_>>()
                .len(),
            25
        );
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[tokio::test]
    async fn the_file_has_the_expected_shape() {
        let dir = scratch("saved-views", "shape");
        let created = SavedViews::new(&dir)
            .create(create("Shape"))
            .await
            .expect("create works");

        let raw = std::fs::read_to_string(saved_views_file(&dir)).expect("read works");
        assert!(raw.contains("\n  \"version\": 1"), "{raw}");
        assert!(raw.contains("\"hiddenColumns\": []"), "{raw}");
        assert!(raw.contains("\"where\": null"), "{raw}");
        assert!(raw.contains("\"createdAt\""), "{raw}");
        assert!(raw.contains("\"updatedAt\""), "{raw}");

        let value: serde_json::Value = serde_json::from_str(&raw).expect("valid JSON");
        assert_eq!(value["version"], 1);
        assert_eq!(value["views"][0]["id"], created.id);
        assert_eq!(value["views"][0]["name"], "Shape");
        assert_eq!(value["views"][0]["connectionId"], "c1");
        assert_eq!(value["views"][0]["state"]["where"], serde_json::Value::Null);

        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[tokio::test]
    async fn timestamps_are_iso_utc_with_milliseconds() {
        let dir = scratch("saved-views", "timestamps");
        let created = SavedViews::new(&dir)
            .create(create("Time"))
            .await
            .expect("create works");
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
        let dir = scratch("saved-views", "corrupt");
        std::fs::create_dir_all(&dir).expect("mkdir works");
        let file = saved_views_file(&dir);
        std::fs::write(&file, "{broken").expect("write works");

        let error = SavedViews::new(&dir)
            .create(create("X"))
            .await
            .expect_err("corrupt file");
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
        let dir = scratch("saved-views", "shape-errors");
        std::fs::create_dir_all(&dir).expect("mkdir works");
        let file = saved_views_file(&dir);
        let views = SavedViews::new(&dir);

        for (raw, message) in [
            (r#"{"version":1}"#, "missing field `views`"),
            (
                r#"{"version":1,"views":{}}"#,
                "views: invalid value, expected a sequence",
            ),
            (
                r#"{"version":1,"views":[{"id":"a"}]}"#,
                "views.0: missing field `name`",
            ),
        ] {
            std::fs::write(&file, raw).expect("write works");
            let error = views.list(target()).await.expect_err("wrong shape");
            assert_eq!(error.to_string(), refused(&file, message), "for {raw}");
            assert_eq!(std::fs::read_to_string(&file).expect("read works"), raw);
        }
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[tokio::test]
    async fn a_file_that_is_not_utf_8_is_refused_and_unchanged_by_a_create() {
        let dir = scratch("saved-views", "not-utf8");
        std::fs::create_dir_all(&dir).expect("mkdir works");
        let file = saved_views_file(&dir);
        let bytes = b"{\"version\":1,\"views\":[{\"id\":\"abcd1234\",\"name\":\"caf\xe9\"}]}";
        std::fs::write(&file, bytes).expect("write works");
        let views = SavedViews::new(&dir);

        let error = views.list(target()).await.expect_err("invalid UTF-8");
        assert_eq!(
            error.to_string(),
            refused(&file, "the file is not UTF-8 text"),
        );

        let error = views
            .create(create("New"))
            .await
            .expect_err("the create is refused");
        assert!(matches!(error, SavedViewError::File(_)), "{error}");
        assert_eq!(std::fs::read(&file).expect("read works"), bytes);
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[tokio::test]
    async fn dropped_creates_leave_whole_views_in_the_file() {
        use futures_util::FutureExt;

        let dir = scratch("saved-views", "dropped");
        let views = SavedViews::new(&dir);
        // Each future is polled once, which starts its write, and then dropped. The write itself
        // runs to its end on the blocking thread.
        for name in ["First", "Second"] {
            let pending = views.create(create(name)).now_or_never();
            assert!(pending.is_none(), "the write is still running");
        }

        // Every read parses the file, and both views arrive in the end.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            // The first write may not have created the file yet. Once it exists it is whole JSON.
            match std::fs::read_to_string(saved_views_file(&dir)) {
                Ok(raw) => {
                    serde_json::from_str::<serde_json::Value>(&raw)
                        .expect("the file is whole JSON");
                }
                Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::NotFound, "{error}"),
            }
            if views.list(target()).await.expect("list works").len() == 2 {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "both writes arrive");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[tokio::test]
    async fn a_file_without_a_version_is_read_as_version_one() {
        let dir = scratch("saved-views", "no-version");
        std::fs::create_dir_all(&dir).expect("mkdir works");
        std::fs::write(
            saved_views_file(&dir),
            r#"{"views":[{"id":"abcd1234","name":"Open","connectionId":"c1","database":"shop","schema":"public","table":"orders","state":{"sort":[],"filters":[],"where":null,"q":null,"hiddenColumns":[]},"createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}]}"#,
        )
        .expect("write works");
        let views = SavedViews::new(&dir);
        assert_eq!(
            views.list(target()).await.expect("the file is read").len(),
            1
        );

        views.delete("abcd1234").await.expect("delete works");
        let raw = std::fs::read_to_string(saved_views_file(&dir)).expect("read works");
        assert!(raw.contains("\"version\": 1"), "{raw}");
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[tokio::test]
    async fn a_file_of_another_version_is_refused_and_not_overwritten() {
        let dir = scratch("saved-views", "other-version");
        std::fs::create_dir_all(&dir).expect("mkdir works");
        let file = saved_views_file(&dir);
        let views = SavedViews::new(&dir);

        for (raw, reason) in [
            (
                r#"{"version":2,"views":[]}"#,
                "version: invalid value, expected version 1",
            ),
            (
                r#"{"version":"1","views":[]}"#,
                "version: invalid value, expected u8",
            ),
        ] {
            std::fs::write(&file, raw).expect("write works");
            let error = views.list(target()).await.expect_err("unknown version");
            assert_eq!(error.to_string(), refused(&file, reason), "for {raw}");

            let error = views.create(create("New")).await.expect_err("refused");
            assert_eq!(error.to_string(), refused(&file, reason), "for {raw}");
            assert_eq!(std::fs::read_to_string(&file).expect("read works"), raw);
        }
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[tokio::test]
    async fn a_missing_file_lists_empty_and_a_blank_file_is_empty() {
        let dir = scratch("saved-views", "blank");
        let views = SavedViews::new(&dir);
        assert!(
            views
                .list(target())
                .await
                .expect("missing is empty")
                .is_empty()
        );
        std::fs::create_dir_all(&dir).expect("mkdir works");
        std::fs::write(saved_views_file(&dir), " \n\t").expect("write works");
        assert!(
            views
                .list(target())
                .await
                .expect("blank is empty")
                .is_empty()
        );
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }
}
