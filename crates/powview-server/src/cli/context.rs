//! Environment, auth headers and the HTTP client shared by every command.
//!
//! The reference CLI is an HTTP client: it never imports server modules. It
//! finds the server through `POWVIEW_URL` (or `PORT`), sends either
//! `POWVIEW_TOKEN` or the data folder's local key, and prints the same
//! unreachable/sign-in hints. This module ports those rules.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::cli::error::Error;

/// The sign-in hint printed for a 401 with no usable credential.
pub(crate) const SIGN_IN_HINT: [&str; 2] = [
    "Not signed in. Set POWVIEW_TOKEN to an API token, or run powview where POWVIEW_DATA_DIR points at pow/view's data folder.",
    "In Docker: docker exec powview powview <command>.",
];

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
    /// `POWVIEW_URL` without trailing slashes, or the local default.
    pub(crate) server_url: String,
    /// The data folder as the reference spells it (`./.data` by default).
    pub(crate) data_dir: PathBuf,
    /// `POWVIEW_TOKEN`, when it is not the empty string.
    pub(crate) token: Option<String>,
    /// The HTTP client.
    pub(crate) client: reqwest::Client,
}

impl Context {
    /// Reads the process environment and builds a client.
    pub(crate) fn from_env() -> Result<Self, Error> {
        let server_url = server_url();
        let data_dir = data_dir();
        let token = std::env::var("POWVIEW_TOKEN")
            .ok()
            .filter(|value| !value.is_empty());
        let client = build_client()?;
        Ok(Self {
            server_url,
            data_dir,
            token,
            client,
        })
    }

    /// `authHeaders` from the reference.
    pub(crate) async fn auth_headers(
        &self,
        mode: AuthMode,
    ) -> Result<Vec<(String, String)>, Error> {
        if mode == AuthMode::None {
            return Ok(Vec::new());
        }
        if mode == AuthMode::Default
            && let Some(token) = self.token.as_deref()
        {
            return Ok(vec![(
                "Authorization".to_owned(),
                format!("Bearer {token}"),
            )]);
        }
        match self.read_local_key().await {
            Some(key) => Ok(vec![("X-PowView-Local-Key".to_owned(), key)]),
            None if mode == AuthMode::Local => Err(Error::message(format!(
                "No local key found in {}. Run this where POWVIEW_DATA_DIR points at pow/view's data folder.",
                self.local_key_path().display()
            ))),
            None => Ok(Vec::new()),
        }
    }

    /// The path of `auth.json` in the data folder.
    ///
    /// The reference builds this with `node:path.join`, which normalizes
    /// `./`, duplicate slashes and `..`; the error messages show that form
    /// (`.data/auth.json`, not `./.data/auth.json`).
    pub(crate) fn local_key_path(&self) -> PathBuf {
        node_join(&self.data_dir, "auth.json")
    }

    /// The reference's `localKeyRejected` message.
    pub(crate) fn local_key_rejected(&self) -> String {
        format!(
            "The local key in {} was not accepted. Check that POWVIEW_DATA_DIR points at pow/view's data folder.",
            self.local_key_path().display()
        )
    }

    /// Reads `localKey` when `auth.json` parses and the field is a non-empty
    /// string. Every failure is treated as "there is no local key", like the
    /// reference's bare `catch`.
    pub(crate) async fn read_local_key(&self) -> Option<String> {
        let bytes = tokio::fs::read(self.local_key_path()).await.ok()?;
        let value: Value = serde_json::from_slice(&bytes).ok()?;
        let key = value.get("localKey")?.as_str()?;
        if key.is_empty() {
            None
        } else {
            Some(key.to_owned())
        }
    }

    /// `ensureLocalKey`: right after a fresh start `auth.json` does not exist
    /// yet, so ask the server once (3 s timeout) before running. Errors are
    /// ignored; the command reports an unreachable server itself.
    pub(crate) async fn ensure_local_key(&self) {
        if self.token.is_some() || self.read_local_key().await.is_some() {
            return;
        }
        let url = format!("{}/api/auth/state", self.server_url);
        let request = self.client.get(url).timeout(Duration::from_secs(3)).send();
        let _ = request.await;
    }
}

/// `serverUrl()`: `POWVIEW_URL` trimmed, else `http://127.0.0.1:$PORT`.
pub(crate) fn server_url() -> String {
    server_url_from(
        std::env::var("POWVIEW_URL").ok().as_deref(),
        std::env::var("PORT").ok().as_deref(),
    )
}

fn server_url_from(powview_url: Option<&str>, port: Option<&str>) -> String {
    let trimmed = powview_url.unwrap_or_default().trim();
    let base = if trimmed.is_empty() {
        let port = port.filter(|value| !value.is_empty()).unwrap_or("3333");
        format!("http://127.0.0.1:{port}")
    } else {
        trimmed.to_owned()
    };
    base.trim_end_matches('/').to_owned()
}

/// `dataDir()`: `POWVIEW_DATA_DIR`, else `./.data`, exactly as spelled.
pub(crate) fn data_dir() -> PathBuf {
    data_dir_from(std::env::var("POWVIEW_DATA_DIR").ok().as_deref())
}

fn data_dir_from(value: Option<&str>) -> PathBuf {
    match value {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => PathBuf::from("./.data"),
    }
}

