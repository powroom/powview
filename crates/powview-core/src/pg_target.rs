//! Where a PostgreSQL client program connects for one connection.
//!
//! Port of `src/server/pg-target.server.ts` and of the `DumpTarget`,
//! `conninfo` and `pgClientEnv` section of `src/server/dump.server.ts` (the
//! two TypeScript interfaces are structurally identical, so Rust keeps one
//! struct). This is the single place that turns a stored connection into
//! host, port and user, so features such as an SSH tunnel only change
//! [`pg_target`].

use std::collections::HashMap;

use crate::store::{self, StoreError};
use crate::tunnel::{TunnelError, TunnelManager};
use crate::types::{ConnectionConfig, SslMode};

/// Where `pg_dump`, `psql` or `pg_restore` connects. The password is kept
/// apart from everything that reaches the argument list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgTarget {
    /// Where the socket goes: the real host, or `127.0.0.1` through a tunnel.
    pub host: String,
    /// The database port, or the tunnel's local port.
    pub port: u16,
    /// The database user.
    pub user: String,
    /// The database to dump or restore into.
    pub database: String,
    /// The TLS mode, passed on as `PGSSLMODE`.
    pub ssl: SslMode,
    /// The password, which only ever travels in `PGPASSWORD`.
    pub password: Option<String>,
    /// Set through an SSH tunnel: `host` is then the local address and this
    /// the real host, used for the TLS certificate check.
    pub tls_host: Option<String>,
}

/// Resolving a connection into a target failed.
#[derive(Debug)]
pub enum PgTargetError {
    /// The connection could not be read or its password decrypted.
    Store(StoreError),
    /// The SSH tunnel could not be started.
    Tunnel(TunnelError),
}

impl std::fmt::Display for PgTargetError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(error) => error.fmt(formatter),
            Self::Tunnel(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for PgTargetError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(error) => Some(error),
            Self::Tunnel(error) => Some(error),
        }
    }
}

impl From<StoreError> for PgTargetError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

impl From<TunnelError> for PgTargetError {
    fn from(error: TunnelError) -> Self {
        Self::Tunnel(error)
    }
}

/// The target for one connection and database.
///
/// Without SSH this is the stored host and port. With SSH the tunnel is
/// ensured first and the socket goes to its local end, while `tls_host` keeps
/// the real host for the TLS certificate check. `tunnels` is the process-wide
/// [`TunnelManager`], shared with the pool registry.
pub async fn pg_target(
    tunnels: &TunnelManager,
    connection: &ConnectionConfig,
    database: &str,
) -> Result<PgTarget, PgTargetError> {
    let password = store::resolve_password(connection)?;
    if connection.ssh.is_none() {
        return Ok(PgTarget {
            host: connection.host.clone(),
            port: connection.port,
            user: connection.user.clone(),
            database: database.to_owned(),
            ssl: connection.ssl,
            password,
            tls_host: None,
        });
    }
    let endpoint = tunnels.ensure_tunnel(connection).await?;
    Ok(PgTarget {
        host: endpoint.host.to_owned(),
        port: endpoint.port,
        user: connection.user.clone(),
        database: database.to_owned(),
        ssl: connection.ssl,
        password,
        tls_host: Some(connection.host.clone()),
    })
}

/// One libpq keyword value, single quoted with backslash escapes.
fn libpq_value(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('\'');
    for character in value.chars() {
        if character == '\\' || character == '\'' {
            quoted.push('\\');
        }
        quoted.push(character);
    }
    quoted.push('\'');
    quoted
}

/// The libpq connection string for a target: host, port, user and database,
/// each single quoted.
///
/// The password is not part of it (it travels in `PGPASSWORD`). Through a
/// tunnel, libpq connects to `hostaddr` (the local end) and checks the
/// certificate against `host`.
pub fn conninfo(target: &PgTarget) -> String {
    let mut parts = Vec::with_capacity(5);
    if let Some(tls_host) = target.tls_host.as_deref() {
        parts.push(format!("host={}", libpq_value(tls_host)));
        parts.push(format!("hostaddr={}", libpq_value(&target.host)));
    } else {
        parts.push(format!("host={}", libpq_value(&target.host)));
    }
    parts.push(format!("port={}", libpq_value(&target.port.to_string())));
    parts.push(format!("user={}", libpq_value(&target.user)));
    parts.push(format!("dbname={}", libpq_value(&target.database)));
    parts.join(" ")
}

/// `PATH` for the child processes, which get nothing else from the server's
/// environment.
pub(crate) fn child_path() -> String {
    std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned())
}

