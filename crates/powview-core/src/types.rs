//! Connection models shared by the store and the server.
//!
//! Port of the connection types in `src/lib/types.ts`. The JSON names are the
//! ones written to `connections.json`: camelCase fields, enum variants as the
//! strings the reference uses, and optional fields left out when absent.
//! Deserialization ignores unknown keys, like the reference's schema helper.

use serde::Deserialize;
use serde::Serialize;

/// Deserializes an optional field that may be missing but may not be `null`,
/// matching the reference's schema (`undefined` passes, `null` does not).
fn optional_present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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

/// How AI agents (MCP and REST tokens) may use a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
        deserialize_with = "optional_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub password: Option<String>,
    /// Encrypted private key text, when `auth` is [`SshAuth::Key`].
    #[serde(
        default,
        deserialize_with = "optional_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub private_key: Option<String>,
    /// Encrypted passphrase for [`Self::private_key`].
    #[serde(
        default,
        deserialize_with = "optional_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub passphrase: Option<String>,
    /// Pinned host key fingerprint, e.g. `SHA256:abc...`.
    #[serde(
        default,
        deserialize_with = "optional_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub host_key: Option<String>,
    /// Managed only: environment variable holding the password.
    #[serde(
        default,
        deserialize_with = "optional_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub password_env: Option<String>,
    /// Managed only: environment variable holding the private key text.
    #[serde(
        default,
        deserialize_with = "optional_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub private_key_env: Option<String>,
    /// Managed only: path to a private key file.
    #[serde(
        default,
        deserialize_with = "optional_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub private_key_file: Option<String>,
    /// Managed only: environment variable holding the key passphrase.
    #[serde(
        default,
        deserialize_with = "optional_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub passphrase_env: Option<String>,
}

/// A connection as stored in `connections.json`.
///
/// Fields the reference marks optional may be missing. `managed` is `None` on
/// connections created in the UI and `Some(true)` on connections loaded from
/// `powview.yaml`; it is kept as an option so a file without the key stays
/// without it when written again.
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
        deserialize_with = "optional_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub password: Option<String>,
    /// Managed only: environment variable holding the password.
    #[serde(
        default,
        deserialize_with = "optional_present",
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
        deserialize_with = "optional_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub ssh: Option<SshSettings>,
    /// `Some(true)` when the connection comes from `powview.yaml`.
    #[serde(
        default,
        deserialize_with = "optional_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub managed: Option<bool>,
    /// Creation time, in the `Date.toISOString()` format.
    pub created_at: String,
    /// Last time the connection was opened, in the same format.
    #[serde(
        default,
        deserialize_with = "optional_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_used_at: Option<String>,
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
        deserialize_with = "optional_present",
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
    pub created_at: String,
    /// Last time the connection was opened.
    #[serde(
        default,
        deserialize_with = "optional_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_used_at: Option<String>,
    /// Whether a database password is available.
    pub has_password: bool,
    /// Safe SSH tunnel information.
    #[serde(
        default,
        deserialize_with = "optional_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub ssh: Option<SshInfo>,
}

/// SSH tunnel settings sent by a client.
///
/// An empty secret on update keeps the stored one. `clearPassword` and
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
    /// New password; empty keeps the stored one.
    #[serde(
        default,
        deserialize_with = "optional_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub password: Option<String>,
    /// New private key; empty keeps the stored one.
    #[serde(
        default,
        deserialize_with = "optional_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub private_key: Option<String>,
    /// New passphrase; empty keeps the stored one.
    #[serde(
        default,
        deserialize_with = "optional_present",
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
/// The reference distinguishes an absent `ssh` key (keep the tunnel) from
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
        deserialize_with = "optional_present",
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
        deserialize_with = "optional_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub ai_access: Option<AiAccess>,
    /// Production marker; absent on update keeps the stored value.
    #[serde(
        default,
        deserialize_with = "optional_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub production: Option<bool>,
    /// SSH tunnel: absent keeps it, `null` removes it.
    #[serde(default, skip_serializing_if = "SshInputUpdate::is_keep")]
    pub ssh: SshInputUpdate,
}

impl SshInputUpdate {
    /// Whether this is [`Self::Keep`].
    pub fn is_keep(&self) -> bool {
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
        assert_eq!(connection.managed, Some(true));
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
            managed: None,
            created_at: "2024-01-01T00:00:00.000Z".to_owned(),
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
        assert_eq!(connection.managed, None);
        assert_eq!(connection.last_used_at, None);
    }

    #[test]
    fn optional_fields_reject_null_like_the_reference() {
        let value = json!({
            "id": "a",
            "name": "A",
            "color": "neutral",
            "host": "h",
            "port": 1,
            "database": "d",
            "user": "u",
            "password": null,
            "ssl": "disable",
            "readOnly": false,
            "production": false,
            "aiAccess": "off",
            "createdAt": "2024-01-01T00:00:00.000Z"
        });
        assert!(serde_json::from_value::<ConnectionConfig>(value).is_err());
    }

    #[test]
    fn unknown_keys_are_dropped() {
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
            "unknownTopLevel": "gone",
            "ssh": {
                "host": "b",
                "port": 22,
                "user": "u",
                "auth": "password",
                "password": "sealed",
                "unknownNested": true
            }
        });
        let connection: ConnectionConfig = serde_json::from_value(value).expect("unknown keys");
        let written = serde_json::to_value(&connection).expect("serializes");
        assert!(written.get("unknownTopLevel").is_none());
        assert!(
            written["ssh"].get("unknownNested").is_none(),
            "nested unknown key is dropped: {written}"
        );
    }

    #[test]
    fn enum_wire_names_match_the_reference() {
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
            created_at: "2024-01-01T00:00:00.000Z".to_owned(),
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
