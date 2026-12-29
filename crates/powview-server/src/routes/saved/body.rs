//! The bodies and query strings of `/api/saved/*`.
//!
//! The bodies are local serde structs, so their OpenAPI schema is derived here;
//! each converts into the core input type, which owns the stored shape. A
//! PostgreSQL name (the connection id, database, schema and table) is an
//! [`Identifier`] and is kept as it was sent. The name of a saved query or view is
//! a label: [`label`] trims it once here, so the core stores it as given. The core
//! checks the other limits (SQL length, the view state limits) when it saves, so a
//! rejected value comes back as a 400 with the core's message, see `saved.rs`.

use powview_core::json_fields::present_or_null;
use powview_core::saved::queries::{SAVED_QUERY_NAME_MAX, SavedQueryCreate, SavedQueryPatch};
use powview_core::saved::views::{
    SAVED_VIEW_NAME_MAX, SavedViewCreate, SavedViewDatabaseTarget, SavedViewPatch, SavedViewState,
    SavedViewTarget,
};
use serde::Deserialize;
use utoipa::ToSchema;

use crate::http::error::ApiError;
use crate::http::values::{Identifier, label};

/// The `POST /api/saved/queries` body.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateQueryBody {
    /// The name; trimmed, 1 to 120 characters.
    pub name: String,
    /// The SQL text, up to 1,000,000 characters.
    pub sql: String,
    /// The connection the query belongs to, or `null` for every connection.
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub connection_id: Option<Identifier>,
    /// The database the query belongs to, or `null` for every database.
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub database: Option<Identifier>,
    /// Whether the query is a check: a query that should return no rows. Default `false`.
    #[serde(default)]
    pub check: bool,
}

impl CreateQueryBody {
    /// The core input.
    ///
    /// # Errors
    /// [`ApiError`] 400 `invalid_request` when the name is blank or longer than 120 characters.
    pub(crate) fn into_input(self) -> Result<SavedQueryCreate, ApiError> {
        Ok(SavedQueryCreate {
            name: label("name", &self.name, SAVED_QUERY_NAME_MAX)?,
            sql: self.sql,
            connection_id: self.connection_id.map(Identifier::into_inner),
            database: self.database.map(Identifier::into_inner),
            check: self.check,
        })
    }
}

/// The `PUT /api/saved/queries/{id}` body. A missing `patch` is a 400 naming it.
#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct UpdateQueryBody {
    /// The fields to change; an absent field keeps its value.
    pub(crate) patch: QueryPatchBody,
}

/// The fields of a query patch. An absent field keeps its value.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QueryPatchBody {
    /// The new name; trimmed, 1 to 120 characters.
    #[serde(default)]
    pub name: Option<String>,
    /// The new SQL text.
    #[serde(default)]
    pub sql: Option<String>,
    /// `null` clears the connection, an id sets it, an absent field keeps it.
    #[serde(default, deserialize_with = "present_or_null")]
    #[schema(value_type = Option<String>)]
    pub connection_id: Option<Option<Identifier>>,
    /// `null` clears the database, a name sets it, an absent field keeps it.
    #[serde(default, deserialize_with = "present_or_null")]
    #[schema(value_type = Option<String>)]
    pub database: Option<Option<Identifier>>,
    /// Whether the query is a check; an absent field keeps it.
    #[serde(default)]
    pub check: Option<bool>,
}

impl QueryPatchBody {
    /// The core patch.
    ///
    /// # Errors
    /// [`ApiError`] 400 `invalid_request` when a name is blank or longer than 120 characters.
    pub(crate) fn into_patch(self) -> Result<SavedQueryPatch, ApiError> {
        Ok(SavedQueryPatch {
            name: self
                .name
                .map(|name| label("name", &name, SAVED_QUERY_NAME_MAX))
                .transpose()?,
            sql: self.sql,
            connection_id: self.connection_id.map(|id| id.map(Identifier::into_inner)),
            database: self
                .database
                .map(|database| database.map(Identifier::into_inner)),
            check: self.check,
        })
    }
}

/// The `POST /api/saved/views` body.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateViewBody {
    /// The connection id of the table.
    #[schema(value_type = String)]
    pub connection_id: Identifier,
    /// The database of the table.
    #[schema(value_type = String)]
    pub database: Identifier,
    /// The schema of the table.
    #[schema(value_type = String)]
    pub schema: Identifier,
    /// The table name.
    #[schema(value_type = String)]
    pub table: Identifier,
    /// The view name; trimmed, 1 to 80 characters.
    pub name: String,
    /// The sort, filters, search and hidden columns to save.
    #[schema(value_type = Object)]
    pub state: SavedViewState,
}

