//! Environment, auth headers and the HTTP client shared by every command.
//!
//! The CLI is an HTTP client: it never imports server state. It finds the
//! server through `POWVIEW_URL` (or `PORT`), sends either `POWVIEW_TOKEN` or
//! the data folder's local key, and prints unreachable/sign-in hints. This
//! module holds those rules.

use std::path::{Path, PathBuf};

use powview_core::auth::file::{self as auth_file, AuthFileError};
use powview_core::config::{self, DataSettings};
use powview_core::json_file::FileError;
use powview_core::postgres::CONNECT_TIMEOUT;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use tokio::io::AsyncReadExt as _;
use url::Url;

use crate::cli::error::Error;
use crate::cli::http;

/// The sign-in hint for a 401 to a request that did not send `POWVIEW_TOKEN`.
const SIGN_IN_HINT: [&str; 2] = [
    "Not signed in. Set POWVIEW_TOKEN to an API token, or run powview where POWVIEW_DATA_DIR points at pow/view's data folder.",
    "In Docker: docker exec powview powview <command>.",
];

/// The message printed for a 401 to a request that sent `POWVIEW_TOKEN`. The token itself is never
/// printed.
const TOKEN_REFUSED_MESSAGE: &str = "The server did not accept the token in POWVIEW_TOKEN. It may be revoked or expired, or belong to another server.";

/// Which credential a request uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuthMode {
    /// `POWVIEW_TOKEN`, else the local key, else no header.
    Default,
    /// Always the local key; fails when there is none.
    Local,
    /// No auth header at all.
    None,
}

/// Process configuration and the reqwest client.
pub(crate) struct Context {
    /// The server's address. Paths and queries are added to it per request.
    pub(crate) base: Url,
    /// `POWVIEW_URL` without trailing slashes, as the messages show it.
    pub(crate) server_url: String,
    /// The data folder settings, read once when the context is built.
    pub(crate) settings: DataSettings,
    /// `POWVIEW_TOKEN`, when it is set.
    pub(crate) token: Option<String>,
    /// The HTTP client.
    pub(crate) client: reqwest::Client,
}

impl Context {
    /// Reads the process environment and builds a client.
    ///
    /// # Errors
    /// [`Error`] for a `PORT`, `POWVIEW_URL` or data folder setting that cannot
    /// be used, and when the HTTP client cannot be built.
    pub(crate) fn from_env() -> Result<Self, Error> {
        let powview_url = config::env_value("POWVIEW_URL")?;
        let port = config::port(config::env_value("PORT")?.as_deref())?;
        let server_url = server_url_from(powview_url.as_deref(), port);
        let base = parse_base(&server_url)?;
        let settings = DataSettings::from_env()?;
        let token = config::env_value("POWVIEW_TOKEN")?;
        let client = build_client(&base)?;
        Ok(Self {
            base,
            server_url,
            settings,
            token,
            client,
        })
    }

    /// The auth headers for one request in `mode`. The token and the key are
    /// marked sensitive, so no tracing or debug output shows them.
    ///
    /// # Errors
    /// [`Error`] when the local key is needed and missing or unreadable, or a
    /// credential holds characters that a header cannot carry.
    pub(crate) fn auth_headers(&self, mode: AuthMode) -> Result<HeaderMap, Error> {
        let mut headers = HeaderMap::new();
        if mode == AuthMode::None {
            return Ok(headers);
        }
        if mode == AuthMode::Default
            && let Some(token) = self.token.as_deref()
        {
            let value = format!("Bearer {token}");
            let value = sensitive_value(&value, "POWVIEW_TOKEN")?;
            headers.insert(reqwest::header::AUTHORIZATION, value);
            return Ok(headers);
        }
        match self.read_local_key()? {
            Some(key) => {
                let value = sensitive_value(&key, "The local key")?;
                headers.insert(HeaderName::from_static("x-powview-local-key"), value);
                Ok(headers)
            }
            None if mode == AuthMode::Local => Err(Error::message(format!(
                "No local key found in {}. Run this where POWVIEW_DATA_DIR points at pow/view's data folder.",
                self.local_key_path().display()
            ))),
            None => Ok(headers),
        }
    }

    /// The path of `auth.json` in the data folder, as the data folder setting
    /// gives it.
    pub(crate) fn local_key_path(&self) -> PathBuf {
        self.settings.data_dir().join("auth.json")
    }

    /// The message for a 401 answer to a request sent in `mode`. A token that was sent and refused
    /// is named as such. A request with the local key says that key was refused, and any other
    /// request gets the sign-in hint.
    pub(crate) fn unauthorized_message(&self, mode: AuthMode) -> String {
        match mode {
            AuthMode::Local => self.local_key_rejected(),
            AuthMode::Default if self.token.is_some() => TOKEN_REFUSED_MESSAGE.to_owned(),
            AuthMode::Default | AuthMode::None => SIGN_IN_HINT.join("\n"),
        }
    }

