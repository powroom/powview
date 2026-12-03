//! PostgreSQL and network errors shaped like the reference.
//!
//! Port of `pgErrorInfo`, `toError` and the network helpers in
//! `src/server/pool.server.ts`, shared by every layer that talks to a
//! database: pools and tunnels, the SQL execution path, introspection and the
//! import. There is exactly one mapping from driver errors to [`PgErrorInfo`];
//! callers that know the TCP target pass it so refused and timed-out
//! connections name the host and port like node-postgres does.

use serde::Serialize;
use sqlx::postgres::{PgDatabaseError, PgErrorPosition, PgSeverity};

/// A PostgreSQL error shaped like `PgErrorInfo` in `src/lib/types.ts`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PgErrorInfo {
    /// The primary message.
    pub message: String,
    /// SQLSTATE for database errors, or a network code such as `ECONNREFUSED`.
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
    /// The server's severity (`ERROR`, `FATAL`, ...).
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

    /// Shapes a sqlx error like `pgErrorInfo`.
    pub fn from_sqlx(error: &sqlx::Error) -> Self {
        Self::from_sqlx_with_target(error, None)
    }

    fn from_sqlx_with_target(error: &sqlx::Error, target: Option<(&str, u16)>) -> Self {
        if let sqlx::Error::Database(database) = error {
            if let Some(postgres) = database.try_downcast_ref::<PgDatabaseError>() {
                return Self {
                    message: postgres.message().to_owned(),
                    code: Some(postgres.code().to_owned()),
                    detail: postgres.detail().map(str::to_owned),
                    hint: postgres.hint().map(str::to_owned),
                    where_: postgres.r#where().map(str::to_owned),
                    severity: Some(severity_name(postgres.severity())),
                    position: match postgres.position() {
                        Some(PgErrorPosition::Original(position)) => {
                            Some(position.saturating_sub(1))
                        }
                        Some(PgErrorPosition::Internal { .. }) | None => None,
                    },
                    column: postgres
                        .column()
                        .filter(|column| !column.is_empty())
                        .map(str::to_owned),
                    constraint: postgres
                        .constraint()
                        .filter(|constraint| !constraint.is_empty())
                        .map(str::to_owned),
                };
            }
            let code = database.code().map(|code| code.into_owned());
            return Self {
                message: database.message().to_owned(),
                code,
                ..Self::message("")
            };
        }
        if let sqlx::Error::Io(error) = error {
            let code = io_code(error);
            let message = network_message(error, code, target);
            return Self {
                message: friendly_network_error(&message, code),
                code: code.map(str::to_owned),
                ..Self::message("")
            };
        }
        match error {
            sqlx::Error::PoolClosed => {
                Self::message("Cannot use a pool after calling end on the pool")
            }
            other => Self::message(other.to_string()),
        }
    }
}

/// `pgErrorInfo`: the shape returned for a database or network error.
pub fn pg_error_info(error: &sqlx::Error) -> PgErrorInfo {
    PgErrorInfo::from_sqlx(error)
}

/// `pgErrorInfo` with the TCP target, so refused and timed-out connections
/// name the host and port like node-postgres does.
pub fn pg_error_info_for_target(error: &sqlx::Error, target: Option<(&str, u16)>) -> PgErrorInfo {
    PgErrorInfo::from_sqlx_with_target(error, target)
}

/// `isPgError`: a database error with a severity and code.
pub fn is_pg_error(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(database) if database.try_downcast_ref::<PgDatabaseError>().is_some())
}

/// The SQLSTATE of a PostgreSQL error.
pub(crate) fn sqlstate(error: &sqlx::Error) -> Option<&str> {
    match error {
        sqlx::Error::Database(database) => database.try_downcast_ref::<PgDatabaseError>(),
        _ => None,
    }
    .map(PgDatabaseError::code)
}

/// `toError` as a message: the primary message plus detail and hint.
pub fn to_error_message(error: &sqlx::Error) -> String {
    let info = PgErrorInfo::from_sqlx(error);
    let mut parts = vec![info.message];
    if let Some(detail) = info.detail {
        parts.push(detail);
    }
    if let Some(hint) = info.hint {
        parts.push(format!("Hint: {hint}"));
    }
    parts.join("\n")
}

fn severity_name(severity: PgSeverity) -> String {
    match severity {
        PgSeverity::Panic => "PANIC",
        PgSeverity::Fatal => "FATAL",
        PgSeverity::Error => "ERROR",
        PgSeverity::Warning => "WARNING",
        PgSeverity::Notice => "NOTICE",
        PgSeverity::Debug => "DEBUG",
        PgSeverity::Info => "INFO",
        PgSeverity::Log => "LOG",
    }
    .to_owned()
}

/// Node-style network code for an I/O error, like the reference reports.
pub(crate) fn io_code(error: &std::io::Error) -> Option<&'static str> {
    match error.kind() {
        std::io::ErrorKind::ConnectionRefused => Some("ECONNREFUSED"),
        std::io::ErrorKind::TimedOut => Some("ETIMEDOUT"),
        std::io::ErrorKind::HostUnreachable => Some("EHOSTUNREACH"),
        std::io::ErrorKind::NetworkUnreachable => Some("ENETUNREACH"),
        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted => {
            Some("ECONNRESET")
        }
        _ => {
            let message = error.to_string();
            if message.contains("failed to lookup address information")
                || message.contains("Name or service not known")
                || message.contains("Temporary failure in name resolution")
            {
                Some("ENOTFOUND")
            } else {
                None
            }
        }
    }
}

fn network_message(
    error: &std::io::Error,
    code: Option<&str>,
    target: Option<(&str, u16)>,
) -> String {
    match (code, target) {
        (Some("ECONNREFUSED"), Some((host, port))) => {
            format!("connect ECONNREFUSED {host}:{port}")
        }
        (Some("ETIMEDOUT"), Some((host, port))) => {
            format!("connect ETIMEDOUT {host}:{port}")
        }
        (Some("EHOSTUNREACH"), Some((host, port))) => {
            format!("connect EHOSTUNREACH {host}:{port}")
        }
        (Some("ENETUNREACH"), Some((host, port))) => {
            format!("connect ENETUNREACH {host}:{port}")
        }
        (Some("ENOTFOUND"), Some((host, _))) => format!("getaddrinfo ENOTFOUND {host}"),
        _ => error.to_string(),
    }
}

fn friendly_network_error(message: &str, code: Option<&str>) -> String {
    match code {
        Some("ECONNREFUSED") => format!(
            "Connection refused. Is PostgreSQL running, and can this machine reach it? ({message})"
        ),
        Some("ENOTFOUND") => format!("Host not found ({message})"),
        Some("ETIMEDOUT") => format!("Connection timed out ({message})"),
        _ => message.to_owned(),
    }
}
