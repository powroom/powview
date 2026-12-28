//! The database backup routes: `POST /api/export/database` starts a backup job, and
//! `GET /api/export/database/status` reports whether `pg_dump` can run.

use std::collections::HashSet;

use axum::extract::State;
use axum::http::StatusCode;
use powview_core::transfer::dump::{
    DatabaseExportRequest, ExportContent, ExportTable, locate_pg_dump,
};
use powview_core::transfer::format::BackupFormat;
use powview_core::transfer::run::tool_version;
use serde::{Deserialize, Serialize};

use crate::http::error::{ApiError, ErrorCode};
use crate::http::extract::ApiJson;
use crate::http::principal::{SignedInUser, UserRule};
use crate::http::state::ApiState;
use crate::http::util::{NoStore, no_store, run_to_end};
use crate::http::values::{Identifier, Reference};
use crate::routes::jobs::JobReply;

/// The most schemas, or tables, one database export names.
const EXPORT_LIST_MAX_ITEMS: usize = 1_000;

/// The rule for the database export and its status: signed-in users only.
pub(crate) struct DatabaseExportRule;

impl UserRule for DatabaseExportRule {
    const SIGN_IN: &'static str = "Sign in, or send the local key, to export a database.";
    const TOKENS: &'static str =
        "Database exports are for signed-in users only. API tokens cannot export.";
}

/// The `GET /api/export/database/status` answer. Exactly one of the two fields is set and the other
/// is `null`: `version` when `pg_dump` reports its version, `problem` when backups cannot run.
#[derive(Debug, Serialize)]
pub(crate) struct DumpStatus {
    /// The version that `pg_dump` prints, such as `18.1`.
    version: Option<String>,
    /// Why backups cannot run: `pg_dump` is missing, or it does not report a version.
    problem: Option<String>,
}

impl From<Result<String, String>> for DumpStatus {
    fn from(outcome: Result<String, String>) -> Self {
        match outcome {
            Ok(version) => Self {
                version: Some(version),
                problem: None,
            },
            Err(problem) => Self {
                version: None,
                problem: Some(problem),
            },
        }
    }
}

/// `GET /api/export/database/status` → `{ version, problem }`: whether `pg_dump` is installed and
/// its version.
pub(crate) async fn export_database_status(
    State(state): State<ApiState>,
    _: SignedInUser<DatabaseExportRule>,
) -> Result<NoStore<DumpStatus>, ApiError> {
    let outcome = match locate_pg_dump(&state.config().pg_tools) {
        Ok(program) => tool_version(&program)
            .await
            .ok_or_else(|| format!("{} --version did not report a version.", program.display())),
        Err(error) => Err(error.message()),
    };
    Ok(no_store(DumpStatus::from(outcome)))
}

/// The `POST /api/export/database` body. `schemas` and `tables` are exclusive.
///
/// The CLI sends the same type. A list that is empty is left out of the JSON.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ExportDatabaseBody {
    /// The saved connection id.
    pub(crate) connection: String,
    /// The database to dump.
    pub(crate) database: String,
    /// `all`, `schema` or `data`.
    pub(crate) content: ExportContent,
    /// `sql`, `sql-gz` or `custom`.
    pub(crate) format: BackupFormat,
    /// Whole schemas to dump; omitted means none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) schemas: Vec<String>,
    /// Tables to dump, as `{ schema, name }`; omitted means none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) tables: Vec<ExportTable>,
}

impl ExportDatabaseBody {
    /// Applies the value rules: a connection id and the names that are not empty,
    /// at most 63 bytes and without NUL, at most 1,000 schemas or tables, and
    /// schemas and tables not both given. An empty name is a 400; a repeated list
    /// item is dropped.
    ///
    /// # Errors
    /// [`ApiError`] 400 `invalid_request` naming the rule that failed.
    fn validate(self) -> Result<DatabaseExportRequest, ApiError> {
        let connection = Reference::parse("connection", &self.connection)?.into_inner();
        let database = Identifier::parse("database", &self.database)?.into_inner();
        let schemas = schema_names(self.schemas)?;
        let tables = table_refs(self.tables)?;
        if !schemas.is_empty() && !tables.is_empty() {
            return Err(ApiError::bad_request("Choose schemas or tables, not both."));
        }
        Ok(DatabaseExportRequest {
            connection,
            database,
            content: self.content,
            format: self.format,
            schemas,
            tables,
        })
    }
}

/// `POST /api/export/database` → 202 `{ job }`, a backup job that runs in the
/// background.
pub(crate) async fn export_database(
    State(state): State<ApiState>,
    _: SignedInUser<DatabaseExportRule>,
    ApiJson(body): ApiJson<ExportDatabaseBody>,
) -> Result<(StatusCode, NoStore<JobReply>), ApiError> {
    let request = body.validate()?;
    let connection = state.connections().get(&request.connection).await?;
    let pg_dump = locate_pg_dump(&state.config().pg_tools).map_err(|error| {
        ApiError::new(
            StatusCode::NOT_IMPLEMENTED,
            ErrorCode::PgDumpMissing,
            error.message(),
        )
    })?;
    let jobs = state.jobs().clone();
    let input = powview_core::transfer::jobs::ExportJobInput {
        connection,
        request,
        pg_dump,
    };
    // The job is created on a task of its own, so a client that disconnects cannot leave it
    // queued or running with nothing to end it.
    let summary = run_to_end(
        state.tasks(),
        async move { jobs.create_export(input).await },
    )
    .await?
    .map_err(ApiError::internal)?;
    Ok((StatusCode::ACCEPTED, no_store(JobReply { job: summary })))
}

