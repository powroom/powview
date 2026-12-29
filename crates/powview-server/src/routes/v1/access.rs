//! Rules shared by the `/api/v1` operations.
//!
//! Which connections a principal can see, how it refers to them, what it may do with them, and the
//! one audited query path.

use std::time::Instant;

use powview_core::auth::audit::{AuditAccess, AuditEntry, AuditSource};
use powview_core::auth::principal::{Access, Principal};
use powview_core::connections::pool::{PoolError, Pooled};
use powview_core::connections::store::match_reference;
use powview_core::connections::types::{
    AiAccess, ConnectionColor, ConnectionConfig, ConnectionInfo,
};
use powview_core::query::agent::{
    self, AgentAccess, AgentQueryInput, AgentQueryResult, ExplainMode,
};
use powview_core::query::execute::elapsed_milliseconds;
use tokio_util::sync::CancellationToken;

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use serde::{Deserialize, Serialize};

use crate::http::error::{ApiError, ErrorCode};
use crate::http::principal::Authenticated;
use crate::http::state::ApiState;
use crate::http::util::run_to_end;

/// Messages agents get when they try to loosen a connection's AI limits.
const AGENT_NO_AI_WRITE: &str =
    "Agents cannot give a connection AI write access. Only the admin can do that in pow/view.";
const AGENT_NO_LOOSEN_AI: &str =
    "Agents can make AI access stricter, not looser. Only the admin can raise it.";
const AGENT_NO_UNLOCK: &str =
    "Agents cannot make a read-only connection writable. Only the admin can do that.";

/// The connection fields a create or edit may request.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct AiFields {
    /// Requested AI access.
    pub ai_access: Option<AiAccess>,
    /// Requested read-only marker.
    pub read_only: Option<bool>,
}

/// A connection as the v1 API answers it: the public fields of [`ConnectionInfo`], plus this
/// principal's access when the answer shows it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ConnectionView {
    /// The public fields.
    #[serde(flatten)]
    pub info: ConnectionInfo,
    /// The access this principal has, when the answer lists it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access: Option<Access>,
}

/// The `POST /api/v1/query` input after validation. The MCP `explain` tool sets
/// `explain`; the REST path leaves it `None`.
#[derive(Debug, Clone)]
pub(crate) struct QueryInput {
    /// Connection id or exact name.
    pub connection: String,
    /// SQL text.
    pub sql: String,
    /// Database override.
    pub database: Option<String>,
    /// Row cap.
    pub max_rows: Option<usize>,
    /// Run with write access.
    pub write: bool,
    /// Run an EXPLAIN of the statement instead of the statement itself.
    pub explain: Option<ExplainMode>,
}

/// The connections this principal can see. A token limited to some ids cannot
/// see the others, so they do not exist for it.
///
/// # Errors
/// [`ApiError`] when the store cannot be read.
pub(crate) async fn visible_connections(
    state: &ApiState,
    principal: &Principal,
) -> Result<Vec<ConnectionConfig>, ApiError> {
    let connections = state.connections().list().await?;
    Ok(connections
        .into_iter()
        .filter(|connection| visible_to(principal, connection))
        .collect())
}

/// The connections this principal can use, each with its access level. A connection the principal
/// has no access to is left out, so it does not show in the answer at all.
///
/// # Errors
/// [`ApiError`] when the store cannot be read.
pub(crate) async fn accessible_connections(
    state: &ApiState,
    principal: &Principal,
) -> Result<Vec<(ConnectionConfig, Access)>, ApiError> {
    let connections = visible_connections(state, principal).await?;
    Ok(connections
        .into_iter()
        .filter_map(|connection| {
            let access = principal.effective_access(
                &connection.id,
                connection.read_only,
                connection.ai_access,
            );
            (access != Access::None).then_some((connection, access))
        })
        .collect())
}

