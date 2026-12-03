//! Saved table views.
//!
//! Port of `src/server/saved-views.server.ts`. A view stores the filters,
//! sort, raw SQL condition, search text and hidden columns of one table of one
//! connection and database under a name. At most 50 views belong to a table
//! and names are unique per table, ignoring case. All views live in
//! `saved-views.json` in the data directory:
//!
//! ```json
//! { "version": 1, "views": [ { "id": "...", "name": "...", ... } ] }
//! ```
//!
//! A missing or blank file is an empty list. A file that cannot be parsed is
//! reported and never overwritten, so a typo cannot wipe the saved views.
//! The text is read and decoded like `Bun.file(...).text()` (invalid UTF-8
//! becomes replacement characters) and parsed by [`parse_file`]; writes go
//! through the shared atomic [`crate::json_file::write_json_file`].
//!
//! The functions that end in `_in` take an explicit data directory; the
//! wrappers without the suffix resolve [`crate::dirs::data_dir()`], like the
//! reference's `dataDir()`. Writes are serialized through one process-wide
//! mutex, matching the reference's promise chain, so two quick saves cannot
//! lose each other's change. Ids come from [`crate::saved_queries::new_id`],
//! exactly like the reference imports `newId` from the saved-query module.
//!
//! Accepted divergences, all only reachable by hand-editing the file: unknown
//! keys are dropped when the file is rewritten (typed parse, like
//! `connections.json`), a record that does not match the shape is reported as
//! an unexpected format instead of failing later with a JavaScript type error,
//! and the case-insensitive sorting uses lower-case code-point order instead of
//! ICU `localeCompare(..., { sensitivity: 'base' })`. The two orders differ
//! only for names that differ solely in accents or punctuation at the compared
//! position; the reference's own order depends on the runtime's ICU data.

use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use chrono::SecondsFormat;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::data::{Filter, Sort};
use crate::dirs;
use crate::json_file::{self, FileError};
use crate::saved_queries;
use crate::text::{javascript_length, javascript_trim};

/// Longest view name, counted in JavaScript string units.
pub const SAVED_VIEW_NAME_MAX: usize = 80;

/// Longest SQL condition and search text, counted in JavaScript string units.
pub const SAVED_VIEW_TEXT_MAX: usize = 10_000;

/// Most views one table may hold.
pub const SAVED_VIEW_MAX_PER_TABLE: usize = 50;

/// Most sort columns one view may hold.
pub const SAVED_VIEW_MAX_SORTS: usize = 20;

/// Most filters one view may hold.
pub const SAVED_VIEW_MAX_FILTERS: usize = 50;

/// Most hidden columns one view may hold.
pub const SAVED_VIEW_MAX_HIDDEN: usize = 2000;

/// Message for an id that no saved view uses.
const SAVED_VIEW_NOT_FOUND: &str = "Saved view not found.";

/// The file that holds the views.
const SAVED_VIEWS_FILE: &str = "saved-views.json";

/// The table a view belongs to, like `SavedViewTarget`.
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

/// A connection and database, like `SavedViewDatabaseTarget`. Views of every
/// table in it match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedViewDatabaseTarget {
    /// Connection id.
    pub connection_id: String,
    /// Database name.
    pub database: String,
}

/// The table view state a saved view keeps, like `SavedViewState`.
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

/// A saved view, like `SavedView` in `src/lib/types.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedView {
    /// Eight lower-case hex characters.
    pub id: String,
    /// Trimmed, 1-80 JavaScript characters.
    pub name: String,
    /// Connection id.
    pub connection_id: String,
    /// Database name.
    pub database: String,
    /// Schema name.
    pub schema: String,
    /// Table or view name.
    pub table: String,
    /// The stored state.
    pub state: SavedViewState,
    /// ISO 8601 creation time.
    pub created_at: String,
    /// ISO 8601 time of the last change.
    pub updated_at: String,
}

/// The `createSavedView` request, like `SavedViewCreate`. The target fields
/// are flattened into the request, as in the reference's `extends`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedViewCreate {
    /// The table the view belongs to.
    #[serde(flatten)]
    pub target: SavedViewTarget,
    /// The name to store; trimmed and checked.
    pub name: String,
    /// The state to store; checked and normalized.
    pub state: SavedViewState,
}

/// A partial update of a saved view, like `SavedViewPatch`.
///
/// An absent field keeps its value.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedViewPatch {
    /// The new name, or absent to keep it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The new state, or absent to keep it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<SavedViewState>,
}

/// The `updateSavedView` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateSavedViewRequest {
    /// The view to change.
    pub id: String,
    /// The fields to change.
    pub patch: SavedViewPatch,
}

/// The `deleteSavedView` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteSavedViewRequest {
    /// The view to delete.
    pub id: String,
}

