//! The wire bodies of `/api/saved/*` and their zod-backed parsing.
//!
//! `savedQueryValidators` and `savedViewValidators` from
//! `src/api/validators.ts` run here, including the nested sort, filter and
//! view-state schemas, so the route handlers only see validated values.

use powview_core::data::{Filter, FilterOperator, Sort, SortDirection};
use powview_core::saved_queries::{SavedQueryCreate, SavedQueryPatch};
use powview_core::saved_views::{SavedViewPatch, SavedViewState, SavedViewTarget};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::http::error::ApiError;
use crate::routes::{input, zod};

/// The validated `createSavedQuery` body.
#[derive(Debug, Deserialize)]
#[serde(try_from = "input::Json")]
pub(crate) struct CreateQueryRequest(pub(crate) SavedQueryCreate);

impl TryFrom<input::Json> for CreateQueryRequest {
    type Error = ApiError;

    fn try_from(value: input::Json) -> Result<Self, Self::Error> {
        let object = zod::object(&value.0, "")?;
        let name = zod::string(object, "name", "")?;
        let name = clean_name(name, "name", 120, "Name must be 120 characters or fewer.")?;
        let sql = zod::string(object, "sql", "")?;
        if sql.chars().count() > 1_000_000 {
            return Err(ApiError::bad_request("sql: SQL is too long (max 1 MB)."));
        }
        let connection_id = zod::nullable_string(object, "connectionId", "")?.map(str::to_owned);
        let database = zod::nullable_string(object, "database", "")?.map(str::to_owned);
        Ok(Self(SavedQueryCreate {
            name,
            sql: sql.to_owned(),
            connection_id,
            database,
        }))
    }
}

/// The validated `updateSavedQuery` body.
#[derive(Debug, Deserialize)]
#[serde(try_from = "input::Json")]
pub(crate) struct UpdateQueryRequest {
    pub(crate) patch: SavedQueryPatch,
}

impl TryFrom<input::Json> for UpdateQueryRequest {
    type Error = ApiError;

    fn try_from(value: input::Json) -> Result<Self, Self::Error> {
        let object = zod::object(&value.0, "")?;
        let patch = match zod::get(object, "patch") {
            Some(value) => query_patch(value, "patch")?,
            None => {
                return Err(ApiError::bad_request(
                    "patch: Invalid input: expected object, received undefined",
                ));
            }
        };
        Ok(Self { patch })
    }
}

/// The validated `createSavedView` body.
#[derive(Debug, Deserialize)]
#[serde(try_from = "input::Json")]
pub(crate) struct CreateViewRequest {
    pub(crate) target: SavedViewTarget,
    pub(crate) name: String,
    pub(crate) state: SavedViewState,
}

impl TryFrom<input::Json> for CreateViewRequest {
    type Error = ApiError;

    fn try_from(value: input::Json) -> Result<Self, Self::Error> {
        let object = zod::object(&value.0, "")?;
        let target = view_target(object, "")?;
        let name = zod::string(object, "name", "")?;
        let name = clean_name(name, "name", 80, "Name must be 80 characters or fewer.")?;
        let state_value = zod::get(object, "state").ok_or_else(|| {
            ApiError::bad_request("state: Invalid input: expected object, received undefined")
        })?;
        let state = view_state(state_value, "state")?;
        Ok(Self {
            target,
            name,
            state,
        })
    }
}

/// The validated `updateSavedView` body.
#[derive(Debug, Deserialize)]
#[serde(try_from = "input::Json")]
pub(crate) struct UpdateViewRequest {
    pub(crate) patch: SavedViewPatch,
}

impl TryFrom<input::Json> for UpdateViewRequest {
    type Error = ApiError;

    fn try_from(value: input::Json) -> Result<Self, Self::Error> {
        let object = zod::object(&value.0, "")?;
        let patch = match zod::get(object, "patch") {
            Some(value) => view_patch(value, "patch")?,
            None => {
                return Err(ApiError::bad_request(
                    "patch: Invalid input: expected object, received undefined",
                ));
            }
        };
        Ok(Self { patch })
    }
}

/// A trimmed, length-checked name, like the reference's name schemas.
fn clean_name(value: &str, path: &str, max: usize, message: &str) -> Result<String, ApiError> {
    let trimmed = powview_core::text::javascript_trim(value);
    if trimmed.is_empty() {
        return Err(ApiError::bad_request(zod::at(path, "Name is required.")));
    }
    if trimmed.chars().count() > max {
        return Err(ApiError::bad_request(zod::at(path, message)));
    }
    Ok(trimmed.to_owned())
}

/// The `SavedQueryPatch`, validated like the reference validators.
fn query_patch(value: &Value, path: &str) -> Result<SavedQueryPatch, ApiError> {
    let map = zod::object(value, path)?;
    let name = match zod::optional_string(map, "name", path)? {
        None => None,
        Some(text) => Some(clean_name(
            text,
            &zod::join(path, "name"),
            120,
            "Name must be 120 characters or fewer.",
        )?),
    };
    let sql = match zod::optional_string(map, "sql", path)? {
        None => None,
        Some(text) => {
            if text.chars().count() > 1_000_000 {
                return Err(ApiError::bad_request(zod::at(
                    &zod::join(path, "sql"),
                    "SQL is too long (max 1 MB).",
                )));
            }
            Some(text.to_owned())
        }
    };
    let connection_id = zod::patch_string(map, "connectionId", path)?;
    let database = zod::patch_string(map, "database", path)?;
    Ok(SavedQueryPatch {
        name,
        sql,
        connection_id,
        database,
    })
}

