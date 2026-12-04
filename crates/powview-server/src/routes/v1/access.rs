//! Rules shared by the `/api/v1` operations.
//!
//! Port of the REST-facing parts of `src/server/http/core.server.ts` and the
//! decision helpers of `src/server/access.server.ts`: which connections a
//! principal can see, how it refers to them, what it may do with them, and the
//! one audited query path.

use std::time::Instant;

use chrono::{SecondsFormat, Utc};
use powview_core::agent::{self, AgentAccess, AgentQueryInput, AgentQueryResult};
use powview_core::audit::{AuditAccess, AuditEntry, AuditSource, RowCount, append_audit};
use powview_core::store::{self, StoreError};
use powview_core::token::{Access, Principal};
use powview_core::types::{
    AiAccess, ConnectionColor, ConnectionConfig, ConnectionInfo, SshInputUpdate,
};

use crate::http::error::ApiError;
use crate::http::state::ApiState;
use crate::routes::v1::body::TokenConnectionsBody;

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

/// A connection as REST clients see it: [`ConnectionInfo`] plus this
/// principal's access, serialized in `connectionView`'s key order.
///
/// `toInfo` spreads the stored object. A non-managed entry has no `managed`
/// property, so `{ ...rest, managed, hasPassword }` appends it after
/// `createdAt`/`lastUsedAt`; a managed entry stores `managed: true` before
/// `createdAt` and keeps that position. This helper reproduces both orders.
///
/// # Errors
/// [`ApiError`] internal when the value cannot be serialized.
pub(crate) fn connection_view(
    info: ConnectionInfo,
    access: Option<Access>,
) -> Result<serde_json::Value, ApiError> {
    let value = serde_json::to_value(info).map_err(|error| {
        ApiError::Internal(format!("could not serialize a connection: {error}"))
    })?;
    let serde_json::Value::Object(mut map) = value else {
        return Err(ApiError::Internal(
            "could not serialize a connection: not an object".to_owned(),
        ));
    };
    if map.get("managed").and_then(serde_json::Value::as_bool) != Some(true) {
        map = unmanaged_order(map);
    }
    if let Some(access) = access {
        map.insert(
            "access".to_owned(),
            serde_json::to_value(access).map_err(|error| {
                ApiError::Internal(format!("could not serialize connection access: {error}"))
            })?,
        );
    }
    Ok(serde_json::Value::Object(map))
}

/// Moves `managed` after `lastUsedAt` (or `createdAt`), the way
/// `{ ...rest, managed, hasPassword }` orders a connection that was stored
/// without a `managed` property.
fn unmanaged_order(
    map: serde_json::Map<String, serde_json::Value>,
) -> serde_json::Map<String, serde_json::Value> {
    let anchor = if map.contains_key("lastUsedAt") {
        "lastUsedAt"
    } else {
        "createdAt"
    };
    let mut map = map;
    let Some(managed) = map.shift_remove("managed") else {
        return map;
    };
    let mut out = serde_json::Map::new();
    for (key, value) in map {
        let is_anchor = key == anchor;
        out.insert(key, value);
        if is_anchor {
            out.insert("managed".to_owned(), managed.clone());
        }
    }
    out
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
    pub max_rows: Option<i64>,
    /// Run with write access.
    pub write: bool,
    /// Run EXPLAIN instead (`Some(analyze)`), like the reference's `explain` param.
    pub explain: Option<bool>,
}

/// Runs a blocking store operation off the async runtime.
///
/// # Errors
/// [`ApiError`] from the store (managed/not found/internal), or an internal
/// error when the blocking task fails.
pub(crate) async fn store_call<T, F>(task: F) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, StoreError> + Send + 'static,
{
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|error| ApiError::Internal(format!("connection store task failed: {error}")))?
        .map_err(ApiError::from)
}

/// The connections this principal can see. A token limited to some ids cannot
/// see the others, so they do not exist for it.
///
/// # Errors
/// [`ApiError`] when the store cannot be read.
pub(crate) async fn visible_connections(
    _state: &ApiState,
    principal: &Principal,
) -> Result<Vec<ConnectionConfig>, ApiError> {
    let connections = store_call(store::list_connections).await?;
    Ok(connections
        .into_iter()
        .filter(|connection| visible_to(principal, connection))
        .collect())
}

fn visible_to(principal: &Principal, connection: &ConnectionConfig) -> bool {
    match principal {
        Principal::User { .. } => true,
        Principal::Agent { connections, .. } => match connections {
            powview_core::auth_file::TokenConnections::All => true,
            powview_core::auth_file::TokenConnections::Ids(ids) => {
                ids.iter().any(|id| id == &connection.id)
            }
        },
    }
}