/// A saved-view operation failed.
#[derive(Debug)]
pub enum SavedViewError {
    /// The name is empty after trimming.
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
    /// `saved-views.json` is not valid JSON.
    NotJson,
    /// `saved-views.json` does not have the expected shape.
    UnexpectedFormat,
    /// The file could not be read or written.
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
                "Name must be {SAVED_VIEW_NAME_MAX} characters or fewer."
            ),
            Self::TooManySorts => write!(
                formatter,
                "Too many sort columns (max {SAVED_VIEW_MAX_SORTS})."
            ),
            Self::TooManyFilters => {
                write!(
                    formatter,
                    "Too many filters (max {SAVED_VIEW_MAX_FILTERS})."
                )
            }
            Self::SqlConditionTooLong => write!(
                formatter,
                "The SQL condition is too long (max {} characters).",
                grouped(SAVED_VIEW_TEXT_MAX)
            ),
            Self::SearchTextTooLong => write!(
                formatter,
                "The search text is too long (max {} characters).",
                grouped(SAVED_VIEW_TEXT_MAX)
            ),
            Self::TooManyHiddenColumns => write!(
                formatter,
                "Too many hidden columns (max {SAVED_VIEW_MAX_HIDDEN})."
            ),
            Self::TooManyViews => write!(
                formatter,
                "This table already has {SAVED_VIEW_MAX_PER_TABLE} saved views. Delete one first."
            ),
            Self::DuplicateName(name) => write!(
                formatter,
                "A view named \"{name}\" already exists for this table."
            ),
            Self::NotFound => formatter.write_str(SAVED_VIEW_NOT_FOUND),
            Self::NotJson => write!(
                formatter,
                "{SAVED_VIEWS_FILE} is not valid JSON. Fix or remove the file."
            ),
            Self::UnexpectedFormat => write!(
                formatter,
                "{SAVED_VIEWS_FILE} has an unexpected format. Fix or remove the file."
            ),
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
            | Self::NotFound
            | Self::NotJson
            | Self::UnexpectedFormat => None,
        }
    }
}

/// The on-disk file: a version marker the reference always writes as 1 and
/// never validates on read, plus the views.
#[derive(Serialize)]
struct SavedViewFile<'a> {
    version: u8,
    views: &'a [SavedView],
}

/// Trims and checks a view name, like `cleanName`.
///
/// # Errors
/// [`SavedViewError::NameRequired`] for a blank name and
/// [`SavedViewError::NameTooLong`] above [`SAVED_VIEW_NAME_MAX`].
pub fn clean_name(name: &str) -> Result<String, SavedViewError> {
    let trimmed = javascript_trim(name);
    if trimmed.is_empty() {
        return Err(SavedViewError::NameRequired);
    }
    if javascript_length(trimmed) > SAVED_VIEW_NAME_MAX {
        return Err(SavedViewError::NameTooLong);
    }
    Ok(trimmed.to_owned())
}

/// Checks the limits of a view state and returns it in its stored form, like
/// `cleanState`.
///
/// Blank `where`/`q` become `null`; non-blank text keeps its whitespace.
/// Hidden columns are deduplicated in first-seen order.
///
/// # Errors
/// The matching [`SavedViewError`] for the first limit that is passed.
pub fn clean_state(state: &SavedViewState) -> Result<SavedViewState, SavedViewError> {
    if state.sort.len() > SAVED_VIEW_MAX_SORTS {
        return Err(SavedViewError::TooManySorts);
    }
    if state.filters.len() > SAVED_VIEW_MAX_FILTERS {
        return Err(SavedViewError::TooManyFilters);
    }
    if state.where_clause.as_deref().map_or(0, javascript_length) > SAVED_VIEW_TEXT_MAX {
        return Err(SavedViewError::SqlConditionTooLong);
    }
    if state.q.as_deref().map_or(0, javascript_length) > SAVED_VIEW_TEXT_MAX {
        return Err(SavedViewError::SearchTextTooLong);
    }
    if state.hidden_columns.len() > SAVED_VIEW_MAX_HIDDEN {
        return Err(SavedViewError::TooManyHiddenColumns);
    }

    let mut seen = HashSet::new();
    let hidden_columns = state
        .hidden_columns
        .iter()
        .filter(|column| seen.insert((*column).clone()))
        .cloned()
        .collect();
    Ok(SavedViewState {
        sort: state.sort.clone(),
        filters: state.filters.clone(),
        where_clause: state
            .where_clause
            .clone()
            .filter(|text| !javascript_trim(text).is_empty()),
        q: state
            .q
            .clone()
            .filter(|text| !javascript_trim(text).is_empty()),
        hidden_columns,
    })
}

/// Whether a view belongs to the table, like `isSameTable`.
pub fn is_same_table(view: &SavedView, target: &SavedViewTarget) -> bool {
    view.connection_id == target.connection_id
        && view.database == target.database
        && view.schema == target.schema
        && view.table == target.table
}

