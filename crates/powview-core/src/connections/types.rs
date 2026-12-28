//! Connection models shared by the store and the server.
//!
//! The JSON names are the ones written to `connections.json`: camelCase fields, enum variants as
//! the strings the client's types in `src/lib/types.ts` use (the two must match), and optional
//! fields left out when absent. Deserialization ignores unknown keys.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::json_fields::{empty_text_as_none, optional_non_null};
use crate::time::Timestamp;

/// The name of a connection that is saved without one: its database and host, as in `app @ db`.
pub fn default_connection_name(database: &str, host: &str) -> String {
    format!("{database} @ {host}")
}

/// The colors a connection can be shown in.
pub const CONNECTION_COLORS: [ConnectionColor; 8] = [
    ConnectionColor::Neutral,
    ConnectionColor::Blue,
    ConnectionColor::Emerald,
    ConnectionColor::Amber,
    ConnectionColor::Rose,
    ConnectionColor::Violet,
    ConnectionColor::Cyan,
    ConnectionColor::Orange,
];

/// A color from [`CONNECTION_COLORS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ConnectionColor {
    /// The default gray marker.
    Neutral,
    /// Blue.
    Blue,
    /// Green.
    Emerald,
    /// Yellow.
    Amber,
    /// Red.
    Rose,
    /// Purple.
    Violet,
    /// Turquoise.
    Cyan,
    /// Orange.
    Orange,
}

impl ConnectionColor {
    /// The string written to `connections.json`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Neutral => "neutral",
            Self::Blue => "blue",
            Self::Emerald => "emerald",
            Self::Amber => "amber",
            Self::Rose => "rose",
            Self::Violet => "violet",
            Self::Cyan => "cyan",
            Self::Orange => "orange",
        }
    }
}

/// How TLS is verified for a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "kebab-case")]
pub enum SslMode {
    /// No TLS.
    Disable,
    /// TLS without certificate verification.
    Require,
    /// TLS with full certificate verification.
    VerifyFull,
}

impl SslMode {
    /// The string written to `connections.json`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disable => "disable",
            Self::Require => "require",
            Self::VerifyFull => "verify-full",
        }
    }
}

/// How AI agents (MCP and REST tokens) may use a connection. The variants are in order of
/// access, so `Off < Read < Write`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum AiAccess {
    /// Agents may not use the connection.
    Off,
    /// Agents may run read-only queries.
    Read,
    /// Agents may also change data.
    Write,
}

impl AiAccess {
    /// The string written to `connections.json`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Read => "read",
            Self::Write => "write",
        }
    }
}

/// How an SSH tunnel authenticates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum SshAuth {
    /// A password.
    Password,
    /// A private key, optionally protected by a passphrase.
    Key,
}

impl SshAuth {
    /// The string written to `connections.json`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Password => "password",
            Self::Key => "key",
        }
    }
}

/// SSH tunnel (bastion) settings for a connection.
///
/// Secrets are encrypted at rest, like the database password. The `*Env` and
/// `privateKeyFile` fields only appear on managed connections: they are
/// references read when the tunnel starts, never stored secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshSettings {
    /// Host name or address of the SSH server.
    pub host: String,
    /// Port of the SSH server.
    pub port: u16,
    /// User to sign in as.
    pub user: String,
    /// Login method.
    pub auth: SshAuth,
    /// Encrypted password, when `auth` is [`SshAuth::Password`].
    #[serde(
        default,
        deserialize_with = "empty_text_as_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub password: Option<String>,
    /// Encrypted private key text, when `auth` is [`SshAuth::Key`].
    #[serde(
        default,
        deserialize_with = "empty_text_as_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub private_key: Option<String>,
    /// Encrypted passphrase for [`Self::private_key`].
    #[serde(
        default,
        deserialize_with = "empty_text_as_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub passphrase: Option<String>,
    /// Pinned host key fingerprint, e.g. `SHA256:abc...`.
    #[serde(
        default,
        deserialize_with = "optional_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub host_key: Option<String>,
    /// Managed only: environment variable holding the password.
    #[serde(
        default,
        deserialize_with = "empty_text_as_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub password_env: Option<String>,
    /// Managed only: environment variable holding the private key text.
    #[serde(
        default,
        deserialize_with = "empty_text_as_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub private_key_env: Option<String>,
    /// Managed only: path to a private key file.
    #[serde(
        default,
        deserialize_with = "empty_text_as_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub private_key_file: Option<String>,
    /// Managed only: environment variable holding the key passphrase.
    #[serde(
        default,
        deserialize_with = "empty_text_as_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub passphrase_env: Option<String>,
}

