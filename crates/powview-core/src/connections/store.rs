//! The connection store: `connections.json`, merged with the connections of `powview.yaml`.
//!
//! [`ConnectionStore`] is the one way to read or change `connections.json`. Each operation runs on
//! a blocking thread and holds the store's lock until the file is written. That also holds when
//! the request that asked for the operation has gone away, so two changes never overwrite each
//! other. Clones of a store share the lock.
//!
//! Writes go through [`crate::json_file`], so they are atomic and the file stays owner-only. The
//! store reads the file on every operation; there is no cache.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::config::{self, DataSettings, SettingError};
use crate::connections::managed;
use crate::connections::secret::{self, SecretError};
use crate::connections::seed;
use crate::connections::ssh::{self, MergeError};
use crate::connections::types::{AiAccess, ConnectionConfig, ConnectionInfo, ConnectionInput};
use crate::id::new_id;
use crate::json_file::{self, FileError, run_locked};
use crate::time::Timestamp;

/// Shown instead of saving when someone tries to edit or delete a
/// `powview.yaml` connection.
pub const MANAGED_ERROR: &str = "Managed by powview.yaml. Change the file and restart pow/view.";

/// Reading, validating, encrypting, or writing the store failed.
#[derive(Debug)]
pub enum StoreError {
    /// The connections file could not be read or written.
    File(FileError),
    /// A saved password could not be decrypted.
    Secret(SecretError),
    /// The environment variable that holds a password is not valid Unicode text.
    Environment(SettingError),
    /// A password that was about to be stored could not be encrypted.
    EncryptPassword {
        /// The encryption failure, whose message is part of this one.
        reason: SecretError,
    },
    /// Merging SSH settings failed, including encrypting a new SSH secret.
    Ssh(MergeError<SecretError>),
    /// The connection comes from `powview.yaml` and may not be changed.
    Managed,
    /// No connection has this id.
    NotFound,
    /// The store shut down before the operation ran. Nothing was written.
    Interrupted,
    /// The operating system did not provide random bytes for a new id.
    Random(getrandom::Error),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File(error) => error.fmt(formatter),
            Self::Secret(error) => error.fmt(formatter),
            Self::Environment(error) => error.fmt(formatter),
            Self::EncryptPassword { reason } => {
                write!(
                    formatter,
                    "A connection password could not be encrypted: {reason}"
                )
            }
            Self::Ssh(error) => error.fmt(formatter),
            Self::Managed => formatter.write_str(MANAGED_ERROR),
            Self::NotFound => {
                formatter.write_str("Connection not found. It may have been deleted.")
            }
            Self::Interrupted => {
                formatter.write_str("The connection store shut down before the change was saved.")
            }
            Self::Random(error) => write!(formatter, "could not generate random bytes: {error}"),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::File(error) => Some(error),
            Self::Secret(error) => Some(error),
            Self::Environment(error) => Some(error),
            Self::EncryptPassword { reason } => Some(reason),
            Self::Ssh(error) => Some(error),
            Self::Random(error) => Some(error),
            Self::Managed | Self::NotFound | Self::Interrupted => None,
        }
    }
}

impl From<FileError> for StoreError {
    fn from(error: FileError) -> Self {
        Self::File(error)
    }
}

impl From<SecretError> for StoreError {
    fn from(error: SecretError) -> Self {
        Self::Secret(error)
    }
}

impl From<MergeError<SecretError>> for StoreError {
    fn from(error: MergeError<SecretError>) -> Self {
        Self::Ssh(error)
    }
}

/// A connection reference that does not name exactly one connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReferenceError {
    /// No connection has this id or name.
    NotFound(String),
    /// More than one connection has this name.
    Ambiguous(String),
}

impl std::fmt::Display for ReferenceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(reference) => {
                write!(formatter, "No connection matches \"{reference}\".")
            }
            Self::Ambiguous(reference) => write!(
                formatter,
                "More than one connection is named \"{reference}\". Use its id instead."
            ),
        }
    }
}

impl std::error::Error for ReferenceError {}

/// Finds a connection by id, or else by exact name when only one connection has that name.
pub fn match_reference<'a>(
    connections: &'a [ConnectionConfig],
    reference: &str,
) -> Result<&'a ConnectionConfig, ReferenceError> {
    if let Some(connection) = connections
        .iter()
        .find(|connection| connection.id == reference)
    {
        return Ok(connection);
    }
    let mut named = connections
        .iter()
        .filter(|connection| connection.name == reference);
    match (named.next(), named.next()) {
        (Some(connection), None) => Ok(connection),
        (Some(_), Some(_)) => Err(ReferenceError::Ambiguous(reference.to_owned())),
        (None, _) => Err(ReferenceError::NotFound(reference.to_owned())),
    }
}

/// The saved connections of one data folder: `connections.json`, with the connections of
/// `powview.yaml`.
#[derive(Debug, Clone)]
pub struct ConnectionStore {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    settings: DataSettings,
    /// Held for every read and write of the connections, from the start of the operation until
    /// the file is written.
    lock: Arc<Mutex<()>>,
}

impl ConnectionStore {
    /// A store for the data folder in `settings`.
    pub fn new(settings: DataSettings) -> Self {
        Self {
            inner: Arc::new(Inner {
                settings,
                lock: Arc::new(Mutex::new(())),
            }),
        }
    }

    /// The settings of the data folder, for reading passwords and files next to the store.
    pub fn settings(&self) -> &DataSettings {
        &self.inner.settings
    }

    /// Every stored connection, newest use first.
    pub async fn list(&self) -> Result<Vec<ConnectionConfig>, StoreError> {
        self.run(list_connections).await
    }

    /// One stored connection by id.
    pub async fn get(&self, id: &str) -> Result<ConnectionConfig, StoreError> {
        let id = id.to_owned();
        self.run(move |settings| get_connection(settings, &id))
            .await
    }

    /// Adds a connection and returns it as stored.
    pub async fn create(&self, input: ConnectionInput) -> Result<ConnectionConfig, StoreError> {
        self.run(move |settings| create_connection(settings, input))
            .await
    }

    /// Replaces a connection and returns it as stored.
    ///
    /// `change` gets the connection as it is saved at that moment, under the lock, and returns
    /// the input to save. It runs once. When it fails, nothing is written.
    pub async fn update<E>(
        &self,
        id: &str,
        change: impl FnOnce(&ConnectionConfig) -> Result<ConnectionInput, E> + Send + 'static,
    ) -> Result<ConnectionConfig, E>
    where
        E: From<StoreError> + Send + 'static,
    {
        let id = id.to_owned();
        self.run(move |settings| update_connection(settings, &id, change))
            .await
    }

    /// Deletes a connection. An unknown id is not an error.
    pub async fn delete(&self, id: &str) -> Result<(), StoreError> {
        let id = id.to_owned();
        self.run(move |settings| delete_connection(settings, &id))
            .await
    }

    /// Sets the last-used time of a connection. An unknown id is not an error.
    pub async fn touch(&self, id: &str) -> Result<(), StoreError> {
        let id = id.to_owned();
        self.run(move |settings| touch_connection(settings, &id))
            .await
    }