/// The views of one database, sorted by schema, table and view name, all
/// case-insensitively, then by id, like `viewsForDatabase`. Returns a new list.
pub fn views_for_database(views: &[SavedView], target: &SavedViewDatabaseTarget) -> Vec<SavedView> {
    let mut matching: Vec<SavedView> = views
        .iter()
        .filter(|view| {
            view.connection_id == target.connection_id && view.database == target.database
        })
        .cloned()
        .collect();
    matching.sort_by(|left, right| {
        compare_case_insensitive(&left.schema, &right.schema)
            .then_with(|| compare_case_insensitive(&left.table, &right.table))
            .then_with(|| compare_case_insensitive(&left.name, &right.name))
            .then_with(|| left.id.cmp(&right.id))
    });
    matching
}

/// The views of one table, sorted by name case-insensitively, then by id, like
/// `viewsForTable`. Returns a new list.
pub fn views_for_table(views: &[SavedView], target: &SavedViewTarget) -> Vec<SavedView> {
    let mut matching: Vec<SavedView> = views
        .iter()
        .filter(|view| is_same_table(view, target))
        .cloned()
        .collect();
    matching.sort_by(|left, right| {
        compare_case_insensitive(&left.name, &right.name).then_with(|| left.id.cmp(&right.id))
    });
    matching
}

/// Throws when the table already has [`SAVED_VIEW_MAX_PER_TABLE`] views, like
/// `assertRoom`.
///
/// # Errors
/// [`SavedViewError::TooManyViews`].
pub fn assert_room(views: &[SavedView], target: &SavedViewTarget) -> Result<(), SavedViewError> {
    if views_for_table(views, target).len() >= SAVED_VIEW_MAX_PER_TABLE {
        return Err(SavedViewError::TooManyViews);
    }
    Ok(())
}

/// Throws when another view of the same table has this name (ignoring case),
/// like `assertUniqueName`. `except_id` is the view being renamed, which may
/// keep its own name.
///
/// # Errors
/// [`SavedViewError::DuplicateName`] with the name as given.
pub fn assert_unique_name(
    views: &[SavedView],
    target: &SavedViewTarget,
    name: &str,
    except_id: Option<&str>,
) -> Result<(), SavedViewError> {
    let wanted = name.to_lowercase();
    let taken = views_for_table(views, target)
        .iter()
        .any(|view| Some(view.id.as_str()) != except_id && view.name.to_lowercase() == wanted);
    if taken {
        return Err(SavedViewError::DuplicateName(name.to_owned()));
    }
    Ok(())
}

/// Builds a new record from validated input, like `newViewRecord`.
///
/// # Errors
/// The name and state checks of [`clean_name`] and [`clean_state`].
pub fn new_view_record(
    input: &SavedViewCreate,
    id: String,
    now: String,
) -> Result<SavedView, SavedViewError> {
    Ok(SavedView {
        id,
        name: clean_name(&input.name)?,
        connection_id: input.target.connection_id.clone(),
        database: input.target.database.clone(),
        schema: input.target.schema.clone(),
        table: input.target.table.clone(),
        state: clean_state(&input.state)?,
        created_at: now.clone(),
        updated_at: now,
    })
}

/// Returns the view with the patch applied, like `applyViewPatch`.
///
/// Fields left absent keep their value. `updatedAt` becomes `now`, `createdAt`
/// is unchanged.
///
/// # Errors
/// The name and state checks of [`clean_name`] and [`clean_state`].
pub fn apply_view_patch(
    view: &SavedView,
    patch: &SavedViewPatch,
    now: String,
) -> Result<SavedView, SavedViewError> {
    let name = match &patch.name {
        Some(name) => clean_name(name)?,
        None => view.name.clone(),
    };
    let state = match &patch.state {
        Some(state) => clean_state(state)?,
        None => view.state.clone(),
    };
    Ok(SavedView {
        name,
        state,
        updated_at: now,
        ..view.clone()
    })
}

/// Reads file contents, like `parseFile`.
///
/// A missing or blank text is an empty list. A file that cannot be parsed
/// throws instead of being treated as empty, so the next save cannot wipe it.
///
/// # Errors
/// [`SavedViewError::NotJson`] for invalid JSON and
/// [`SavedViewError::UnexpectedFormat`] for a wrong shape.
pub fn parse_file(raw: Option<&str>) -> Result<Vec<SavedView>, SavedViewError> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    if javascript_trim(raw).is_empty() {
        return Ok(Vec::new());
    }
    let value: Value = serde_json::from_str(raw).map_err(|_| SavedViewError::NotJson)?;
    parse_value(&value)
}

/// The views of one table, sorted by name, like `listSavedViews`.
///
/// Uses [`dirs::data_dir()`].
///
/// # Errors
/// Reading or parsing `saved-views.json` failed.
pub fn list_saved_views(target: &SavedViewTarget) -> Result<Vec<SavedView>, SavedViewError> {
    list_saved_views_in(&dirs::data_dir(), target)
}

/// The views of every table in one database, like `listSavedViewsForDatabase`.
///
/// Uses [`dirs::data_dir()`].
///
/// # Errors
/// Reading or parsing `saved-views.json` failed.
pub fn list_saved_views_for_database(
    target: &SavedViewDatabaseTarget,
) -> Result<Vec<SavedView>, SavedViewError> {
    list_saved_views_for_database_in(&dirs::data_dir(), target)
}

