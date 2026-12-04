//! Request-body validation for the data routes.
//!
//! The browser validates these inputs with the schema helper in
//! `src/lib/schema.ts`; this module reproduces the messages `parseBody` puts in
//! the `invalid_request` error (`"<path>: <message>"`). Unknown object keys are
//! dropped, like a non-strict schema object.
//!
//! The primitive checks live in [`crate::routes::zod`] and are shared with the
//! REST route groups; this module keeps only the data-route schemas built on
//! top of them (`filterSchema`, `sortSchema`, `rowsRequest`, `applyChanges`,
//! the SQL requests and the `string | boolean | null` cell unions).

use axum::http::HeaderMap;
use powview_core::apply::{EditValue, OrderedMap, RowChanges, RowKey};
use powview_core::data::{Filter, FilterOperator, RowsRequest, Sort, SortDirection, TableView};
use serde_json::{Map, Value};

use crate::http::error::ApiError;
use crate::http::util::read_json;
use crate::routes::zod;

/// Largest accepted SQL text: 5,000,000 code points (`sql: s.string().max(5_000_000)`).
pub const MAX_SQL_CHARS: usize = 5_000_000;
/// Largest accepted `maxRows`: 50,000.
pub const MAX_MAX_ROWS: i64 = 50_000;

/// Reads the JSON body and requires an object.
pub async fn read_object(
    headers: &HeaderMap,
    body: axum::body::Body,
) -> Result<Map<String, Value>, ApiError> {
    let value = read_json(headers, body).await?;
    Ok(zod::object(&value, "")?.clone())
}

fn string_value(object: &Map<String, Value>, key: &str, path: &str) -> Result<String, ApiError> {
    Ok(zod::string(object, key, path)?.to_owned())
}

fn optional_string(
    object: &Map<String, Value>,
    key: &str,
    path: &str,
) -> Result<Option<String>, ApiError> {
    Ok(zod::optional_string(object, key, path)?.map(str::to_owned))
}

fn ranged_integer(
    object: &Map<String, Value>,
    key: &str,
    path: &str,
    min: i64,
    max: i64,
) -> Result<i64, ApiError> {
    match object.get(key) {
        Some(value) => zod::int_range_api(value, &zod::join(path, key), min, max),
        None => Err(zod::type_error(&zod::join(path, key), "number", None)),
    }
}

fn string_max(
    object: &Map<String, Value>,
    key: &str,
    path: &str,
    max: usize,
) -> Result<String, ApiError> {
    let value = string_value(object, key, path)?;
    zod::max_chars(&value, max, &zod::join(path, key))?;
    Ok(value)
}

fn enum_value(
    object: &Map<String, Value>,
    key: &str,
    path: &str,
    values: &[&str],
) -> Result<String, ApiError> {
    Ok(zod::enum_field(object, key, values, path)?.to_owned())
}

fn filter(value: &Value, path: &str) -> Result<Filter, ApiError> {
    let object = zod::object(value, path)?;
    let column = string_value(object, "column", path)?;
    let op = enum_value(
        object,
        "op",
        path,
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
    );
    let op = match op? {
        text if text == "eq" => FilterOperator::Eq,
        text if text == "neq" => FilterOperator::Neq,
        text if text == "gt" => FilterOperator::Gt,
        text if text == "gte" => FilterOperator::Gte,
        text if text == "lt" => FilterOperator::Lt,
        text if text == "lte" => FilterOperator::Lte,
        text if text == "contains" => FilterOperator::Contains,
        text if text == "not_contains" => FilterOperator::NotContains,
        text if text == "starts_with" => FilterOperator::StartsWith,
        text if text == "ends_with" => FilterOperator::EndsWith,
        text if text == "in" => FilterOperator::In,
        text if text == "is_null" => FilterOperator::IsNull,
        _ => FilterOperator::NotNull,
    };
    let value = optional_string(object, "value", path)?;
    Ok(Filter { column, op, value })
}

fn sort(value: &Value, path: &str) -> Result<Sort, ApiError> {
    let object = zod::object(value, path)?;
    let column = string_value(object, "column", path)?;
    let direction = enum_value(object, "direction", path, &["asc", "desc"])?;
    Ok(Sort {
        column,
        direction: if direction == "desc" {
            SortDirection::Desc
        } else {
            SortDirection::Asc
        },
    })
}

