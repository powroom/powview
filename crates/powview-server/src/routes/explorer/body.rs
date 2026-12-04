//! The `referenceLabels` wire body and its zod-backed parsing.

use serde::Deserialize;
use serde_json::Value;

use crate::http::error::ApiError;
use crate::routes::{input, zod};

/// The validated `referenceLabels` body.
#[derive(Debug, Deserialize)]
#[serde(try_from = "input::Json")]
pub(crate) struct ReferenceLabelsRequest {
    pub(crate) connection_id: String,
    pub(crate) database: String,
    pub(crate) schema: String,
    pub(crate) table: String,
    pub(crate) column: String,
    pub(crate) values: Vec<String>,
}

impl TryFrom<input::Json> for ReferenceLabelsRequest {
    type Error = ApiError;

    fn try_from(value: input::Json) -> Result<Self, Self::Error> {
        let object = zod::object(&value.0, "")?;
        let connection_id = zod::string(object, "connectionId", "")?.to_owned();
        let database = zod::string(object, "database", "")?.to_owned();
        let schema = zod::string(object, "schema", "")?.to_owned();
        let table = zod::string(object, "table", "")?.to_owned();
        let column = zod::string(object, "column", "")?.to_owned();
        let values = zod::check_array(
            object,
            "values",
            "",
            1000,
            None,
            |value, path| match value {
                Value::String(text) => {
                    zod::max_chars(text, 500, path)?;
                    Ok(())
                }
                other => Err(zod::type_error(path, "string", Some(other))),
            },
        )?;
        let values = values
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        Ok(Self {
            connection_id,
            database,
            schema,
            table,
            column,
            values,
        })
    }
}