fn node_join(base: &Path, leaf: &str) -> PathBuf {
    use std::path::Component;

    let mut prefix: Option<std::ffi::OsString> = None;
    let mut absolute = false;
    let mut parts: Vec<std::ffi::OsString> = Vec::new();
    for component in base.components() {
        match component {
            Component::Prefix(value) => prefix = Some(value.as_os_str().to_owned()),
            Component::RootDir => absolute = true,
            Component::CurDir => {}
            Component::ParentDir => {
                if parts.last().is_some_and(|last| last != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..".into());
                }
            }
            Component::Normal(value) => parts.push(value.to_owned()),
        }
    }
    let mut out = PathBuf::new();
    if let Some(prefix) = prefix {
        out.push(prefix);
    }
    if absolute {
        out.push(std::path::MAIN_SEPARATOR_STR);
    }
    for part in parts {
        out.push(part);
    }
    out.push(leaf);
    out
}

fn build_client() -> Result<reqwest::Client, Error> {
    static PROVIDER: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    PROVIDER.get_or_init(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
    reqwest::Client::builder()
        .build()
        .map_err(|error| Error::message(format!("Cannot create the HTTP client: {error}")))
}

/// Reads a private key file and formats a missing/unreadable file the way Bun
/// does, because the CLI prints `Could not read <file>: <message>`.
pub(crate) async fn read_key_file(path: &Path) -> Result<String, Error> {
    match tokio::fs::read(path).await {
        Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
        Err(error) => {
            let message = bun_file_error(&error, path);
            Err(Error::message(format!(
                "Could not read {}: {message}",
                path.display()
            )))
        }
    }
}

/// Bun's `Bun.file(...).text()` messages for the common failures.
pub(crate) fn bun_file_error(error: &std::io::Error, path: &Path) -> String {
    match error.kind() {
        std::io::ErrorKind::NotFound => {
            format!(
                "ENOENT: no such file or directory, open '{}'",
                path.display()
            )
        }
        std::io::ErrorKind::PermissionDenied => {
            format!("EACCES: permission denied, open '{}'", path.display())
        }
        std::io::ErrorKind::IsADirectory => "Directories cannot be read like files".to_owned(),
        _ => error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_url_matches_the_reference() {
        assert_eq!(
            server_url_from(Some("  http://example.test:9///  "), Some("4444")),
            "http://example.test:9"
        );
        assert_eq!(
            server_url_from(Some("   "), Some("4444")),
            "http://127.0.0.1:4444"
        );
        assert_eq!(server_url_from(None, Some("")), "http://127.0.0.1:3333");
        assert_eq!(server_url_from(None, None), "http://127.0.0.1:3333");
    }

    #[test]
    fn data_dir_keeps_the_reference_spelling() {
        assert_eq!(
            data_dir_from(Some("relative/folder")),
            PathBuf::from("relative/folder")
        );
        assert_eq!(data_dir_from(Some("")), PathBuf::from("./.data"));
        assert_eq!(data_dir_from(None), PathBuf::from("./.data"));
    }

    #[test]
    fn local_key_path_is_normalized_like_node_path_join() {
        let cases = [
            ("./.data", ".data/auth.json"),
            (".", "auth.json"),
            ("rel/", "rel/auth.json"),
            ("rel//", "rel/auth.json"),
            ("/tmp/x/", "/tmp/x/auth.json"),
            ("a/../b", "b/auth.json"),
            ("a/../../b", "../b/auth.json"),
            ("../..", "../../auth.json"),
        ];
        for (base, expected) in cases {
            assert_eq!(
                node_join(Path::new(base), "auth.json"),
                PathBuf::from(expected),
                "{base}"
            );
        }
    }

    #[tokio::test]
    async fn auth_headers_read_a_temp_data_folder() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "powview-cli-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let client = build_client().unwrap();
        let context = Context {
            server_url: "http://127.0.0.1:1".to_owned(),
            data_dir: dir.clone(),
            token: None,
            client,
        };
        assert!(
            context
                .auth_headers(AuthMode::Default)
                .await
                .unwrap()
                .is_empty()
        );
        let error = context
            .auth_headers(AuthMode::Local)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            format!(
                "No local key found in {}. Run this where POWVIEW_DATA_DIR points at pow/view's data folder.",
                dir.join("auth.json").display()
            )
        );

        std::fs::write(
            dir.join("auth.json"),
            r#"{"localKey":"key-from-file","other":true}"#,
        )
        .unwrap();
        assert_eq!(
            context.read_local_key().await.as_deref(),
            Some("key-from-file")
        );
        assert_eq!(
            context.auth_headers(AuthMode::Default).await.unwrap(),
            vec![("X-PowView-Local-Key".to_owned(), "key-from-file".to_owned())]
        );

        let with_token = Context {
            server_url: context.server_url.clone(),
            data_dir: dir.clone(),
            token: Some("api-token".to_owned()),
            client: build_client().unwrap(),
        };
        assert_eq!(
            with_token.auth_headers(AuthMode::Default).await.unwrap(),
            vec![("Authorization".to_owned(), "Bearer api-token".to_owned())]
        );
        // The local mode ignores POWVIEW_TOKEN.
        assert_eq!(
            with_token.auth_headers(AuthMode::Local).await.unwrap(),
            vec![("X-PowView-Local-Key".to_owned(), "key-from-file".to_owned())]
        );

        for body in [r#"{"localKey":""}"#, r#"{"localKey":1}"#, "not json", "{}"] {
            std::fs::write(dir.join("auth.json"), body).unwrap();
            assert_eq!(context.read_local_key().await, None);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
