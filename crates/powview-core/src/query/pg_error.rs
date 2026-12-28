//! Database errors in the shape the client reads.

use serde::Serialize;

use crate::postgres::PgError;

/// A failed request to PostgreSQL, the client's `PgErrorInfo` in `src/lib/types.ts`. An error that
/// does not come from the server, such as a broken connection, has a message only.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PgErrorInfo {
    /// The primary message.
    pub message: String,
    /// The SQLSTATE.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// The server's detail line.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// The server's hint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// The server's context.
    #[serde(rename = "where", skip_serializing_if = "Option::is_none")]
    pub where_: Option<String>,
    /// `ERROR`, `FATAL`, ..., in the language of the server.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub severity: Option<String>,
    /// 0-based character offset in the statement, when the server reports one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<usize>,
    /// The column the error is about.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    /// The constraint the error is about.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub constraint: Option<String>,
}

impl PgErrorInfo {
    pub(crate) fn message(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            ..Self::default()
        }
    }
}

impl From<&PgError> for PgErrorInfo {
    fn from(error: &PgError) -> Self {
        let Some(server) = error.server() else {
            return Self::message(error.to_string());
        };
        Self {
            message: server.message.clone(),
            code: Some(server.code.clone()),
            detail: server.detail.clone(),
            hint: server.hint.clone(),
            where_: server.context.clone(),
            severity: Some(server.severity.clone()),
            position: server.position.map(|position| position.saturating_sub(1)),
            column: server.column.clone(),
            constraint: server.constraint.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::postgres::ServerMessage;

    #[test]
    fn a_server_error_keeps_its_fields_and_counts_characters_from_zero() {
        let error = PgError::from(ServerMessage {
            severity: "ERROR".to_owned(),
            code: "23505".to_owned(),
            message: "duplicate key".to_owned(),
            detail: Some("Key (id)=(1) already exists.".to_owned()),
            position: Some(1),
            context: Some("PL/pgSQL function f()".to_owned()),
            constraint: Some("orders_pkey".to_owned()),
            ..ServerMessage::default()
        });
        assert_eq!(
            serde_json::to_value(PgErrorInfo::from(&error)).expect("JSON"),
            serde_json::json!({
                "message": "duplicate key",
                "code": "23505",
                "detail": "Key (id)=(1) already exists.",
                "where": "PL/pgSQL function f()",
                "severity": "ERROR",
                "position": 0,
                "constraint": "orders_pkey",
            })
        );
    }

    #[test]
    fn other_errors_have_a_message_only() {
        let info = PgErrorInfo::from(&PgError::Busy);
        assert_eq!(info, PgErrorInfo::message(PgError::Busy.to_string()));
    }
}