/// The schema list: each name is checked as an identifier. A repeated name is dropped and does
/// not count. The limit is checked while the list is read, so a list that is too long stops at the
/// item that goes over it, and a set finds the repeats in one step each.
fn schema_names(items: Vec<String>) -> Result<Vec<String>, ApiError> {
    let mut names: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (index, item) in items.into_iter().enumerate() {
        let name = Identifier::parse(&format!("schemas[{index}]"), &item)?.into_inner();
        if seen.insert(name.clone()) {
            if names.len() == EXPORT_LIST_MAX_ITEMS {
                return Err(too_many_items("schemas"));
            }
            names.push(name);
        }
    }
    Ok(names)
}

/// The table list: each entry names a schema and a table, both checked as identifiers. A repeated
/// entry is dropped and does not count, and the limit is checked while the list is read, as for
/// the schema list.
fn table_refs(items: Vec<ExportTable>) -> Result<Vec<ExportTable>, ApiError> {
    let mut tables: Vec<ExportTable> = Vec::new();
    let mut seen: HashSet<ExportTable> = HashSet::new();
    for (index, item) in items.into_iter().enumerate() {
        let schema = Identifier::parse(&format!("tables[{index}].schema"), &item.schema)?;
        let name = Identifier::parse(&format!("tables[{index}].name"), &item.name)?;
        let table = ExportTable {
            schema: schema.into_inner(),
            name: name.into_inner(),
        };
        if seen.insert(table.clone()) {
            if tables.len() == EXPORT_LIST_MAX_ITEMS {
                return Err(too_many_items("tables"));
            }
            tables.push(table);
        }
    }
    Ok(tables)
}

/// The 400 answer of a list with more distinct items than the limit.
fn too_many_items(field: &str) -> ApiError {
    ApiError::bad_request(format!(
        "`{field}` can have at most {EXPORT_LIST_MAX_ITEMS} items."
    ))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn export_body(value: Value) -> Result<DatabaseExportRequest, ApiError> {
        serde_json::from_value::<ExportDatabaseBody>(value)
            .expect("the wire shape parses")
            .validate()
    }

    fn message(error: ApiError) -> String {
        error.to_string()
    }

    #[test]
    fn export_body_keeps_the_names_and_drops_repeated_items() {
        let request = export_body(json!({
            "connection": " c1 ", "database": "shop", "content": "data", "format": "custom",
            "schemas": [" a ", "a", "b"],
        }))
        .expect("valid");
        assert_eq!(request.connection, " c1 ");
        assert_eq!(request.content, ExportContent::Data);
        assert_eq!(request.format, BackupFormat::Custom);
        assert_eq!(request.schemas, [" a ", "a", "b"]);
        assert!(request.tables.is_empty());

        let tables = export_body(json!({
            "connection": "c1", "database": "shop", "content": "all", "format": "sql",
            "tables": [{"schema": "s", "name": "t"}, {"schema": "s", "name": "t"}],
        }))
        .expect("valid");
        assert_eq!(tables.tables.len(), 1);
    }

    #[test]
    fn the_limit_counts_distinct_items_only() {
        // 1000 distinct names with repeats of them are accepted: the repeats do not count.
        let mut names: Vec<String> = (0..EXPORT_LIST_MAX_ITEMS)
            .map(|i| format!("s{i}"))
            .collect();
        names.extend(names.clone());
        let request = export_body(json!({
            "connection": "c1", "database": "shop", "content": "all", "format": "sql",
            "schemas": names,
        }))
        .expect("1000 distinct names are within the limit");
        assert_eq!(request.schemas.len(), EXPORT_LIST_MAX_ITEMS);

        // The 1001st distinct name is refused, however many repeats came before it.
        let mut too_many: Vec<String> = (0..=EXPORT_LIST_MAX_ITEMS)
            .map(|i| format!("s{i}"))
            .collect();
        too_many.insert(0, "s0".to_owned());
        assert_eq!(
            message(
                export_body(json!({
                    "connection": "c1", "database": "shop", "content": "all", "format": "sql",
                    "schemas": too_many,
                }))
                .expect_err("1001 distinct names")
            ),
            "`schemas` can have at most 1000 items."
        );
    }

    #[test]
    fn export_body_value_rules_name_the_rule() {
        let base = |extra: Value| {
            let mut value = json!({
                "connection": "c1", "database": "shop", "content": "all", "format": "sql"
            });
            value
                .as_object_mut()
                .expect("object")
                .extend(extra.as_object().expect("object").clone());
            value
        };
        assert_eq!(
            message(export_body(base(json!({ "connection": "" }))).expect_err("empty")),
            "`connection` must not be empty."
        );
        assert_eq!(
            message(export_body(base(json!({ "database": "" }))).expect_err("empty name")),
            "`database` must not be empty."
        );
        assert_eq!(
            message(export_body(base(json!({ "database": "d".repeat(64) }))).expect_err("long")),
            "`database` must be at most 63 bytes."
        );
        assert_eq!(
            message(
                export_body(base(
                    json!({ "schemas": ["s"], "tables": [{"schema": "s", "name": "t"}] })
                ))
                .expect_err("both")
            ),
            "Choose schemas or tables, not both."
        );
        let many: Vec<String> = (0..=EXPORT_LIST_MAX_ITEMS)
            .map(|i| format!("s{i}"))
            .collect();
        assert_eq!(
            message(export_body(base(json!({ "schemas": many }))).expect_err("too many")),
            "`schemas` can have at most 1000 items."
        );
        assert_eq!(
            message(
                export_body(base(json!({ "tables": [{"schema": "s", "name": ""}] })))
                    .expect_err("empty table name")
            ),
            "`tables[0].name` must not be empty."
        );
        assert_eq!(
            message(export_body(base(json!({ "schemas": ["a", ""] }))).expect_err("empty schema")),
            "`schemas[1]` must not be empty."
        );
    }
}