/// Adds a saved view and returns it as stored.
///
/// Uses [`dirs::data_dir()`].
///
/// # Errors
/// Reading or writing the file failed, the input is not valid, the name is
/// taken, the table is full, or no id could be generated.
pub fn create_saved_view(input: SavedViewCreate) -> Result<SavedView, SavedViewError> {
    create_saved_view_in(&dirs::data_dir(), input)
}

/// Changes a saved view and returns it as stored.
///
/// Uses [`dirs::data_dir()`].
///
/// # Errors
/// [`SavedViewError::NotFound`], an invalid patch, a taken name, or file access
/// failed.
pub fn update_saved_view(id: &str, patch: SavedViewPatch) -> Result<SavedView, SavedViewError> {
    update_saved_view_in(&dirs::data_dir(), id, patch)
}

/// Deletes a saved view.
///
/// Uses [`dirs::data_dir()`].
///
/// # Errors
/// [`SavedViewError::NotFound`] or file access failed.
pub fn delete_saved_view(id: &str) -> Result<(), SavedViewError> {
    delete_saved_view_in(&dirs::data_dir(), id)
}

/// The views of one table, sorted by name, read from `data_dir`.
///
/// # Errors
/// Reading or parsing `saved-views.json` failed.
pub fn list_saved_views_in(
    data_dir: &Path,
    target: &SavedViewTarget,
) -> Result<Vec<SavedView>, SavedViewError> {
    Ok(views_for_table(&read_views(data_dir)?, target))
}

/// The views of every table in one database, read from `data_dir`.
///
/// # Errors
/// Reading or parsing `saved-views.json` failed.
pub fn list_saved_views_for_database_in(
    data_dir: &Path,
    target: &SavedViewDatabaseTarget,
) -> Result<Vec<SavedView>, SavedViewError> {
    Ok(views_for_database(&read_views(data_dir)?, target))
}

/// Adds a saved view to `data_dir` and returns it as stored.
///
/// # Errors
/// Reading or writing the file failed, the input is not valid, the name is
/// taken, the table is full, or no id could be generated.
pub fn create_saved_view_in(
    data_dir: &Path,
    input: SavedViewCreate,
) -> Result<SavedView, SavedViewError> {
    exclusive(|| {
        let mut views = read_views(data_dir)?;
        assert_room(&views, &input.target)?;
        let name = clean_name(&input.name)?;
        assert_unique_name(&views, &input.target, &name, None)?;
        let now = now_iso();
        let taken: HashSet<String> = views.iter().map(|view| view.id.clone()).collect();
        let id = saved_queries::new_id(&taken).map_err(SavedViewError::Random)?;
        let view = new_view_record(&input, id, now)?;
        views.push(view.clone());
        write_views(data_dir, &views)?;
        Ok(view)
    })
}

/// Changes a saved view in `data_dir` and returns it as stored.
///
/// # Errors
/// [`SavedViewError::NotFound`], an invalid patch, a taken name, or file access
/// failed.
pub fn update_saved_view_in(
    data_dir: &Path,
    id: &str,
    patch: SavedViewPatch,
) -> Result<SavedView, SavedViewError> {
    exclusive(|| {
        let mut views = read_views(data_dir)?;
        let index = views
            .iter()
            .position(|view| view.id == id)
            .ok_or(SavedViewError::NotFound)?;
        let current = views[index].clone();
        if let Some(name) = &patch.name {
            let name = clean_name(name)?;
            assert_unique_name(&views, &target_of(&current), &name, Some(id))?;
        }
        let next = apply_view_patch(&current, &patch, now_iso())?;
        views[index] = next.clone();
        write_views(data_dir, &views)?;
        Ok(next)
    })
}

/// Deletes a saved view from `data_dir`.
///
/// # Errors
/// [`SavedViewError::NotFound`] or file access failed.
pub fn delete_saved_view_in(data_dir: &Path, id: &str) -> Result<(), SavedViewError> {
    exclusive(|| {
        let mut views = read_views(data_dir)?;
        if !views.iter().any(|view| view.id == id) {
            return Err(SavedViewError::NotFound);
        }
        views.retain(|view| view.id != id);
        write_views(data_dir, &views)
    })
}

/// The serialized write queue, matching the reference's promise chain.
fn chain() -> &'static Mutex<()> {
    static CHAIN: OnceLock<Mutex<()>> = OnceLock::new();
    CHAIN.get_or_init(|| Mutex::new(()))
}

/// Runs one read-modify-write under the write lock. A panic in an earlier task
/// does not block later writes, like the reference's recovered chain.
fn exclusive<T>(task: impl FnOnce() -> Result<T, SavedViewError>) -> Result<T, SavedViewError> {
    let _guard = chain()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    task()
}

/// The path of the views file in a data directory.
fn saved_views_file(data_dir: &Path) -> PathBuf {
    data_dir.join(SAVED_VIEWS_FILE)
}