fn visible_to(principal: &Principal, connection: &ConnectionConfig) -> bool {
    match principal {
        Principal::User { .. } => true,
        Principal::Agent { connections, .. } => match connections {
            powview_core::auth::file::TokenConnections::All => true,
            powview_core::auth::file::TokenConnections::Ids(ids) => {
                ids.iter().any(|id| id == &connection.id)
            }
        },
    }
}

/// One visible connection by id or exact name.
///
/// # Errors
/// [`ApiError`] from [`visible_connections`] or [`match_reference`].
pub(crate) async fn find_connection(
    state: &ApiState,
    principal: &Principal,
    reference: &str,
) -> Result<ConnectionConfig, ApiError> {
    let connections = visible_connections(state, principal).await?;
    Ok(match_reference(&connections, reference)?.clone())
}

/// The connection that `reference` names, when the principal has some access to it.
///
/// # Errors
/// [`ApiError`] from [`find_connection`], or 403 `no_access` when the principal has no access.
pub(crate) async fn readable_connection(
    state: &ApiState,
    principal: &Principal,
    reference: &str,
) -> Result<ConnectionConfig, ApiError> {
    let connection = find_connection(state, principal, reference).await?;
    require_access(principal, &connection)?;
    Ok(connection)
}

/// The pool of one database of a connection that the principal can use. The three steps that every
/// connection-scoped read takes, in order: find the connection, check the principal's access, open
/// the pool. A failure to open the pool becomes the caller's answer through `pool_error`, so each
/// route keeps its own error code.
///
/// # Errors
/// [`ApiError`] from [`readable_connection`], or from `pool_error` when the pool cannot be opened.
pub(crate) async fn open_pool(
    state: &ApiState,
    principal: &Principal,
    reference: &str,
    database: Option<&str>,
    pool_error: impl FnOnce(PoolError) -> ApiError,
) -> Result<Pooled, ApiError> {
    let connection = readable_connection(state, principal, reference).await?;
    state
        .pools()
        .pool_for_connection(&connection, database)
        .await
        .map_err(pool_error)
}

/// The access level for this principal, or a 403 when it has none.
///
/// # Errors
/// [`ApiError`] 403 `no_access`.
pub(crate) fn require_access(
    principal: &Principal,
    connection: &ConnectionConfig,
) -> Result<Access, ApiError> {
    let level =
        principal.effective_access(&connection.id, connection.read_only, connection.ai_access);
    if level == Access::None {
        let message = if connection.ai_access == AiAccess::Off {
            format!(
                "AI access is off for \"{}\". An admin can turn it on in the connection settings.",
                connection.name
            )
        } else {
            format!("This token cannot use \"{}\".", connection.name)
        };
        return Err(ApiError::new(
            axum::http::StatusCode::FORBIDDEN,
            ErrorCode::NoAccess,
            message,
        ));
    }
    Ok(level)
}

/// Refuses a principal that cannot change connections.
///
/// # Errors
/// [`ApiError`] 403 `forbidden`.
pub(crate) fn require_connection_admin(principal: &Principal) -> Result<(), ApiError> {
    if principal.can_manage_connections() {
        Ok(())
    } else {
        Err(ApiError::forbidden(
            "This token cannot change connections. It needs the admin scope.",
        ))
    }
}

/// Refuses anyone but the signed-in admin (or the local user).
///
/// # Errors
/// [`ApiError`] 403 `forbidden`.
pub(crate) fn require_admin_user(principal: &Principal) -> Result<(), ApiError> {
    if principal.can_manage_tokens() {
        Ok(())
    } else {
        Err(ApiError::forbidden(
            "Only the signed-in admin can manage tokens and read the audit log.",
        ))
    }
}

/// The principal of a route that changes connections: an API token needs the
/// `admin` scope. The check runs before the body is read, so a refused caller
/// gets 403 whatever its body holds.
#[derive(Debug)]
pub(crate) struct ConnectionAdmin(pub(crate) Principal);