/// A sort column, validated like the reference.
fn view_sort(value: &Value, path: &str) -> Result<Sort, ApiError> {
    let map = zod::object(value, path)?;
    let column = zod::string(map, "column", path)?.to_owned();
    let direction = match zod::enum_field(map, "direction", &["asc", "desc"], path)? {
        "asc" => SortDirection::Asc,
        _ => SortDirection::Desc,
    };
    Ok(Sort { column, direction })
}

/// A filter, validated like the reference.
fn view_filter(value: &Value, path: &str) -> Result<Filter, ApiError> {
    use FilterOperator as Op;
    let map = zod::object(value, path)?;
    let column = zod::string(map, "column", path)?.to_owned();
    let op = match zod::enum_field(
        map,
        "op",
        &[
            "eq",
            "neq",
            "gt",
            "gte",
            "lt",
            "lte",
            "contains",
            "not_contains",
            "starts_with",
            "ends_with",
            "in",
            "is_null",
            "not_null",
        ],
        path,
    )? {
        "eq" => Op::Eq,
        "neq" => Op::Neq,
        "gt" => Op::Gt,
        "gte" => Op::Gte,
        "lt" => Op::Lt,
        "lte" => Op::Lte,
        "contains" => Op::Contains,
        "not_contains" => Op::NotContains,
        "starts_with" => Op::StartsWith,
        "ends_with" => Op::EndsWith,
        "in" => Op::In,
        "is_null" => Op::IsNull,
        _ => Op::NotNull,
    };
    let filter_value = zod::optional_string(map, "value", path)?.map(str::to_owned);
    Ok(Filter {
        column,
        op,
        value: filter_value,
    })
}

/// A view state, validated like the reference (limits included).
fn view_state(value: &Value, path: &str) -> Result<SavedViewState, ApiError> {
    let map = zod::object(value, path)?;
    let sort = zod::check_array(
        map,
        "sort",
        path,
        20,
        Some("Too many sort columns (max 20)."),
        |value, path| view_sort(value, path).map(|_| ()),
    )?;
    let sort = sort
        .iter()
        .map(|value| view_sort(value, ""))
        .collect::<Result<Vec<_>, _>>()?;
    let filters = zod::check_array(
        map,
        "filters",
        path,
        50,
        Some("Too many filters (max 50)."),
        |value, path| view_filter(value, path).map(|_| ()),
    )?;
    let filters = filters
        .iter()
        .map(|value| view_filter(value, ""))
        .collect::<Result<Vec<_>, _>>()?;
    for key in ["where", "q"] {
        if let Some(text) = zod::nullable_string(map, key, path)?
            && text.chars().count() > 10_000
        {
            return Err(ApiError::bad_request(zod::at(
                &zod::join(path, key),
                "The text is too long (max 10,000 characters).",
            )));
        }
    }
    let hidden = zod::check_array(
        map,
        "hiddenColumns",
        path,
        2000,
        Some("Too many hidden columns (max 2000)."),
        |value, path| match value {
            Value::String(_) => Ok(()),
            other => Err(ApiError::bad_request(zod::at(
                path,
                format!(
                    "Invalid input: expected string, received {}",
                    zod::received(other)
                ),
            ))),
        },
    )?;
    let hidden_columns = hidden
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let get_text = |key: &str| match zod::get(map, key) {
        Some(Value::String(text)) => Some(text.clone()),
        _ => None,
    };
    Ok(SavedViewState {
        sort,
        filters,
        where_clause: get_text("where"),
        q: get_text("q"),
        hidden_columns,
    })
}

/// The `SavedViewTarget` of the reference validators.
fn view_target(map: &Map<String, Value>, path: &str) -> Result<SavedViewTarget, ApiError> {
    Ok(SavedViewTarget {
        connection_id: zod::string(map, "connectionId", path)?.to_owned(),
        database: zod::string(map, "database", path)?.to_owned(),
        schema: zod::string(map, "schema", path)?.to_owned(),
        table: zod::string(map, "table", path)?.to_owned(),
    })
}

/// The `SavedViewPatch`, validated like the reference validators.
fn view_patch(value: &Value, path: &str) -> Result<SavedViewPatch, ApiError> {
    let map = zod::object(value, path)?;
    let name = match zod::optional_string(map, "name", path)? {
        None => None,
        Some(text) => Some(clean_name(
            text,
            &zod::join(path, "name"),
            80,
            "Name must be 80 characters or fewer.",
        )?),
    };
    let view_state = match zod::get(map, "state") {
        None => None,
        Some(Value::Null) => {
            return Err(ApiError::bad_request(zod::at(
                &zod::join(path, "state"),
                "Invalid input: expected object, received null",
            )));
        }
        Some(state) => Some(view_state(state, &zod::join(path, "state"))?),
    };
    Ok(SavedViewPatch {
        name,
        state: view_state,
    })
}