    /// Stores the SSH host key that a sign-in to `server:port` learned, when the connection still
    /// uses that server and has no key yet. A connection that now names another server is left as
    /// it is, so a key learned from another server never reaches it.
    pub(crate) async fn remember_host_key(
        &self,
        id: &str,
        host: &str,
        port: u16,
        host_key: &str,
    ) -> Result<(), StoreError> {
        let id = id.to_owned();
        let host = host.to_owned();
        let host_key = host_key.to_owned();
        self.run(move |settings| remember_host_key(settings, &id, &host, port, &host_key))
            .await
    }

    /// Runs one operation on a blocking thread, under the lock.
    ///
    /// The lock is taken inside the blocking task, so it is held until the file is written even
    /// when the caller has stopped waiting. A task that was cancelled before it started wrote
    /// nothing.
    async fn run<T, E, F>(&self, work: F) -> Result<T, E>
    where
        F: FnOnce(&DataSettings) -> Result<T, E> + Send + 'static,
        T: Send + 'static,
        E: From<StoreError> + Send + 'static,
    {
        let inner = Arc::clone(&self.inner);
        match run_locked(Arc::clone(&self.inner.lock), move || work(&inner.settings)).await {
            Some(result) => result,
            None => Err(StoreError::Interrupted.into()),
        }
    }
}

/// The on-disk file. `version` is always written as 1 and never read.
#[derive(Debug, Serialize, Deserialize)]
struct StoreFile {
    #[serde(skip_deserializing, default = "store_version")]
    version: u8,
    #[serde(default)]
    connections: Vec<ConnectionConfig>,
}

/// The only `connections.json` version; it is always written.
const STORE_VERSION: u8 = 1;

fn store_version() -> u8 {
    STORE_VERSION
}

/// The password to connect with.
///
/// Managed connections read it from an environment variable at connect time,
/// so the secret never has to live in `powview.yaml` or `connections.json`.
/// A variable that is not valid Unicode is an error that names it. Stored
/// passwords are decrypted here. A stored value that is not encrypted is
/// refused (see [`secret::decrypt_secret`]).
pub(crate) fn resolve_password(
    settings: &DataSettings,
    connection: &ConnectionConfig,
) -> Result<Option<String>, StoreError> {
    resolve_password_with(settings, connection, config::env_value)
}

/// The public view of a connection, without passwords, password environment
/// variable names, or SSH secrets.
pub fn to_info(connection: &ConnectionConfig) -> ConnectionInfo {
    to_info_with_env(connection, config::env_value)
}

/// The connections file in the data folder.
pub(super) fn connections_file(context: &DataSettings) -> PathBuf {
    context.data_dir().join("connections.json")
}

/// Reads the connections and merges `powview.yaml` into them. The file is written only when the
/// merge changed something.
fn load(settings: &DataSettings) -> Result<Vec<ConnectionConfig>, StoreError> {
    let mut connections = read_store(settings)?;
    if managed::reconcile_file(settings, &mut connections)? {
        persist(settings, &connections)?;
    }
    Ok(connections)
}

fn read_store(settings: &DataSettings) -> Result<Vec<ConnectionConfig>, StoreError> {
    let file = connections_file(settings);
    match json_file::read_json_file::<StoreFile>(&file) {
        Ok(stored) => Ok(stored.connections),
        Err(FileError::Io { error, .. }) if error.kind() == std::io::ErrorKind::NotFound => {
            let connections = seed::seed_connections(settings)?;
            if !connections.is_empty() {
                persist(settings, &connections)?;
            }
            Ok(connections)
        }
        Err(error) => Err(error.into()),
    }
}

fn persist(settings: &DataSettings, connections: &[ConnectionConfig]) -> Result<(), StoreError> {
    json_file::write_json_file(
        &connections_file(settings),
        &StoreFile {
            version: STORE_VERSION,
            connections: connections.to_vec(),
        },
    )
    .map_err(StoreError::File)
}

pub(super) fn list_connections(
    settings: &DataSettings,
) -> Result<Vec<ConnectionConfig>, StoreError> {
    let mut connections = load(settings)?;
    connections.sort_by_key(|connection| std::cmp::Reverse(sort_key(connection)));
    Ok(connections)
}

/// The time that orders a connection: its last use, or its creation when it was never used.
fn sort_key(connection: &ConnectionConfig) -> Timestamp {
    connection.last_used_at.unwrap_or(connection.created_at)
}

pub(super) fn get_connection(
    settings: &DataSettings,
    id: &str,
) -> Result<ConnectionConfig, StoreError> {
    let connections = load(settings)?;
    connections
        .into_iter()
        .find(|connection| connection.id == id)
        .ok_or(StoreError::NotFound)
}

fn create_connection(
    settings: &DataSettings,
    input: ConnectionInput,
) -> Result<ConnectionConfig, StoreError> {
    let mut connections = load(settings)?;
    let id = new_id(|candidate: &str| {
        connections
            .iter()
            .any(|connection| connection.id == candidate)
    })
    .map_err(StoreError::Random)?;
    let (password, password_env) = merge_password(None, &input, |plain| encrypt(settings, plain))?;
    // The caller trims the name once. An empty name takes the user and host as its name.
    let name = if input.name.is_empty() {
        format!("{}@{}", input.user, input.host)
    } else {
        input.name
    };
    let ssh = ssh::merge_ssh_input(None, &input.ssh, |plain| encrypt(settings, plain))?;
    let connection = ConnectionConfig {
        id,
        name,
        color: input.color,
        host: input.host,
        port: input.port,
        database: input.database,
        user: input.user,
        password,
        password_env,
        ssl: input.ssl,
        read_only: input.read_only,
        production: input.production.unwrap_or(false),
        ai_access: input.ai_access.unwrap_or(AiAccess::Read),
        ssh,
        managed: false,
        created_at: Timestamp::now(),
        last_used_at: None,
    };
    connections.push(connection.clone());
    persist(settings, &connections)?;
    Ok(connection)
}

/// Replaces a connection. `change` builds the new input from the connection as it is saved,
/// under the lock. Its error is returned as it is, and nothing is written.
fn update_connection<E>(
    settings: &DataSettings,
    id: &str,
    change: impl FnOnce(&ConnectionConfig) -> Result<ConnectionInput, E>,
) -> Result<ConnectionConfig, E>
where
    E: From<StoreError>,
{
    let mut connections = load(settings)?;
    let index = connections
        .iter()
        .position(|connection| connection.id == id)
        .ok_or(StoreError::NotFound)?;
    let prev = connections[index].clone();
    if prev.managed {
        return Err(StoreError::Managed.into());
    }
    let input = change(&prev)?;
    let next = merge_update(settings, &prev, input)?;
    connections[index] = next.clone();
    persist(settings, &connections)?;
    Ok(next)
}

/// The password of a connection after an input, sealed with `seal`, and the variable that holds it.
/// `clear_password` removes both, a typed password replaces both, and any other input keeps the
/// saved ones.
pub(super) fn merge_password<E>(
    saved: Option<&ConnectionConfig>,
    input: &ConnectionInput,
    seal: impl Fn(&str) -> Result<String, E>,
) -> Result<(Option<String>, Option<String>), E> {
    if input.clear_password {
        return Ok((None, None));
    }
    if let Some(plain) = input.password.as_deref() {
        return Ok((Some(seal(plain)?), None));
    }
    Ok(saved.map_or((None, None), |saved| {
        (saved.password.clone(), saved.password_env.clone())
    }))
}

