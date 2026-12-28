//! How a PostgreSQL client program connects: the libpq connection string and the environment.
//!
//! The options come from the connection registry ([`crate::connections::pool::PoolRegistry`]),
//! so a client program reaches the database the same way the server does, SSH tunnel included.
//! Through a tunnel, the program connects to a local port that belongs to its [`Target`].

use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use crate::connections::types::SslMode;
use crate::postgres::{CONNECT_TIMEOUT, ConnectOptions};
use crate::transfer::local_port::LocalPort;
use crate::transfer::run::{major_version, tool_version};

/// The environment of a client program: libpq settings, with the password only in `PGPASSWORD`.
pub type ClientEnv = Vec<(&'static str, String)>;

/// The value of one variable of a [`ClientEnv`].
pub fn env_value<'a>(env: &'a ClientEnv, name: &str) -> Option<&'a str> {
    env.iter()
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.as_str())
}

/// Where a client program connects: the options, and the local port of the SSH tunnel when the
/// connection has one.
///
/// It must live as long as the program that uses it runs. Dropping it closes the local port, and
/// the program can no longer connect.
pub struct Target {
    options: ConnectOptions,
    local_port: Option<LocalPort>,
}

impl Target {
    /// Prepares the connection of a client program. Nothing is connected yet. Through an SSH
    /// tunnel this opens a local port, so it needs a Tokio runtime.
    ///
    /// # Errors
    /// [`io::Error`] when the local port cannot be opened.
    pub fn open(options: ConnectOptions) -> io::Result<Self> {
        let local_port = options
            .tunnel
            .as_ref()
            .map(|passage| LocalPort::open(Arc::clone(passage)))
            .transpose()?;
        Ok(Self {
            options,
            local_port,
        })
    }

    /// The local end of the SSH tunnel, which the program connects to. `None` without a tunnel.
    pub fn endpoint(&self) -> Option<SocketAddr> {
        self.local_port.as_ref().map(LocalPort::endpoint)
    }

    /// The libpq connection string: host, port, user and database, each single quoted.
    ///
    /// The password is not part of it (it travels in `PGPASSWORD`). Through an SSH tunnel, libpq
    /// connects to `hostaddr` and `port` (the local port) and checks the certificate against
    /// `host`, the real host.
    pub fn conninfo(&self) -> String {
        let options = &self.options;
        let mut parts = vec![format!("host={}", libpq_value(&options.host))];
        let port = match self.endpoint() {
            Some(endpoint) => {
                parts.push(format!("hostaddr='{}'", endpoint.ip()));
                endpoint.port()
            }
            None => options.port,
        };
        parts.push(format!("port='{port}'"));
        parts.push(format!("user={}", libpq_value(&options.user)));
        parts.push(format!("dbname={}", libpq_value(&options.database)));
        parts.join(" ")
    }

    /// libpq settings for a child process. The password is only ever in `PGPASSWORD`.
    ///
    /// `verify-full` checks the server certificate against the system's certificates
    /// (`PGSSLROOTCERT=system`), as pow/view's own connections do. That needs PostgreSQL 16 or
    /// later, see [`Self::check_tls_roots`].
    pub(crate) fn client_env(&self) -> ClientEnv {
        let options = &self.options;
        let mut env: ClientEnv = vec![
            ("PGSSLMODE", options.ssl.as_str().to_owned()),
            // libpq takes whole seconds. The same wait applies to the connections of pow/view.
            ("PGCONNECT_TIMEOUT", CONNECT_TIMEOUT.as_secs().to_string()),
            ("PGAPPNAME", "powview".to_owned()),
        ];
        if options.ssl == SslMode::VerifyFull {
            env.push(("PGSSLROOTCERT", "system".to_owned()));
        }
        // An empty password counts as no password.
        if let Some(password) = options.password.as_deref()
            && !password.is_empty()
        {
            env.push(("PGPASSWORD", password.to_owned()));
        }
        env
    }