/// A connection as stored in `connections.json`.
///
/// Optional fields may be missing. `managed` is `false` on connections created
/// in the UI and `true` on connections loaded from `powview.yaml`. A `false` is
/// left out when written, so a file without the key stays without it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionConfig {
    /// Short identifier, eight lowercase hexadecimal characters for new ones.
    pub id: String,
    /// Name shown in the UI.
    pub name: String,
    /// Color marker.
    pub color: ConnectionColor,
    /// Database host.
    pub host: String,
    /// Database port.
    pub port: u16,
    /// Database name.
    pub database: String,
    /// Database user.
    pub user: String,
    /// Encrypted database password.
    #[serde(
        default,
        deserialize_with = "empty_text_as_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub password: Option<String>,
    /// Managed only: environment variable holding the password.
    #[serde(
        default,
        deserialize_with = "empty_text_as_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub password_env: Option<String>,
    /// TLS mode.
    pub ssl: SslMode,
    /// Whether the connection is shown read-only.
    pub read_only: bool,
    /// Whether the connection is marked as production.
    pub production: bool,
    /// How AI agents may use the connection.
    pub ai_access: AiAccess,
    /// SSH tunnel settings.
    #[serde(
        default,
        deserialize_with = "optional_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub ssh: Option<SshSettings>,
    /// `true` when the connection comes from `powview.yaml`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub managed: bool,
    /// Creation time.
    pub created_at: Timestamp,
    /// Last time the connection was opened.
    #[serde(
        default,
        deserialize_with = "optional_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_used_at: Option<Timestamp>,
}

/// A change was asked for on a read-only connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadOnlyConnection;

impl std::fmt::Display for ReadOnlyConnection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("This connection is read-only.")
    }
}

impl std::error::Error for ReadOnlyConnection {}

impl ConnectionConfig {
    /// Refuses a change on a read-only connection.
    ///
    /// # Errors
    /// [`ReadOnlyConnection`] when the connection is read-only.
    pub fn require_writable(&self) -> Result<(), ReadOnlyConnection> {
        if self.read_only {
            return Err(ReadOnlyConnection);
        }
        Ok(())
    }
}

/// The public view of an SSH tunnel: whether secrets exist, never their values
/// or the names of environment variables and files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshInfo {
    /// Host name or address of the SSH server.
    pub host: String,
    /// Port of the SSH server.
    pub port: u16,
    /// User to sign in as.
    pub user: String,
    /// Login method.
    pub auth: SshAuth,
    /// Whether a password is available.
    pub has_password: bool,
    /// Whether a private key is available.
    pub has_key: bool,
    /// Pinned host key fingerprint.
    #[serde(
        default,
        deserialize_with = "optional_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub host_key: Option<String>,
}