/// The connection that an update saves: the input over the saved one. Empty secrets keep the
/// stored ones.
fn merge_update(
    settings: &DataSettings,
    prev: &ConnectionConfig,
    input: ConnectionInput,
) -> Result<ConnectionConfig, StoreError> {
    let (password, password_env) =
        merge_password(Some(prev), &input, |plain| encrypt(settings, plain))?;
    let name = if input.name.is_empty() {
        prev.name.clone()
    } else {
        input.name
    };
    let ssh = ssh::merge_ssh_input(prev.ssh.as_ref(), &input.ssh, |plain| {
        encrypt(settings, plain)
    })?;
    Ok(ConnectionConfig {
        id: prev.id.clone(),
        name,
        color: input.color,
        host: input.host,
        port: input.port,
        database: input.database,
        user: input.user,
        password,
        password_env,
        ssl: input.ssl,
        read_only: input.read_only,
        production: input.production.unwrap_or(prev.production),
        ai_access: input.ai_access.unwrap_or(prev.ai_access),
        ssh,
        managed: prev.managed,
        created_at: prev.created_at,
        last_used_at: prev.last_used_at,
    })
}

/// Deletes a connection. A missing id is not an error.
fn delete_connection(settings: &DataSettings, id: &str) -> Result<(), StoreError> {
    let mut connections = load(settings)?;
    if connections
        .iter()
        .any(|connection| connection.id == id && connection.managed)
    {
        return Err(StoreError::Managed);
    }
    connections.retain(|connection| connection.id != id);
    persist(settings, &connections)
}

/// Saves the host key that a sign-in to `host:port` learned, on the connection `id`. Nothing is
/// written when the connection is gone, when it now names another SSH host or port, or when it has
/// a key already.
fn remember_host_key(
    settings: &DataSettings,
    id: &str,
    host: &str,
    port: u16,
    host_key: &str,
) -> Result<(), StoreError> {
    let mut connections = load(settings)?;
    let Some(ssh) = connections
        .iter_mut()
        .find(|connection| connection.id == id)
        .and_then(|connection| connection.ssh.as_mut())
    else {
        return Ok(());
    };
    if ssh.host != host || ssh.port != port {
        return Ok(());
    }
    if ssh
        .host_key
        .as_deref()
        .is_some_and(|host_key| !host_key.is_empty())
    {
        return Ok(());
    }
    ssh.host_key = Some(host_key.to_owned());
    persist(settings, &connections)
}

fn touch_connection(settings: &DataSettings, id: &str) -> Result<(), StoreError> {
    let mut connections = load(settings)?;
    let Some(connection) = connections
        .iter_mut()
        .find(|connection| connection.id == id)
    else {
        return Ok(());
    };
    connection.last_used_at = Some(Timestamp::now());
    persist(settings, &connections)
}

pub(super) fn resolve_password_with<E>(
    context: &DataSettings,
    connection: &ConnectionConfig,
    env: E,
) -> Result<Option<String>, StoreError>
where
    E: Fn(&str) -> Result<Option<String>, SettingError>,
{
    if let Some(name) = connection.password_env.as_deref() {
        return env(name).map_err(StoreError::Environment);
    }
    match connection.password.as_deref() {
        None => Ok(None),
        Some(stored) => Ok(Some(secret::decrypt_secret_with(
            stored,
            context.secret(),
            context.data_dir(),
        )?)),
    }
}

fn to_info_with_env<E>(connection: &ConnectionConfig, env: E) -> ConnectionInfo
where
    E: Fn(&str) -> Result<Option<String>, SettingError>,
{
    let has_password = match connection.password_env.as_deref() {
        Some(name) => config::env_is_set(&env(name)),
        None => connection.password.is_some(),
    };
    ConnectionInfo {
        id: connection.id.clone(),
        name: connection.name.clone(),
        color: connection.color,
        host: connection.host.clone(),
        port: connection.port,
        database: connection.database.clone(),
        user: connection.user.clone(),
        ssl: connection.ssl,
        read_only: connection.read_only,
        production: connection.production,
        ai_access: connection.ai_access,
        managed: connection.managed,
        created_at: connection.created_at,
        last_used_at: connection.last_used_at,
        has_password,
        ssh: connection.ssh.as_ref().map(|ssh| ssh::ssh_info(ssh, &env)),
    }
}

/// Encrypts a password that was read from `powview.yaml` or `POWVIEW_CONNECTIONS`. Such a text is
/// always plain, so a password that starts with `enc:v1:` is encrypted like any other. If that
/// fails, keeps the underlying reason in the message.
pub(super) fn seal_at_load(
    context: &DataSettings,
    plain: Option<&str>,
) -> Result<Option<String>, StoreError> {
    let Some(plain) = plain else {
        return Ok(None);
    };
    encrypt(context, plain)
        .map(Some)
        .map_err(|reason| StoreError::EncryptPassword { reason })
}

/// True when the stored value already holds this plain password (no need to
/// encrypt it again).
pub(super) fn same_secret(
    context: &DataSettings,
    stored: Option<&str>,
    plain: Option<&str>,
) -> bool {
    let (Some(stored), Some(plain)) = (stored, plain) else {
        return false;
    };
    if stored == plain {
        return true;
    }
    matches!(
        secret::decrypt_secret_with(stored, context.secret(), context.data_dir()),
        Ok(decrypted) if decrypted == plain
    )
}