/// `path.key.index`, the path an array element reports.
fn element_path(path: &str, key: &str, index: usize) -> String {
    zod::join(&zod::join(path, key), &index.to_string())
}

fn filters(object: &Map<String, Value>, path: &str) -> Result<Vec<Filter>, ApiError> {
    let items = zod::array(object, "filters", path)?;
    items
        .iter()
        .enumerate()
        .map(|(index, item)| filter(item, &element_path(path, "filters", index)))
        .collect()
}

fn sorts(object: &Map<String, Value>, path: &str) -> Result<Vec<Sort>, ApiError> {
    let items = zod::array(object, "sort", path)?;
    items
        .iter()
        .enumerate()
        .map(|(index, item)| sort(item, &element_path(path, "sort", index)))
        .collect()
}

/// The `target` schema: `connectionId` and `database`, both required strings.
pub fn target(object: &Map<String, Value>) -> Result<(String, String), ApiError> {
    Ok((
        string_value(object, "connectionId", "")?,
        string_value(object, "database", "")?,
    ))
}

/// `rowsRequest`: the full grid page request.
pub fn rows_request(
    object: &Map<String, Value>,
) -> Result<(String, String, RowsRequest), ApiError> {
    let (connection_id, database) = target(object)?;
    let schema = string_value(object, "schema", "")?;
    let table = string_value(object, "table", "")?;
    let page = ranged_integer(object, "page", "", 1, i64::MAX)?;
    let page_size = ranged_integer(object, "pageSize", "", 1, 5000)?;
    let sort = sorts(object, "")?;
    let filters = filters(object, "")?;
    let where_clause = optional_string(object, "where", "")?;
    let search = optional_string(object, "search", "")?;
    Ok((
        connection_id,
        database,
        RowsRequest {
            schema,
            table,
            page,
            page_size,
            view: TableView {
                filters,
                where_clause,
                search,
                sort,
            },
        },
    ))
}

/// `countRows`: the filtered count request (no paging or sort).
pub fn count_request(
    object: &Map<String, Value>,
) -> Result<(String, String, powview_core::data::CountRequest), ApiError> {
    let (connection_id, database) = target(object)?;
    let schema = string_value(object, "schema", "")?;
    let table = string_value(object, "table", "")?;
    let filters = filters(object, "")?;
    let where_clause = optional_string(object, "where", "")?;
    let search = optional_string(object, "search", "")?;
    Ok((
        connection_id,
        database,
        powview_core::data::CountRequest {
            schema,
            table,
            filters,
            where_clause,
            search,
        },
    ))
}

fn cell(value: &Value, path: &str) -> Result<powview_core::rows::Cell, ApiError> {
    match value {
        Value::Null => Ok(powview_core::rows::Cell::Null),
        Value::Bool(value) => Ok(powview_core::rows::Cell::Bool(*value)),
        Value::String(value) => Ok(powview_core::rows::Cell::Text(value.clone())),
        // The reference's union of string | boolean | null reports one
        // generic issue when no branch passes its type check.
        _ => Err(ApiError::bad_request(zod::at(path, "Invalid input"))),
    }
}

fn record_cells(
    value: &Value,
    path: &str,
) -> Result<OrderedMap<powview_core::rows::Cell>, ApiError> {
    let object = value
        .as_object()
        .ok_or_else(|| zod::type_error(path, "record", Some(value)))?;
    let mut cells = OrderedMap::new();
    for (key, value) in object {
        cells.insert(key.clone(), cell(value, &zod::join(path, key))?);
    }
    Ok(cells)
}

fn edit_value(value: &Value, path: &str) -> Result<EditValue, ApiError> {
    if let Value::Object(object) = value
        && matches!(object.get("default"), Some(Value::Bool(true)))
    {
        return Ok(EditValue::Default(powview_core::apply::DefaultValue {
            default: true,
        }));
    }
    match value {
        Value::Null => Ok(EditValue::Value(powview_core::rows::Cell::Null)),
        Value::Bool(value) => Ok(EditValue::Value(powview_core::rows::Cell::Bool(*value))),
        Value::String(value) => Ok(EditValue::Value(powview_core::rows::Cell::Text(
            value.clone(),
        ))),
        _ => Err(ApiError::bad_request(zod::at(path, "Invalid input"))),
    }
}

