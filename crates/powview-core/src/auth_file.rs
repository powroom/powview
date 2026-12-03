//! The `auth.json` model and its persistence.
//!
//! Port of the types and the `parseAuthFile`/`persist` pair in
//! `src/server/auth.server.ts`. The file lives in the data directory, is mode
//! 0600 and has this shape:
//!
//! ```json
//! {
//!   "version": 1,
//!   "admin": { "username": "admin", "passwordHash": "$argon2id$...", "sessionVersion": 1 },
//!   "secret": "<base64, 32 random bytes>",
//!   "localKey": "<base64url, 32 random bytes>",
//!   "tokens": []
//! }
//! ```
//!
//! `version` is not part of the reference's validation schema: whatever a file
//! contains is ignored and the value is always written back as `1`. A missing
//! `admin` is only allowed as `null`, never as an absent key, and the same goes
//! for a token's `expiresAt`; `lastUsedAt` may be absent but not `null`.

use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use serde::Deserialize;
use serde::Serialize;
use serde::de::{Deserializer, Error as _};

use crate::dirs;
use crate::json_file::{self, FileError};

/// Name of the file inside the data directory.
pub const FILE_NAME: &str = "auth.json";

/// The only `auth.json` version the reference knows; it is always written.
pub const VERSION: u8 = 1;

/// Resolves `$POWVIEW_DATA_DIR/auth.json` (or `./.data/auth.json`).
pub fn path() -> PathBuf {
    dirs::data_dir().join(FILE_NAME)
}

/// The admin account. There is at most one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminAccount {
    /// The sign-in name, 1-64 characters after trimming.
    pub username: String,
    /// The argon2id PHC string, as written by Bun or [`crate::auth::hash_password`].
    pub password_hash: String,
    /// Bumped on every password change; sessions carry the version they were
    /// issued for.
    pub session_version: u64,
}

/// What an API token may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TokenScope {
    /// Read-only access.
    Read,
    /// Read and write access.
    Write,
    /// Read, write and connection management.
    Admin,
}

impl TokenScope {
    /// The wire value, as stored in `auth.json`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Admin => "admin",
        }
    }

    /// Parses a wire value. The reference rejects anything else with
    /// `Unknown token scope.`, which callers can use when validating input.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "read" => Some(Self::Read),
            "write" => Some(Self::Write),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }
}

/// The connections a token may use: all of them, or a fixed list of ids.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenConnections {
    /// Every connection.
    All,
    /// Only these connection ids, in their stored order.
    Ids(Vec<String>),
}

impl Serialize for TokenConnections {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::All => serializer.serialize_str("all"),
            Self::Ids(ids) => ids.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for TokenConnections {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ConnectionsVisitor;

        impl<'de> serde::de::Visitor<'de> for ConnectionsVisitor {
            type Value = TokenConnections;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("the string \"all\" or an array of connection ids")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                if value == "all" {
                    Ok(TokenConnections::All)
                } else {
                    Err(E::invalid_value(serde::de::Unexpected::Str(value), &self))
                }
            }

            fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let mut ids = Vec::with_capacity(sequence.size_hint().unwrap_or(0));
                while let Some(id) = sequence.next_element::<String>()? {
                    ids.push(id);
                }
                Ok(TokenConnections::Ids(ids))
            }
        }

        deserializer.deserialize_any(ConnectionsVisitor)
    }
}

/// The public part of an API token, as the reference's `ApiTokenInfo`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiTokenInfo {
    /// Eight characters, random per token.
    pub id: String,
    /// The label chosen by the admin, 1-80 characters.
    pub name: String,
    /// The first 12 characters of the token, safe to show.
    pub prefix: String,
    /// What the token may do.
    pub scope: TokenScope,
    /// The connections it may use.
    pub connections: TokenConnections,
    /// Creation time, ISO 8601 with milliseconds.
    pub created_at: String,
    /// Expiry time, ISO 8601 with milliseconds; `None` never expires.
    #[serde(deserialize_with = "deserialize_required_option")]
    pub expires_at: Option<String>,
    /// Last use, ISO 8601 with milliseconds. Absent when never used.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_used_at: Option<String>,
}

/// An API token as stored: the public info plus the SHA-256 of the full token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredToken {
    /// The public fields, flattened into the stored object.
    #[serde(flatten)]
    pub info: ApiTokenInfo,
    /// Lowercase hex SHA-256 of the complete token, including `powview_`.
    pub hash: String,
}

/// Explicit wire shape for [`StoredToken`].
///
/// Deserializing through named fields (instead of the flattened `info`) keeps
/// `serde_path_to_error` paths like `tokens.0.id`, the notation the reference
/// uses in its auth.json errors.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredTokenWire {
    id: String,
    name: String,
    prefix: String,
    scope: TokenScope,
    connections: TokenConnections,
    created_at: String,
    #[serde(deserialize_with = "deserialize_required_option")]
    expires_at: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    last_used_at: Option<String>,
    hash: String,
}