/// The public view of a connection: never includes the database password, its
/// environment variable name, or SSH secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionInfo {
    /// Short identifier.
    pub id: String,
    /// Name shown in the UI.
    pub name: String,
    /// Color marker.
    pub color: ConnectionColor,
    /// Database host.
    pub host: String,
    /// Database port.
    pub port: u16,
    /// Database name.
    pub database: String,
    /// Database user.
    pub user: String,
    /// TLS mode.
    pub ssl: SslMode,
    /// Whether the connection is shown read-only.
    pub read_only: bool,
    /// Whether the connection is marked as production.
    pub production: bool,
    /// How AI agents may use the connection.
    pub ai_access: AiAccess,
    /// `true` when the connection comes from `powview.yaml`.
    pub managed: bool,
    /// Creation time.
    pub created_at: Timestamp,
    /// Last time the connection was opened.
    #[serde(
        default,
        deserialize_with = "optional_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_used_at: Option<Timestamp>,
    /// Whether a database password is available.
    pub has_password: bool,
    /// Safe SSH tunnel information.
    #[serde(
        default,
        deserialize_with = "optional_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub ssh: Option<SshInfo>,
}

/// SSH tunnel settings sent by a client.
///
/// An absent or empty secret on update keeps the stored one. `clearPassword` and
/// `clearKey` explicitly remove it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshInput {
    /// Host name or address of the SSH server.
    pub host: String,
    /// Port of the SSH server.
    pub port: u16,
    /// User to sign in as.
    pub user: String,
    /// Login method.
    pub auth: SshAuth,
    /// New password; absent or empty keeps the stored one.
    #[serde(
        default,
        deserialize_with = "empty_text_as_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub password: Option<String>,
    /// New private key; absent or empty keeps the stored one.
    #[serde(
        default,
        deserialize_with = "empty_text_as_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub private_key: Option<String>,
    /// New passphrase; absent or empty keeps the stored one.
    #[serde(
        default,
        deserialize_with = "empty_text_as_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub passphrase: Option<String>,
    /// Explicitly remove the stored SSH password.
    #[serde(default)]
    pub clear_password: bool,
    /// Explicitly remove the stored private key and its passphrase.
    #[serde(default)]
    pub clear_key: bool,
}

/// What an update does with the stored SSH tunnel.
///
/// An update distinguishes an absent `ssh` key (keep the tunnel) from
/// `null` (remove it), which `Option` alone cannot express.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SshInputUpdate {
    /// The request did not mention `ssh`: keep the stored tunnel.
    #[default]
    Keep,
    /// The request sent `ssh: null`: remove the tunnel.
    Remove,
    /// The request sent new settings.
    Set(SshInput),
}

impl<'de> Deserialize<'de> for SshInputUpdate {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        match Option::<SshInput>::deserialize(deserializer)? {
            None => Ok(Self::Remove),
            Some(input) => Ok(Self::Set(input)),
        }
    }
}

impl Serialize for SshInputUpdate {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::Keep | Self::Remove => serializer.serialize_none(),
            Self::Set(input) => input.serialize(serializer),
        }
    }
}

/// A connection created or edited by a client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionInput {
    /// Name shown in the UI; empty falls back to `user@host` on create.
    pub name: String,
    /// Color marker.
    pub color: ConnectionColor,
    /// Database host.
    pub host: String,
    /// Database port.
    pub port: u16,
    /// Database name.
    pub database: String,
    /// Database user.
    pub user: String,
    /// New password; empty or absent keeps the stored one on update.
    #[serde(
        default,
        deserialize_with = "empty_text_as_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub password: Option<String>,
    /// Explicitly remove the stored database password.
    #[serde(default)]
    pub clear_password: bool,
    /// TLS mode.
    pub ssl: SslMode,
    /// Whether the connection is shown read-only.
    pub read_only: bool,
    /// How AI agents may use the connection; the server defaults new ones to
    /// [`AiAccess::Read`].
    #[serde(
        default,
        deserialize_with = "optional_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub ai_access: Option<AiAccess>,
    /// Production marker; absent on update keeps the stored value.
    #[serde(
        default,
        deserialize_with = "optional_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub production: Option<bool>,
    /// SSH tunnel: absent keeps it, `null` removes it.
    #[serde(default, skip_serializing_if = "SshInputUpdate::is_keep")]
    pub ssh: SshInputUpdate,
}