impl FromRequestParts<ApiState> for ConnectionAdmin {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &ApiState) -> Result<Self, ApiError> {
        let Authenticated(principal) = Authenticated::from_request_parts(parts, state).await?;
        require_connection_admin(&principal)?;
        Ok(Self(principal))
    }
}

/// A route that only the signed-in admin may use (tokens and the audit log).
/// API tokens are refused with 403; the check runs before the handler's body
/// or query extractors.
#[derive(Debug)]
pub(crate) struct TokenAdmin;

impl FromRequestParts<ApiState> for TokenAdmin {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &ApiState) -> Result<Self, ApiError> {
        let Authenticated(principal) = Authenticated::from_request_parts(parts, state).await?;
        require_admin_user(&principal)?;
        Ok(Self)
    }
}

/// Values for a new connection. Users choose freely; agents may only create
/// connections that are off or read-only for AI.
///
/// # Errors
/// [`ApiError`] 403 `agent_loosening` when an agent asks for AI write access.
pub(crate) fn create_ai_fields(
    principal: &Principal,
    requested: AiFields,
) -> Result<(AiAccess, bool), ApiError> {
    if matches!(principal, Principal::User { .. }) {
        return Ok((
            requested.ai_access.unwrap_or(AiAccess::Read),
            requested.read_only.unwrap_or(false),
        ));
    }
    if requested.ai_access == Some(AiAccess::Write) {
        return Err(ApiError::new(
            axum::http::StatusCode::FORBIDDEN,
            ErrorCode::AgentLoosening,
            AGENT_NO_AI_WRITE,
        ));
    }
    Ok((
        if requested.ai_access == Some(AiAccess::Off) {
            AiAccess::Off
        } else {
            AiAccess::Read
        },
        requested.read_only == Some(true),
    ))
}

/// Values after an edit. Users choose freely; agents may tighten but never
/// loosen AI access or the read-only marker.
///
/// # Errors
/// [`ApiError`] 403 `agent_loosening` for any loosening.
pub(crate) fn edit_ai_fields(
    principal: &Principal,
    previous: AiFields,
    requested: AiFields,
) -> Result<(AiAccess, bool), ApiError> {
    let previous_ai = previous.ai_access.unwrap_or(AiAccess::Read);
    let previous_read_only = previous.read_only.unwrap_or(false);
    if matches!(principal, Principal::User { .. }) {
        return Ok((
            requested.ai_access.unwrap_or(previous_ai),
            requested.read_only.unwrap_or(previous_read_only),
        ));
    }
    if let Some(requested_ai) = requested.ai_access
        && requested_ai > previous_ai
    {
        return Err(ApiError::new(
            axum::http::StatusCode::FORBIDDEN,
            ErrorCode::AgentLoosening,
            AGENT_NO_LOOSEN_AI,
        ));
    }
    if requested.read_only == Some(false) && previous_read_only {
        return Err(ApiError::new(
            axum::http::StatusCode::FORBIDDEN,
            ErrorCode::AgentLoosening,
            AGENT_NO_UNLOCK,
        ));
    }
    Ok((
        requested.ai_access.unwrap_or(previous_ai),
        requested.read_only.unwrap_or(previous_read_only),
    ))
}

/// The message of a query whose client went away before it finished.
const DISCONNECTED_MESSAGE: &str = "The client disconnected before the query finished.";
/// The message of a query that the server stopped before it finished.
const STOPPING_MESSAGE: &str = "pow/view was stopped before the query finished.";