impl<'de> Deserialize<'de> for StoredToken {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = StoredTokenWire::deserialize(deserializer)?;
        Ok(Self {
            info: ApiTokenInfo {
                id: wire.id,
                name: wire.name,
                prefix: wire.prefix,
                scope: wire.scope,
                connections: wire.connections,
                created_at: wire.created_at,
                expires_at: wire.expires_at,
                last_used_at: wire.last_used_at,
            },
            hash: wire.hash,
        })
    }
}

impl StoredToken {
    /// The public view: no hash, and an empty `lastUsedAt` is omitted like the
    /// reference's truthiness check.
    pub fn public_info(&self) -> ApiTokenInfo {
        let mut info = self.info.clone();
        if info.last_used_at.as_deref() == Some("") {
            info.last_used_at = None;
        }
        info
    }
}

/// The complete `auth.json` document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthFile {
    /// Always [`VERSION`]. The stored value is ignored, like the reference.
    pub version: u8,
    /// The admin account, or `None` before setup. The key is required.
    pub admin: Option<AdminAccount>,
    /// The HMAC key for session tokens, standard base64.
    pub secret: String,
    /// The local CLI key, base64url.
    pub local_key: String,
    /// Every API token, newest last.
    pub tokens: Vec<StoredToken>,
}

impl AuthFile {
    /// Creates the document written on a fresh start: no admin, no tokens and
    /// 32 random bytes for both the session secret and the local key.
    pub fn fresh() -> Result<Self, AuthFileError> {
        let mut secret = [0_u8; 32];
        getrandom::fill(&mut secret).map_err(AuthFileError::Random)?;
        let mut local_key = [0_u8; 32];
        getrandom::fill(&mut local_key).map_err(AuthFileError::Random)?;
        Ok(Self {
            version: VERSION,
            admin: None,
            secret: STANDARD.encode(secret),
            local_key: URL_SAFE_NO_PAD.encode(local_key),
            tokens: Vec::new(),
        })
    }
}

/// The fields the reference's schema validates. `version` is intentionally
/// absent: the reference ignores it on load.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuthFileWire {
    #[serde(deserialize_with = "deserialize_required_option")]
    admin: Option<AdminAccount>,
    secret: String,
    local_key: String,
    tokens: Vec<StoredToken>,
}

impl<'de> Deserialize<'de> for AuthFile {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        let wire: AuthFileWire = serde_path_to_error::deserialize(value)
            .map_err(|error| D::Error::custom(format_error_path(&error)))?;
        Ok(Self {
            version: VERSION,
            admin: wire.admin,
            secret: wire.secret,
            local_key: wire.local_key,
            tokens: wire.tokens,
        })
    }
}

/// Formats a path like `tokens.0.id` (the reference's schema notation), unlike
/// `serde_path_to_error`'s default `tokens[0].id`.
fn format_error_path(error: &serde_path_to_error::Error<serde_json::Error>) -> String {
    let mut path = String::new();
    for segment in error.path() {
        match segment {
            serde_path_to_error::Segment::Seq { index } => {
                path.push('.');
                path.push_str(&index.to_string());
            }
            serde_path_to_error::Segment::Map { key }
            | serde_path_to_error::Segment::Enum { variant: key } => {
                if !path.is_empty() {
                    path.push('.');
                }
                path.push_str(key);
            }
            serde_path_to_error::Segment::Unknown => {
                if !path.is_empty() {
                    path.push('.');
                }
                path.push('?');
            }
        }
    }
    if path.is_empty() {
        format!("(root): {}", error.inner())
    } else {
        format!("{path}: {}", error.inner())
    }
}

/// Reading or writing `auth.json` failed.
#[derive(Debug)]
pub enum AuthFileError {
    /// The file could not be read, parsed or written.
    File(FileError),
    /// The system random source failed while creating a fresh file.
    Random(getrandom::Error),
}

impl std::fmt::Display for AuthFileError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File(error) => error.fmt(formatter),
            Self::Random(error) => write!(formatter, "could not generate random data: {error}"),
        }
    }
}

impl std::error::Error for AuthFileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::File(error) => Some(error),
            Self::Random(error) => Some(error),
        }
    }
}

impl From<FileError> for AuthFileError {
    fn from(error: FileError) -> Self {
        Self::File(error)
    }
}

/// Reads and validates an existing `auth.json`.
///
/// A missing file is reported as [`FileError::Io`]; use [`load_or_create`] when
/// a first start is allowed to create one.
pub fn load(path: &Path) -> Result<AuthFile, AuthFileError> {
    json_file::read_json_file(path).map_err(AuthFileError::File)
}