    /// The message for a local key the server did not accept.
    fn local_key_rejected(&self) -> String {
        format!(
            "The local key in {} was not accepted. Check that POWVIEW_DATA_DIR points at pow/view's data folder.",
            self.local_key_path().display()
        )
    }

    /// The local key from `auth.json`. A missing file means there is no key.
    /// A file that cannot be read or does not parse is an error; the core
    /// message names the file and the reason.
    ///
    /// # Errors
    /// [`Error`] for a file that exists but cannot be read or is damaged.
    pub(crate) fn read_local_key(&self) -> Result<Option<String>, Error> {
        match auth_file::load(&self.local_key_path()) {
            Ok(file) => Ok(Some(file.local_key)),
            Err(AuthFileError::File(FileError::Io { error, .. }))
                if error.kind() == std::io::ErrorKind::NotFound =>
            {
                Ok(None)
            }
            Err(error) => Err(Error::message(error.to_string())),
        }
    }
}

/// A header value for a credential, marked sensitive. The error names the
/// setting and never the value.
fn sensitive_value(value: &str, what: &str) -> Result<HeaderValue, Error> {
    let mut header = HeaderValue::from_str(value).map_err(|_| {
        Error::message(format!(
            "{what} holds characters that cannot be sent in an HTTP header. Check it."
        ))
    })?;
    header.set_sensitive(true);
    Ok(header)
}

/// The server's address as the messages show it: `POWVIEW_URL` trimmed, else
/// `http://127.0.0.1:$PORT`, without trailing slashes. `PORT` is parsed by the
/// server's parser, so an invalid value is the same error and an unset one
/// gives the same default port.
fn server_url_from(powview_url: Option<&str>, port: u16) -> String {
    let trimmed = powview_url.unwrap_or_default().trim();
    let base = if trimmed.is_empty() {
        format!("http://127.0.0.1:{port}")
    } else {
        trimmed.to_owned()
    };
    base.trim_end_matches('/').to_owned()
}

/// Parses the server's address. Only `http` and `https` are allowed, and a
/// query or a fragment would end up in front of every path.
///
/// # Errors
/// [`Error`] naming `POWVIEW_URL` when the address cannot be used.
fn parse_base(server_url: &str) -> Result<Url, Error> {
    let base = Url::parse(server_url)
        .map_err(|_| Error::message("POWVIEW_URL is not a valid URL. Fix it or unset it."))?;
    if !matches!(base.scheme(), "http" | "https") {
        return Err(Error::message(
            "POWVIEW_URL must start with http:// or https://. Fix it or unset it.",
        ));
    }
    if base.query().is_some() || base.fragment().is_some() {
        return Err(Error::message(
            "POWVIEW_URL must not have a query or a fragment. Fix it or unset it.",
        ));
    }
    Ok(base)
}

/// The HTTP client of every command. A server that does not answer the
/// connect fails after [`CONNECT_TIMEOUT`], the same wait as a PostgreSQL
/// connection. There is no timeout for the whole request, because exports and
/// queries can run for a long time. A redirect is not followed, so the local key
/// reaches only the address that `POWVIEW_URL` names.
fn build_client(base: &Url) -> Result<reqwest::Client, Error> {
    let mut client = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none());
    if base.scheme() == "http" {
        // No certificate is checked here, so the command also runs on a system that has none.
        client = client.tls_certs_only(std::iter::empty());
    }
    client.build().map_err(|error| {
        Error::message(format!(
            "Cannot create the HTTP client: {}.",
            http::chain(&error)
        ))
    })
}

/// Reads a private key file as UTF-8 text.
///
/// # Errors
/// [`Error`] `Could not read <file>: <reason>` for a file that cannot be read,
/// or that is not UTF-8.
pub(crate) async fn read_key_file(path: &Path) -> Result<String, Error> {
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|error| Error::message(format!("Could not read {}: {error}", path.display())))?;
    String::from_utf8(bytes).map_err(|_| {
        Error::message(format!(
            "Could not read {}: the file is not UTF-8 text",
            path.display()
        ))
    })
}

/// Reads all of stdin as UTF-8 and drops one trailing `\r\n` or `\n`, so
/// `echo secret | powview ...` passes `secret`.
///
/// # Errors
/// [`Error`] when stdin cannot be read or is not UTF-8.
pub(crate) async fn read_stdin_value() -> Result<String, Error> {
    let mut bytes = Vec::new();
    tokio::io::stdin()
        .read_to_end(&mut bytes)
        .await
        .map_err(stdin_error)?;
    let text = String::from_utf8(bytes)
        .map_err(|_| Error::message("The standard input is not UTF-8 text."))?;
    Ok(strip_one_newline(&text))
}