impl SshInputUpdate {
    /// Whether this is [`Self::Keep`].
    pub(crate) fn is_keep(&self) -> bool {
        matches!(self, Self::Keep)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const STORED: &str = r#"{
        "id": "saved1",
        "name": "Saved",
        "color": "blue",
        "host": "db.invalid",
        "port": 5432,
        "database": "shop",
        "user": "app",
        "password": "enc:v1:iv:body",
        "passwordEnv": "SHOP_PASSWORD",
        "ssl": "verify-full",
        "readOnly": true,
        "production": true,
        "aiAccess": "write",
        "ssh": {
            "host": "bastion",
            "port": 22,
            "user": "deploy",
            "auth": "key",
            "privateKey": "enc:v1:iv:body",
            "hostKey": "SHA256:abc",
            "privateKeyEnv": "BASTION_KEY",
            "privateKeyFile": "/run/key",
            "passphraseEnv": "BASTION_PASS"
        },
        "managed": true,
        "createdAt": "2024-01-01T00:00:00.000Z",
        "lastUsedAt": "2024-01-02T00:00:00.000Z"
    }"#;

    #[test]
    fn reads_every_field_of_a_stored_connection() {
        let connection: ConnectionConfig = serde_json::from_str(STORED).expect("stored shape");
        assert_eq!(connection.id, "saved1");
        assert_eq!(connection.color, ConnectionColor::Blue);
        assert_eq!(connection.ssl, SslMode::VerifyFull);
        assert_eq!(connection.ai_access, AiAccess::Write);
        assert!(connection.managed);
        let ssh = connection.ssh.expect("ssh settings");
        assert_eq!(ssh.auth, SshAuth::Key);
        assert_eq!(ssh.private_key_env.as_deref(), Some("BASTION_KEY"));
        assert_eq!(ssh.host_key.as_deref(), Some("SHA256:abc"));
    }

    #[test]
    fn writes_the_same_json_names_and_leaves_optional_fields_out() {
        let connection = ConnectionConfig {
            id: "new1".to_owned(),
            name: "New".to_owned(),
            color: ConnectionColor::Emerald,
            host: "127.0.0.1".to_owned(),
            port: 5432,
            database: "shop".to_owned(),
            user: "app".to_owned(),
            password: None,
            password_env: None,
            ssl: SslMode::Disable,
            read_only: false,
            production: false,
            ai_access: AiAccess::Read,
            ssh: None,
            managed: false,
            created_at: "2024-01-01T00:00:00.000Z".parse().expect("a time"),
            last_used_at: None,
        };
        let value = serde_json::to_value(&connection).expect("serializes");
        assert_eq!(
            value,
            json!({
                "id": "new1",
                "name": "New",
                "color": "emerald",
                "host": "127.0.0.1",
                "port": 5432,
                "database": "shop",
                "user": "app",
                "ssl": "disable",
                "readOnly": false,
                "production": false,
                "aiAccess": "read",
                "createdAt": "2024-01-01T00:00:00.000Z"
            })
        );
        assert_eq!(SslMode::VerifyFull.as_str(), "verify-full");
        assert_eq!(SshAuth::Password.as_str(), "password");
    }

    #[test]
    fn optional_fields_may_be_missing() {
        let value = json!({
            "id": "a",
            "name": "A",
            "color": "neutral",
            "host": "h",
            "port": 1,
            "database": "d",
            "user": "u",
            "ssl": "disable",
            "readOnly": false,
            "production": false,
            "aiAccess": "off",
            "createdAt": "2024-01-01T00:00:00.000Z"
        });
        let connection: ConnectionConfig = serde_json::from_value(value).expect("optional fields");
        assert_eq!(connection.password, None);
        assert_eq!(connection.password_env, None);
        assert_eq!(connection.ssh, None);
        assert!(!connection.managed);
        assert_eq!(connection.last_used_at, None);
    }