/// Reads the views, treating a missing or blank file as empty.
fn read_views(data_dir: &Path) -> Result<Vec<SavedView>, SavedViewError> {
    let file = saved_views_file(data_dir);
    match std::fs::read(&file) {
        // `Bun.file(...).text()` decodes UTF-8 with replacement characters.
        Ok(bytes) => parse_file(Some(&String::from_utf8_lossy(&bytes))),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(SavedViewError::File(FileError::Io {
            file: file.to_string_lossy().into_owned(),
            error,
        })),
    }
}

/// Writes the views through the shared atomic JSON writer.
fn write_views(data_dir: &Path, views: &[SavedView]) -> Result<(), SavedViewError> {
    json_file::write_json_file(
        &saved_views_file(data_dir),
        &SavedViewFile { version: 1, views },
    )
    .map_err(SavedViewError::File)
}

/// Parses a JSON value that should be `{ version, views }`.
fn parse_value(value: &Value) -> Result<Vec<SavedView>, SavedViewError> {
    let Some(views) = value.get("views").and_then(Value::as_array) else {
        return Err(SavedViewError::UnexpectedFormat);
    };
    views
        .iter()
        .map(|view| SavedView::deserialize(view).map_err(|_| SavedViewError::UnexpectedFormat))
        .collect()
}

/// The four target fields of a stored view.
fn target_of(view: &SavedView) -> SavedViewTarget {
    SavedViewTarget {
        connection_id: view.connection_id.clone(),
        database: view.database.clone(),
        schema: view.schema.clone(),
        table: view.table.clone(),
    }
}

/// Case-insensitive comparison, like `localeCompare(..., { sensitivity: 'base' })`
/// for the names this app stores (see the module docs for the accent caveat).
fn compare_case_insensitive(left: &str, right: &str) -> std::cmp::Ordering {
    left.to_lowercase().cmp(&right.to_lowercase())
}