impl CreateViewBody {
    /// The core input.
    ///
    /// # Errors
    /// [`ApiError`] 400 `invalid_request` when the name is blank or longer than 80 characters.
    pub(crate) fn into_input(self) -> Result<SavedViewCreate, ApiError> {
        Ok(SavedViewCreate {
            target: SavedViewTarget {
                connection_id: self.connection_id.into_inner(),
                database: self.database.into_inner(),
                schema: self.schema.into_inner(),
                table: self.table.into_inner(),
            },
            name: label("name", &self.name, SAVED_VIEW_NAME_MAX)?,
            state: self.state,
        })
    }
}

/// The `PUT /api/saved/views/{id}` body.
#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct UpdateViewBody {
    /// The fields to change; an absent field keeps its value.
    pub(crate) patch: ViewPatchBody,
}

/// The fields of a view patch. An absent field keeps its value.
#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct ViewPatchBody {
    /// The new name; trimmed, 1 to 80 characters.
    #[serde(default)]
    pub name: Option<String>,
    /// The new state.
    #[serde(default)]
    #[schema(value_type = Option<Object>)]
    pub state: Option<SavedViewState>,
}

impl ViewPatchBody {
    /// The core patch.
    ///
    /// # Errors
    /// [`ApiError`] 400 `invalid_request` when a name is blank or longer than 80 characters.
    pub(crate) fn into_patch(self) -> Result<SavedViewPatch, ApiError> {
        Ok(SavedViewPatch {
            name: self
                .name
                .map(|name| label("name", &name, SAVED_VIEW_NAME_MAX))
                .transpose()?,
            state: self.state,
        })
    }
}

/// The `GET /api/saved/queries` query string.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ListQueriesQuery {
    connection_id: String,
}

impl ListQueriesQuery {
    /// The connection id, as sent.
    ///
    /// # Errors
    /// [`ApiError`] 400 when the id is empty.
    pub(crate) fn validate(self) -> Result<String, ApiError> {
        Identifier::parse("connectionId", &self.connection_id).map(Identifier::into_inner)
    }
}

/// The `GET /api/saved/views` query string.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ListViewsQuery {
    connection_id: String,
    database: String,
    schema: String,
    table: String,
}

impl ListViewsQuery {
    /// The target of the views of one table, as sent.
    ///
    /// # Errors
    /// [`ApiError`] 400 when a field is empty.
    pub(crate) fn validate(self) -> Result<SavedViewTarget, ApiError> {
        Ok(SavedViewTarget {
            connection_id: Identifier::parse("connectionId", &self.connection_id)?.into_inner(),
            database: Identifier::parse("database", &self.database)?.into_inner(),
            schema: Identifier::parse("schema", &self.schema)?.into_inner(),
            table: Identifier::parse("table", &self.table)?.into_inner(),
        })
    }
}

/// The `GET /api/saved/views/for-database` query string.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ListViewsForDatabaseQuery {
    connection_id: String,
    database: String,
}

