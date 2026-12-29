//! One call of a tool: who calls, how it reads the database, and how its answer is sent.

use axum::http::StatusCode;
use axum::http::request::Parts;
use powview_core::admin::error::AdminError;
use powview_core::auth::principal::Principal;
use powview_core::postgres::{Connection, PooledConnection};
use powview_core::query::agent::begin_read;
use powview_core::query::steps::Steps;
use rmcp::ErrorData;
use rmcp::handler::server::common::FromContextPart;
use rmcp::handler::server::tool::{IntoCallToolResult, ToolCallContext};
use rmcp::model::{CallToolResponse, CallToolResult, ContentBlock};

use super::McpServer;
use super::args::{ConnectionArg, DatabaseArg};
use super::text::{Budget, Text};
use crate::http::error::ApiError;
use crate::routes::v1::access::open_pool;

/// Who calls a tool. The route puts the principal of the request into the extensions of its head,
/// and the SDK hands that head to the tools.
#[derive(Debug, Clone)]
pub(super) struct Caller(pub(super) Principal);

impl FromContextPart<ToolCallContext<'_, McpServer>> for Caller {
    fn from_context_part(context: &mut ToolCallContext<'_, McpServer>) -> Result<Self, ErrorData> {
        let head = context.request_context.extensions.get::<Parts>();
        head.and_then(|head| head.extensions.get::<Principal>())
            .map(|principal| Self(principal.clone()))
            .ok_or_else(|| ErrorData::internal_error("the request has no principal", None))
    }
}

/// The answer of a tool: its text, or the text of its failure.
#[derive(Debug)]
pub(super) struct Answer {
    text: Text,
    failed: bool,
}

impl IntoCallToolResult for Answer {
    fn into_call_tool_result(self) -> Result<CallToolResponse, ErrorData> {
        let content = vec![ContentBlock::text(self.text.into_inner())];
        let result = if self.failed {
            CallToolResult::error(content)
        } else {
            CallToolResult::success(content)
        };
        Ok(result.into())
    }
}

/// Runs the work of a tool. A failure is an answer too: the agent reads its message and can act on
/// it. Secrets in the message of a server failure are redacted, and the failure is logged.
pub(super) async fn answer(
    budget: Budget,
    work: impl Future<Output = Result<Text, ApiError>>,
) -> Answer {
    match work.await {
        Ok(text) => Answer {
            text,
            failed: false,
        },
        Err(error) => {
            let message = error.public_message();
            if error.status() == StatusCode::INTERNAL_SERVER_ERROR {
                tracing::error!("[powview] an MCP tool failed: {message}");
            }
            Answer {
                text: budget.text(&message),
                failed: true,
            }
        }
    }
}

impl McpServer {
    /// Runs `work` on a connection of the database that the caller may use, in a read-only
    /// transaction whose statements have the time limit of agent queries. The transaction is
    /// rolled back at the end.
    ///
    /// # Errors
    /// [`ApiError`] when the caller cannot use the connection, no connection can be opened, or
    /// `work` fails.
    pub(super) async fn read<T>(
        &self,
        caller: &Caller,
        connection: &ConnectionArg,
        database: Option<&DatabaseArg>,
        work: impl AsyncFnOnce(&mut Connection) -> Result<T, AdminError>,
    ) -> Result<T, ApiError> {
        let mut connection = self.connect(caller, connection, database).await?;
        let result = match begin_read(&mut connection).await {
            Ok(()) => work(&mut connection).await,
            Err(error) => Err(error.into()),
        };
        connection.release();
        Ok(result?)
    }

    /// Runs `work` with [`Steps`] on a connection of the database that the caller may use. Use it
    /// for a report that reads the rows of tables: each statement has its own read-only transaction,
    /// so a part that takes too long is named and the others still run.
    ///
    /// # Errors
    /// The errors of [`Self::read`].
    pub(super) async fn read_steps<T>(
        &self,
        caller: &Caller,
        connection: &ConnectionArg,
        database: Option<&DatabaseArg>,
        work: impl AsyncFnOnce(&mut Steps<'_>) -> Result<T, AdminError>,
    ) -> Result<T, ApiError> {
        let mut connection = self.connect(caller, connection, database).await?;
        let result = work(&mut Steps::new(&mut connection)).await;
        connection.release();
        Ok(result?)
    }

    /// A connection of the database that the caller may use.
    async fn connect(
        &self,
        caller: &Caller,
        connection: &ConnectionArg,
        database: Option<&DatabaseArg>,
    ) -> Result<PooledConnection, ApiError> {
        let database = database.map(|name| &**name);
        let pooled =
            open_pool(&self.state, &caller.0, connection, database, ApiError::from).await?;
        Ok(pooled.pool().get().await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_text_of_a_failure_has_no_secrets_and_fits_the_budget() {
        let failure =
            ApiError::internal("connect postgres://app:hunter2secret@db.internal/shop failed");
        let answer = answer(Budget::default(), async { Err(failure) }).await;
        assert!(answer.failed);
        let text = answer.text.into_inner();
        assert!(!text.contains("hunter2secret"), "{text}");
        assert!(text.contains("db.internal"), "{text}");

        let long = ApiError::bad_request("x".repeat(100_000));
        let answer = super::answer(Budget::new(700), async { Err(long) }).await;
        assert!(answer.text.into_inner().chars().count() <= 700);
    }
}