/// Runs one query for a REST or MCP client, and audits it.
///
/// # Errors
/// [`ApiError`] 400 `query_failed` with the database's message, and the errors of [`run_audited`].
pub(crate) async fn run_query(
    state: &ApiState,
    principal: &Principal,
    source: AuditSource,
    input: &QueryInput,
) -> Result<AgentQueryResult, ApiError> {
    let call = SqlCall {
        connection: input.connection.clone(),
        database: input.database.clone(),
        write: input.write,
        // The audit entry records the statement that runs, which is the EXPLAIN text from core.
        sql: match input.explain {
            Some(mode) => agent::explained_sql(&input.sql, mode),
            None => input.sql.clone(),
        },
    };
    let query = AgentQueryInput {
        sql: input.sql.clone(),
        access: if input.write {
            AgentAccess::Write
        } else {
            AgentAccess::Read
        },
        max_rows: input.max_rows,
        explain: input.explain,
    };
    run_audited(state, principal, source, call, move |target| async move {
        let result = agent::run_agent_query(target.pooled.pool(), &query)
            .await
            .map_err(query_failed)?;
        Ok(Ran {
            row_count: result.row_count,
            duration_ms: result.duration_ms,
            value: result,
        })
    })
    .await
}

/// SQL that a caller wants to run on a connection, as the audit log records it.
#[derive(Debug, Clone)]
pub(crate) struct SqlCall {
    /// Connection id or exact name.
    pub connection: String,
    /// Database override.
    pub database: Option<String>,
    /// Whether the SQL needs write access.
    pub write: bool,
    /// The SQL that runs.
    pub sql: String,
}

/// Where the SQL of a call runs: the caller may use this connection as it asked.
pub(crate) struct SqlTarget {
    /// The connection that the reference named.
    pub connection: ConnectionConfig,
    /// The pool of the database.
    pub pooled: Pooled,
}

/// What the SQL of a call did: the value for the caller, and the numbers for the audit log.
#[derive(Debug)]
pub(crate) struct Ran<T> {
    /// The rows that were returned or changed, when they are known.
    pub row_count: Option<u64>,
    /// The time of the statements in whole milliseconds.
    pub duration_ms: u64,
    /// The result.
    pub value: T,
}

/// A failure of the SQL of a call: 400 `query_failed` with the database's message.
pub(crate) fn query_failed(error: impl std::fmt::Display) -> ApiError {
    ApiError::new(
        axum::http::StatusCode::BAD_REQUEST,
        ErrorCode::QueryFailed,
        error.to_string(),
    )
}

/// Runs SQL of a REST or MCP client with `work`, and audits it.
///
/// The connection and the access are checked first. The work and its audit entry run on a task of
/// their own. A client that goes away does not leave the call unaudited: the work is dropped, which
/// stops its statement, and its entry says so. The same holds when the server stops its queries,
/// which ends the call with 503 `server_stopping`. Every call is audited, including refused ones.
///
/// # Errors
/// [`ApiError`] 403 `no_access`/`write_denied`, 404 from the connection lookup, 400
/// `query_failed` when no pool can be opened, 503 `server_stopping`, or the error of `work`.
pub(crate) async fn run_audited<T, F>(
    state: &ApiState,
    principal: &Principal,
    source: AuditSource,
    call: SqlCall,
    work: impl FnOnce(SqlTarget) -> F + Send + 'static,
) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: Future<Output = Result<Ran<T>, ApiError>> + Send,
{
    let started = Instant::now();
    let mut draft = QueryDraft {
        source,
        database: call.database.clone().unwrap_or_default(),
        connection: None,
        call,
    };
    // Dropping this call, which happens when the client has gone away, cancels the task.
    let token = CancellationToken::new();
    let _cancel_on_drop = token.clone().drop_guard();
    let task_state = state.clone();
    let task_principal = principal.clone();
    run_to_end(state.tasks(), async move {
        let steps = async {
            let target = open_target(&task_state, &task_principal, &mut draft).await?;
            work(target).await
        };
        // The server's stop comes first when both happen: it is the reason the query ends.
        let result = tokio::select! {
            biased;
            () = task_state.stopping().cancelled() => Err(ApiError::new(
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                ErrorCode::ServerStopping,
                STOPPING_MESSAGE,
            )),
            () = token.cancelled() => Err(ApiError::new(
                axum::http::StatusCode::BAD_REQUEST,
                ErrorCode::ClientDisconnected,
                DISCONNECTED_MESSAGE,
            )),
            result = steps => result,
        };
        let entry = draft.entry(&task_principal, &result, started);
        task_state.audit().append(entry).await;
        result.map(|ran| ran.value)
    })
    .await?
}

