//! Request-body validation for the data routes.
//!
//! The browser validates these inputs with the schema helper in
//! `src/lib/schema.ts`; this module reproduces the messages `parseBody` puts in
//! the `invalid_request` error (`"<path>: <message>"`). Unknown object keys are
//! dropped, like a non-strict schema object.

use axum::http::HeaderMap;
use powview_core::apply::{EditValue, OrderedMap, RowChanges, RowKey};
use powview_core::data::{Filter, FilterOperator, RowsRequest, Sort, SortDirection, TableView};
use serde_json::{Map, Value};

use crate::http::error::ApiError;
use crate::http::util::read_json;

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
    match value {
        Value::Object(object) => Ok(object),
        other => Err(invalid_type("", "object", Some(&other))),
    }
}

fn received(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_owned(),
        Some(Value::Null) => "null".to_owned(),
        Some(Value::Array(_)) => "array".to_owned(),
        Some(Value::Bool(_)) => "boolean".to_owned(),
        Some(Value::Number(_)) => "number".to_owned(),
        Some(Value::String(_)) => "string".to_owned(),
        Some(Value::Object(_)) => "object".to_owned(),
    }
}

fn with_path(path: &str, message: String) -> ApiError {
    if path.is_empty() {
        ApiError::bad_request(message)
    } else {
        ApiError::bad_request(format!("{path}: {message}"))
    }
}

fn invalid_type(path: &str, expected: &str, value: Option<&Value>) -> ApiError {
    with_path(
        path,
        format!(
            "Invalid input: expected {expected}, received {}",
            received(value)
        ),
    )
}

fn array_value<'a>(
    object: &'a Map<String, Value>,
    key: &str,
    path: &str,
) -> Result<&'a Vec<Value>, ApiError> {
    let field_path = join(path, key);
    match object.get(key) {
        Some(Value::Array(items)) => Ok(items),
        other => Err(invalid_type(&field_path, "array", other)),
    }
}

fn string_value(object: &Map<String, Value>, key: &str, path: &str) -> Result<String, ApiError> {
    let field_path = join(path, key);
    match object.get(key) {
        Some(Value::String(text)) => Ok(text.clone()),
        other => Err(invalid_type(&field_path, "string", other)),
    }
}

fn optional_string(
    object: &Map<String, Value>,
    key: &str,
    path: &str,
) -> Result<Option<String>, ApiError> {
    match object.get(key) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        other => Err(invalid_type(&join(path, key), "string", other)),
    }
}

fn bool_value(object: &Map<String, Value>, key: &str, path: &str) -> Result<bool, ApiError> {
    match object.get(key) {
        Some(Value::Bool(value)) => Ok(*value),
        other => Err(invalid_type(&join(path, key), "boolean", other)),
    }
}

fn integer_value(object: &Map<String, Value>, key: &str, path: &str) -> Result<i64, ApiError> {
    let field_path = join(path, key);
    match object.get(key) {
        Some(Value::Number(number)) => {
            let Some(value) = number.as_f64() else {
                return Err(invalid_type(&field_path, "number", object.get(key)));
            };
            if !value.is_finite() {
                return Err(invalid_type(&field_path, "number", object.get(key)));
            }
            if value.fract() != 0.0 {
                return Err(ApiError::bad_request(format!(
                    "{field_path}: Invalid input: expected int, received number"
                )));
            }
            if value > 9_007_199_254_740_991.0 {
                return Err(ApiError::bad_request(format!(
                    "{field_path}: Too big: expected int to be <=9007199254740991"
                )));
            }
            if value < -9_007_199_254_740_991.0 {
                return Err(ApiError::bad_request(format!(
                    "{field_path}: Too small: expected int to be >=-9007199254740991"
                )));
            }
            Ok(value as i64)
        }
        other => Err(invalid_type(&field_path, "number", other)),
    }
}

fn ranged_integer(
    object: &Map<String, Value>,
    key: &str,
    path: &str,
    min: i64,
    max: i64,
) -> Result<i64, ApiError> {
    let value = integer_value(object, key, path)?;
    let field_path = join(path, key);
    if value < min {
        return Err(ApiError::bad_request(format!(
            "{field_path}: Too small: expected number to be >={min}"
        )));
    }
    if value > max {
        return Err(ApiError::bad_request(format!(
            "{field_path}: Too big: expected number to be <={max}"
        )));
    }
    Ok(value)
}

fn string_max(
    object: &Map<String, Value>,
    key: &str,
    path: &str,
    max: usize,
) -> Result<String, ApiError> {
    let value = string_value(object, key, path)?;
    if value.chars().count() > max {
        return Err(ApiError::bad_request(format!(
            "{}: Too big: expected string to have <={max} characters",
            join(path, key)
        )));
    }
    Ok(value)
}

fn enum_value(
    object: &Map<String, Value>,
    key: &str,
    path: &str,
    values: &[&str],
) -> Result<String, ApiError> {
    let field_path = join(path, key);
    let Some(Value::String(text)) = object.get(key) else {
        return Err(invalid_enum(&field_path, values));
    };
    if values.contains(&text.as_str()) {
        Ok(text.clone())
    } else {
        Err(invalid_enum(&field_path, values))
    }
}