/// The error of a failed read of the standard input.
pub(crate) fn stdin_error(error: std::io::Error) -> Error {
    Error::message(format!("Could not read the standard input: {error}"))
}

fn strip_one_newline(text: &str) -> String {
    text.strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(text)
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_url_trims_and_uses_the_local_port() {
        assert_eq!(
            server_url_from(Some("  http://example.test:9///  "), 4444),
            "http://example.test:9"
        );
        assert_eq!(server_url_from(Some("   "), 4444), "http://127.0.0.1:4444");
        assert_eq!(
            server_url_from(None, config::DEFAULT_PORT),
            "http://127.0.0.1:3333"
        );
    }

    #[test]
    fn server_addresses_must_be_http_without_query_or_fragment() {
        assert!(parse_base("http://127.0.0.1:3333").is_ok());
        assert!(parse_base("https://host.test/powview").is_ok());
        for bad in [
            "ftp://host.test",
            "not a url",
            "http://h/?x=1",
            "http://h/#f",
        ] {
            let error = parse_base(bad).expect_err(bad).to_string();
            assert!(error.contains("POWVIEW_URL"), "{bad}: {error}");
        }
        assert_eq!(
            parse_base("ftp://host.test").expect_err("ftp").to_string(),
            "POWVIEW_URL must start with http:// or https://. Fix it or unset it."
        );
    }

    #[test]
    fn port_uses_the_server_parser_and_default() {
        assert_eq!(config::port(None), Ok(config::DEFAULT_PORT));
        assert_eq!(
            config::port(Some("junk")).expect_err("junk").to_string(),
            "[powview] PORT must be a whole number from 1 to 65535, not \"junk\". Fix it or unset it."
        );
    }

    #[test]
    fn a_header_value_with_line_breaks_is_refused_without_the_value() {
        let error = sensitive_value("secret\nvalue", "POWVIEW_TOKEN")
            .expect_err("refused")
            .to_string();
        assert_eq!(
            error,
            "POWVIEW_TOKEN holds characters that cannot be sent in an HTTP header. Check it."
        );
        assert!(!error.contains("secret"));
        assert!(
            sensitive_value("token", "POWVIEW_TOKEN")
                .unwrap()
                .is_sensitive()
        );
    }

    /// The context of a command for an address where nothing listens.
    fn context(data_dir: &Path, token: Option<&str>) -> Context {
        let base = Url::parse("http://127.0.0.1:1").unwrap();
        Context {
            client: build_client(&base).unwrap(),
            base,
            server_url: "http://127.0.0.1:1".to_owned(),
            settings: DataSettings::in_dir(data_dir.to_owned()),
            token: token.map(str::to_owned),
        }
    }

    #[test]
    fn a_401_names_the_credential_that_was_sent() {
        let with_token = context(&std::env::temp_dir(), Some("powview_secret-value"));
        assert_eq!(
            with_token.unauthorized_message(AuthMode::Default),
            "The server did not accept the token in POWVIEW_TOKEN. It may be revoked or expired, or belong to another server."
        );
        assert_eq!(
            with_token.unauthorized_message(AuthMode::None),
            SIGN_IN_HINT.join("\n")
        );
        assert!(
            !with_token
                .unauthorized_message(AuthMode::Default)
                .contains("secret-value")
        );

        let without_token = context(&std::env::temp_dir(), None);
        assert_eq!(
            without_token.unauthorized_message(AuthMode::Default),
            SIGN_IN_HINT.join("\n")
        );
        assert_eq!(
            without_token.unauthorized_message(AuthMode::Local),
            without_token.local_key_rejected()
        );
    }

    #[tokio::test]
    async fn auth_headers_read_a_temp_data_folder() {
        let dir = std::env::temp_dir().join(format!(
            "powview-context-test-{}-auth-headers",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let context = context(&dir, None);
        assert!(
            context
                .auth_headers(AuthMode::Default)
                .expect("no key is not an error for the default mode")
                .is_empty()
        );
        let error = context
            .auth_headers(AuthMode::Local)
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            format!(
                "No local key found in {}. Run this where POWVIEW_DATA_DIR points at pow/view's data folder.",
                dir.join("auth.json").display()
            )
        );
        assert_eq!(context.read_local_key().unwrap(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn one_newline_is_stripped() {
        assert_eq!(strip_one_newline("a\r\n"), "a");
        assert_eq!(strip_one_newline("a\n"), "a");
        assert_eq!(strip_one_newline("a\n\n"), "a\n");
        assert_eq!(strip_one_newline("a"), "a");
    }
}