    #[test]
    fn optional_fields_reject_null() {
        let value = json!({
            "id": "a",
            "name": "A",
            "color": "neutral",
            "host": "h",
            "port": 1,
            "database": "d",
            "user": "u",
            "ssl": "disable",
            "readOnly": false,
            "production": false,
            "aiAccess": "off",
            "createdAt": "2024-01-01T00:00:00.000Z",
            "lastUsedAt": null
        });
        assert!(serde_json::from_value::<ConnectionConfig>(value).is_err());
    }

    /// A stored connection with no secrets, for adding one field at a time.
    fn stored_without_secrets() -> serde_json::Map<String, Value> {
        json!({
            "id": "a",
            "name": "A",
            "color": "neutral",
            "host": "h",
            "port": 1,
            "database": "d",
            "user": "u",
            "ssl": "disable",
            "readOnly": false,
            "production": false,
            "aiAccess": "off",
            "createdAt": "2024-01-01T00:00:00.000Z"
        })
        .as_object()
        .cloned()
        .expect("object")
    }

    #[test]
    fn an_absent_null_or_empty_stored_secret_is_not_sent() {
        for value in [None, Some(Value::Null), Some(json!(""))] {
            let mut object = stored_without_secrets();
            if let Some(value) = value {
                object.insert("password".to_owned(), value.clone());
                object.insert("passwordEnv".to_owned(), value);
            }
            let connection: ConnectionConfig =
                serde_json::from_value(Value::Object(object)).expect("stored shape");
            assert_eq!(connection.password, None);
            assert_eq!(connection.password_env, None);
        }
    }

    #[test]
    fn a_stored_secret_of_spaces_is_a_secret() {
        let mut object = stored_without_secrets();
        object.insert("password".to_owned(), json!(" "));
        let connection: ConnectionConfig =
            serde_json::from_value(Value::Object(object)).expect("stored shape");
        assert_eq!(connection.password.as_deref(), Some(" "));
    }

    #[test]
    fn an_absent_null_or_empty_ssh_secret_is_not_sent() {
        const SECRETS: [&str; 7] = [
            "password",
            "privateKey",
            "passphrase",
            "passwordEnv",
            "privateKeyEnv",
            "privateKeyFile",
            "passphraseEnv",
        ];
        for value in [None, Some(Value::Null), Some(json!(""))] {
            let mut ssh = json!({ "host": "b", "port": 22, "user": "u", "auth": "key" })
                .as_object()
                .cloned()
                .expect("object");
            if let Some(value) = value {
                for name in SECRETS {
                    ssh.insert(name.to_owned(), value.clone());
                }
            }
            let settings: SshSettings =
                serde_json::from_value(Value::Object(ssh)).expect("ssh shape");
            assert_eq!(settings.password, None);
            assert_eq!(settings.private_key, None);
            assert_eq!(settings.passphrase, None);
            assert_eq!(settings.password_env, None);
            assert_eq!(settings.private_key_env, None);
            assert_eq!(settings.private_key_file, None);
            assert_eq!(settings.passphrase_env, None);
        }
    }

    #[test]
    fn an_absent_null_or_empty_typed_secret_is_not_sent() {
        for value in [None, Some(Value::Null), Some(json!(""))] {
            let mut object = json!({ "host": "b", "port": 22, "user": "u", "auth": "password" })
                .as_object()
                .cloned()
                .expect("object");
            if let Some(value) = value {
                object.insert("password".to_owned(), value);
            }
            let input: SshInput =
                serde_json::from_value(Value::Object(object)).expect("input shape");
            assert_eq!(input.password, None);
            assert_eq!(input.private_key, None);
            assert_eq!(input.passphrase, None);
        }
        let input: SshInput = serde_json::from_value(json!({
            "host": "b", "port": 22, "user": "u", "auth": "password", "password": " "
        }))
        .expect("input shape");
        assert_eq!(input.password.as_deref(), Some(" "));
    }