/// Reads `auth.json`, creating and persisting a fresh one when it is missing.
///
/// Returns the document and whether it was created, mirroring `loadAuthFile`
/// (the environment seeding and the cache live a layer above).
pub fn load_or_create(path: &Path) -> Result<(AuthFile, bool), AuthFileError> {
    match json_file::read_json_file(path) {
        Ok(data) => Ok((data, false)),
        Err(FileError::Io { error, .. }) if error.kind() == std::io::ErrorKind::NotFound => {
            let data = AuthFile::fresh()?;
            save(path, &data)?;
            Ok((data, true))
        }
        Err(error) => Err(AuthFileError::File(error)),
    }
}

/// Writes `auth.json` atomically (temp file, mode 0600, rename).
pub fn save(path: &Path, data: &AuthFile) -> Result<(), AuthFileError> {
    json_file::write_json_file(path, data).map_err(AuthFileError::File)
}

/// Deserializes a field that is required but nullable: the key must be
/// present, and `null` maps to `None`.
fn deserialize_required_option<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

/// Deserializes an optional string that may be absent but not `null`.
fn deserialize_optional_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    String::deserialize(deserializer)
        .map(Some)
        .map_err(D::Error::custom)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("powview-auth-file-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    const CURRENT: &str = r#"{
      "version": 1,
      "admin": { "username": "admin", "passwordHash": "$argon2id$v=19$m=65536,t=2,p=1$c2FsdA$aGFzaA", "sessionVersion": 2 },
      "secret": "c2VjcmV0",
      "localKey": "bG9jYWw",
      "tokens": [
        {
          "id": "abcd1234",
          "name": "CI",
          "prefix": "powview_abc123",
          "scope": "read",
          "connections": "all",
          "createdAt": "2025-01-01T00:00:00.000Z",
          "expiresAt": "2025-04-01T00:00:00.000Z",
          "lastUsedAt": "2025-01-02T00:00:00.000Z",
          "hash": "f00d"
        },
        {
          "id": "scoped01",
          "name": "prod",
          "prefix": "powview_def456",
          "scope": "write",
          "connections": ["prod", "staging"],
          "createdAt": "2025-01-03T00:00:00.000Z",
          "expiresAt": null,
          "hash": "beef"
        }
      ]
    }"#;

    #[test]
    fn loads_the_reference_shape_and_ignores_version_contents() {
        let data: AuthFile = serde_json::from_str(CURRENT).expect("current file parses");
        assert_eq!(data.version, VERSION);
        let admin = data.admin.as_ref().expect("admin is present");
        assert_eq!(admin.username, "admin");
        assert_eq!(admin.session_version, 2);
        assert_eq!(data.tokens[0].info.scope, TokenScope::Read);
        assert_eq!(data.tokens[0].info.connections, TokenConnections::All);
        assert_eq!(
            data.tokens[1].info.connections,
            TokenConnections::Ids(vec!["prod".to_owned(), "staging".to_owned()])
        );
        assert_eq!(data.tokens[1].info.expires_at, None);

        // The reference overwrites whatever version says.
        let other = CURRENT.replace("\"version\": 1", "\"version\": 99");
        let data: AuthFile = serde_json::from_str(&other).expect("version value is ignored");
        assert_eq!(data.version, VERSION);

        // The schema does not include version at all, so even a missing one is fine.
        let no_version = CURRENT.replace("      \"version\": 1,\n", "");
        let data: AuthFile = serde_json::from_str(&no_version).expect("version key is optional");
        assert_eq!(data.version, VERSION);

        // The reference rewrites a loaded file with version last (it spreads
        // the parsed value, then appends version). Key order must not matter.
        let version_last = r#"{"admin":null,"secret":"s","localKey":"k","tokens":[],"version":1}"#;
        let data: AuthFile = serde_json::from_str(version_last).expect("version last parses");
        assert_eq!(data.version, VERSION);
        assert!(data.admin.is_none());
    }

    #[test]
    fn requires_nullable_keys_and_rejects_null_where_the_reference_does() {
        let no_admin = CURRENT.replace(
            "      \"admin\": { \"username\": \"admin\", \"passwordHash\": \"$argon2id$v=19$m=65536,t=2,p=1$c2FsdA$aGFzaA\", \"sessionVersion\": 2 },\n",
            "",
        );
        assert!(
            serde_json::from_str::<AuthFile>(&no_admin).is_err(),
            "admin key is required"
        );

        let no_expiry = CURRENT.replace("          \"expiresAt\": null,\n", "");
        let error =
            serde_json::from_str::<AuthFile>(&no_expiry).expect_err("expiresAt is required");
        assert!(error.to_string().contains("expiresAt"), "{error}");

        let broken_token = CURRENT.replace("\"id\": \"abcd1234\"", "\"id\": 1");
        let error = serde_json::from_str::<AuthFile>(&broken_token).expect_err("bad id type");
        assert!(error.to_string().contains("tokens.0.id"), "{error}");

        let null_last_used = CURRENT.replace(
            "\"lastUsedAt\": \"2025-01-02T00:00:00.000Z\"",
            "\"lastUsedAt\": null",
        );
        assert!(
            serde_json::from_str::<AuthFile>(&null_last_used).is_err(),
            "lastUsedAt is optional but not nullable"
        );

        let all_spelled_wrong =
            CURRENT.replace("\"connections\": \"all\"", "\"connections\": \"ALL\"");
        assert!(
            serde_json::from_str::<AuthFile>(&all_spelled_wrong).is_err(),
            "connections is \"all\" or an array of strings"
        );
    }

    #[test]
    fn fresh_files_round_trip_and_write_the_reference_keys() {
        let dir = scratch("roundtrip");
        let file = dir.join("auth.json");
        let (created, was_created) = load_or_create(&file).expect("creates the file");
        assert!(was_created);
        assert_eq!(created.version, VERSION);
        assert!(created.admin.is_none());
        assert!(created.tokens.is_empty());
        assert_eq!(STANDARD.decode(&created.secret).expect("base64").len(), 32);
        assert_eq!(
            URL_SAFE_NO_PAD
                .decode(&created.local_key)
                .expect("base64url")
                .len(),
            32
        );

        let raw = std::fs::read_to_string(&file).expect("read works");
        assert!(
            raw.starts_with("{\n  \"version\": 1,\n  \"admin\": null,\n"),
            "{raw}"
        );
        assert!(raw.contains("\n  \"localKey\": "), "{raw}");
        assert!(raw.contains("\n  \"tokens\": []\n}"), "{raw}");

        let (loaded, was_created) = load_or_create(&file).expect("loads the file");
        assert!(!was_created);
        assert_eq!(loaded, created);
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[test]
    fn saves_the_admin_and_tokens_with_camel_case_keys() {
        let dir = scratch("save");
        let file = dir.join("auth.json");
        let mut data = AuthFile::fresh().expect("random works");
        data.admin = Some(AdminAccount {
            username: "admin".to_owned(),
            password_hash: "$argon2id$v=19$m=65536,t=2,p=1$c2FsdA$aGFzaA".to_owned(),
            session_version: 1,
        });
        data.tokens.push(StoredToken {
            info: ApiTokenInfo {
                id: "abcd1234".to_owned(),
                name: "CI".to_owned(),
                prefix: "powview_abc12".to_owned(),
                scope: TokenScope::Admin,
                connections: TokenConnections::Ids(vec!["prod".to_owned()]),
                created_at: "2025-01-01T00:00:00.000Z".to_owned(),
                expires_at: None,
                last_used_at: Some("2025-01-02T00:00:00.000Z".to_owned()),
            },
            hash: "f00d".to_owned(),
        });
        save(&file, &data).expect("save works");

        let loaded = load(&file).expect("load works");
        assert_eq!(loaded, data);
        let raw = std::fs::read_to_string(&file).expect("read works");
        assert!(raw.contains("\"passwordHash\""), "{raw}");
        assert!(raw.contains("\"sessionVersion\": 1"), "{raw}");
        assert!(raw.contains("\"createdAt\""), "{raw}");
        assert!(raw.contains("\"lastUsedAt\""), "{raw}");
        assert!(raw.contains("\"expiresAt\": null"), "{raw}");
        assert!(!raw.contains("\"password_hash\""), "{raw}");
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[test]
    fn load_reports_missing_files_and_never_creates_them() {
        let dir = scratch("missing");
        std::fs::create_dir_all(&dir).expect("mkdir works");
        let file = dir.join("auth.json");
        let error = load(&file).expect_err("missing file fails");
        assert!(matches!(error, AuthFileError::File(FileError::Io { .. })));
        assert!(!file.exists(), "load must not create the file");
        std::fs::remove_dir_all(&dir).expect("cleanup works");
    }

    #[test]
    fn public_info_omits_the_hash_and_empty_last_used() {
        let token = StoredToken {
            info: ApiTokenInfo {
                id: "abcd1234".to_owned(),
                name: "CI".to_owned(),
                prefix: "powview_abc12".to_owned(),
                scope: TokenScope::Read,
                connections: TokenConnections::All,
                created_at: "2025-01-01T00:00:00.000Z".to_owned(),
                expires_at: None,
                last_used_at: Some(String::new()),
            },
            hash: "f00d".to_owned(),
        };
        let info = token.public_info();
        assert_eq!(info.last_used_at, None);
        let json = serde_json::to_string(&info).expect("serializes");
        assert!(!json.contains("hash"), "{json}");
        assert!(!json.contains("lastUsedAt"), "{json}");
    }
}