/// Matches an id first, then an exact name. An ambiguous name asks for the id.
///
/// # Errors
/// [`ApiError`] 409 `ambiguous_connection` or 404 `not_found`.
pub(crate) fn match_connection(
    candidates: &[ConnectionConfig],
    reference: &str,
) -> Result<ConnectionConfig, ApiError> {
    if let Some(connection) = candidates.iter().find(|c| c.id == reference) {
        return Ok(connection.clone());
    }
    let by_name: Vec<&ConnectionConfig> =
        candidates.iter().filter(|c| c.name == reference).collect();
    match by_name.as_slice() {
        [connection] => Ok((*connection).clone()),
        [] => Err(ApiError::not_found(format!(
            "No connection matches \"{reference}\"."
        ))),
        _ => Err(ApiError::new(
            axum::http::StatusCode::CONFLICT,
            "ambiguous_connection",
            format!("More than one connection is named \"{reference}\". Use its id instead."),
        )),
    }
}

/// One visible connection by id or exact name.
///
/// # Errors
/// [`ApiError`] from [`visible_connections`] or [`match_connection`].
pub(crate) async fn find_connection(
    state: &ApiState,
    principal: &Principal,
    reference: &str,
) -> Result<ConnectionConfig, ApiError> {
    let connections = visible_connections(state, principal).await?;
    match_connection(&connections, reference)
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
            "no_access",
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
            "agent_loosening",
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
        && ai_rank(requested_ai) > ai_rank(previous_ai)
    {
        return Err(ApiError::new(
            axum::http::StatusCode::FORBIDDEN,
            "agent_loosening",
            AGENT_NO_LOOSEN_AI,
        ));
    }
    if requested.read_only == Some(false) && previous_read_only {
        return Err(ApiError::new(
            axum::http::StatusCode::FORBIDDEN,
            "agent_loosening",
            AGENT_NO_UNLOCK,
        ));
    }
    Ok((
        requested.ai_access.unwrap_or(previous_ai),
        requested.read_only.unwrap_or(previous_read_only),
    ))
}

fn ai_rank(access: AiAccess) -> u8 {
    match access {
        AiAccess::Off => 0,
        AiAccess::Read => 1,
        AiAccess::Write => 2,
    }
}

/// The connections a new token may use, from ids or exact names. `all` and an
/// omitted list pass through.
///
/// # Errors
/// [`ApiError`] 404/409 when a reference does not resolve.
pub(crate) async fn token_connection_ids(
    _state: &ApiState,
    references: Option<&TokenConnectionsBody>,
) -> Result<powview_core::auth_file::TokenConnections, ApiError> {
    let Some(TokenConnectionsBody::Ids(references)) = references else {
        return Ok(powview_core::auth_file::TokenConnections::All);
    };
    let all = store_call(store::list_connections).await?;
    let mut ids = Vec::with_capacity(references.len());
    for reference in references {
        ids.push(match_connection(&all, reference)?.id);
    }
    Ok(powview_core::auth_file::TokenConnections::Ids(ids))
}

/// Checks an SSH change before anything is saved, so a bad one is a 400 and
/// not a 500.
///
/// # Errors
/// [`ApiError`] 400 `invalid_connection` from the merge rules.
pub(crate) fn check_ssh(
    previous: Option<&powview_core::types::SshSettings>,
    update: &SshInputUpdate,
) -> Result<(), ApiError> {
    powview_core::ssh_settings::merge_ssh_input(previous, update, |plain| {
        Ok::<String, std::convert::Infallible>(plain.to_owned())
    })
    .map(|_| ())
    .map_err(|error| {
        ApiError::new(
            axum::http::StatusCode::BAD_REQUEST,
            "invalid_connection",
            error.to_string(),
        )
    })
}