/// Finds the connection of a call, checks the access and opens the pool. Each step is written into
/// `draft` as it is reached, so the audit entry of a call that stops early describes the same
/// connection as a finished one.
async fn open_target(
    state: &ApiState,
    principal: &Principal,
    draft: &mut QueryDraft,
) -> Result<SqlTarget, ApiError> {
    let connection = find_connection(state, principal, &draft.call.connection).await?;
    if draft.call.database.is_none() {
        draft.database.clone_from(&connection.database);
    }
    draft.connection = Some(connection.clone());
    let level = require_access(principal, &connection)?;
    if draft.call.write && level != Access::Write {
        return Err(write_denied(principal, &connection));
    }
    // A released contract: every failure to open the pool of a query is 400 `query_failed`, a
    // tunnel that does not work included. The browser routes answer a tunnel failure with 500
    // `internal` instead (see `data_common::pool_for`).
    let pooled = state
        .pools()
        .pool_for_connection(&connection, draft.call.database.as_deref())
        .await
        .map_err(query_failed)?;
    Ok(SqlTarget { connection, pooled })
}

fn write_denied(principal: &Principal, connection: &ConnectionConfig) -> ApiError {
    let message = match principal {
        Principal::Agent {
            scope: powview_core::auth::file::TokenScope::Read,
            ..
        } => "This token has read scope. Use a token with write scope to run writes.".to_owned(),
        Principal::Agent { .. } if connection.ai_access != AiAccess::Write => format!(
            "AI write access is not enabled for \"{}\". An admin can allow it in the connection settings.",
            connection.name
        ),
        _ => format!(
            "\"{}\" is read-only. Writes need the connection to be writable.",
            connection.name
        ),
    };
    ApiError::new(
        axum::http::StatusCode::FORBIDDEN,
        ErrorCode::WriteDenied,
        message,
    )
}

/// The audit record of one call, filled in as the call goes on.
struct QueryDraft {
    source: AuditSource,
    /// What the caller asked for.
    call: SqlCall,
    /// The connection, once it was found.
    connection: Option<ConnectionConfig>,
    /// The database of the call, once it is known.
    database: String,
}

impl QueryDraft {
    /// The entry of this call, built from what it reached and how it ended.
    fn entry<T>(
        &self,
        principal: &Principal,
        result: &Result<Ran<T>, ApiError>,
        started: Instant,
    ) -> AuditEntry {
        let (row_count, duration_ms) = match result {
            Ok(result) => (result.row_count, result.duration_ms),
            Err(_) => (None, elapsed_milliseconds(started)),
        };
        AuditEntry {
            at: powview_core::time::Timestamp::now(),
            source: self.source,
            actor: principal.label().to_owned(),
            token_id: match principal {
                Principal::Agent { token_id, .. } => token_id.clone(),
                Principal::User { .. } => None,
            },
            connection_id: self
                .connection
                .as_ref()
                .map_or_else(|| self.call.connection.clone(), |c| c.id.clone()),
            connection_name: self
                .connection
                .as_ref()
                .map_or_else(|| self.call.connection.clone(), |c| c.name.clone()),
            database: self.database.clone(),
            access: if self.call.write {
                AuditAccess::Write
            } else {
                AuditAccess::Read
            },
            sql: self.call.sql.clone(),
            ok: result.is_ok(),
            error: result.as_ref().err().map(ApiError::public_message),
            row_count,
            duration_ms,
        }
    }
}

/// The color default used when a create body omits it.
pub(crate) const DEFAULT_COLOR: ConnectionColor = ConnectionColor::Blue;

#[cfg(test)]
mod tests {
    use super::*;