fn invalid_enum(path: &str, values: &[&str]) -> ApiError {
    let list = values
        .iter()
        .map(|value| format!("\"{value}\""))
        .collect::<Vec<_>>()
        .join("|");
    with_path(path, format!("Invalid option: expected one of {list}"))
}

fn join(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_owned()
    } else {
        format!("{path}.{key}")
    }
}

fn index_path(path: &str, index: usize) -> String {
    if path.is_empty() {
        index.to_string()
    } else {
        format!("{path}.{index}")
    }
}

fn filter(value: &Value, path: &str) -> Result<Filter, ApiError> {
    let Value::Object(object) = value else {
        return Err(invalid_type(path, "object", Some(value)));
    };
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
    let Value::Object(object) = value else {
        return Err(invalid_type(path, "object", Some(value)));
    };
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

fn filters(object: &Map<String, Value>, path: &str) -> Result<Vec<Filter>, ApiError> {
    let items = array_value(object, "filters", path)?;
    items
        .iter()
        .enumerate()
        .map(|(index, item)| filter(item, &index_path(&join(path, "filters"), index)))
        .collect()
}

fn sorts(object: &Map<String, Value>, path: &str) -> Result<Vec<Sort>, ApiError> {
    let items = array_value(object, "sort", path)?;
    items
        .iter()
        .enumerate()
        .map(|(index, item)| sort(item, &index_path(&join(path, "sort"), index)))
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
        _ => Err(with_path(path, "Invalid input".to_owned())),
    }
}

fn record_cells(
    value: &Value,
    path: &str,
) -> Result<OrderedMap<powview_core::rows::Cell>, ApiError> {
    let Value::Object(object) = value else {
        return Err(invalid_type(path, "record", Some(value)));
    };
    let mut cells = OrderedMap::new();
    for (key, value) in object {
        cells.insert(key.clone(), cell(value, &join(path, key))?);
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
        _ => Err(with_path(path, "Invalid input".to_owned())),
    }
}

fn record_edit_values(value: &Value, path: &str) -> Result<OrderedMap<EditValue>, ApiError> {
    let Value::Object(object) = value else {
        return Err(invalid_type(path, "record", Some(value)));
    };
    let mut values = OrderedMap::new();
    for (key, value) in object {
        values.insert(key.clone(), edit_value(value, &join(path, key))?);
    }
    Ok(values)
}

/// `applyChanges`: a full staged change set.
pub fn row_changes(object: &Map<String, Value>) -> Result<(String, String, RowChanges), ApiError> {
    let (connection_id, database) = target(object)?;
    let schema = string_value(object, "schema", "")?;
    let table = string_value(object, "table", "")?;

    let updates_path = "updates";
    let updates = array_value(object, "updates", "")?
        .iter()
        .enumerate()
        .map(|(index, value)| {
            let path = index_path(updates_path, index);
            let Value::Object(entry) = value else {
                return Err(invalid_type(&path, "object", Some(value)));
            };
            let key = record_cells(
                entry
                    .get("key")
                    .ok_or_else(|| invalid_type(&join(&path, "key"), "record", None))?,
                &join(&path, "key"),
            )?;
            let values = record_cells(
                entry
                    .get("values")
                    .ok_or_else(|| invalid_type(&join(&path, "values"), "record", None))?,
                &join(&path, "values"),
            )?;
            Ok(powview_core::apply::UpdateChange { key, values })
        })
        .collect::<Result<Vec<_>, ApiError>>()?;

    let inserts_path = "inserts";
    let inserts = array_value(object, "inserts", "")?
        .iter()
        .enumerate()
        .map(|(index, value)| {
            let path = index_path(inserts_path, index);
            let Value::Object(entry) = value else {
                return Err(invalid_type(&path, "object", Some(value)));
            };
            let values = record_edit_values(
                entry
                    .get("values")
                    .ok_or_else(|| invalid_type(&join(&path, "values"), "record", None))?,
                &join(&path, "values"),
            )?;
            Ok(powview_core::apply::InsertChange { values })
        })
        .collect::<Result<Vec<_>, ApiError>>()?;

    let deletes_path = "deletes";
    let deletes = array_value(object, "deletes", "")?
        .iter()
        .enumerate()
        .map(|(index, value)| {
            let path = index_path(deletes_path, index);
            let Value::Object(entry) = value else {
                return Err(invalid_type(&path, "object", Some(value)));
            };
            let key: RowKey = record_cells(
                entry
                    .get("key")
                    .ok_or_else(|| invalid_type(&join(&path, "key"), "record", None))?,
                &join(&path, "key"),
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
    let analyze = bool_value(object, "analyze", "")?;
    let execution_id = string_value(object, "executionId", "")?;
    Ok((connection_id, database, sql, analyze, execution_id))
}

/// `cancelSql`: `{ executionId }`.
pub fn cancel_sql(object: &Map<String, Value>) -> Result<String, ApiError> {
    string_value(object, "executionId", "")
}