    #[test]
    fn an_empty_connection_secret_in_a_request_is_not_sent() {
        let input: ConnectionInput = serde_json::from_value(json!({
            "name": "A", "color": "neutral", "host": "h", "port": 1, "database": "d", "user": "u",
            "ssl": "disable", "readOnly": false, "password": ""
        }))
        .expect("input shape");
        assert_eq!(input.password, None);
    }

    #[test]
    fn enum_wire_names_match_the_client() {
        let colors: Vec<Value> = CONNECTION_COLORS
            .iter()
            .map(|color| serde_json::to_value(color).expect("serializes"))
            .collect();
        assert_eq!(
            colors,
            vec![
                json!("neutral"),
                json!("blue"),
                json!("emerald"),
                json!("amber"),
                json!("rose"),
                json!("violet"),
                json!("cyan"),
                json!("orange")
            ]
        );
        assert_eq!(
            serde_json::to_value(SslMode::VerifyFull).expect("serializes"),
            json!("verify-full")
        );
        assert_eq!(
            serde_json::to_value(AiAccess::Off).expect("serializes"),
            json!("off")
        );
    }

    /// Every variant of each enum with an `as_str` writes the same text as serde.
    #[test]
    fn every_as_str_matches_what_serde_writes() {
        for color in CONNECTION_COLORS {
            assert_eq!(
                serde_json::to_value(color).expect("serializes"),
                json!(color.as_str())
            );
        }
        for mode in [SslMode::Disable, SslMode::Require, SslMode::VerifyFull] {
            assert_eq!(
                serde_json::to_value(mode).expect("serializes"),
                json!(mode.as_str())
            );
        }
        for access in [AiAccess::Off, AiAccess::Read, AiAccess::Write] {
            assert_eq!(
                serde_json::to_value(access).expect("serializes"),
                json!(access.as_str())
            );
        }
        for auth in [SshAuth::Password, SshAuth::Key] {
            assert_eq!(
                serde_json::to_value(auth).expect("serializes"),
                json!(auth.as_str())
            );
        }
    }

    #[test]
    fn ssh_update_tells_absent_from_null() {
        #[derive(Deserialize)]
        struct Wrapper {
            #[serde(default)]
            ssh: SshInputUpdate,
        }

        let absent: Wrapper = serde_json::from_str("{}").expect("absent");
        assert_eq!(absent.ssh, SshInputUpdate::Keep);
        let null: Wrapper = serde_json::from_str(r#"{"ssh": null}"#).expect("null");
        assert_eq!(null.ssh, SshInputUpdate::Remove);
        let set: Wrapper = serde_json::from_str(
            r#"{"ssh": {"host": "b", "port": 22, "user": "u", "auth": "password", "password": "pw"}}"#,
        )
        .expect("set");
        assert!(matches!(set.ssh, SshInputUpdate::Set(_)));
    }

    #[test]
    fn info_serializes_without_secrets() {
        let info = ConnectionInfo {
            id: "a".to_owned(),
            name: "A".to_owned(),
            color: ConnectionColor::Cyan,
            host: "h".to_owned(),
            port: 5432,
            database: "d".to_owned(),
            user: "u".to_owned(),
            ssl: SslMode::Require,
            read_only: false,
            production: true,
            ai_access: AiAccess::Read,
            managed: false,
            created_at: "2024-01-01T00:00:00.000Z".parse().expect("a time"),
            last_used_at: None,
            has_password: true,
            ssh: Some(SshInfo {
                host: "b".to_owned(),
                port: 22,
                user: "deploy".to_owned(),
                auth: SshAuth::Password,
                has_password: true,
                has_key: false,
                host_key: None,
            }),
        };
        let text = serde_json::to_string(&info).expect("serializes");
        assert!(text.contains(r#""hasPassword":true"#), "{text}");
        assert!(text.contains(r#""auth":"password""#), "{text}");
        assert!(!text.contains("passwordEnv"), "{text}");
        assert!(!text.contains("privateKey"), "{text}");
    }
}