impl ListViewsForDatabaseQuery {
    /// The target of the views of one database, as sent.
    ///
    /// # Errors
    /// [`ApiError`] 400 when a field is empty.
    pub(crate) fn validate(self) -> Result<SavedViewDatabaseTarget, ApiError> {
        Ok(SavedViewDatabaseTarget {
            connection_id: Identifier::parse("connectionId", &self.connection_id)?.into_inner(),
            database: Identifier::parse("database", &self.database)?.into_inner(),
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn empty_query_values_are_rejected_and_values_are_kept_as_sent() {
        let query: ListViewsQuery = serde_json::from_value(json!({
            "connectionId": " c ",
            "database": "d",
            "schema": "s",
            "table": "t",
        }))
        .expect("parses");
        let target = query.validate().expect("valid");
        assert_eq!(target.connection_id, " c ");

        let empty: ListViewsQuery = serde_json::from_value(json!({
            "connectionId": "c",
            "database": "",
            "schema": "s",
            "table": "t",
        }))
        .expect("parses");
        let error = empty.validate().expect_err("empty database");
        assert_eq!(error.to_string(), "`database` must not be empty.");

        let spaced: ListViewsQuery = serde_json::from_value(json!({
            "connectionId": "c",
            "database": "  ",
            "schema": "s",
            "table": "t",
        }))
        .expect("parses");
        assert_eq!(spaced.validate().expect("valid").database, "  ");
    }

    #[test]
    fn a_table_with_a_leading_space_is_kept_as_its_own_name() {
        let query: ListViewsQuery = serde_json::from_value(json!({
            "connectionId": "c",
            "database": "d",
            "schema": "s",
            "table": " t",
        }))
        .expect("parses");
        assert_eq!(query.validate().expect("valid").table, " t");

        let body: CreateViewBody = serde_json::from_value(json!({
            "connectionId": "c",
            "database": "d",
            "schema": "s",
            "table": " t",
            "name": "V",
            "state": {"sort": [], "filters": [], "hiddenColumns": []},
        }))
        .expect("parses");
        assert_eq!(body.into_input().expect("valid").target.table, " t");
    }

    #[test]
    fn a_missing_patch_names_the_field() {
        let error = serde_json::from_value::<UpdateQueryBody>(json!({})).expect_err("required");
        assert!(
            error.to_string().contains("missing field `patch`"),
            "{error}"
        );
    }

    #[test]
    fn a_query_name_is_trimmed_once_and_checked() {
        let body: CreateQueryBody =
            serde_json::from_value(json!({ "name": "  Q  ", "sql": "select 1" })).expect("parses");
        assert_eq!(body.into_input().expect("valid").name, "Q");

        let body: CreateQueryBody =
            serde_json::from_value(json!({ "name": "   ", "sql": "select 1" })).expect("parses");
        assert_eq!(
            body.into_input().expect_err("blank").to_string(),
            "`name` is required."
        );

        let body: CreateQueryBody = serde_json::from_value(json!({
            "name": "x".repeat(121),
            "sql": "select 1",
        }))
        .expect("parses");
        assert_eq!(
            body.into_input().expect_err("long").to_string(),
            "`name` must be at most 120 characters."
        );
    }

    #[test]
    fn a_view_name_is_trimmed_once_and_checked() {
        let view = |name: String| {
            serde_json::from_value::<CreateViewBody>(json!({
                "connectionId": "c",
                "database": "d",
                "schema": "s",
                "table": "t",
                "name": name,
                "state": {"sort": [], "filters": [], "hiddenColumns": []},
            }))
            .expect("parses")
        };
        assert_eq!(
            view("  Open  ".to_owned())
                .into_input()
                .expect("valid")
                .name,
            "Open"
        );
        assert_eq!(
            view(" ".to_owned())
                .into_input()
                .expect_err("blank")
                .to_string(),
            "`name` is required."
        );
        assert_eq!(
            view("x".repeat(81))
                .into_input()
                .expect_err("long")
                .to_string(),
            "`name` must be at most 80 characters."
        );
    }

    #[test]
    fn an_empty_identifier_is_refused_while_the_body_is_read() {
        let error = serde_json::from_value::<CreateQueryBody>(json!({
            "name": "Q", "sql": "select 1", "database": ""
        }))
        .expect_err("empty database");
        assert!(
            error.to_string().contains("a name must not be empty."),
            "{error}"
        );

        let error = serde_json::from_value::<CreateQueryBody>(json!({
            "name": "Q", "sql": "select 1", "connectionId": ""
        }))
        .expect_err("empty connection");
        assert!(
            error.to_string().contains("a name must not be empty."),
            "{error}"
        );
    }

    #[test]
    fn a_query_patch_sets_clears_or_keeps_its_fields() {
        let body: UpdateQueryBody = serde_json::from_value(json!({
            "patch": { "name": "  R  ", "connectionId": null, "database": " shop " }
        }))
        .expect("parses");
        let patch = body.patch.into_patch().expect("valid");
        assert_eq!(patch.name.as_deref(), Some("R"));
        assert_eq!(patch.sql, None);
        assert_eq!(patch.connection_id, Some(None));
        assert_eq!(patch.database, Some(Some(" shop ".to_owned())));

        let body: UpdateQueryBody = serde_json::from_value(json!({ "patch": {} })).expect("parses");
        let patch = body.patch.into_patch().expect("valid");
        assert_eq!(patch, SavedQueryPatch::default());

        let body: UpdateQueryBody =
            serde_json::from_value(json!({ "patch": { "name": "  " } })).expect("parses");
        assert_eq!(
            body.patch.into_patch().expect_err("blank name").to_string(),
            "`name` is required."
        );
    }

    #[test]
    fn a_view_patch_trims_its_name() {
        let body: UpdateViewBody =
            serde_json::from_value(json!({ "patch": { "name": " V " } })).expect("parses");
        assert_eq!(
            body.patch.into_patch().expect("valid").name.as_deref(),
            Some("V")
        );
    }
}
