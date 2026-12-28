//! The `POST /api/explorer/reference-labels` body and its value rules.

use serde::Deserialize;
use utoipa::ToSchema;

use crate::http::error::ApiError;
use crate::http::values::{Identifier, Reference};

/// The most key values one request may ask about.
const VALUES_MAX_ITEMS: usize = 1000;

/// The longest key value, in characters.
const VALUE_MAX_CHARS: usize = 500;

/// The foreign-key labels body: the target table and the key values.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReferenceLabelsBody {
    /// The connection id.
    #[schema(value_type = String)]
    pub(crate) connection_id: Reference,
    /// The database name.
    #[schema(value_type = String)]
    pub(crate) database: Identifier,
    /// The schema of the table the foreign key points at.
    #[schema(value_type = String)]
    pub(crate) schema: Identifier,
    /// The table the foreign key points at.
    #[schema(value_type = String)]
    pub(crate) table: Identifier,
    /// The column the foreign key points at.
    #[schema(value_type = String)]
    pub(crate) column: Identifier,
    /// The key values to label, up to 1000 items of 500 characters each.
    pub(crate) values: Vec<String>,
}

impl ReferenceLabelsBody {
    /// Checks the item count and the length of each value. The names are checked when
    /// the body is read.
    ///
    /// # Errors
    /// [`ApiError`] 400 when there are more than 1000 values or one is longer
    /// than 500 characters.
    pub(crate) fn validate(self) -> Result<Self, ApiError> {
        if self.values.len() > VALUES_MAX_ITEMS {
            return Err(ApiError::bad_request(format!(
                "`values` can have at most {VALUES_MAX_ITEMS} items."
            )));
        }
        for (index, value) in self.values.iter().enumerate() {
            if value.chars().count() > VALUE_MAX_CHARS {
                return Err(ApiError::bad_request(format!(
                    "`values[{index}]` must be {VALUE_MAX_CHARS} characters or fewer."
                )));
            }
        }
        Ok(self)
    }
}