    fn connection(id: &str, name: &str) -> ConnectionConfig {
        ConnectionConfig {
            id: id.to_owned(),
            name: name.to_owned(),
            color: ConnectionColor::Blue,
            host: "h".to_owned(),
            port: 5432,
            database: "d".to_owned(),
            user: "u".to_owned(),
            password: None,
            password_env: None,
            ssl: powview_core::connections::types::SslMode::Disable,
            read_only: false,
            production: false,
            ai_access: AiAccess::Read,
            ssh: None,
            managed: false,
            created_at: "2026-01-01T00:00:00.000Z".parse().expect("a time"),
            last_used_at: None,
        }
    }

    #[test]
    fn ids_win_and_ambiguous_names_ask_for_the_id() {
        let rows = vec![connection("a", "same"), connection("b", "same")];
        assert_eq!(
            match_reference(&rows, "b").expect("by id").id,
            "b".to_owned()
        );
        assert_eq!(
            match_reference(&rows[..1], "same").expect("by name").id,
            "a".to_owned()
        );
        let ambiguous = ApiError::from(match_reference(&rows, "same").expect_err("ambiguous"));
        assert_eq!(ambiguous.status(), axum::http::StatusCode::CONFLICT);
        assert_eq!(
            ambiguous.to_string(),
            "More than one connection is named \"same\". Use its id instead."
        );
        let missing = ApiError::from(match_reference(&rows, "nope").expect_err("missing"));
        assert_eq!(missing.status(), axum::http::StatusCode::NOT_FOUND);
        assert_eq!(missing.to_string(), "No connection matches \"nope\".");
    }

    #[test]
    fn ai_fields_follow_the_agent_rules() {
        let user = Principal::User {
            label: "admin".to_owned(),
        };
        let agent = Principal::Agent {
            label: "bot".to_owned(),
            scope: powview_core::auth::file::TokenScope::Admin,
            connections: powview_core::auth::file::TokenConnections::All,
            token_id: Some("t".to_owned()),
        };
        assert_eq!(
            create_ai_fields(
                &user,
                AiFields {
                    ai_access: Some(AiAccess::Write),
                    read_only: None,
                }
            )
            .expect("user"),
            (AiAccess::Write, false)
        );
        assert_eq!(
            create_ai_fields(&agent, AiFields::default()).expect("agent"),
            (AiAccess::Read, false)
        );
        assert_eq!(
            create_ai_fields(
                &agent,
                AiFields {
                    ai_access: Some(AiAccess::Off),
                    read_only: Some(true),
                }
            )
            .expect("agent off"),
            (AiAccess::Off, true)
        );
        assert!(
            create_ai_fields(
                &agent,
                AiFields {
                    ai_access: Some(AiAccess::Write),
                    read_only: None,
                }
            )
            .is_err()
        );
        assert_eq!(
            edit_ai_fields(
                &agent,
                AiFields {
                    ai_access: Some(AiAccess::Read),
                    read_only: Some(true),
                },
                AiFields {
                    ai_access: Some(AiAccess::Off),
                    read_only: None,
                }
            )
            .expect("tighten"),
            (AiAccess::Off, true)
        );
        assert!(
            edit_ai_fields(
                &agent,
                AiFields {
                    ai_access: Some(AiAccess::Read),
                    read_only: Some(true),
                },
                AiFields {
                    ai_access: Some(AiAccess::Write),
                    read_only: None,
                }
            )
            .is_err()
        );
        assert!(
            edit_ai_fields(
                &agent,
                AiFields {
                    ai_access: Some(AiAccess::Read),
                    read_only: Some(true),
                },
                AiFields {
                    ai_access: None,
                    read_only: Some(false),
                }
            )
            .is_err()
        );
        // Unchanged values are not a change.
        assert_eq!(
            edit_ai_fields(
                &agent,
                AiFields {
                    ai_access: Some(AiAccess::Read),
                    read_only: Some(true),
                },
                AiFields {
                    ai_access: Some(AiAccess::Read),
                    read_only: Some(true),
                }
            )
            .expect("same"),
            (AiAccess::Read, true)
        );
    }
}