/// Groups an integer with commas, like `Number.prototype.toLocaleString('en-US')`.
fn grouped(value: usize) -> String {
    let digits = value.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// The current time as an ISO 8601 UTC string with milliseconds, like
/// `new Date().toISOString()`.
fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::{FilterOperator, SortDirection};

    const NOW: &str = "2026-01-01T00:00:00.000Z";

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("powview-saved-views-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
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
            connection_id: "c1".to_owned(),
            database: "shop".to_owned(),
            schema: "public".to_owned(),
            table: "orders".to_owned(),
            state: empty_state(),
            created_at: NOW.to_owned(),
            updated_at: NOW.to_owned(),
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
    fn clean_name_trims_and_rejects_empty_or_too_long_names() {
        assert_eq!(clean_name("  Open orders  ").expect("valid"), "Open orders");
        assert_eq!(
            clean_name("   ").expect_err("blank").to_string(),
            "Name is required."
        );
        assert!(
            clean_name(&"x".repeat(81))
                .expect_err("too long")
                .to_string()
                .contains("80 characters")
        );
        assert_eq!(clean_name(&"x".repeat(80)).expect("fits").len(), 80);
        // JavaScript `String.length` counts UTF-16 units: 40 emoji are 80.
        assert!(clean_name(&"😀".repeat(40)).is_ok());
        assert!(clean_name(&"😀".repeat(41)).is_err());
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

        let error = clean_state(&SavedViewState {
            hidden_columns: hidden(2001),
            ..empty_state()
        })
        .expect_err("too many hidden");
        assert!(error.to_string().contains("max 2000"), "{error}");

        let error = clean_state(&SavedViewState {
            sort: sorts(21),
            ..empty_state()
        })
        .expect_err("too many sorts");
        assert!(error.to_string().contains("max 20"), "{error}");

        let error = clean_state(&SavedViewState {
            filters: filters(51),
            ..empty_state()
        })
        .expect_err("too many filters");
        assert!(error.to_string().contains("max 50"), "{error}");

        let error = clean_state(&SavedViewState {
            where_clause: Some("x".repeat(10_001)),
            ..empty_state()
        })
        .expect_err("where too long");
        assert!(error.to_string().contains("SQL condition"), "{error}");

        let error = clean_state(&SavedViewState {
            q: Some("x".repeat(10_001)),
            ..empty_state()
        })
        .expect_err("q too long");
        assert!(error.to_string().contains("search text"), "{error}");

        assert_eq!(
            clean_state(&SavedViewState {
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
    fn clean_state_nulls_blank_text_and_deduplicates_hidden_columns() {
        let clean = clean_state(&SavedViewState {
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
        let kept = clean_state(&SavedViewState {
            where_clause: Some(" a > 1 ".to_owned()),
            q: Some(" hello ".to_owned()),
            ..empty_state()
        })
        .expect("valid");
        assert_eq!(kept.where_clause.as_deref(), Some(" a > 1 "));
        assert_eq!(kept.q.as_deref(), Some(" hello "));
    }

    #[test]
    fn is_same_table_compares_all_four_parts() {
        let target = target();
        assert!(is_same_table(&view(|_| {}), &target));
        assert!(!is_same_table(
            &view(|view| view.table = "users".to_owned()),
            &target
        ));
        assert!(!is_same_table(
            &view(|view| view.schema = "sales".to_owned()),
            &target
        ));
        assert!(!is_same_table(
            &view(|view| view.database = "other".to_owned()),
            &target
        ));
        assert!(!is_same_table(
            &view(|view| view.connection_id = "c2".to_owned()),
            &target
        ));
    }

    #[test]
    fn views_for_table_keeps_one_table_and_sorts_by_name_ignoring_case() {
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
                view.table = "users".to_owned();
            }),
            view(|view| {
                view.id = "4".to_owned();
                view.name = "apple2".to_owned();
            }),
        ];
        let ids: Vec<String> = views_for_table(&list, &target())
            .into_iter()
            .map(|view| view.id)
            .collect();
        assert_eq!(ids, ["2", "4", "1"]);
        assert_eq!(list[0].id, "1");
    }

    #[test]
    fn views_for_database_keeps_one_database_and_sorts_by_table_then_name() {
        let list = vec![
            view(|view| {
                view.id = "1".to_owned();
                view.name = "zeta".to_owned();
            }),
            view(|view| {
                view.id = "2".to_owned();
                view.name = "Alpha".to_owned();
                view.table = "users".to_owned();
            }),
            view(|view| {
                view.id = "3".to_owned();
                view.name = "beta".to_owned();
            }),
            view(|view| {
                view.id = "4".to_owned();
                view.name = "gamma".to_owned();
                view.schema = "archive".to_owned();
            }),
            view(|view| {
                view.id = "5".to_owned();
                view.name = "delta".to_owned();
                view.table = "Accounts".to_owned();
            }),
            view(|view| {
                view.id = "6".to_owned();
                view.name = "other db".to_owned();
                view.database = "other".to_owned();
            }),
            view(|view| {
                view.id = "7".to_owned();
                view.name = "other conn".to_owned();
                view.connection_id = "c2".to_owned();
                view.table = "accounts".to_owned();
            }),
        ];
        let target = SavedViewDatabaseTarget {
            connection_id: "c1".to_owned(),
            database: "shop".to_owned(),
        };
        // archive.orders, public.Accounts, public.orders (beta before zeta), public.users
        let ids: Vec<String> = views_for_database(&list, &target)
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
                view.table = "users".to_owned();
                view
            })
            .collect();
        assert!(assert_room(&other_table, &target()).is_ok());
    }

    #[test]
    fn new_view_record_normalizes_the_input() {
        let record = new_view_record(&create(" Open "), "abc12345".to_owned(), "now".to_owned())
            .expect("valid");
        assert_eq!(
            record,
            SavedView {
                id: "abc12345".to_owned(),
                name: "Open".to_owned(),
                connection_id: "c1".to_owned(),
                database: "shop".to_owned(),
                schema: "public".to_owned(),
                table: "orders".to_owned(),
                state: empty_state(),
                created_at: "now".to_owned(),
                updated_at: "now".to_owned(),
            }
        );
    }

    #[test]
    fn apply_view_patch_keeps_untouched_fields_and_bumps_updated_at() {
        let base = view(|view| {
            view.state.q = Some("x".to_owned());
        });

        let renamed = apply_view_patch(
            &base,
            &SavedViewPatch {
                name: Some(" New ".to_owned()),
                ..SavedViewPatch::default()
            },
            "later".to_owned(),
        )
        .expect("valid");
        assert_eq!(renamed.name, "New");
        assert_eq!(renamed.state, base.state);
        assert_eq!(renamed.updated_at, "later");
        assert_eq!(renamed.created_at, base.created_at);

        let restated = apply_view_patch(
            &base,
            &SavedViewPatch {
                state: Some(SavedViewState {
                    where_clause: Some("a > 1".to_owned()),
                    ..empty_state()
                }),
                ..SavedViewPatch::default()
            },
            "later".to_owned(),
        )
        .expect("valid");
        assert_eq!(restated.name, "View");
        assert_eq!(restated.state.where_clause.as_deref(), Some("a > 1"));

        let error = apply_view_patch(
            &base,
            &SavedViewPatch {
                name: Some(String::new()),
                ..SavedViewPatch::default()
            },
            "later".to_owned(),
        )
        .expect_err("blank name");
        assert_eq!(error.to_string(), "Name is required.");
    }

    #[test]
    fn parse_file_treats_missing_or_empty_as_empty_and_garbage_as_an_error() {
        assert_eq!(parse_file(None).expect("missing is empty"), Vec::new());
        assert_eq!(parse_file(Some("   ")).expect("blank is empty"), Vec::new());
        assert_eq!(
            parse_file(Some(
                &serde_json::to_string(&serde_json::json!({
                    "version": 1,
                    "views": [view(|_| {})],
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
            "saved-views.json is not valid JSON. Fix or remove the file."
        );

        let error = parse_file(Some(r#"{"version":1}"#)).expect_err("missing views");
        assert_eq!(
            error.to_string(),
            "saved-views.json has an unexpected format. Fix or remove the file."
        );

        let error = parse_file(Some(r#"{"version":1,"views":{}}"#)).expect_err("not an array");
        assert_eq!(
            error.to_string(),
            "saved-views.json has an unexpected format. Fix or remove the file."
        );

        let error =
            parse_file(Some(r#"{"version":1,"views":[{"id":"a"}]}"#)).expect_err("record shape");
        assert_eq!(
            error.to_string(),
            "saved-views.json has an unexpected format. Fix or remove the file."
        );
    }

    #[test]
    fn state_and_request_shapes_match_the_reference_json() {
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

        let create: SavedViewCreate = serde_json::from_str(
            r#"{
                "connectionId": "c1", "database": "shop", "schema": "public", "table": "orders",
                "name": "Open", "state": {"sort": [], "filters": [], "where": null, "q": null, "hiddenColumns": []}
            }"#,
        )
        .expect("create parses");
        assert_eq!(create.target, target());
        assert_eq!(create.name, "Open");

        let update: UpdateSavedViewRequest = serde_json::from_str(
            r#"{"id":"abc12345","patch":{"name":"Renamed","state":{"sort":[],"filters":[],"where":null,"q":null,"hiddenColumns":[]}}}"#,
        )
        .expect("update parses");
        assert_eq!(update.id, "abc12345");
        assert_eq!(update.patch.name.as_deref(), Some("Renamed"));
        assert!(update.patch.state.is_some());

        let delete: DeleteSavedViewRequest =
            serde_json::from_str(r#"{"id":"abc12345"}"#).expect("delete parses");
        assert_eq!(delete.id, "abc12345");

        let list: SavedViewTarget = serde_json::from_str(
            r#"{"connectionId":"c1","database":"shop","schema":"public","table":"orders"}"#,
        )
        .expect("list parses");
        assert_eq!(list, target());
    }

    #[test]
    fn grouped_matches_en_us_grouping() {
        assert_eq!(grouped(0), "0");
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(1000), "1,000");
        assert_eq!(grouped(10_000), "10,000");
        assert_eq!(grouped(1_234_567), "1,234,567");
    }

    #[test]
    fn create_list_update_delete_through_a_temp_data_dir() {
        let dir = scratch("crud");

        let open = create_saved_view_in(
            &dir,
            SavedViewCreate {
                state: SavedViewState {
                    q: Some("a".to_owned()),
                    ..empty_state()
                },
                ..create("Open")
            },
        )
        .expect("create works");
        let users = create_saved_view_in(
            &dir,
            SavedViewCreate {
                target: SavedViewTarget {
                    table: "users".to_owned(),
                    ..target()
                },
                ..create("Active")
            },
        )
        .expect("create works");
        assert_eq!(open.id.len(), 8);

        let listed: Vec<String> = list_saved_views_in(&dir, &target())
            .expect("list works")
            .into_iter()
            .map(|view| view.name)
            .collect();
        assert_eq!(listed, ["Open"]);
        assert_eq!(
            list_saved_views_in(
                &dir,
                &SavedViewTarget {
                    table: "users".to_owned(),
                    ..target()
                }
            )
            .expect("list works")
            .iter()
            .map(|view| view.id.clone())
            .collect::<Vec<_>>(),
            std::slice::from_ref(&users.id)
        );

        let renamed = update_saved_view_in(
            &dir,
            &open.id,
            SavedViewPatch {
                name: Some("Open orders".to_owned()),
                ..SavedViewPatch::default()
            },
        )
        .expect("update works");
        assert_eq!(renamed.name, "Open orders");
        assert_eq!(renamed.state.q.as_deref(), Some("a"));

        let restated = update_saved_view_in(
            &dir,
            &open.id,
            SavedViewPatch {
                state: Some(SavedViewState {
                    hidden_columns: vec!["id".to_owned()],
                    ..empty_state()
                }),
                ..SavedViewPatch::default()
            },
        )
        .expect("update works");
        assert_eq!(restated.state.hidden_columns, ["id"]);

        delete_saved_view_in(&dir, &open.id).expect("delete works");
        assert!(
            list_saved_views_in(&dir, &target())
                .expect("list works")
                .is_empty()
        );
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[test]
    fn names_are_unique_per_table_ignoring_case_and_a_view_may_keep_its_own_name() {
        let dir = scratch("unique");
        let first = create_saved_view_in(&dir, create("Open")).expect("create works");

        let error = create_saved_view_in(&dir, create("OPEN")).expect_err("taken");
        assert!(error.to_string().contains("already exists for this table"));

        // The same name on another table is fine.
        create_saved_view_in(
            &dir,
            SavedViewCreate {
                target: SavedViewTarget {
                    table: "users".to_owned(),
                    ..target()
                },
                ..create("Open")
            },
        )
        .expect("create works");

        let kept = update_saved_view_in(
            &dir,
            &first.id,
            SavedViewPatch {
                name: Some("open".to_owned()),
                ..SavedViewPatch::default()
            },
        )
        .expect("own name is allowed");
        assert_eq!(kept.name, "open");

        let second = create_saved_view_in(&dir, create("Other")).expect("create works");
        let error = update_saved_view_in(
            &dir,
            &second.id,
            SavedViewPatch {
                name: Some("Open".to_owned()),
                ..SavedViewPatch::default()
            },
        )
        .expect_err("taken");
        assert!(error.to_string().contains("already exists for this table"));

        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[test]
    fn invalid_input_writes_nothing() {
        let dir = scratch("invalid");
        let error = create_saved_view_in(
            &dir,
            SavedViewCreate {
                name: "   ".to_owned(),
                ..create("unused")
            },
        )
        .expect_err("blank name");
        assert_eq!(error.to_string(), "Name is required.");
        assert!(!saved_views_file(&dir).exists(), "no file is written");

        std::fs::create_dir_all(&dir).expect("mkdir works");
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[test]
    fn a_table_holds_at_most_fifty_views() {
        let dir = scratch("room");
        for index in 0..50 {
            create_saved_view_in(&dir, create(&format!("V{index}"))).expect("create works");
        }
        let error = create_saved_view_in(&dir, create("One more")).expect_err("full");
        assert!(error.to_string().contains("already has 50 saved views"));
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[test]
    fn list_saved_views_for_database_returns_every_table_in_the_database() {
        let dir = scratch("database");
        let orders = create_saved_view_in(&dir, create("Open")).expect("create works");
        let users = create_saved_view_in(
            &dir,
            SavedViewCreate {
                target: SavedViewTarget {
                    table: "users".to_owned(),
                    ..target()
                },
                ..create("Active")
            },
        )
        .expect("create works");
        create_saved_view_in(
            &dir,
            SavedViewCreate {
                target: SavedViewTarget {
                    database: "other".to_owned(),
                    ..target()
                },
                ..create("Elsewhere")
            },
        )
        .expect("create works");

        let listed = list_saved_views_for_database_in(
            &dir,
            &SavedViewDatabaseTarget {
                connection_id: "c1".to_owned(),
                database: "shop".to_owned(),
            },
        )
        .expect("list works");
        let ids: Vec<&str> = listed.iter().map(|view| view.id.as_str()).collect();
        assert_eq!(ids, [orders.id.as_str(), users.id.as_str()]);
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[test]
    fn unknown_ids_use_the_reference_message() {
        let dir = scratch("not-found");
        std::fs::create_dir_all(&dir).expect("mkdir works");
        let error = update_saved_view_in(
            &dir,
            "nope0000",
            SavedViewPatch {
                name: Some("x".to_owned()),
                ..SavedViewPatch::default()
            },
        )
        .expect_err("missing id");
        assert_eq!(error.to_string(), "Saved view not found.");

        let error = delete_saved_view_in(&dir, "nope0000").expect_err("missing id");
        assert_eq!(error.to_string(), "Saved view not found.");

        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[test]
    fn concurrent_saves_do_not_lose_each_other() {
        let dir = scratch("concurrent");
        std::thread::scope(|scope| {
            for index in 0..25 {
                let dir = dir.clone();
                scope.spawn(move || {
                    create_saved_view_in(&dir, create(&format!("V{index}"))).expect("create works");
                });
            }
        });

        let all = list_saved_views_in(&dir, &target()).expect("list works");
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

    #[test]
    fn the_file_has_the_reference_shape() {
        let dir = scratch("shape");
        let created = create_saved_view_in(&dir, create("Shape")).expect("create works");

        let raw = std::fs::read_to_string(saved_views_file(&dir)).expect("read works");
        assert!(raw.contains("\n  \"version\": 1"), "{raw}");
        assert!(raw.contains("\"hiddenColumns\": []"), "{raw}");
        assert!(raw.contains("\"where\": null"), "{raw}");
        assert!(raw.contains("\"createdAt\""), "{raw}");
        assert!(raw.contains("\"updatedAt\""), "{raw}");

        let value: Value = serde_json::from_str(&raw).expect("valid JSON");
        assert_eq!(value["version"], 1);
        assert_eq!(value["views"][0]["id"], created.id);
        assert_eq!(value["views"][0]["name"], "Shape");
        assert_eq!(value["views"][0]["connectionId"], "c1");
        assert_eq!(value["views"][0]["state"]["where"], Value::Null);

        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[test]
    fn timestamps_are_iso_utc_with_milliseconds() {
        let dir = scratch("timestamps");
        let created = create_saved_view_in(&dir, create("Time")).expect("create works");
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
        let file = saved_views_file(&dir);
        std::fs::write(&file, "{broken").expect("write works");

        let error = create_saved_view_in(&dir, create("X")).expect_err("corrupt file");
        assert_eq!(
            error.to_string(),
            "saved-views.json is not valid JSON. Fix or remove the file."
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
            list_saved_views_in(&dir, &target())
                .expect("missing is empty")
                .is_empty()
        );
        std::fs::create_dir_all(&dir).expect("mkdir works");
        std::fs::write(saved_views_file(&dir), " \n\t").expect("write works");
        assert!(
            list_saved_views_in(&dir, &target())
                .expect("blank is empty")
                .is_empty()
        );
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }
}
