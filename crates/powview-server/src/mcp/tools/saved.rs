//! Finding a saved query by its name.

use powview_core::saved::queries::SavedQuery;

use crate::http::error::ApiError;
use crate::mcp::McpServer;
use crate::mcp::args::ConnectionArg;
use crate::mcp::call::Caller;
use crate::routes::v1::access::readable_connection;

impl McpServer {
    /// The saved queries of a connection that the caller may use, and those for every connection.
    /// The newest change comes first.
    ///
    /// # Errors
    /// [`ApiError`] when the caller cannot use the connection or the file cannot be read.
    pub(super) async fn saved_queries(
        &self,
        caller: &Caller,
        connection: &ConnectionArg,
    ) -> Result<Vec<SavedQuery>, ApiError> {
        let connection = readable_connection(&self.state, &caller.0, connection).await?;
        Ok(self.state.saved_queries().list(&connection.id).await?)
    }

    /// The saved query with this name or id.
    ///
    /// # Errors
    /// [`ApiError`] when there is none, when several have the name, and the errors of
    /// [`Self::saved_queries`].
    pub(super) async fn saved_query(
        &self,
        caller: &Caller,
        connection: &ConnectionArg,
        name: &str,
    ) -> Result<SavedQuery, ApiError> {
        named(self.saved_queries(caller, connection).await?, name)
    }
}

/// The query with this name or id. An id is unique, and it names a query whose name another one has.
fn named(queries: Vec<SavedQuery>, name: &str) -> Result<SavedQuery, ApiError> {
    let mut found: Vec<SavedQuery> = queries
        .into_iter()
        .filter(|query| query.id == name || query.name == name)
        .collect();
    if let Some(index) = found.iter().position(|query| query.id == name) {
        return Ok(found.swap_remove(index));
    }
    match found.len() {
        0 => Err(ApiError::not_found(format!(
            "There is no saved query \"{name}\" for this connection. list_saved_queries shows them."
        ))),
        1 => Ok(found.swap_remove(0)),
        _ => {
            let ids: Vec<&str> = found.iter().map(|query| query.id.as_str()).collect();
            Err(ApiError::bad_request(format!(
                "{} saved queries are named \"{name}\". Use an id instead: {}.",
                found.len(),
                ids.join(", ")
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(id: &str, name: &str) -> SavedQuery {
        SavedQuery {
            id: id.to_owned(),
            name: name.to_owned(),
            sql: String::new(),
            connection_id: None,
            database: None,
            check: false,
            created_at: "2026-01-01T00:00:00.000Z".parse().expect("a time"),
            updated_at: "2026-01-01T00:00:00.000Z".parse().expect("a time"),
        }
    }

    #[test]
    fn a_query_is_found_by_its_name_or_by_its_id() {
        let queries = || {
            vec![
                query("a1", "Daily"),
                query("b2", "Weekly"),
                query("c3", "Daily"),
            ]
        };
        assert_eq!(named(queries(), "Weekly").expect("by name").id, "b2");
        assert_eq!(named(queries(), "c3").expect("by id").id, "c3");
        let several = named(queries(), "Daily").expect_err("two have it");
        assert_eq!(
            several.to_string(),
            "2 saved queries are named \"Daily\". Use an id instead: a1, c3."
        );
        assert!(named(queries(), "daily").is_err());
    }
}