/// libpq and PostgreSQL client settings for a child process. The password is
/// only ever in `PGPASSWORD`.
pub fn pg_client_env(target: &PgTarget) -> HashMap<String, String> {
    let mut env = HashMap::from([
        ("PATH".to_owned(), child_path()),
        ("PGSSLMODE".to_owned(), target.ssl.as_str().to_owned()),
        ("PGCONNECT_TIMEOUT".to_owned(), "10".to_owned()),
        ("PGAPPNAME".to_owned(), "powview".to_owned()),
    ]);
    // An empty password counts as no password, like the reference's
    // `if (target.password)`.
    if let Some(password) = target.password.as_deref()
        && !password.is_empty()
    {
        env.insert("PGPASSWORD".to_owned(), password.to_owned());
    }
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> PgTarget {
        PgTarget {
            host: "127.0.0.1".to_owned(),
            port: 55432,
            user: "demo".to_owned(),
            database: "shop".to_owned(),
            ssl: SslMode::Disable,
            password: Some("p@ss w'o\"rd\\1".to_owned()),
            tls_host: None,
        }
    }

    #[test]
    fn conninfo_quotes_each_keyword() {
        assert_eq!(
            conninfo(&target()),
            "host='127.0.0.1' port='55432' user='demo' dbname='shop'"
        );
    }

    #[test]
    fn conninfo_escapes_quotes_and_backslashes() {
        let target = PgTarget {
            database: "it's\\odd".to_owned(),
            ..target()
        };
        assert!(conninfo(&target).contains("dbname='it\\'s\\\\odd'"));
    }

    #[test]
    fn conninfo_through_a_tunnel_checks_the_real_host() {
        let target = PgTarget {
            host: "127.0.0.1".to_owned(),
            port: 55555,
            tls_host: Some("db.internal".to_owned()),
            ssl: SslMode::VerifyFull,
            ..target()
        };
        let info = conninfo(&target);
        assert!(info.starts_with("host='db.internal' hostaddr='127.0.0.1' port='55555'"));
        assert!(info.contains("user='demo' dbname='shop'"));
    }

    #[test]
    fn env_carries_tls_mode_timeout_and_app_name() {
        let _env = crate::run::lock_env_for_test();
        let env = pg_client_env(&target());
        assert_eq!(env.get("PGSSLMODE").map(String::as_str), Some("disable"));
        assert_eq!(env.get("PGCONNECT_TIMEOUT").map(String::as_str), Some("10"));
        assert_eq!(env.get("PGAPPNAME").map(String::as_str), Some("powview"));
        assert_eq!(
            env.get("PGPASSWORD").map(String::as_str),
            Some("p@ss w'o\"rd\\1")
        );
        for key in env.keys() {
            if key.starts_with("PG") {
                assert!(
                    ["PGPASSWORD", "PGSSLMODE", "PGCONNECT_TIMEOUT", "PGAPPNAME"]
                        .contains(&key.as_str()),
                    "{key}"
                );
            }
        }
    }

    #[test]
    fn env_has_no_password_without_one() {
        let _env = crate::run::lock_env_for_test();
        for password in [None, Some(String::new())] {
            let target = PgTarget {
                password,
                ..target()
            };
            assert!(!pg_client_env(&target).contains_key("PGPASSWORD"));
        }
    }

    #[test]
    fn env_passes_the_tls_mode_on() {
        let _env = crate::run::lock_env_for_test();
        for (mode, expected) in [
            (SslMode::Disable, "disable"),
            (SslMode::Require, "require"),
            (SslMode::VerifyFull, "verify-full"),
        ] {
            let target = PgTarget {
                ssl: mode,
                ..target()
            };
            assert_eq!(
                pg_client_env(&target).get("PGSSLMODE").map(String::as_str),
                Some(expected)
            );
        }
    }

    #[test]
    fn child_path_falls_back_when_unset() {
        let _env = crate::run::lock_env_for_test();
        // SAFETY: serialized with the other environment tests by `_env`.
        unsafe {
            let saved = std::env::var("PATH").ok();
            std::env::remove_var("PATH");
            assert_eq!(child_path(), "/usr/bin:/bin");
            // An empty PATH stays empty, like the reference's `??`.
            std::env::set_var("PATH", "");
            assert_eq!(child_path(), "");
            match saved {
                Some(value) => std::env::set_var("PATH", value),
                None => std::env::remove_var("PATH"),
            }
        }
    }
}