    /// Checks that a client program that connects with `sslmode=verify-full` can use the system's
    /// certificates. libpq does that from PostgreSQL 16 on (`sslrootcert=system`); an older libpq
    /// reads `~/.postgresql/root.crt` instead, which pow/view does not provide.
    ///
    /// Other modes pass without a check.
    ///
    /// # Errors
    /// A sentence for the user when the version of `program` is unknown or older than 16.
    pub async fn check_tls_roots(&self, program: &Path, name: &str) -> Result<(), String> {
        if self.options.ssl != SslMode::VerifyFull {
            return Ok(());
        }
        let Some(version) = tool_version(program).await else {
            return Err(format!(
                "{name} did not report its version, so pow/view cannot tell whether it can check the server certificate for sslmode=verify-full."
            ));
        };
        match major_version(&version) {
            Some(major) if major >= 16 => Ok(()),
            _ => Err(format!(
                "{name} {version} cannot check the server certificate for sslmode=verify-full. PostgreSQL 16 or later is needed, because only then can libpq use the system's certificates."
            )),
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::postgres::{ConnectOptions, NoPassage};
    #[cfg(unix)]
    use crate::transfer::test_program::write_script;

    #[test]
    fn the_connect_timeout_is_whole_seconds() {
        // libpq reads PGCONNECT_TIMEOUT in whole seconds, so a fraction would be lost.
        assert_eq!(CONNECT_TIMEOUT.subsec_nanos(), 0);
    }

    fn options() -> ConnectOptions {
        ConnectOptions {
            host: "127.0.0.1".to_owned(),
            port: 55432,
            tunnel: None,
            user: "demo".to_owned(),
            password: Some("p@ss w'o\"rd\\1".to_owned()),
            database: "shop".to_owned(),
            ssl: SslMode::Disable,
            read_only: false,
        }
    }

    fn target(options: ConnectOptions) -> Target {
        Target::open(options).expect("a target")
    }

    #[test]
    fn conninfo_quotes_each_keyword() {
        assert_eq!(
            target(options()).conninfo(),
            "host='127.0.0.1' port='55432' user='demo' dbname='shop'"
        );
    }

    #[test]
    fn conninfo_escapes_quotes_and_backslashes() {
        let options = ConnectOptions {
            database: "it's\\odd".to_owned(),
            ..options()
        };
        assert!(
            target(options)
                .conninfo()
                .contains("dbname='it\\'s\\\\odd'")
        );
    }

    #[tokio::test]
    async fn conninfo_through_a_tunnel_checks_the_real_host() {
        let options = ConnectOptions {
            host: "db.internal".to_owned(),
            port: 5432,
            tunnel: Some(Arc::new(NoPassage)),
            ssl: SslMode::VerifyFull,
            ..options()
        };
        let target = target(options);
        let endpoint = target.endpoint().expect("a local port");
        assert!(endpoint.ip().is_loopback());
        assert_eq!(
            target.conninfo(),
            format!(
                "host='db.internal' hostaddr='127.0.0.1' port='{}' user='demo' dbname='shop'",
                endpoint.port()
            )
        );
    }

    #[test]
    fn without_a_tunnel_there_is_no_local_port() {
        assert!(target(options()).endpoint().is_none());
    }

    #[test]
    fn env_names_are_exactly_the_client_settings() {
        let env = target(options()).client_env();
        let mut names: Vec<&str> = env.iter().map(|(name, _)| *name).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            vec!["PGAPPNAME", "PGCONNECT_TIMEOUT", "PGPASSWORD", "PGSSLMODE"]
        );
        assert_eq!(env_value(&env, "PGSSLMODE"), Some("disable"));
        assert_eq!(env_value(&env, "PGCONNECT_TIMEOUT"), Some("10"));
        assert_eq!(env_value(&env, "PGAPPNAME"), Some("powview"));
        assert_eq!(env_value(&env, "PGPASSWORD"), Some("p@ss w'o\"rd\\1"));
    }

    #[test]
    fn verify_full_uses_the_system_roots_and_nothing_else_does() {
        let verify = ConnectOptions {
            ssl: SslMode::VerifyFull,
            ..options()
        };
        assert_eq!(
            env_value(&target(verify).client_env(), "PGSSLROOTCERT"),
            Some("system")
        );
        for ssl in [SslMode::Disable, SslMode::Require] {
            let env = target(ConnectOptions { ssl, ..options() }).client_env();
            assert!(env_value(&env, "PGSSLROOTCERT").is_none(), "{ssl:?}");
        }
    }

    #[test]
    fn env_has_no_password_without_one() {
        for password in [None, Some(String::new())] {
            let options = ConnectOptions {
                password,
                ..options()
            };
            assert!(env_value(&target(options).client_env(), "PGPASSWORD").is_none());
        }
    }

    #[test]
    fn env_passes_the_tls_mode_on() {
        for (mode, expected) in [
            (SslMode::Disable, "disable"),
            (SslMode::Require, "require"),
            (SslMode::VerifyFull, "verify-full"),
        ] {
            let options = ConnectOptions {
                ssl: mode,
                ..options()
            };
            assert_eq!(
                env_value(&target(options).client_env(), "PGSSLMODE"),
                Some(expected)
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn verify_full_needs_libpq_16_or_later() {
        let dir = std::env::temp_dir().join(format!("powview-pgtarget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let old = write_script(&dir, "old", "echo 'pg_dump (PostgreSQL) 15.4'");
        let new = write_script(&dir, "new", "echo 'pg_dump (PostgreSQL) 16.0'");
        let silent = write_script(&dir, "silent", "true");
        let verify = target(ConnectOptions {
            ssl: SslMode::VerifyFull,
            ..options()
        });
        assert!(
            verify
                .check_tls_roots(&old, "pg_dump")
                .await
                .expect_err("too old")
                .starts_with("pg_dump 15.4 cannot check")
        );
        verify
            .check_tls_roots(&new, "pg_dump")
            .await
            .expect("16 is enough");
        assert!(
            verify
                .check_tls_roots(&silent, "pg_dump")
                .await
                .expect_err("no version")
                .contains("did not report its version")
        );
        // Other modes never ask the program.
        target(options())
            .check_tls_roots(&old, "pg_dump")
            .await
            .expect("no check without verify-full");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
