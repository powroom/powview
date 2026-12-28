//! The `GET /api/activity` query string.

use serde::Deserialize;

use crate::http::values::{Identifier, Reference};

/// The connection and database to list, and whether to list every database.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ListActivityQuery {
    /// The saved connection id.
    pub(crate) connection_id: Reference,
    /// The database whose sessions are listed.
    pub(crate) database: Identifier,
    /// `true` or `false`; any other text is a 400.
    pub(crate) all_databases: bool,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn parse(value: serde_json::Value) -> Result<ListActivityQuery, serde_json::Error> {
        serde_json::from_value(value)
    }

    #[test]
    fn all_databases_is_a_boolean() {
        let query = parse(json!({ "connectionId": "c", "database": "d", "allDatabases": true }))
            .expect("parses");
        assert_eq!(&*query.connection_id, "c");
        assert!(query.all_databases);

        let text = parse(json!({ "connectionId": "c", "database": "d", "allDatabases": "1" }))
            .expect_err("not a boolean");
        assert!(text.to_string().contains("invalid type"), "{text}");
    }

    #[test]
    fn names_are_used_as_sent_and_empty_ones_are_refused() {
        let spaced =
            parse(json!({ "connectionId": " c ", "database": " d", "allDatabases": false }))
                .expect("parses");
        assert_eq!(&*spaced.connection_id, " c ");
        assert_eq!(&*spaced.database, " d");

        let empty = parse(json!({ "connectionId": "c", "database": "", "allDatabases": false }))
            .expect_err("an empty database");
        assert!(
            empty.to_string().contains("a name must not be empty."),
            "{empty}"
        );
    }
}