fn record_edit_values(value: &Value, path: &str) -> Result<OrderedMap<EditValue>, ApiError> {
    let object = value
        .as_object()
        .ok_or_else(|| zod::type_error(path, "record", Some(value)))?;
    let mut values = OrderedMap::new();
    for (key, value) in object {
        values.insert(key.clone(), edit_value(value, &zod::join(path, key))?);
    }
    Ok(values)
}

/// `applyChanges`: a full staged change set.
pub fn row_changes(object: &Map<String, Value>) -> Result<(String, String, RowChanges), ApiError> {
    let (connection_id, database) = target(object)?;
    let schema = string_value(object, "schema", "")?;
    let table = string_value(object, "table", "")?;

    let updates_path = "updates";
    let updates = zod::array(object, "updates", "")?
        .iter()
        .enumerate()
        .map(|(index, value)| {
            let path = element_path("", updates_path, index);
            let Value::Object(entry) = value else {
                return Err(zod::type_error(&path, "object", Some(value)));
            };
            let key = record_cells(
                entry
                    .get("key")
                    .ok_or_else(|| zod::type_error(&zod::join(&path, "key"), "record", None))?,
                &zod::join(&path, "key"),
            )?;
            let values = record_cells(
                entry
                    .get("values")
                    .ok_or_else(|| zod::type_error(&zod::join(&path, "values"), "record", None))?,
                &zod::join(&path, "values"),
            )?;
            Ok(powview_core::apply::UpdateChange { key, values })
        })
        .collect::<Result<Vec<_>, ApiError>>()?;

    let inserts_path = "inserts";
    let inserts = zod::array(object, "inserts", "")?
        .iter()
        .enumerate()
        .map(|(index, value)| {
            let path = element_path("", inserts_path, index);
            let Value::Object(entry) = value else {
                return Err(zod::type_error(&path, "object", Some(value)));
            };
            let values = record_edit_values(
                entry
                    .get("values")
                    .ok_or_else(|| zod::type_error(&zod::join(&path, "values"), "record", None))?,
                &zod::join(&path, "values"),
            )?;
            Ok(powview_core::apply::InsertChange { values })
        })
        .collect::<Result<Vec<_>, ApiError>>()?;

    let deletes_path = "deletes";
    let deletes = zod::array(object, "deletes", "")?
        .iter()
        .enumerate()
        .map(|(index, value)| {
            let path = element_path("", deletes_path, index);
            let Value::Object(entry) = value else {
                return Err(zod::type_error(&path, "object", Some(value)));
            };
            let key: RowKey = record_cells(
                entry
                    .get("key")
                    .ok_or_else(|| zod::type_error(&zod::join(&path, "key"), "record", None))?,
                &zod::join(&path, "key"),
            )?;
            Ok(powview_core::apply::DeleteChange { key })
        })
        .collect::<Result<Vec<_>, ApiError>>()?;

    Ok((
        connection_id,
        database,
        RowChanges {
            schema,
            table,
            updates,
            inserts,
            deletes,
        },
    ))
}

/// `executeSql`: `{ sql, maxRows = 1000, executionId }` after the target.
pub fn execute_sql(
    object: &Map<String, Value>,
) -> Result<(String, String, String, i64, String), ApiError> {
    let (connection_id, database) = target(object)?;
    let sql = string_max(object, "sql", "", MAX_SQL_CHARS)?;
    let max_rows = match object.get("maxRows") {
        None => 1000,
        Some(_) => ranged_integer(object, "maxRows", "", 1, MAX_MAX_ROWS)?,
    };
    let execution_id = string_value(object, "executionId", "")?;
    Ok((connection_id, database, sql, max_rows, execution_id))
}

/// `explainSql`: `{ sql, analyze, executionId }` after the target.
pub fn explain_sql(
    object: &Map<String, Value>,
) -> Result<(String, String, String, bool, String), ApiError> {
    let (connection_id, database) = target(object)?;
    let sql = string_max(object, "sql", "", MAX_SQL_CHARS)?;
    let analyze = zod::boolean(object, "analyze", "")?;
    let execution_id = string_value(object, "executionId", "")?;
    Ok((connection_id, database, sql, analyze, execution_id))
}

/// `cancelSql`: `{ executionId }`.
pub fn cancel_sql(object: &Map<String, Value>) -> Result<String, ApiError> {
    string_value(object, "executionId", "")
}