/// `POST /api/v1/query`: the one audited path that runs SQL for REST clients.
///
/// Every call is audited, including refused ones. Errors come back as
/// [`ApiError`].
///
/// # Errors
/// [`ApiError`] 403 `no_access`/`write_denied`, 404 from the connection lookup,
/// or 400 `query_failed` with the database's message.
pub(crate) async fn run_query(
    state: &ApiState,
    principal: &Principal,
    source: AuditSource,
    input: &QueryInput,
) -> Result<AgentQueryResult, ApiError> {
    let started = Instant::now();
    let mut record_connection: Option<ConnectionConfig> = None;
    let access = if input.write {
        AuditAccess::Write
    } else {
        AuditAccess::Read
    };
    let mut database = input.database.clone().unwrap_or_default();
    let mut sql = input.sql.clone();

    let outcome: Result<AgentQueryResult, ApiError> = async {
        let connection = find_connection(state, principal, &input.connection).await?;
        database = input
            .database
            .clone()
            .unwrap_or_else(|| connection.database.clone());
        record_connection = Some(connection.clone());
        let level = require_access(principal, &connection)?;
        if input.write && level != Access::Write {
            return Err(write_denied(principal, &connection));
        }
        if let Some(analyze) = input.explain {
            if let Err(error) = agent::is_read_only_sql(&sql) {
                return Err(ApiError::new(
                    axum::http::StatusCode::BAD_REQUEST,
                    "read_only",
                    error.message(),
                ));
            }
            sql = format!(
                "EXPLAIN {}{sql}",
                if analyze { "(ANALYZE, BUFFERS) " } else { "" }
            );
        }
        let pooled = state
            .pools()
            .pool_for_connection(&connection, input.database.as_deref())
            .await
            .map_err(|error| {
                ApiError::new(
                    axum::http::StatusCode::BAD_REQUEST,
                    "query_failed",
                    error.to_string(),
                )
            })?;
        let agent_input = AgentQueryInput {
            sql: sql.clone(),
            access: if input.write {
                AgentAccess::Write
            } else {
                AgentAccess::Read
            },
            max_rows: input.max_rows,
            timeout_ms: None,
        };
        agent::run_agent_query(pooled.pool(), &agent_input)
            .await
            .map_err(|error| {
                ApiError::new(
                    axum::http::StatusCode::BAD_REQUEST,
                    "query_failed",
                    error.message(),
                )
            })
    }
    .await;

    match outcome {
        Ok(result) => {
            record(
                principal,
                source,
                record_connection.as_ref(),
                &input.connection,
                database,
                access,
                sql,
                true,
                None,
                match result.row_count {
                    Some(count) => RowCount::Value(count),
                    None => RowCount::Null,
                },
                result.duration_ms as f64,
            )
            .await;
            Ok(result)
        }
        Err(error) => {
            record(
                principal,
                source,
                record_connection.as_ref(),
                &input.connection,
                database,
                access,
                sql,
                false,
                Some(error.to_string()),
                RowCount::Absent,
                round_millis(started),
            )
            .await;
            Err(error)
        }
    }
}

fn write_denied(principal: &Principal, connection: &ConnectionConfig) -> ApiError {
    let message = match principal {
        Principal::Agent {
            scope: powview_core::auth_file::TokenScope::Read,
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
    ApiError::new(axum::http::StatusCode::FORBIDDEN, "write_denied", message)
}

#[allow(clippy::too_many_arguments)]
async fn record(
    principal: &Principal,
    source: AuditSource,
    connection: Option<&ConnectionConfig>,
    reference: &str,
    database: String,
    access: AuditAccess,
    sql: String,
    ok: bool,
    error: Option<String>,
    row_count: RowCount,
    duration_ms: f64,
) {
    let entry = AuditEntry {
        at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        source,
        actor: principal.label().to_owned(),
        token_id: match principal {
            Principal::Agent { token_id, .. } => token_id.clone(),
            Principal::User { .. } => None,
        },
        connection_id: connection.map_or_else(|| reference.to_owned(), |c| c.id.clone()),
        connection_name: connection.map_or_else(|| reference.to_owned(), |c| c.name.clone()),
        database,
        access,
        sql,
        ok,
        error,
        row_count,
        duration_ms,
    };
    append_audit(&entry).await;
}

/// Rounds elapsed time to whole milliseconds, like `Math.round`.
fn round_millis(started: Instant) -> f64 {
    (started.elapsed().as_secs_f64() * 1000.0).round()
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
            ssl: powview_core::types::SslMode::Disable,
            read_only: false,
            production: false,
            ai_access: AiAccess::Read,
            ssh: None,
            managed: None,
            created_at: "2026-01-01T00:00:00.000Z".to_owned(),
            last_used_at: None,
        }
    }

    #[test]
    fn ids_win_and_ambiguous_names_ask_for_the_id() {
        let rows = vec![connection("a", "same"), connection("b", "same")];
        assert_eq!(
            match_connection(&rows, "b").expect("by id").id,
            "b".to_owned()
        );
        assert_eq!(
            match_connection(&rows[..1], "same").expect("by name").id,
            "a".to_owned()
        );
        let ambiguous = match_connection(&rows, "same").expect_err("ambiguous");
        assert_eq!(ambiguous.status(), axum::http::StatusCode::CONFLICT);
        assert_eq!(
            ambiguous.to_string(),
            "More than one connection is named \"same\". Use its id instead."
        );
        let missing = match_connection(&rows, "nope").expect_err("missing");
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
            scope: powview_core::auth_file::TokenScope::Admin,
            connections: powview_core::auth_file::TokenConnections::All,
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