pub(super) fn encrypt(context: &DataSettings, plain: &str) -> Result<String, SecretError> {
    secret::encrypt_secret_with(plain, context.secret(), context.data_dir())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::connections::secret::PREFIX as SECRET_PREFIX;
    use crate::connections::types::{ConnectionColor, SshAuth, SshInputUpdate, SslMode};
    use serde_json::{Value, json};

    /// Parses `connections.json` text the way [`read_store`] parses the file.
    fn parse_store_file(raw: &str, file: &str) -> Result<Vec<ConnectionConfig>, FileError> {
        json_file::parse_json::<StoreFile>(raw, file).map(|stored| stored.connections)
    }

    /// Updates a connection with an input that does not depend on the saved one.
    fn update_with(
        context: &DataSettings,
        id: &str,
        input: ConnectionInput,
    ) -> Result<ConnectionConfig, StoreError> {
        update_connection(context, id, |_| Ok::<_, StoreError>(input))
    }

    pub(in crate::connections) fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("powview-store-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    pub(in crate::connections) fn context(name: &str) -> DataSettings {
        DataSettings::in_dir(scratch(name)).with_secret(Some("0123456789abcdef".to_owned()))
    }

    pub(in crate::connections) fn cleanup(context: &DataSettings) {
        std::fs::remove_dir_all(context.data_dir()).expect("cleanup");
    }

    pub(in crate::connections) fn write_store(context: &DataSettings, value: &Value) {
        std::fs::write(
            connections_file(context),
            serde_json::to_string_pretty(value).expect("json"),
        )
        .expect("write store");
    }

    pub(in crate::connections) fn saved_connection() -> Value {
        json!({
            "version": 1,
            "connections": [
                {
                    "id": "saved1",
                    "name": "Saved",
                    "color": "blue",
                    "host": "db.invalid",
                    "port": 1,
                    "database": "d",
                    "user": "u",
                    "ssl": "disable",
                    "readOnly": false,
                    "production": false,
                    "aiAccess": "read",
                    "createdAt": "2024-01-01T00:00:00.000Z"
                }
            ]
        })
    }

    pub(in crate::connections) fn input(name: &str) -> ConnectionInput {
        ConnectionInput {
            name: name.to_owned(),
            color: ConnectionColor::Blue,
            host: "127.0.0.1".to_owned(),
            port: 1,
            database: "d".to_owned(),
            user: "u".to_owned(),
            password: None,
            clear_password: false,
            ssl: SslMode::Disable,
            read_only: false,
            ai_access: Some(AiAccess::Write),
            production: None,
            ssh: SshInputUpdate::Keep,
        }
    }

    fn ssh_input(password: &str) -> SshInputUpdate {
        SshInputUpdate::Set(crate::connections::types::SshInput {
            host: "bastion.example.com".to_owned(),
            port: 22,
            user: "deploy".to_owned(),
            auth: SshAuth::Password,
            password: Some(password.to_owned()),
            private_key: None,
            passphrase: None,
            clear_password: false,
            clear_key: false,
        })
    }

    #[test]
    fn parse_store_file_accepts_the_stored_shape_and_drops_unknown_keys() {
        let raw = r#"{
            "version": 2,
            "unknown": true,
            "connections": [{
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
                "unknownConnectionKey": "gone",
                "ssh": {
                    "host": "b",
                    "port": 22,
                    "user": "u",
                    "auth": "password",
                    "password": "enc:v1:x:y",
                    "unknownSshKey": true
                }
            }]
        }"#;
        let connections = parse_store_file(raw, "/data/connections.json").expect("parses");
        assert_eq!(connections.len(), 1);
        let written = serde_json::to_string(&connections[0]).expect("serializes");
        assert!(!written.contains("unknownConnectionKey"));
        assert!(!written.contains("unknownSshKey"));
        assert!(!connections[0].managed);
    }

    #[test]
    fn a_current_connections_file_loads_every_field() {
        let raw = r#"{
            "version": 1,
            "connections": [{
                "id": "prod",
                "name": "Production",
                "color": "rose",
                "host": "db.internal",
                "port": 5432,
                "database": "app",
                "user": "app",
                "password": "enc:v1:AAAA:BBBB",
                "passwordEnv": "POWVIEW_PROD_PW",
                "ssl": "verify-full",
                "readOnly": true,
                "production": true,
                "aiAccess": "write",
                "ssh": {
                    "host": "bastion",
                    "port": 22,
                    "user": "jump",
                    "auth": "key",
                    "privateKey": "enc:v1:CCCC:DDDD",
                    "hostKey": "SHA256:abc"
                },
                "managed": false,
                "createdAt": "2025-01-01T00:00:00.000Z",
                "lastUsedAt": "2025-02-01T00:00:00.000Z"
            }]
        }"#;
        let connections = parse_store_file(raw, "/data/connections.json").expect("loads");
        let connection = &connections[0];
        assert_eq!(connection.id, "prod");
        assert_eq!(connection.color, ConnectionColor::Rose);
        assert_eq!(connection.ssl, SslMode::VerifyFull);
        assert!(connection.production);
        assert_eq!(connection.ai_access, AiAccess::Write);
        assert!(!connection.managed);
        assert_eq!(
            connection.last_used_at,
            Some("2025-02-01T00:00:00.000Z".parse().expect("a time"))
        );
        let ssh = connection.ssh.as_ref().expect("ssh");
        assert_eq!(ssh.host, "bastion");
        assert_eq!(ssh.auth, SshAuth::Key);
        assert_eq!(ssh.host_key.as_deref(), Some("SHA256:abc"));
    }

    #[test]
    fn parse_store_file_errors_name_the_file_and_field_without_quoting_secrets() {
        let error = parse_store_file(
            r#"{"connections":[{"id":"x","password":"hunter2-secret",}]"#,
            "/data/connections.json",
        )
        .expect_err("broken JSON");
        assert_eq!(
            error.to_string(),
            "/data/connections.json is not valid: the file is not valid JSON. Fix the file, or restore it from a backup."
        );
        assert!(!error.to_string().contains("hunter2"));

        let error = parse_store_file(
            r#"{"connections":[{"id":"a","port":"abc"}]}"#,
            "/data/connections.json",
        )
        .expect_err("corrupt port");
        assert!(matches!(error, FileError::Invalid { .. }), "{error}");
        assert!(
            error
                .to_string()
                .contains("connections.0.port: invalid value, expected u16"),
            "{error}"
        );
        assert!(
            error
                .to_string()
                .starts_with("/data/connections.json is not valid: "),
            "{error}"
        );

        let missing = r#"{
            "connections": [{
                "id": "prod",
                "name": "Production",
                "color": "rose",
                "host": "db.internal",
                "port": 5432,
                "database": "app",
                "user": "app",
                "ssl": "verify-full",
                "readOnly": true,
                "production": true,
                "createdAt": "2025-01-01T00:00:00.000Z"
            }]
        }"#;
        let error =
            parse_store_file(missing, "/data/connections.json").expect_err("missing aiAccess");
        assert_eq!(
            error.to_string(),
            "/data/connections.json is not valid: connections.0: missing field `aiAccess`. Fix the file, or restore it from a backup."
        );

        let odd = missing.replace(
            r#""createdAt": "2025-01-01T00:00:00.000Z""#,
            r#""aiAccess": "maybe", "createdAt": "2025-01-01T00:00:00.000Z""#,
        );
        let error = parse_store_file(&odd, "/data/connections.json").expect_err("odd aiAccess");
        assert_eq!(
            error.to_string(),
            "/data/connections.json is not valid: connections.0.aiAccess: invalid value, expected one of `off`, `read`, `write`. Fix the file, or restore it from a backup."
        );
        assert!(!error.to_string().contains("maybe"), "{error}");
    }

    #[test]
    fn empty_connections_file_shape() {
        assert!(
            parse_store_file("{}", "connections.json")
                .expect("defaults")
                .is_empty()
        );
        assert!(
            parse_store_file(r#"{"connections":[]}"#, "connections.json")
                .expect("empty")
                .is_empty()
        );
        assert!(
            parse_store_file(r#"{"connections":null}"#, "connections.json").is_err(),
            "null is not an array"
        );
    }

    #[test]
    fn managed_connections_load_and_are_protected() {
        let context = context("managed");
        write_store(&context, &saved_connection());
        std::fs::write(
            context.config_file(),
            "connections:\n  - id: prod\n    url: postgres://app@db.invalid/app\n    password_env: POWVIEW_TEST_PROD_PASSWORD\n    read_only: true\n",
        )
        .expect("config");

        let all = list_connections(&context).expect("list");
        let prod = all.iter().find(|c| c.id == "prod").expect("managed");
        assert!(prod.managed);
        assert!(prod.read_only);
        assert_eq!(prod.ai_access, AiAccess::Read);
        assert_eq!(
            all.iter().find(|c| c.id == "saved1").map(|c| c.ai_access),
            Some(AiAccess::Read)
        );

        let info = to_info_with_env(prod, |name| {
            Ok((name == "POWVIEW_TEST_PROD_PASSWORD").then(|| "from-env".to_owned()))
        });
        assert!(info.managed);
        assert!(info.has_password);
        let text = serde_json::to_string(&info).expect("serializes");
        assert!(!text.contains("passwordEnv"), "{text}");
        assert!(!text.contains("from-env"), "{text}");
        assert_eq!(
            resolve_password_with(&context, prod, |name| {
                Ok((name == "POWVIEW_TEST_PROD_PASSWORD").then(|| "from-env".to_owned()))
            })
            .expect("resolves"),
            Some("from-env".to_owned())
        );
        let on_disk =
            std::fs::read_to_string(connections_file(&context)).expect("read connections");
        assert!(!on_disk.contains("from-env"));

        let error = update_with(&context, "prod", input("X")).expect_err("managed edit");
        assert_eq!(error.to_string(), MANAGED_ERROR);
        let error = delete_connection(&context, "prod").expect_err("managed delete");
        assert_eq!(error.to_string(), MANAGED_ERROR);
        cleanup(&context);
    }

    #[test]
    fn create_update_defaults_and_password_handling() {
        let context = context("crud");
        let created = create_connection(
            &context,
            ConnectionInput {
                ai_access: None,
                ..input("Scratch")
            },
        )
        .expect("create");
        assert_eq!(created.ai_access, AiAccess::Read);
        assert!(!created.production);
        assert_eq!(created.id.len(), 8);
        assert!(!to_info(&created).production);

        let marked = update_with(
            &context,
            &created.id,
            ConnectionInput {
                production: Some(true),
                ..input("Scratch")
            },
        )
        .expect("update");
        assert!(marked.production);
        let kept = update_with(
            &context,
            &created.id,
            ConnectionInput {
                production: None,
                ..input("Scratch")
            },
        )
        .expect("update");
        assert!(kept.production, "absent production keeps the stored value");
        let unmarked = update_with(
            &context,
            &created.id,
            ConnectionInput {
                production: Some(false),
                ..input("Scratch")
            },
        )
        .expect("update");
        assert!(!unmarked.production);

        let with_password = update_with(
            &context,
            &created.id,
            ConnectionInput {
                password: Some("fresh-secret".to_owned()),
                ..input("Scratch")
            },
        )
        .expect("update");
        let stored = with_password.password.clone().expect("stored password");
        assert!(stored.starts_with(SECRET_PREFIX));
        let on_disk =
            std::fs::read_to_string(connections_file(&context)).expect("read connections");
        assert!(!on_disk.contains("fresh-secret"));
        assert_eq!(
            resolve_password_with(&context, &with_password, |_| Ok(None)).expect("resolves"),
            Some("fresh-secret".to_owned())
        );
        let kept = update_with(
            &context,
            &created.id,
            ConnectionInput {
                password: None,
                ..input("Scratch")
            },
        )
        .expect("update");
        assert_eq!(kept.password, Some(stored));
        assert_eq!(
            resolve_password_with(&context, &kept, |_| Ok(None)).expect("resolves"),
            Some("fresh-secret".to_owned())
        );
        let cleared = update_with(
            &context,
            &created.id,
            ConnectionInput {
                clear_password: true,
                ..input("Scratch")
            },
        )
        .expect("update");
        assert_eq!(cleared.password, None);

        let missing = update_with(&context, "nope", input("Nope")).expect_err("missing");
        assert_eq!(
            missing.to_string(),
            "Connection not found. It may have been deleted."
        );
        let missing = get_connection(&context, "nope").expect_err("missing");
        assert_eq!(
            missing.to_string(),
            "Connection not found. It may have been deleted."
        );
        delete_connection(&context, &created.id).expect("delete");
        assert!(list_connections(&context).expect("list").is_empty());
        cleanup(&context);
    }

    #[test]
    fn saved_connections_can_be_edited() {
        let context = context("saved-edit");
        write_store(&context, &saved_connection());
        let updated = update_with(
            &context,
            "saved1",
            ConnectionInput {
                ai_access: Some(AiAccess::Off),
                ..input("Saved")
            },
        )
        .expect("update");
        assert_eq!(updated.ai_access, AiAccess::Off);
        assert_eq!(
            updated.created_at,
            "2024-01-01T00:00:00.000Z".parse().expect("a time")
        );
        cleanup(&context);
    }

    #[test]
    fn timestamps_use_iso_8601_with_milliseconds() {
        let stamp = Timestamp::now().to_string();
        assert_eq!(stamp.len(), 24, "{stamp}");
        let bytes = stamp.as_bytes();
        assert_eq!(&stamp[4..5], "-");
        assert_eq!(&stamp[7..8], "-");
        assert_eq!(&stamp[10..11], "T");
        assert_eq!(&stamp[13..14], ":");
        assert_eq!(&stamp[16..17], ":");
        assert_eq!(&stamp[19..20], ".");
        assert_eq!(&stamp[23..24], "Z");
        assert!(
            bytes[..4].iter().all(u8::is_ascii_digit)
                && bytes[5..7].iter().all(u8::is_ascii_digit)
                && bytes[8..10].iter().all(u8::is_ascii_digit)
                && bytes[11..13].iter().all(u8::is_ascii_digit)
                && bytes[14..16].iter().all(u8::is_ascii_digit)
                && bytes[17..19].iter().all(u8::is_ascii_digit)
                && bytes[20..23].iter().all(u8::is_ascii_digit)
        );
    }

    #[test]
    fn list_orders_by_last_use_then_creation() {
        let context = context("sort");
        write_store(
            &context,
            &json!({
                "version": 1,
                "connections": [
                    {
                        "id": "old",
                        "name": "Old",
                        "color": "blue",
                        "host": "h",
                        "port": 1,
                        "database": "d",
                        "user": "u",
                        "ssl": "disable",
                        "readOnly": false,
                        "production": false,
                        "aiAccess": "read",
                        "createdAt": "2024-01-01T00:00:00.000Z"
                    },
                    {
                        "id": "newer",
                        "name": "Newer",
                        "color": "blue",
                        "host": "h",
                        "port": 1,
                        "database": "d",
                        "user": "u",
                        "ssl": "disable",
                        "readOnly": false,
                        "production": false,
                        "aiAccess": "read",
                        "createdAt": "2024-03-01T00:00:00.000Z"
                    },
                    {
                        "id": "used",
                        "name": "Used",
                        "color": "blue",
                        "host": "h",
                        "port": 1,
                        "database": "d",
                        "user": "u",
                        "ssl": "disable",
                        "readOnly": false,
                        "production": false,
                        "aiAccess": "read",
                        "createdAt": "2024-02-01T00:00:00.000Z",
                        "lastUsedAt": "2024-04-01T00:00:00.000Z"
                    }
                ]
            }),
        );
        let ids: Vec<String> = list_connections(&context)
            .expect("list")
            .into_iter()
            .map(|connection| connection.id)
            .collect();
        assert_eq!(ids, vec!["used", "newer", "old"]);
        cleanup(&context);
    }

    #[test]
    fn seed_connections_are_encrypted_and_load_again() {
        let context = context("seed").with_connections_seed(Some(
            "Shop=postgresql://app:s3cret@db.invalid:5432/shop".to_owned(),
        ));
        let first = list_connections(&context).expect("seed");
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].name, "Shop");
        assert!(!first[0].production);
        assert_eq!(first[0].ai_access, AiAccess::Read);
        let stored = first[0].password.clone().expect("password");
        assert!(stored.starts_with(SECRET_PREFIX));
        assert_eq!(
            resolve_password_with(&context, &first[0], |_| Ok(None)).expect("resolves"),
            Some("s3cret".to_owned())
        );

        let restarted = context.clone().with_connections_seed(None);
        let loaded = list_connections(&restarted).expect("restart");
        assert_eq!(loaded[0].id, first[0].id);
        assert_eq!(loaded[0].name, "Shop");
        cleanup(&context);
    }

    #[test]
    fn invalid_seed_entries_are_ignored_without_writing_a_file() {
        let context = context("invalid-seed")
            .with_connections_seed(Some("postgres://app:s3cret/pw@db:notaport/app".to_owned()));
        assert!(list_connections(&context).expect("list").is_empty());
        assert!(!connections_file(&context).exists());
        cleanup(&context);
    }

    #[test]
    fn a_failed_write_does_not_block_later_writes() {
        let context = context("failed-write");
        let blocker = context.data_dir().join("blocker-file");
        std::fs::write(&blocker, "not a directory").expect("blocker");
        let broken = DataSettings::in_dir(blocker.join("sub"))
            .with_secret(Some("0123456789abcdef".to_owned()));
        create_connection(&broken, input("Lost")).expect_err("write fails");

        let saved = create_connection(&context, input("Saved after failure")).expect("create");
        let on_disk: Value = serde_json::from_str(
            &std::fs::read_to_string(connections_file(&context)).expect("read"),
        )
        .expect("json");
        assert!(
            on_disk["connections"]
                .as_array()
                .expect("array")
                .iter()
                .any(|connection| connection["id"] == saved.id)
        );
        cleanup(&context);
    }

    #[test]
    fn remember_host_key_stores_only_the_first_and_touch_updates_last_used() {
        let context = context("ssh");
        let created = create_connection(
            &context,
            ConnectionInput {
                ssh: ssh_input("ssh-pw-123456"),
                ..input("Behind bastion")
            },
        )
        .expect("create");
        assert!(
            created
                .ssh
                .as_ref()
                .and_then(|ssh| ssh.password.as_deref())
                .is_some_and(|password| password.starts_with(SECRET_PREFIX))
        );
        let info = to_info_with_env(&created, |_| Ok(None));
        assert_eq!(
            info.ssh.expect("ssh info"),
            crate::connections::types::SshInfo {
                host: "bastion.example.com".to_owned(),
                port: 22,
                user: "deploy".to_owned(),
                auth: SshAuth::Password,
                has_password: true,
                has_key: false,
                host_key: None,
            }
        );
        remember_host_key(
            &context,
            &created.id,
            "bastion.example.com",
            22,
            "SHA256:first",
        )
        .expect("remember");
        remember_host_key(
            &context,
            &created.id,
            "bastion.example.com",
            22,
            "SHA256:second",
        )
        .expect("remember");
        let saved = get_connection(&context, &created.id).expect("get");
        assert_eq!(
            saved.ssh.as_ref().and_then(|ssh| ssh.host_key.as_deref()),
            Some("SHA256:first")
        );
        let previous = saved.last_used_at;
        touch_connection(&context, &created.id).expect("touch");
        let touched = get_connection(&context, &created.id).expect("get");
        assert!(touched.last_used_at.is_some());
        assert_ne!(touched.last_used_at, previous);

        let without_ssh = create_connection(&context, input("No ssh")).expect("create");
        remember_host_key(&context, &without_ssh.id, "127.0.0.1", 1, "SHA256:nope")
            .expect("remember");
        assert!(
            get_connection(&context, &without_ssh.id)
                .expect("get")
                .ssh
                .is_none()
        );
        cleanup(&context);
    }

    #[test]
    fn resolve_password_refuses_clear_text_and_prefers_the_environment() {
        let context = context("resolve");
        let mut connection = create_connection(
            &context,
            ConnectionInput {
                password: Some("s3cret".to_owned()),
                ..input("Resolve")
            },
        )
        .expect("create");
        assert_eq!(
            resolve_password_with(&context, &connection, |_| Ok(None)).expect("resolves"),
            Some("s3cret".to_owned())
        );

        connection.password = Some("plain-text".to_owned());
        let error =
            resolve_password_with(&context, &connection, |_| Ok(None)).expect_err("refused");
        assert_eq!(
            error.to_string(),
            "A stored secret is not encrypted. Save it again."
        );

        connection.password_env = Some("SHOP_PASSWORD".to_owned());
        assert_eq!(
            resolve_password_with(&context, &connection, |name| {
                Ok((name == "SHOP_PASSWORD").then(|| "from-env".to_owned()))
            })
            .expect("env"),
            Some("from-env".to_owned())
        );
        // `config::env_value` reads an empty variable as unset, so an empty
        // password is no password at all.
        assert_eq!(
            resolve_password_with(&context, &connection, |_| Ok(None)).expect("unset env"),
            None
        );
        cleanup(&context);
    }

    #[test]
    fn empty_stored_secrets_are_read_as_not_sent() {
        let context = context("empty-stored");
        write_store(
            &context,
            &json!({
                "version": 1,
                "connections": [{
                    "id": "a",
                    "name": "A",
                    "color": "blue",
                    "host": "h",
                    "port": 1,
                    "database": "d",
                    "user": "u",
                    "password": "",
                    "passwordEnv": "",
                    "ssl": "disable",
                    "readOnly": false,
                    "production": false,
                    "aiAccess": "read",
                    "ssh": {
                        "host": "b",
                        "port": 22,
                        "user": "u",
                        "auth": "key",
                        "password": "",
                        "privateKey": "",
                        "passphrase": "",
                        "passwordEnv": "",
                        "privateKeyEnv": "",
                        "privateKeyFile": "",
                        "passphraseEnv": ""
                    },
                    "createdAt": "2024-01-01T00:00:00.000Z"
                }]
            }),
        );
        let connection = get_connection(&context, "a").expect("loads");
        assert_eq!(connection.password, None);
        assert_eq!(connection.password_env, None);
        let ssh = connection.ssh.as_ref().expect("ssh");
        assert_eq!(ssh.password, None);
        assert_eq!(ssh.private_key, None);
        assert_eq!(ssh.passphrase, None);
        assert_eq!(ssh.password_env, None);
        assert_eq!(ssh.private_key_env, None);
        assert_eq!(ssh.private_key_file, None);
        assert_eq!(ssh.passphrase_env, None);
        assert!(!to_info_with_env(&connection, |_| Ok(None)).has_password);
        assert_eq!(
            resolve_password_with(&context, &connection, |_| Ok(None)).expect("resolves"),
            None
        );
        cleanup(&context);
    }

    #[test]
    fn a_stored_secret_of_spaces_is_a_secret_that_is_refused_when_not_encrypted() {
        let context = context("spaces-stored");
        write_store(
            &context,
            &json!({
                "version": 1,
                "connections": [{
                    "id": "a",
                    "name": "A",
                    "color": "blue",
                    "host": "h",
                    "port": 1,
                    "database": "d",
                    "user": "u",
                    "password": " ",
                    "ssl": "disable",
                    "readOnly": false,
                    "production": false,
                    "aiAccess": "read",
                    "createdAt": "2024-01-01T00:00:00.000Z"
                }]
            }),
        );
        let connection = get_connection(&context, "a").expect("loads");
        assert_eq!(connection.password.as_deref(), Some(" "));
        assert!(to_info_with_env(&connection, |_| Ok(None)).has_password);
        let error =
            resolve_password_with(&context, &connection, |_| Ok(None)).expect_err("refused");
        assert_eq!(
            error.to_string(),
            "A stored secret is not encrypted. Save it again."
        );
        cleanup(&context);
    }

    #[test]
    fn a_seeded_password_of_spaces_is_sealed_as_a_password() {
        let context = context("seed-spaces").with_connections_seed(Some(
            "Shop=postgresql://app:%20@db.invalid:5432/shop".to_owned(),
        ));
        let seeded = list_connections(&context).expect("seed");
        assert_eq!(seeded.len(), 1);
        assert_eq!(
            resolve_password_with(&context, &seeded[0], |_| Ok(None)).expect("resolves"),
            Some(" ".to_owned())
        );
        cleanup(&context);
    }

    #[cfg(unix)]
    #[test]
    fn a_password_variable_that_is_not_unicode_is_refused_and_named() {
        use std::os::unix::ffi::OsStringExt;
        const NAME: &str = "SHOP_PASSWORD";
        let env = |name: &str| {
            let raw = std::ffi::OsString::from_vec(b"s3cret\xff".to_vec());
            config::text_value(name, (name == NAME).then_some(raw))
        };
        let context = context("password-not-unicode");
        let mut connection = create_connection(&context, input("Env password")).expect("create");
        connection.password_env = Some(NAME.to_owned());
        let error =
            resolve_password_with(&context, &connection, env).expect_err("not Unicode is refused");
        assert!(error.to_string().contains(NAME), "{error}");
        // The variable is set, so the list still says there is a password.
        assert!(to_info_with_env(&connection, env).has_password);
        cleanup(&context);
    }

    /// The input of an update that keeps everything of `saved` and appends `suffix` to the name.
    fn appended(saved: &ConnectionConfig, suffix: &str) -> ConnectionInput {
        ConnectionInput {
            name: format!("{}{suffix}", saved.name),
            color: saved.color,
            host: saved.host.clone(),
            port: saved.port,
            database: saved.database.clone(),
            user: saved.user.clone(),
            password: None,
            clear_password: false,
            ssl: saved.ssl,
            read_only: saved.read_only,
            ai_access: Some(saved.ai_access),
            production: Some(saved.production),
            ssh: SshInputUpdate::Keep,
        }
    }

    #[tokio::test]
    async fn concurrent_creates_touches_and_lists_lose_nothing() {
        let context = context("concurrent");
        let store = ConnectionStore::new(context.clone());

        let mut tasks = tokio::task::JoinSet::new();
        for index in 0..20 {
            let creator = store.clone();
            tasks.spawn(async move {
                creator
                    .create(input(&format!("Created {index}")))
                    .await
                    .map(|connection| connection.id)
            });
            let lister = store.clone();
            tasks.spawn(async move { lister.list().await.map(|_| String::new()) });
        }
        let mut ids = Vec::new();
        while let Some(result) = tasks.join_next().await {
            let id = result.expect("task joins").expect("store call succeeds");
            if !id.is_empty() {
                ids.push(id);
            }
        }
        assert_eq!(ids.len(), 20);
        assert_eq!(store.list().await.expect("list").len(), 20);

        let mut tasks = tokio::task::JoinSet::new();
        for id in ids.clone() {
            let toucher = store.clone();
            tasks.spawn(async move { toucher.touch(&id).await });
            let lister = store.clone();
            tasks.spawn(async move { lister.list().await.map(|_| ()) });
        }
        while let Some(result) = tasks.join_next().await {
            result.expect("task joins").expect("store call succeeds");
        }
        let all = store.list().await.expect("list");
        assert_eq!(all.len(), 20, "no connection was lost");
        assert!(
            all.iter()
                .all(|connection| connection.last_used_at.is_some()),
            "every touch was saved"
        );
        cleanup(&context);
    }

    #[tokio::test]
    async fn a_dropped_update_still_writes_and_the_next_one_sees_it() {
        use std::future::Future;
        use std::task::Poll;

        let context = context("dropped-update");
        let store = ConnectionStore::new(context.clone());
        let created = store.create(input("First")).await.expect("create");

        // The closure reports that it ran. The caller drops the update right after its first
        // poll, so the write must happen without anyone waiting for it.
        let (ran_sender, ran_receiver) = tokio::sync::oneshot::channel();
        let mut first = Box::pin(store.update(&created.id, move |saved| {
            let _ = ran_sender.send(());
            Ok::<_, StoreError>(appended(saved, " dropped"))
        }));
        std::future::poll_fn(|cx| {
            let _ = first.as_mut().poll(cx);
            Poll::Ready(())
        })
        .await;
        drop(first);
        ran_receiver
            .await
            .expect("the change ran after the caller left");

        let next = store
            .update(&created.id, |saved| {
                assert_eq!(
                    saved.name, "First dropped",
                    "the next update sees the write"
                );
                Ok::<_, StoreError>(appended(saved, " next"))
            })
            .await
            .expect("second update");
        assert_eq!(next.name, "First dropped next");
        assert_eq!(
            store.get(&created.id).await.expect("get").name,
            "First dropped next"
        );
        cleanup(&context);
    }

    #[tokio::test]
    async fn updates_at_the_same_time_keep_both_changes() {
        let context = context("two-updates");
        let store = ConnectionStore::new(context.clone());
        let created = store.create(input("Base")).await.expect("create");

        let first = {
            let store = store.clone();
            let id = created.id.clone();
            tokio::spawn(async move {
                store
                    .update(&id, |saved| Ok::<_, StoreError>(appended(saved, " a")))
                    .await
            })
        };
        let second = {
            let store = store.clone();
            let id = created.id.clone();
            tokio::spawn(async move {
                store
                    .update(&id, |saved| Ok::<_, StoreError>(appended(saved, " b")))
                    .await
            })
        };
        first.await.expect("joins").expect("first update");
        second.await.expect("joins").expect("second update");

        let name = store.get(&created.id).await.expect("get").name;
        assert!(name.contains(" a") && name.contains(" b"), "{name}");
        assert_eq!(
            name.len(),
            "Base a b".len(),
            "each change applied once: {name}"
        );
        cleanup(&context);
    }

    #[tokio::test]
    async fn a_failing_change_writes_nothing() {
        let context = context("failing-change");
        let store = ConnectionStore::new(context.clone());
        let created = store.create(input("Kept")).await.expect("create");
        let before = std::fs::read_to_string(connections_file(&context)).expect("read");

        let error = store
            .update(&created.id, |_| {
                Err::<ConnectionInput, StoreError>(StoreError::NotFound)
            })
            .await
            .expect_err("the change refuses");
        assert_eq!(
            error.to_string(),
            "Connection not found. It may have been deleted."
        );
        let after = std::fs::read_to_string(connections_file(&context)).expect("read");
        assert_eq!(before, after, "nothing was written");
        cleanup(&context);
    }

    #[test]
    fn match_reference_prefers_ids_and_refuses_ambiguous_names() {
        let context = context("reference");
        let mut first = saved_connection_config("a1", "Same");
        let mut second = saved_connection_config("b2", "Same");
        let third = saved_connection_config("same", "Other");
        first.last_used_at = None;
        second.last_used_at = None;
        let connections = vec![first, second, third];

        // An id wins even when another connection has that name.
        assert_eq!(
            match_reference(&connections, "same").expect("by id").name,
            "Other"
        );
        assert_eq!(
            match_reference(&connections, "b2").expect("by id").name,
            "Same"
        );
        assert_eq!(
            match_reference(&connections[..1], "Same")
                .expect("by name")
                .id,
            "a1"
        );
        assert_eq!(
            match_reference(&connections, "Same").expect_err("two named Same"),
            ReferenceError::Ambiguous("Same".to_owned())
        );
        assert_eq!(
            match_reference(&connections, "nope").expect_err("missing"),
            ReferenceError::NotFound("nope".to_owned())
        );
        cleanup(&context);
    }

    fn saved_connection_config(id: &str, name: &str) -> ConnectionConfig {
        ConnectionConfig {
            id: id.to_owned(),
            name: name.to_owned(),
            color: ConnectionColor::Blue,
            host: "db.invalid".to_owned(),
            port: 5432,
            database: "d".to_owned(),
            user: "u".to_owned(),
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
        }
    }

    /// The `powview.yaml` of one managed connection, with an SSH block on `host`. `host_key` adds a
    /// `host_key` line when given.
    fn managed_yaml(host: &str, host_key: Option<&str>) -> String {
        let host_key = host_key
            .map(|key| format!("      host_key: {key}\n"))
            .unwrap_or_default();
        format!(
            "connections:\n  - id: prod\n    url: postgres://app@db.invalid:5432/app\n    ssh:\n      host: {host}\n      port: 22\n      user: deploy\n      password_env: POWVIEW_TEST_SSH_PASSWORD\n{host_key}"
        )
    }

    fn learned_key(connection: &ConnectionConfig) -> Option<&str> {
        connection
            .ssh
            .as_ref()
            .and_then(|ssh| ssh.host_key.as_deref())
    }

    #[tokio::test]
    async fn a_learned_host_key_of_a_managed_connection_survives_a_restart() {
        let context = context("managed-host-key");
        std::fs::write(
            context.config_file(),
            managed_yaml("bastion.example.com", None),
        )
        .expect("config");
        let store = ConnectionStore::new(context.clone());
        let loaded = store.get("prod").await.expect("loads");
        assert_eq!(learned_key(&loaded), None);
        store
            .remember_host_key("prod", "bastion.example.com", 22, "SHA256:learned")
            .await
            .expect("remember");
        // A new store on the same folder reads the file and the saved key.
        let reopened = ConnectionStore::new(context.clone());
        let again = reopened.get("prod").await.expect("loads again");
        assert_eq!(learned_key(&again), Some("SHA256:learned"));
        cleanup(&context);
    }

    #[tokio::test]
    async fn a_managed_connection_that_names_another_ssh_host_drops_the_learned_key() {
        let context = context("managed-host-moved");
        std::fs::write(
            context.config_file(),
            managed_yaml("bastion.example.com", None),
        )
        .expect("config");
        let store = ConnectionStore::new(context.clone());
        store.get("prod").await.expect("loads");
        store
            .remember_host_key("prod", "bastion.example.com", 22, "SHA256:learned")
            .await
            .expect("remember");
        std::fs::write(
            context.config_file(),
            managed_yaml("other.example.com", None),
        )
        .expect("config");
        let moved = store.get("prod").await.expect("loads");
        assert_eq!(
            moved.ssh.as_ref().map(|ssh| ssh.host.as_str()),
            Some("other.example.com")
        );
        assert_eq!(learned_key(&moved), None);
        cleanup(&context);
    }

    #[tokio::test]
    async fn a_host_key_in_powview_yaml_wins_over_the_learned_one() {
        let context = context("managed-host-key-in-file");
        std::fs::write(
            context.config_file(),
            managed_yaml("bastion.example.com", None),
        )
        .expect("config");
        let store = ConnectionStore::new(context.clone());
        store.get("prod").await.expect("loads");
        store
            .remember_host_key("prod", "bastion.example.com", 22, "SHA256:learned")
            .await
            .expect("remember");
        std::fs::write(
            context.config_file(),
            managed_yaml("bastion.example.com", Some("SHA256:fromfile")),
        )
        .expect("config");
        let pinned = store.get("prod").await.expect("loads");
        assert_eq!(learned_key(&pinned), Some("SHA256:fromfile"));
        cleanup(&context);
    }

    #[test]
    fn a_host_key_learned_for_another_server_is_not_saved() {
        let context = context("host-key-other-server");
        let created = create_connection(
            &context,
            ConnectionInput {
                ssh: ssh_input("ssh-pw-123456"),
                ..input("Behind bastion")
            },
        )
        .expect("create");
        // The SSH host or port changed while the sign-in ran, so the key belongs to another server.
        remember_host_key(
            &context,
            &created.id,
            "elsewhere.example.com",
            22,
            "SHA256:old",
        )
        .expect("remember");
        remember_host_key(
            &context,
            &created.id,
            "bastion.example.com",
            2222,
            "SHA256:old",
        )
        .expect("remember");
        let saved = get_connection(&context, &created.id).expect("get");
        assert_eq!(learned_key(&saved), None);
        cleanup(&context);
    }

    #[test]
    fn a_password_that_starts_with_the_prefix_is_sealed_as_plain_text() {
        let context = context("prefix-password");
        std::fs::write(
            context.config_file(),
            "connections:\n  - id: prod\n    url: postgres://app:enc:v1:secret@db.invalid:5432/app\n",
        )
        .expect("config");
        let loaded = get_connection(&context, "prod").expect("load");
        assert_eq!(
            resolve_password_with(&context, &loaded, |_| Ok(None)).expect("resolves"),
            Some("enc:v1:secret".to_owned())
        );
        cleanup(&context);
    }

    #[test]
    fn a_seeded_password_that_starts_with_the_prefix_is_sealed_as_plain_text() {
        let context = context("prefix-seed").with_connections_seed(Some(
            "Seeded=postgres://app:enc:v1:secret@db.invalid/app".to_owned(),
        ));
        let connections = list_connections(&context).expect("list");
        assert_eq!(connections.len(), 1);
        assert_eq!(
            resolve_password_with(&context, &connections[0], |_| Ok(None)).expect("resolves"),
            Some("enc:v1:secret".to_owned())
        );
        cleanup(&context);
    }
}
