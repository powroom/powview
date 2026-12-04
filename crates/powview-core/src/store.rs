//! The connection store: `connections.json` plus managed entries from
//! `powview.yaml`.
//!
//! Port of `src/server/store.server.ts` and the parts of
//! `src/server/config.server.ts` it uses. Reads and writes go through
//! [`crate::json_file`], so writes are atomic and files stay owner-only.
//!
//! The reference keeps the parsed file in module state and serializes writes
//! through one promise chain. These functions are synchronous and read the file
//! for every operation; the server layer serializes calls with its own lock.
//! Atomic rename already prevents torn writes, and the reference only
//! serialized writes (not read-modify-write), so this is not a behavior
//! regression. The module cache itself is not ported: every call sees the file
//! as it is on disk.

use std::collections::HashSet;
use std::path::PathBuf;

use serde::Serialize;
use serde_json::Value;
use url::Url;

use crate::config;
use crate::dirs;
use crate::json_file::{self, FileError};
use crate::secret::{self, SecretError};
use crate::ssh_settings::{self, MergeError};
use crate::text::{javascript_trim, non_empty};
use crate::types::{
    AiAccess, CONNECTION_COLORS, ConnectionColor, ConnectionConfig, ConnectionInfo,
    ConnectionInput, SshAuth, SshSettings, SslMode,
};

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
    /// A password that was about to be stored could not be encrypted.
    EncryptPassword {
        /// The encryption failure, whose message is part of this one.
        reason: SecretError,
    },
    /// Merging SSH settings failed, including encrypting a new SSH secret.
    Ssh(MergeError<SecretError>),
    /// The connection comes from `powview.yaml` and may not be changed.
    Managed,
    /// [`get_connection`] did not find the id.
    ConnectionNotFound,
    /// [`update_connection`] did not find the id.
    ConnectionMissing,
    /// The operating system did not provide random bytes for a new id.
    Random(getrandom::Error),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File(error) => error.fmt(formatter),
            Self::Secret(error) => error.fmt(formatter),
            Self::EncryptPassword { reason } => {
                write!(
                    formatter,
                    "A connection password could not be encrypted: {reason}"
                )
            }
            Self::Ssh(error) => error.fmt(formatter),
            Self::Managed => formatter.write_str(MANAGED_ERROR),
            Self::ConnectionNotFound => {
                formatter.write_str("Connection not found. It may have been deleted.")
            }
            Self::ConnectionMissing => formatter.write_str("Connection not found."),
            Self::Random(error) => write!(formatter, "could not generate random bytes: {error}"),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::File(error) => Some(error),
            Self::Secret(error) => Some(error),
            Self::EncryptPassword { reason } => Some(reason),
            Self::Ssh(error) => Some(error),
            Self::Random(error) => Some(error),
            Self::Managed | Self::ConnectionNotFound | Self::ConnectionMissing => None,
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

/// Everything one store operation needs: where the files are, the environment
/// snapshot the reference reads on every call, and the secret source.
#[derive(Clone)]
struct StoreContext {
    data_dir: PathBuf,
    config_file: PathBuf,
    seed: Option<String>,
    secret: Option<String>,
}

impl StoreContext {
    fn from_env() -> Self {
        let data_dir = dirs::data_dir();
        let config_file = config::config_path(
            std::env::var("POWVIEW_CONFIG").ok().as_deref(),
            &data_dir,
            &dirs::current_dir(),
        );
        Self {
            data_dir,
            config_file,
            seed: std::env::var("POWVIEW_CONNECTIONS").ok(),
            secret: std::env::var("POWVIEW_SECRET")
                .ok()
                .filter(|secret| !secret.is_empty()),
        }
    }

    fn connections_file(&self) -> PathBuf {
        self.data_dir.join("connections.json")
    }
}

/// The on-disk file: a version marker the reference always writes as 1 and
/// never validates on read, plus the connections.
#[derive(Debug, Serialize)]
struct StoreFile {
    version: u8,
    connections: Vec<ConnectionConfig>,
}

/// Parses and validates `connections.json` text. Errors name the file and never
/// quote its contents.
pub fn parse_store_file(raw: &str, file: &str) -> Result<Vec<ConnectionConfig>, FileError> {
    let value: Value = serde_json::from_str(raw).map_err(|_| FileError::NotJson {
        file: file.to_owned(),
    })?;
    parse_store_value(&value, file)
}

fn parse_store_value(value: &Value, file: &str) -> Result<Vec<ConnectionConfig>, FileError> {
    let mut issues = Issues::default();
    let Some(root) = value.as_object() else {
        issues.type_error("", "object", Some(value));
        return Err(invalid_file(file, issues));
    };
    let entries: Vec<&Value> = match root.get("connections") {
        None => Vec::new(),
        Some(Value::Array(entries)) => entries.iter().collect(),
        Some(value) => {
            issues.type_error("connections", "array", Some(value));
            Vec::new()
        }
    };
    let mut connections = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        if let Some(connection) =
            parse_stored_connection(entry, &format!("connections.{index}"), &mut issues)
        {
            connections.push(connection);
        }
    }
    if !issues.entries.is_empty() {
        return Err(invalid_file(file, issues));
    }
    Ok(connections)
}

fn invalid_file(file: &str, issues: Issues) -> FileError {
    FileError::Invalid {
        file: file.to_owned(),
        message: issues.finish(),
    }
}

fn parse_stored_connection(
    value: &Value,
    path: &str,
    issues: &mut Issues,
) -> Option<ConnectionConfig> {
    let Some(object) = value.as_object() else {
        issues.type_error(path, "object", Some(value));
        return None;
    };
    let field = |name: &str| format!("{path}.{name}");

    let id = required_string(object, "id", &field("id"), issues);
    let name = required_string(object, "name", &field("name"), issues);
    let color = required_enum(object, "color", &field("color"), issues, &color_values());
    let host = required_string(object, "host", &field("host"), issues);
    let port = required_port(object, "port", &field("port"), issues);
    let database = required_string(object, "database", &field("database"), issues);
    let user = required_string(object, "user", &field("user"), issues);
    let password = optional_string(object, "password", &field("password"), issues);
    let password_env = optional_string(object, "passwordEnv", &field("passwordEnv"), issues);
    let ssl = required_enum(object, "ssl", &field("ssl"), issues, &ssl_values());
    let read_only = required_bool(object, "readOnly", &field("readOnly"), issues);
    let production = required_bool(object, "production", &field("production"), issues);
    let ai_access = required_enum(object, "aiAccess", &field("aiAccess"), issues, &ai_values());
    let ssh_path = field("ssh");
    let ssh = match object.get("ssh") {
        None => None,
        Some(value @ Value::Object(_)) => parse_stored_ssh(value, &ssh_path, issues),
        Some(value) => {
            issues.type_error(&ssh_path, "object", Some(value));
            None
        }
    };
    let managed = optional_option_bool(object, "managed", &field("managed"), issues);
    let created_at = required_string(object, "createdAt", &field("createdAt"), issues);
    let last_used_at = optional_string(object, "lastUsedAt", &field("lastUsedAt"), issues);

    Some(ConnectionConfig {
        id: id?,
        name: name?,
        color: color?,
        host: host?,
        port: port?,
        database: database?,
        user: user?,
        password,
        password_env,
        ssl: ssl?,
        read_only: read_only?,
        production: production?,
        ai_access: ai_access?,
        ssh,
        managed,
        created_at: created_at?,
        last_used_at,
    })
}

fn parse_stored_ssh(value: &Value, path: &str, issues: &mut Issues) -> Option<SshSettings> {
    let object = value.as_object()?;
    let field = |name: &str| format!("{path}.{name}");
    let host = required_string(object, "host", &field("host"), issues);
    let port = required_port(object, "port", &field("port"), issues);
    let user = required_string(object, "user", &field("user"), issues);
    let auth = required_enum(
        object,
        "auth",
        &field("auth"),
        issues,
        &[("password", SshAuth::Password), ("key", SshAuth::Key)],
    );
    let password = optional_string(object, "password", &field("password"), issues);
    let private_key = optional_string(object, "privateKey", &field("privateKey"), issues);
    let passphrase = optional_string(object, "passphrase", &field("passphrase"), issues);
    let host_key = optional_string(object, "hostKey", &field("hostKey"), issues);
    let password_env = optional_string(object, "passwordEnv", &field("passwordEnv"), issues);
    let private_key_env = optional_string(object, "privateKeyEnv", &field("privateKeyEnv"), issues);
    let private_key_file =
        optional_string(object, "privateKeyFile", &field("privateKeyFile"), issues);
    let passphrase_env = optional_string(object, "passphraseEnv", &field("passphraseEnv"), issues);
    Some(SshSettings {
        host: host?,
        port: port?,
        user: user?,
        auth: auth?,
        password,
        private_key,
        passphrase,
        host_key,
        password_env,
        private_key_env,
        private_key_file,
        passphrase_env,
    })
}

/// Every stored connection, newest use first.
pub fn list_connections() -> Result<Vec<ConnectionConfig>, StoreError> {
    list_connections_in(&StoreContext::from_env())
}

/// One stored connection by id.
pub fn get_connection(id: &str) -> Result<ConnectionConfig, StoreError> {
    get_connection_in(&StoreContext::from_env(), id)
}

/// Adds a connection and returns it as stored.
pub fn create_connection(input: ConnectionInput) -> Result<ConnectionConfig, StoreError> {
    create_connection_in(&StoreContext::from_env(), input)
}

/// Replaces an existing connection and returns it as stored.
pub fn update_connection(id: &str, input: ConnectionInput) -> Result<ConnectionConfig, StoreError> {
    update_connection_in(&StoreContext::from_env(), id, input)
}

/// Deletes a connection. A missing id is not an error, like the reference.
pub fn delete_connection(id: &str) -> Result<(), StoreError> {
    delete_connection_in(&StoreContext::from_env(), id)
}

/// Stores the SSH host key seen on first use, so later connections can detect a
/// changed server. Never overwrites an existing pin and never touches managed
/// connections.
pub fn remember_host_key(id: &str, host_key: &str) -> Result<(), StoreError> {
    remember_host_key_in(&StoreContext::from_env(), id, host_key)
}

/// Updates the last-used time of a connection.
pub fn touch_connection(id: &str) -> Result<(), StoreError> {
    touch_connection_in(&StoreContext::from_env(), id)
}

/// The password to connect with.
///
/// Managed connections read it from an environment variable at connect time,
/// so the secret never has to live in `powview.yaml` or `connections.json`.
/// Stored passwords are decrypted here. A stored value that is not encrypted
/// is refused (see [`secret::decrypt_secret`]).
pub fn resolve_password(connection: &ConnectionConfig) -> Result<Option<String>, StoreError> {
    resolve_password_in(&StoreContext::from_env(), connection, |name| {
        std::env::var(name).ok()
    })
}

/// The public view of a connection, without passwords, password environment
/// variable names, or SSH secrets.
pub fn to_info(connection: &ConnectionConfig) -> ConnectionInfo {
    to_info_with_env(connection, |name| std::env::var(name).ok())
}

fn load(context: &StoreContext) -> Result<Vec<ConnectionConfig>, StoreError> {
    let mut connections = read_store(context)?;
    if let Some(managed) = load_managed_connections(context)
        && reconcile_managed(context, &mut connections, &managed)?
    {
        persist(context, &connections)?;
    }
    Ok(connections)
}

fn read_store(context: &StoreContext) -> Result<Vec<ConnectionConfig>, StoreError> {
    let file = context.connections_file();
    match json_file::read_json_file::<Value>(&file) {
        Ok(value) => parse_store_value(&value, &file.to_string_lossy()).map_err(StoreError::File),
        Err(FileError::Io { error, .. }) if error.kind() == std::io::ErrorKind::NotFound => {
            let connections = seed_connections(context)?;
            if !connections.is_empty() {
                persist(context, &connections)?;
            }
            Ok(connections)
        }
        Err(error) => Err(error.into()),
    }
}

fn persist(context: &StoreContext, connections: &[ConnectionConfig]) -> Result<(), StoreError> {
    json_file::write_json_file(
        &context.connections_file(),
        &StoreFile {
            version: 1,
            connections: connections.to_vec(),
        },
    )
    .map_err(StoreError::File)
}

fn list_connections_in(context: &StoreContext) -> Result<Vec<ConnectionConfig>, StoreError> {
    let mut connections = load(context)?;
    connections.sort_by(|a, b| sort_key(b).cmp(sort_key(a)));
    Ok(connections)
}

fn sort_key(connection: &ConnectionConfig) -> &str {
    connection
        .last_used_at
        .as_deref()
        .unwrap_or(&connection.created_at)
}

fn get_connection_in(context: &StoreContext, id: &str) -> Result<ConnectionConfig, StoreError> {
    let connections = load(context)?;
    connections
        .into_iter()
        .find(|connection| connection.id == id)
        .ok_or(StoreError::ConnectionNotFound)
}

fn create_connection_in(
    context: &StoreContext,
    input: ConnectionInput,
) -> Result<ConnectionConfig, StoreError> {
    let mut connections = load(context)?;
    let id = random_id()?;
    let name = {
        let trimmed = javascript_trim(&input.name);
        if trimmed.is_empty() {
            format!("{}@{}", input.user, input.host)
        } else {
            trimmed.to_owned()
        }
    };
    let password = match non_empty(input.password.as_deref()) {
        Some(plain) => Some(encrypt(context, plain)?),
        None => None,
    };
    let ssh = ssh_settings::merge_ssh_input(None, &input.ssh, |plain| encrypt(context, plain))?;
    let connection = ConnectionConfig {
        id,
        name,
        color: input.color,
        host: javascript_trim(&input.host).to_owned(),
        port: input.port,
        database: javascript_trim(&input.database).to_owned(),
        user: javascript_trim(&input.user).to_owned(),
        password,
        password_env: None,
        ssl: input.ssl,
        read_only: input.read_only,
        production: input.production.unwrap_or(false),
        ai_access: input.ai_access.unwrap_or(AiAccess::Read),
        ssh,
        managed: None,
        created_at: now_iso(),
        last_used_at: None,
    };
    connections.push(connection.clone());
    persist(context, &connections)?;
    Ok(connection)
}

fn update_connection_in(
    context: &StoreContext,
    id: &str,
    input: ConnectionInput,
) -> Result<ConnectionConfig, StoreError> {
    let mut connections = load(context)?;
    let index = connections
        .iter()
        .position(|connection| connection.id == id)
        .ok_or(StoreError::ConnectionMissing)?;
    let prev = connections[index].clone();
    if prev.managed == Some(true) {
        return Err(StoreError::Managed);
    }

    let name = {
        let trimmed = javascript_trim(&input.name);
        if trimmed.is_empty() {
            prev.name.clone()
        } else {
            trimmed.to_owned()
        }
    };
    let password = if input.clear_password {
        None
    } else {
        match non_empty(input.password.as_deref()) {
            Some(plain) => Some(encrypt(context, plain)?),
            None => prev.password.clone(),
        }
    };
    let ssh = ssh_settings::merge_ssh_input(prev.ssh.as_ref(), &input.ssh, |plain| {
        encrypt(context, plain)
    })?;
    let next = ConnectionConfig {
        id: prev.id,
        name,
        color: input.color,
        host: javascript_trim(&input.host).to_owned(),
        port: input.port,
        database: javascript_trim(&input.database).to_owned(),
        user: javascript_trim(&input.user).to_owned(),
        password,
        password_env: prev.password_env,
        ssl: input.ssl,
        read_only: input.read_only,
        production: input.production.unwrap_or(prev.production),
        ai_access: input.ai_access.unwrap_or(prev.ai_access),
        ssh,
        managed: prev.managed,
        created_at: prev.created_at,
        last_used_at: prev.last_used_at,
    };
    connections[index] = next.clone();
    persist(context, &connections)?;
    Ok(next)
}

fn delete_connection_in(context: &StoreContext, id: &str) -> Result<(), StoreError> {
    let mut connections = load(context)?;
    if let Some(connection) = connections.iter().find(|connection| connection.id == id)
        && connection.managed == Some(true)
    {
        return Err(StoreError::Managed);
    }
    connections.retain(|connection| connection.id != id);
    persist(context, &connections)
}

fn remember_host_key_in(
    context: &StoreContext,
    id: &str,
    host_key: &str,
) -> Result<(), StoreError> {
    let mut connections = load(context)?;
    let Some(connection) = connections
        .iter_mut()
        .find(|connection| connection.id == id)
    else {
        return Ok(());
    };
    if connection.managed == Some(true) {
        return Ok(());
    }
    let Some(ssh) = connection.ssh.as_mut() else {
        return Ok(());
    };
    if ssh
        .host_key
        .as_deref()
        .is_some_and(|host_key| !host_key.is_empty())
    {
        return Ok(());
    }
    ssh.host_key = Some(host_key.to_owned());
    persist(context, &connections)
}

fn touch_connection_in(context: &StoreContext, id: &str) -> Result<(), StoreError> {
    let mut connections = load(context)?;
    let Some(connection) = connections
        .iter_mut()
        .find(|connection| connection.id == id)
    else {
        return Ok(());
    };
    connection.last_used_at = Some(now_iso());
    persist(context, &connections)
}

fn resolve_password_in<E>(
    context: &StoreContext,
    connection: &ConnectionConfig,
    env: E,
) -> Result<Option<String>, StoreError>
where
    E: Fn(&str) -> Option<String>,
{
    if let Some(name) = non_empty(connection.password_env.as_deref()) {
        return Ok(env(name).filter(|value| !value.is_empty()));
    }
    match connection.password.as_deref() {
        None => Ok(None),
        Some(stored) => Ok(Some(secret::decrypt_secret_with(
            stored,
            context.secret.as_deref(),
            &context.data_dir,
        )?)),
    }
}

fn to_info_with_env<E>(connection: &ConnectionConfig, env: E) -> ConnectionInfo
where
    E: Fn(&str) -> Option<String>,
{
    let env_set = |name: &str| env(name).is_some_and(|value| !value.is_empty());
    let has_password = match non_empty(connection.password_env.as_deref()) {
        Some(name) => env_set(name),
        None => non_empty(connection.password.as_deref()).is_some(),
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
        managed: connection.managed == Some(true),
        created_at: connection.created_at.clone(),
        last_used_at: connection.last_used_at.clone(),
        has_password,
        ssh: connection
            .ssh
            .as_ref()
            .map(|ssh| ssh_settings::ssh_info(ssh, &env)),
    }
}

/// Encrypts a password that is about to be stored at startup. If that fails,
/// keeps the original reason in the message, like the reference.
fn seal_at_load(context: &StoreContext, plain: Option<&str>) -> Result<Option<String>, StoreError> {
    let Some(plain) = non_empty(plain) else {
        return Ok(None);
    };
    if secret::is_encrypted(plain) {
        return Ok(Some(plain.to_owned()));
    }
    encrypt(context, plain)
        .map(Some)
        .map_err(|reason| StoreError::EncryptPassword { reason })
}

/// True when the stored value already holds this plain password (no need to
/// encrypt it again).
fn same_secret(context: &StoreContext, stored: Option<&str>, plain: Option<&str>) -> bool {
    let (Some(stored), Some(plain)) = (non_empty(stored), non_empty(plain)) else {
        return false;
    };
    if stored == plain {
        return true;
    }
    matches!(
        secret::decrypt_secret_with(stored, context.secret.as_deref(), &context.data_dir),
        Ok(decrypted) if decrypted == plain
    )
}

fn encrypt(context: &StoreContext, plain: &str) -> Result<String, SecretError> {
    secret::encrypt_secret_with(plain, context.secret.as_deref(), &context.data_dir)
}

fn random_id() -> Result<String, StoreError> {
    let mut bytes = [0_u8; 4];
    getrandom::fill(&mut bytes).map_err(StoreError::Random)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// `POWVIEW_CONNECTIONS`: one connection per line (or separated by `;`), either
/// a plain URL or `Name=postgresql://user:pass@host:5432/db`. Only used when no
/// connections file exists yet.
fn seed_connections(context: &StoreContext) -> Result<Vec<ConnectionConfig>, StoreError> {
    let colors: Vec<ConnectionColor> = CONNECTION_COLORS
        .into_iter()
        .filter(|color| *color != ConnectionColor::Neutral)
        .collect();
    let mut out = Vec::new();
    for seed in config::connection_seeds(context.seed.as_deref()) {
        let Some(parsed) = parse_connection_url(&seed.url) else {
            // Never print the entry or any part of it: a password can contain
            // "/" and slip past any masking.
            tracing::warn!(
                "[powview] ignoring invalid connection #{} in POWVIEW_CONNECTIONS (passwords are not printed; check its postgres:// URL)",
                seed.number
            );
            continue;
        };
        let name = seed
            .name
            .clone()
            .unwrap_or_else(|| format!("{} @ {}", parsed.database, parsed.host));
        let password = if parsed.password.is_empty() {
            None
        } else {
            seal_at_load(context, Some(&parsed.password))?
        };
        out.push(ConnectionConfig {
            id: random_id()?,
            name,
            color: colors[out.len() % colors.len()],
            host: parsed.host,
            port: parsed.port,
            database: parsed.database,
            user: parsed.user,
            password,
            password_env: None,
            ssl: parsed.ssl,
            read_only: false,
            production: false,
            ai_access: AiAccess::Read,
            ssh: None,
            managed: None,
            created_at: now_iso(),
            last_used_at: None,
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// powview.yaml
// ---------------------------------------------------------------------------

/// A connection declared in `powview.yaml`. It has no timestamps: those stay
/// from the stored entry when it is reconciled.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ManagedConnection {
    id: String,
    name: String,
    color: ConnectionColor,
    host: String,
    port: u16,
    database: String,
    user: String,
    password: Option<String>,
    password_env: Option<String>,
    ssl: SslMode,
    read_only: bool,
    production: bool,
    ai_access: AiAccess,
    ssh: Option<SshSettings>,
    managed: bool,
}

/// A `powview.yaml` problem.
#[derive(Debug)]
enum ConfigError {
    /// The `.json` variant of the file is not valid JSON.
    Json(String),
    /// The YAML could not be parsed or converted.
    Yaml(String),
    /// Validation failed; the message lists every issue as `path: message`.
    Issues(String),
    /// Two entries use the same id.
    DuplicateId(String),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Json(message) | Self::Yaml(message) | Self::Issues(message) => {
                formatter.write_str(message)
            }
            Self::DuplicateId(id) => write!(formatter, "duplicate connection id \"{id}\""),
        }
    }
}

impl std::error::Error for ConfigError {}

/// Parses and validates `powview.yaml` text (or its `.json` variant).
///
/// The message lists every problem as `path: message`, matching the schema
/// helper in the reference. A missing `connections` key means no connections.
fn parse_config_text(text: &str, file: &str) -> Result<Vec<ManagedConnection>, ConfigError> {
    let raw = if file.ends_with(".json") {
        serde_json::from_str::<Value>(text).map_err(|error| ConfigError::Json(error.to_string()))?
    } else {
        yaml_to_value(text)?
    };
    let raw = if raw.is_null() {
        Value::Object(Default::default())
    } else {
        raw
    };

    let mut issues = Issues::default();
    let Some(root) = raw.as_object() else {
        issues.type_error("", "object", Some(&raw));
        return Err(ConfigError::Issues(issues.finish()));
    };
    let entries: Vec<&Value> = match root.get("connections") {
        None => Vec::new(),
        Some(Value::Array(entries)) => entries.iter().collect(),
        Some(value) => {
            issues.type_error("connections", "array", Some(value));
            Vec::new()
        }
    };
    let mut parsed = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        if let Some(entry) = parse_config_entry(entry, &format!("connections.{index}"), &mut issues)
        {
            parsed.push(entry);
        }
    }
    if !issues.entries.is_empty() {
        return Err(ConfigError::Issues(issues.finish()));
    }

    let mut seen = HashSet::new();
    for entry in &parsed {
        if !seen.insert(entry.id.as_str()) {
            return Err(ConfigError::DuplicateId(entry.id.clone()));
        }
    }
    Ok(parsed.into_iter().map(managed_connection).collect())
}

struct RawEntry {
    id: String,
    name: Option<String>,
    url: ParsedConnectionUrl,
    password_env: Option<String>,
    read_only: bool,
    production: bool,
    ai_access: AiAccess,
    color: ConnectionColor,
    ssh: Option<RawSsh>,
}

struct RawSsh {
    host: String,
    port: u16,
    user: String,
    password_env: Option<String>,
    private_key_file: Option<String>,
    private_key_env: Option<String>,
    passphrase_env: Option<String>,
    host_key: Option<String>,
}

fn managed_connection(entry: RawEntry) -> ManagedConnection {
    let name = entry
        .name
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| format!("{} @ {}", entry.url.database, entry.url.host));
    let password = if entry.url.password.is_empty() {
        None
    } else {
        Some(entry.url.password.clone())
    };
    ManagedConnection {
        id: entry.id,
        name,
        color: entry.color,
        host: entry.url.host,
        port: entry.url.port,
        database: entry.url.database,
        user: entry.url.user,
        password,
        password_env: entry.password_env,
        ssl: entry.url.ssl,
        read_only: entry.read_only,
        production: entry.production,
        ai_access: entry.ai_access,
        ssh: entry.ssh.map(managed_ssh),
        managed: true,
    }
}

fn managed_ssh(ssh: RawSsh) -> SshSettings {
    SshSettings {
        host: ssh.host,
        port: ssh.port,
        user: ssh.user,
        auth: if ssh.password_env.is_some() {
            SshAuth::Password
        } else {
            SshAuth::Key
        },
        password: None,
        private_key: None,
        passphrase: None,
        host_key: ssh.host_key,
        password_env: ssh.password_env,
        private_key_env: ssh.private_key_env,
        private_key_file: ssh.private_key_file,
        passphrase_env: ssh.passphrase_env,
    }
}

fn load_managed_connections(context: &StoreContext) -> Option<Vec<ManagedConnection>> {
    let file = context.config_file.to_string_lossy().into_owned();
    let text = match std::fs::read_to_string(&context.config_file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(error) => {
            tracing::warn!(
                "[powview] cannot read {file}, ignoring it: {}",
                redact_secrets(&error.to_string(), &[])
            );
            return None;
        }
    };
    match parse_config_text(&text, &file) {
        Ok(managed) => Some(managed),
        Err(error) => {
            // A YAML or JSON syntax error can quote the line it failed on,
            // which may hold a URL password.
            tracing::warn!(
                "[powview] ignoring invalid {file}: {}",
                redact_secrets(&error.to_string(), &[])
            );
            None
        }
    }
}

/// Makes the managed entries in `connections.json` match `powview.yaml`: add
/// or update the ones in the file, drop the managed ones that are gone.
///
/// Returns true when anything changed. Ids are the key, so a UI connection
/// with the same id becomes managed.
fn reconcile_managed(
    context: &StoreContext,
    connections: &mut Vec<ConnectionConfig>,
    managed: &[ManagedConnection],
) -> Result<bool, StoreError> {
    let before = connections.clone();
    let wanted: HashSet<&str> = managed.iter().map(|entry| entry.id.as_str()).collect();
    connections.retain(|connection| {
        connection.managed != Some(true) || wanted.contains(connection.id.as_str())
    });
    let now = now_iso();
    for definition in managed {
        let index = connections
            .iter()
            .position(|connection| connection.id == definition.id);
        match index {
            None => {
                let password = seal_at_load(context, definition.password.as_deref())?;
                connections.push(ConnectionConfig {
                    id: definition.id.clone(),
                    name: definition.name.clone(),
                    color: definition.color,
                    host: definition.host.clone(),
                    port: definition.port,
                    database: definition.database.clone(),
                    user: definition.user.clone(),
                    password,
                    password_env: definition.password_env.clone(),
                    ssl: definition.ssl,
                    read_only: definition.read_only,
                    production: definition.production,
                    ai_access: definition.ai_access,
                    ssh: definition.ssh.clone(),
                    managed: Some(true),
                    created_at: now.clone(),
                    last_used_at: None,
                });
            }
            Some(index) => {
                let prev = connections[index].clone();
                let password = if same_secret(
                    context,
                    prev.password.as_deref(),
                    definition.password.as_deref(),
                ) {
                    // Keep the stored ciphertext when the password is unchanged,
                    // so the file is not rewritten with a new IV each start.
                    prev.password
                } else {
                    seal_at_load(context, definition.password.as_deref())?
                };
                connections[index] = ConnectionConfig {
                    id: definition.id.clone(),
                    name: definition.name.clone(),
                    color: definition.color,
                    host: definition.host.clone(),
                    port: definition.port,
                    database: definition.database.clone(),
                    user: definition.user.clone(),
                    password,
                    password_env: definition.password_env.clone(),
                    ssl: definition.ssl,
                    read_only: definition.read_only,
                    production: definition.production,
                    ai_access: definition.ai_access,
                    // The reference keeps the stored tunnel when the YAML entry
                    // has no ssh key at all, and replaces it when one is given.
                    ssh: definition.ssh.clone().or_else(|| prev.ssh.clone()),
                    managed: Some(true),
                    created_at: prev.created_at,
                    last_used_at: prev.last_used_at,
                };
            }
        }
    }
    Ok(*connections != before)
}

// ---------------------------------------------------------------------------
// powview.yaml schema
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Issues {
    entries: Vec<String>,
    /// Issues that abort the checks after them, like the reference's
    /// `cont: false`: wrong types, bad enum options and non-integer numbers.
    /// Length, range, regex, refine and unknown-key issues never abort.
    aborts: usize,
}

impl Issues {
    fn add(&mut self, path: &str, message: impl Into<String>) {
        let path = if path.is_empty() { "(root)" } else { path };
        self.entries.push(format!("{path}: {}", message.into()));
    }

    fn type_error(&mut self, path: &str, expected: &str, value: Option<&Value>) {
        self.aborts += 1;
        self.add(
            path,
            format!(
                "Invalid input: expected {expected}, received {}",
                received(value)
            ),
        );
    }

    fn finish(self) -> String {
        self.entries.join("; ")
    }
}

fn received(value: Option<&Value>) -> &'static str {
    match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

fn optional_string(
    object: &serde_json::Map<String, Value>,
    key: &str,
    path: &str,
    issues: &mut Issues,
) -> Option<String> {
    match object.get(key) {
        None => None,
        Some(Value::String(value)) => Some(value.clone()),
        Some(value) => {
            issues.type_error(path, "string", Some(value));
            None
        }
    }
}

fn required_string(
    object: &serde_json::Map<String, Value>,
    key: &str,
    path: &str,
    issues: &mut Issues,
) -> Option<String> {
    match object.get(key) {
        None => {
            issues.type_error(path, "string", None);
            None
        }
        Some(Value::String(value)) => Some(value.clone()),
        Some(value) => {
            issues.type_error(path, "string", Some(value));
            None
        }
    }
}

fn required_bool(
    object: &serde_json::Map<String, Value>,
    key: &str,
    path: &str,
    issues: &mut Issues,
) -> Option<bool> {
    match object.get(key) {
        None => {
            issues.type_error(path, "boolean", None);
            None
        }
        Some(Value::Bool(value)) => Some(*value),
        Some(value) => {
            issues.type_error(path, "boolean", Some(value));
            None
        }
    }
}

fn optional_bool(
    object: &serde_json::Map<String, Value>,
    key: &str,
    path: &str,
    issues: &mut Issues,
    default: bool,
) -> bool {
    match object.get(key) {
        None => default,
        Some(Value::Bool(value)) => *value,
        Some(value) => {
            issues.type_error(path, "boolean", Some(value));
            default
        }
    }
}

fn optional_option_bool(
    object: &serde_json::Map<String, Value>,
    key: &str,
    path: &str,
    issues: &mut Issues,
) -> Option<bool> {
    match object.get(key) {
        None => None,
        Some(Value::Bool(value)) => Some(*value),
        Some(value) => {
            issues.type_error(path, "boolean", Some(value));
            None
        }
    }
}

fn required_port(
    object: &serde_json::Map<String, Value>,
    key: &str,
    path: &str,
    issues: &mut Issues,
) -> Option<u16> {
    let Some(value) = object.get(key) else {
        issues.type_error(path, "number", None);
        return None;
    };
    let Some(number) = value.as_f64() else {
        issues.type_error(path, "number", Some(value));
        return None;
    };
    if number.fract() != 0.0 {
        issues.aborts += 1;
        issues.add(path, "Invalid input: expected int, received number");
        return None;
    }
    if number < 0.0 {
        issues.add(path, "Too small: expected number to be >=0");
        return None;
    }
    if number > f64::from(u16::MAX) {
        issues.add(path, "Too big: expected number to be <=65535");
        return None;
    }
    Some(number as u16)
}

fn optional_port(
    object: &serde_json::Map<String, Value>,
    key: &str,
    path: &str,
    issues: &mut Issues,
    default: u16,
    min: u16,
    max: u16,
) -> u16 {
    let Some(value) = object.get(key) else {
        return default;
    };
    let Some(number) = value.as_f64() else {
        issues.type_error(path, "number", Some(value));
        return default;
    };
    if number.fract() != 0.0 {
        issues.aborts += 1;
        issues.add(path, "Invalid input: expected int, received number");
        return default;
    }
    if number < f64::from(min) {
        issues.add(path, format!("Too small: expected number to be >={min}"));
        return default;
    }
    if number > f64::from(max) {
        issues.add(path, format!("Too big: expected number to be <={max}"));
        return default;
    }
    number as u16
}

fn enum_value<T: Copy>(
    value: Option<&Value>,
    path: &str,
    issues: &mut Issues,
    values: &[(&str, T)],
) -> Option<T> {
    if let Some(Value::String(text)) = value
        && let Some((_, parsed)) = values.iter().find(|(name, _)| name == text)
    {
        return Some(*parsed);
    }
    let expected = values
        .iter()
        .map(|(name, _)| format!("\"{name}\""))
        .collect::<Vec<_>>()
        .join("|");
    issues.aborts += 1;
    issues.add(path, format!("Invalid option: expected one of {expected}"));
    None
}

fn required_enum<T: Copy>(
    object: &serde_json::Map<String, Value>,
    key: &str,
    path: &str,
    issues: &mut Issues,
    values: &[(&str, T)],
) -> Option<T> {
    enum_value(object.get(key), path, issues, values)
}

fn optional_enum<T: Copy>(
    object: &serde_json::Map<String, Value>,
    key: &str,
    path: &str,
    issues: &mut Issues,
    values: &[(&str, T)],
    default: T,
) -> T {
    match object.get(key) {
        None => default,
        Some(value) => enum_value(Some(value), path, issues, values).unwrap_or(default),
    }
}

fn ssl_values() -> [(&'static str, SslMode); 3] {
    [
        ("disable", SslMode::Disable),
        ("require", SslMode::Require),
        ("verify-full", SslMode::VerifyFull),
    ]
}

fn color_values() -> Vec<(&'static str, ConnectionColor)> {
    CONNECTION_COLORS
        .into_iter()
        .map(|color| (color.as_str(), color))
        .collect()
}

fn ai_values() -> [(&'static str, AiAccess); 3] {
    [
        ("off", AiAccess::Off),
        ("read", AiAccess::Read),
        ("write", AiAccess::Write),
    ]
}

fn reject_unknown(
    object: &serde_json::Map<String, Value>,
    allowed: &[&str],
    path: &str,
    issues: &mut Issues,
) {
    let unknown: Vec<String> = object
        .keys()
        .filter(|key| !allowed.contains(&key.as_str()))
        .map(|key| format!("\"{key}\""))
        .collect();
    if unknown.is_empty() {
        return;
    }
    let plural = if unknown.len() > 1 { "s" } else { "" };
    issues.add(
        path,
        format!("Unrecognized key{plural}: {}", unknown.join(", ")),
    );
}

fn parse_config_entry(value: &Value, path: &str, issues: &mut Issues) -> Option<RawEntry> {
    let Some(object) = value.as_object() else {
        issues.type_error(path, "object", Some(value));
        return None;
    };

    let id_path = format!("{path}.id");
    let id = required_string(object, "id", &id_path, issues);
    if let Some(id) = &id
        && !valid_id(id)
    {
        issues.add(
            &id_path,
            "id must be 1-40 characters: a-z, 0-9, \"_\" or \"-\"",
        );
    }

    let name_path = format!("{path}.name");
    let name = optional_string(object, "name", &name_path, issues).map(|name| {
        let name = javascript_trim(&name).to_owned();
        if name.chars().count() > 120 {
            issues.add(
                &name_path,
                "Too big: expected string to have <=120 characters",
            );
        }
        name
    });

    let url_path = format!("{path}.url");
    let url_text = required_string(object, "url", &url_path, issues);
    let url = url_text.as_deref().and_then(parse_connection_url);
    if url_text.is_some() && url.is_none() {
        issues.add(
            &url_path,
            "url must start with postgres:// or postgresql://",
        );
    }

    let password_env_path = format!("{path}.password_env");
    let password_env = optional_string(object, "password_env", &password_env_path, issues);
    if let Some(name) = &password_env
        && !valid_env_name(name)
    {
        issues.add(
            &password_env_path,
            "password_env must be an environment variable name",
        );
    }

    let read_only_path = format!("{path}.read_only");
    let read_only = optional_bool(object, "read_only", &read_only_path, issues, false);
    let production_path = format!("{path}.production");
    let production = optional_bool(object, "production", &production_path, issues, false);
    let ai_path = format!("{path}.ai_access");
    let ai_access = optional_enum(
        object,
        "ai_access",
        &ai_path,
        issues,
        &ai_values(),
        AiAccess::Read,
    );
    let color_path = format!("{path}.color");
    let color = optional_enum(
        object,
        "color",
        &color_path,
        issues,
        &color_values(),
        ConnectionColor::Neutral,
    );

    let ssh_path = format!("{path}.ssh");
    let ssh = match object.get("ssh") {
        None => None,
        Some(value @ Value::Object(_)) => parse_config_ssh(value, &ssh_path, issues),
        Some(value) => {
            issues.type_error(&ssh_path, "object", Some(value));
            None
        }
    };

    reject_unknown(
        object,
        &[
            "id",
            "name",
            "url",
            "password_env",
            "read_only",
            "production",
            "ai_access",
            "color",
            "ssh",
        ],
        path,
        issues,
    );

    Some(RawEntry {
        id: id?,
        name,
        url: url?,
        password_env,
        read_only,
        production,
        ai_access,
        color,
        ssh,
    })
}

fn parse_config_ssh(value: &Value, path: &str, issues: &mut Issues) -> Option<RawSsh> {
    let object = value.as_object()?;
    // Only aborting field problems (wrong types, bad enums, non-integers)
    // skip the schema's `superRefine` checks; length, range, regex and
    // unknown-key issues do not. Track that count to match the order.
    let hard_before = issues.aborts;

    let host_path = format!("{path}.host");
    let host = required_string(object, "host", &host_path, issues).map(|host| {
        let host = javascript_trim(&host).to_owned();
        if host.is_empty() {
            issues.add(&host_path, "host is required");
        } else if host.chars().count() > 255 {
            issues.add(
                &host_path,
                "Too big: expected string to have <=255 characters",
            );
        }
        host
    });

    let port_path = format!("{path}.port");
    let port = optional_port(object, "port", &port_path, issues, 22, 1, 65535);

    let user_path = format!("{path}.user");
    let user = required_string(object, "user", &user_path, issues).map(|user| {
        let user = javascript_trim(&user).to_owned();
        if user.is_empty() {
            issues.add(&user_path, "user is required");
        } else if user.chars().count() > 255 {
            issues.add(
                &user_path,
                "Too big: expected string to have <=255 characters",
            );
        }
        user
    });

    let password_env_path = format!("{path}.password_env");
    let password_env = optional_string(object, "password_env", &password_env_path, issues);
    if let Some(name) = &password_env
        && !valid_env_name(name)
    {
        issues.add(&password_env_path, "must be an environment variable name");
    }

    let private_key_file_path = format!("{path}.private_key_file");
    let private_key_file =
        optional_string(object, "private_key_file", &private_key_file_path, issues).map(|file| {
            let file = javascript_trim(&file).to_owned();
            if file.is_empty() {
                issues.add(
                    &private_key_file_path,
                    "Too small: expected string to have >=1 characters",
                );
            }
            file
        });

    let private_key_env_path = format!("{path}.private_key_env");
    let private_key_env = optional_string(object, "private_key_env", &private_key_env_path, issues);
    if let Some(name) = &private_key_env
        && !valid_env_name(name)
    {
        issues.add(
            &private_key_env_path,
            "must be an environment variable name",
        );
    }

    let passphrase_env_path = format!("{path}.passphrase_env");
    let passphrase_env = optional_string(object, "passphrase_env", &passphrase_env_path, issues);
    if let Some(name) = &passphrase_env
        && !valid_env_name(name)
    {
        issues.add(&passphrase_env_path, "must be an environment variable name");
    }

    let host_key_path = format!("{path}.host_key");
    let host_key = optional_string(object, "host_key", &host_key_path, issues);
    if let Some(host_key) = &host_key
        && !valid_host_key(host_key)
    {
        issues.add(
            &host_key_path,
            "host_key must look like SHA256:... (the fingerprint pow/view shows)",
        );
    }

    let hard_issues = issues.aborts > hard_before;

    reject_unknown(
        object,
        &[
            "host",
            "port",
            "user",
            "password_env",
            "private_key_file",
            "private_key_env",
            "passphrase_env",
            "host_key",
        ],
        path,
        issues,
    );

    if !hard_issues {
        let logins = ["password_env", "private_key_file", "private_key_env"]
            .into_iter()
            .filter(|key| object.contains_key(*key))
            .count();
        if logins != 1 {
            issues.add(
                path,
                "give exactly one of password_env, private_key_file or private_key_env",
            );
        }
        // Truthiness, like the reference: an empty string does not count.
        let has_passphrase = passphrase_env
            .as_deref()
            .is_some_and(|value| !value.is_empty());
        let has_password = password_env
            .as_deref()
            .is_some_and(|value| !value.is_empty());
        if has_passphrase && has_password {
            issues.add(path, "passphrase_env only applies to a private key");
        }
    }

    Some(RawSsh {
        host: host?,
        port,
        user: user?,
        password_env,
        private_key_file,
        private_key_env,
        passphrase_env,
        host_key,
    })
}

fn valid_id(value: &str) -> bool {
    let mut count = 0;
    for character in value.chars() {
        count += 1;
        if !(character.is_ascii_lowercase()
            || character.is_ascii_digit()
            || character == '_'
            || character == '-')
        {
            return false;
        }
    }
    (1..=40).contains(&count)
}

fn valid_env_name(value: &str) -> bool {
    let mut characters = value.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && characters.all(|character| character.is_ascii_alphanumeric() || character == '_')
}

fn valid_host_key(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("SHA256:") else {
        return false;
    };
    !rest.is_empty()
        && rest.chars().all(|character| {
            character.is_ascii_alphanumeric() || character == '+' || character == '/'
        })
}

// ---------------------------------------------------------------------------
// YAML 1.2 to JSON
// ---------------------------------------------------------------------------

fn yaml_to_value(text: &str) -> Result<Value, ConfigError> {
    // Bun's `YAML.parse` keeps the last of duplicate keys, so the loader does
    // the same instead of rejecting the file.
    let mut parser = saphyr_parser::Parser::new_from_str(text);
    let mut loader = saphyr::YamlLoader::<saphyr::Yaml>::default();
    loader.allow_duplicate_keys(true);
    parser
        .load(&mut loader, true)
        .map_err(|error| ConfigError::Yaml(error.to_string()))?;
    if let Some(error) = loader.error() {
        let message = error.to_string();
        return Err(ConfigError::Yaml(message));
    }
    let documents = loader.into_documents();
    match documents.len() {
        0 => Ok(Value::Null),
        1 => yaml_node_to_value(&documents[0]),
        _ => Ok(Value::Array(
            documents
                .iter()
                .map(yaml_node_to_value)
                .collect::<Result<_, _>>()?,
        )),
    }
}

fn yaml_node_to_value(node: &saphyr::Yaml<'_>) -> Result<Value, ConfigError> {
    use saphyr::{Scalar, Yaml};
    match node {
        Yaml::Value(Scalar::Null) => Ok(Value::Null),
        Yaml::Value(Scalar::Boolean(value)) => Ok(Value::Bool(*value)),
        Yaml::Value(Scalar::Integer(value)) => Ok(Value::Number((*value).into())),
        Yaml::Value(Scalar::FloatingPoint(value)) => Ok(serde_json::Number::from_f64(value.0)
            .map(Value::Number)
            .unwrap_or(Value::Null)),
        Yaml::Value(Scalar::String(value)) => Ok(Value::String(value.to_string())),
        Yaml::Sequence(sequence) => Ok(Value::Array(
            sequence
                .iter()
                .map(yaml_node_to_value)
                .collect::<Result<_, _>>()?,
        )),
        Yaml::Mapping(mapping) => {
            let mut object = serde_json::Map::new();
            // YAML merge keys (`<<`), resolved like Bun: a mapping or a
            // sequence of mappings fills in the keys that are not set
            // explicitly, and earlier mappings win. Anything else under `<<`
            // stays a literal key (which strict validation then rejects).
            let mut merges: Vec<&saphyr::Yaml> = Vec::new();
            for (key, value) in mapping.iter() {
                let name = yaml_key_to_string(key)?;
                if name == "<<" {
                    match value {
                        Yaml::Mapping(_) => merges.push(value),
                        Yaml::Sequence(sequence) => {
                            merges.extend(
                                sequence
                                    .iter()
                                    .filter(|node| matches!(node, Yaml::Mapping(_))),
                            );
                        }
                        _ => {
                            object.insert(name, yaml_node_to_value(value)?);
                        }
                    }
                } else {
                    object.insert(name, yaml_node_to_value(value)?);
                }
            }
            for source in merges {
                if let Value::Object(resolved) = yaml_node_to_value(source)? {
                    for (key, value) in resolved {
                        object.entry(key).or_insert(value);
                    }
                }
            }
            Ok(Value::Object(object))
        }
        Yaml::Tagged(_, value) => yaml_node_to_value(value),
        Yaml::Representation(value, _, _) => Ok(Value::String(value.to_string())),
        Yaml::Alias(_) => Err(ConfigError::Yaml("unresolved YAML alias".to_owned())),
        Yaml::BadValue => Err(ConfigError::Yaml("invalid YAML scalar".to_owned())),
    }
}

fn yaml_key_to_string(node: &saphyr::Yaml<'_>) -> Result<String, ConfigError> {
    use saphyr::{Scalar, Yaml};
    match node {
        Yaml::Value(Scalar::String(value)) => Ok(value.to_string()),
        Yaml::Value(Scalar::Boolean(value)) => Ok(value.to_string()),
        Yaml::Value(Scalar::Integer(value)) => Ok(value.to_string()),
        Yaml::Value(Scalar::FloatingPoint(value)) => Ok(value.0.to_string()),
        Yaml::Value(Scalar::Null) => Ok("null".to_owned()),
        Yaml::Tagged(_, value) => yaml_key_to_string(value),
        _ => Err(ConfigError::Yaml(
            "YAML mapping keys must be scalars".to_owned(),
        )),
    }
}

// ---------------------------------------------------------------------------
// Connection URL
// ---------------------------------------------------------------------------

/// The parts of a `postgres://` URL, as [`parse_connection_url`] returns them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedConnectionUrl {
    /// The host name, with IPv6 brackets removed.
    pub host: String,
    /// The port, defaulting to 5432.
    pub port: u16,
    /// The database, defaulting to `postgres`.
    pub database: String,
    /// The user, defaulting to `postgres`.
    pub user: String,
    /// The password, undecoded when it contains a bare `%`.
    pub password: String,
    /// TLS mode from `sslmode`/`ssl`.
    pub ssl: SslMode,
}

/// Parse `postgres://user:pass@host:port/db?sslmode=require`.
///
/// A password is pasted as typed, so it can hold `#`, `/`, `?`, `:`, and `@`.
/// The credentials are cut off by hand: the LAST `@` ends them (a host never
/// holds one), and the first `:` in them ends the user name. Only the address
/// part goes through the URL parser. This mirrors `parseConnectionUrl` in
/// `src/lib/connection-url.ts`, including the WHATWG URL quirks (`:80` on an
/// `http` address counts as the default port and falls back to 5432).
pub fn parse_connection_url(value: &str) -> Option<ParsedConnectionUrl> {
    let trimmed = javascript_trim(value);
    let rest = strip_postgres_scheme(trimmed)?;

    let at = rest.rfind('@');
    let (credentials, address) = match at {
        Some(at) => (&rest[..at], &rest[at + 1..]),
        None => ("", rest),
    };
    let colon = credentials.find(':');
    let raw_user = colon.map_or(credentials, |colon| &credentials[..colon]);
    let raw_password = colon.map_or("", |colon| &credentials[colon + 1..]);

    let url = Url::parse(&format!("http://{address}")).ok()?;
    let decoded_host = percent_decode(url.host_str().unwrap_or(""))?;
    let hostname = match decoded_host.strip_prefix('[') {
        Some(rest) => rest.strip_suffix(']').unwrap_or(rest),
        None => decoded_host.as_str(),
    };
    let host = if hostname.is_empty() {
        "localhost".to_owned()
    } else {
        hostname.to_owned()
    };
    // The reference parses the address with `new URL("http://…")`, where an
    // explicit `:80` is the http default and `u.port` is empty, so it falls
    // back to 5432.
    let port = match url.port() {
        Some(80) | None => 5432,
        Some(port) => port,
    };
    let path = url.path().strip_prefix('/').unwrap_or(url.path());
    let database = percent_decode(path)?;
    let database = if database.is_empty() {
        "postgres".to_owned()
    } else {
        database
    };
    let user = decode_or_keep(raw_user);
    let user = if user.is_empty() {
        "postgres".to_owned()
    } else {
        user
    };
    let password = decode_or_keep(raw_password);

    let sslmode = query_param(&url, "sslmode").to_lowercase();
    let ssl_param = query_param(&url, "ssl").to_lowercase();
    let ssl = if sslmode == "verify-full" || sslmode == "verify-ca" {
        SslMode::VerifyFull
    } else if (!sslmode.is_empty() && sslmode != "disable")
        || ssl_param == "true"
        || ssl_param == "1"
    {
        SslMode::Require
    } else {
        SslMode::Disable
    };

    Some(ParsedConnectionUrl {
        host,
        port,
        database,
        user,
        password,
        ssl,
    })
}

fn strip_postgres_scheme(value: &str) -> Option<&str> {
    for prefix in ["postgresql://", "postgres://"] {
        if value
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        {
            return value.get(prefix.len()..);
        }
    }
    None
}

fn percent_decode(value: &str) -> Option<String> {
    percent_encoding::percent_decode_str(value)
        .decode_utf8()
        .ok()
        .map(|value| value.into_owned())
}

/// `decodeURIComponent`, but a value with a bare `%` (not an escape) is kept as
/// typed.
fn decode_or_keep(value: &str) -> String {
    percent_decode(value).unwrap_or_else(|| value.to_owned())
}

fn query_param(url: &Url, name: &str) -> String {
    url.query_pairs()
        .find(|(key, _)| key.as_ref() == name)
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Redaction
// ---------------------------------------------------------------------------

/// Hides secrets in log text: the password in a `postgres://` URL, a password
/// setting, and any known secret value. A safety net for log lines, not a
/// parser; the patterns match `redactSecrets` in `src/lib/redact.ts`.
pub fn redact_secrets(text: &str, secrets: &[&str]) -> String {
    let mut out = redact_url_passwords(text);
    out = redact_password_settings(&out);
    for secret in secrets {
        if !secret.is_empty() {
            out = out.replace(secret, "***");
        }
    }
    out
}

fn redact_url_passwords(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut index = 0;
    while index < bytes.len() {
        if let Some((colon, at)) = url_password_match(bytes, index) {
            out.push_str(&text[copied..=colon]);
            out.push_str("***@");
            copied = at + 1;
            index = at + 1;
        } else {
            index += character_len(bytes[index]);
        }
    }
    out.push_str(&text[copied..]);
    out
}

/// Returns the byte offsets of the `:` after the user name and the last `@`
/// that ends the password.
fn url_password_match(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    if !bytes.get(start)?.is_ascii_alphabetic() {
        return None;
    }
    let mut index = start;
    while index < bytes.len() && is_scheme_byte(bytes[index]) {
        index += 1;
    }
    if bytes.get(index..index + 3)? != b"://" {
        return None;
    }
    index += 3;
    while index < bytes.len() && !is_url_boundary(bytes[index]) {
        index += 1;
    }
    if bytes.get(index) != Some(&b':') {
        return None;
    }
    let colon = index;
    index += 1;
    let mut last_at = None;
    while index < bytes.len() && !bytes[index].is_ascii_whitespace() {
        if bytes[index] == b'@' {
            last_at = Some(index);
        }
        index += 1;
    }
    last_at.map(|at| (colon, at))
}

fn redact_password_settings(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut index = 0;
    while index < bytes.len() {
        if let Some((value_start, value_end)) = password_setting_match(bytes, index) {
            out.push_str(&text[copied..value_start]);
            out.push_str("***");
            copied = value_end;
            index = value_end;
        } else {
            index += character_len(bytes[index]);
        }
    }
    out.push_str(&text[copied..]);
    out
}

fn password_setting_match(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    if !bytes
        .get(start..start + 8)?
        .eq_ignore_ascii_case(b"password")
    {
        return None;
    }
    let mut index = start + 8;
    if matches!(bytes.get(index), Some(&b'\'' | &b'"')) {
        index += 1;
    }
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    if !matches!(bytes.get(index), Some(&b':' | &b'=')) {
        return None;
    }
    index += 1;
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    let value_start = index;
    match bytes.get(index) {
        Some(&b'\'') => {
            let end = bytes[index + 1..].iter().position(|byte| *byte == b'\'')?;
            Some((value_start, index + 1 + end + 1))
        }
        Some(&b'"') => {
            let end = bytes[index + 1..].iter().position(|byte| *byte == b'"')?;
            Some((value_start, index + 1 + end + 1))
        }
        Some(_) => {
            while index < bytes.len() && !is_setting_value_end(bytes[index]) {
                index += 1;
            }
            (index > value_start).then_some((value_start, index))
        }
        None => None,
    }
}

fn is_scheme_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'.' | b'-')
}

fn is_url_boundary(byte: u8) -> bool {
    byte.is_ascii_whitespace() || matches!(byte, b':' | b'/' | b'@')
}

fn is_setting_value_end(byte: u8) -> bool {
    byte.is_ascii_whitespace() || matches!(byte, b'\'' | b'"' | b',' | b'}')
}

fn character_len(byte: u8) -> usize {
    if byte < 0x80 {
        1
    } else if byte < 0xE0 {
        2
    } else if byte < 0xF0 {
        3
    } else {
        4
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret::PREFIX as SECRET_PREFIX;
    use crate::types::SshInputUpdate;
    use serde_json::json;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("powview-store-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    fn context(name: &str) -> StoreContext {
        let data_dir = scratch(name);
        StoreContext {
            config_file: data_dir.join("powview.yaml"),
            data_dir,
            seed: None,
            secret: Some("0123456789abcdef".to_owned()),
        }
    }

    fn cleanup(context: &StoreContext) {
        std::fs::remove_dir_all(&context.data_dir).expect("cleanup");
    }

    fn write_store(context: &StoreContext, value: &Value) {
        std::fs::write(
            context.connections_file(),
            serde_json::to_string_pretty(value).expect("json"),
        )
        .expect("write store");
    }

    fn saved_connection() -> Value {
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

    fn input(name: &str) -> ConnectionInput {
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
        SshInputUpdate::Set(crate::types::SshInput {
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
        assert_eq!(connections[0].managed, None);
    }

    #[test]
    fn a_current_reference_connections_file_loads_every_field() {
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
        assert_eq!(connection.managed, Some(false));
        assert_eq!(
            connection.last_used_at.as_deref(),
            Some("2025-02-01T00:00:00.000Z")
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
            "connections.json is not valid: /data/connections.json: the file is not valid JSON"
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
                .contains("connections.0.port: Invalid input: expected number, received string"),
            "{error}"
        );
        assert!(
            error
                .to_string()
                .starts_with("connections.json is not valid: /data/connections.json: "),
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
            "connections.json is not valid: /data/connections.json: connections.0.aiAccess: Invalid option: expected one of \"off\"|\"read\"|\"write\""
        );

        let odd = missing.replace(
            r#""createdAt": "2025-01-01T00:00:00.000Z""#,
            r#""aiAccess": "maybe", "createdAt": "2025-01-01T00:00:00.000Z""#,
        );
        let error = parse_store_file(&odd, "/data/connections.json").expect_err("odd aiAccess");
        assert!(
            error.to_string().contains("connections.0.aiAccess"),
            "{error}"
        );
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
            context.config_file.clone(),
            "connections:\n  - id: prod\n    url: postgres://app@db.invalid/app\n    password_env: POWVIEW_TEST_PROD_PW\n    read_only: true\n",
        )
        .expect("config");

        let all = list_connections_in(&context).expect("list");
        let prod = all.iter().find(|c| c.id == "prod").expect("managed");
        assert_eq!(prod.managed, Some(true));
        assert!(prod.read_only);
        assert_eq!(prod.ai_access, AiAccess::Read);
        assert_eq!(
            all.iter().find(|c| c.id == "saved1").map(|c| c.ai_access),
            Some(AiAccess::Read)
        );

        let info = to_info_with_env(prod, |name| {
            (name == "POWVIEW_TEST_PROD_PW").then(|| "from-env".to_owned())
        });
        assert!(info.managed);
        assert!(info.has_password);
        let text = serde_json::to_string(&info).expect("serializes");
        assert!(!text.contains("passwordEnv"), "{text}");
        assert!(!text.contains("from-env"), "{text}");
        assert_eq!(
            resolve_password_in(&context, prod, |name| {
                (name == "POWVIEW_TEST_PROD_PW").then(|| "from-env".to_owned())
            })
            .expect("resolves"),
            Some("from-env".to_owned())
        );
        let on_disk =
            std::fs::read_to_string(context.connections_file()).expect("read connections");
        assert!(!on_disk.contains("from-env"));

        let error = update_connection_in(&context, "prod", input("X")).expect_err("managed edit");
        assert_eq!(error.to_string(), MANAGED_ERROR);
        let error = delete_connection_in(&context, "prod").expect_err("managed delete");
        assert_eq!(error.to_string(), MANAGED_ERROR);
        cleanup(&context);
    }

    #[test]
    fn create_update_defaults_and_password_handling() {
        let context = context("crud");
        let created = create_connection_in(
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

        let marked = update_connection_in(
            &context,
            &created.id,
            ConnectionInput {
                production: Some(true),
                ..input("Scratch")
            },
        )
        .expect("update");
        assert!(marked.production);
        let kept = update_connection_in(
            &context,
            &created.id,
            ConnectionInput {
                production: None,
                ..input("Scratch")
            },
        )
        .expect("update");
        assert!(kept.production, "absent production keeps the stored value");
        let unmarked = update_connection_in(
            &context,
            &created.id,
            ConnectionInput {
                production: Some(false),
                ..input("Scratch")
            },
        )
        .expect("update");
        assert!(!unmarked.production);

        let with_password = update_connection_in(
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
            std::fs::read_to_string(context.connections_file()).expect("read connections");
        assert!(!on_disk.contains("fresh-secret"));
        assert_eq!(
            resolve_password_in(&context, &with_password, |_| None).expect("resolves"),
            Some("fresh-secret".to_owned())
        );
        let kept = update_connection_in(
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
            resolve_password_in(&context, &kept, |_| None).expect("resolves"),
            Some("fresh-secret".to_owned())
        );
        let cleared = update_connection_in(
            &context,
            &created.id,
            ConnectionInput {
                clear_password: true,
                ..input("Scratch")
            },
        )
        .expect("update");
        assert_eq!(cleared.password, None);

        let missing = update_connection_in(&context, "nope", input("Nope")).expect_err("missing");
        assert_eq!(missing.to_string(), "Connection not found.");
        let missing = get_connection_in(&context, "nope").expect_err("missing");
        assert_eq!(
            missing.to_string(),
            "Connection not found. It may have been deleted."
        );
        delete_connection_in(&context, &created.id).expect("delete");
        assert!(list_connections_in(&context).expect("list").is_empty());
        cleanup(&context);
    }

    #[test]
    fn saved_connections_can_be_edited() {
        let context = context("saved-edit");
        write_store(&context, &saved_connection());
        let updated = update_connection_in(
            &context,
            "saved1",
            ConnectionInput {
                ai_access: Some(AiAccess::Off),
                ..input("Saved")
            },
        )
        .expect("update");
        assert_eq!(updated.ai_access, AiAccess::Off);
        assert_eq!(updated.created_at, "2024-01-01T00:00:00.000Z");
        cleanup(&context);
    }

    #[test]
    fn timestamps_use_the_javascript_iso_format() {
        let stamp = now_iso();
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
        let ids: Vec<String> = list_connections_in(&context)
            .expect("list")
            .into_iter()
            .map(|connection| connection.id)
            .collect();
        assert_eq!(ids, vec!["used", "newer", "old"]);
        cleanup(&context);
    }

    #[test]
    fn reconcile_keeps_an_unchanged_managed_password() {
        let context = context("managed-password");
        let stored = encrypt(&context, "s3cret").expect("encrypt");
        write_store(
            &context,
            &json!({
                "version": 1,
                "connections": [{
                    "id": "prod",
                    "name": "Prod",
                    "color": "blue",
                    "host": "db.invalid",
                    "port": 5432,
                    "database": "app",
                    "user": "app",
                    "password": stored,
                    "ssl": "disable",
                    "readOnly": false,
                    "production": false,
                    "aiAccess": "read",
                    "managed": true,
                    "createdAt": "2024-01-01T00:00:00.000Z"
                }]
            }),
        );
        std::fs::write(
            context.config_file.clone(),
            "connections:\n  - id: prod\n    url: postgres://app:s3cret@db.invalid:5432/app\n",
        )
        .expect("config");
        let loaded = get_connection_in(&context, "prod").expect("load");
        assert_eq!(loaded.password.as_deref(), Some(stored.as_str()));
        assert_eq!(
            resolve_password_in(&context, &loaded, |_| None).expect("resolves"),
            Some("s3cret".to_owned())
        );

        std::fs::write(
            context.config_file.clone(),
            "connections:\n  - id: prod\n    url: postgres://app:changed@db.invalid:5432/app\n",
        )
        .expect("config");
        let changed = get_connection_in(&context, "prod").expect("load");
        assert_ne!(changed.password.as_deref(), Some(stored.as_str()));
        assert_eq!(
            resolve_password_in(&context, &changed, |_| None).expect("resolves"),
            Some("changed".to_owned())
        );
        cleanup(&context);
    }

    #[test]
    fn managed_reconcile_adds_updates_and_removes() {
        let context = context("reconcile");
        write_store(
            &context,
            &json!({
                "version": 1,
                "connections": [
                    {
                        "id": "prod",
                        "name": "Old",
                        "color": "blue",
                        "host": "old.invalid",
                        "port": 1,
                        "database": "old",
                        "user": "old",
                        "password": "enc:v1:x:y",
                        "ssl": "disable",
                        "readOnly": false,
                        "production": false,
                        "aiAccess": "read",
                        "managed": true,
                        "createdAt": "2024-01-01T00:00:00.000Z",
                        "lastUsedAt": "2024-02-01T00:00:00.000Z"
                    },
                    {
                        "id": "gone",
                        "name": "Gone",
                        "color": "blue",
                        "host": "h",
                        "port": 1,
                        "database": "d",
                        "user": "u",
                        "ssl": "disable",
                        "readOnly": false,
                        "production": false,
                        "aiAccess": "read",
                        "managed": true,
                        "createdAt": "2024-01-01T00:00:00.000Z"
                    }
                ]
            }),
        );
        std::fs::write(
            context.config_file.clone(),
            "connections:\n  - id: prod\n    name: New\n    url: postgres://app@db.invalid/app\n    read_only: true\n",
        )
        .expect("config");
        let all = list_connections_in(&context).expect("list");
        assert_eq!(all.len(), 1);
        let prod = &all[0];
        assert_eq!(prod.name, "New");
        assert_eq!(prod.created_at, "2024-01-01T00:00:00.000Z");
        assert_eq!(
            prod.last_used_at.as_deref(),
            Some("2024-02-01T00:00:00.000Z")
        );
        assert_eq!(prod.managed, Some(true));
        cleanup(&context);
    }

    #[test]
    fn a_ui_connection_with_the_same_id_becomes_managed() {
        let context = context("adopt");
        write_store(&context, &saved_connection());
        std::fs::write(
            context.config_file.clone(),
            "connections:\n  - id: saved1\n    url: postgres://app@db.invalid/app\n",
        )
        .expect("config");
        let all = list_connections_in(&context).expect("list");
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].managed, Some(true));
        assert_eq!(all[0].name, "app @ db.invalid");
        cleanup(&context);
    }

    #[test]
    fn an_invalid_config_is_ignored_and_managed_entries_stay() {
        let context = context("invalid-config");
        write_store(
            &context,
            &json!({
                "version": 1,
                "connections": [{
                    "id": "prod",
                    "name": "Prod",
                    "color": "blue",
                    "host": "h",
                    "port": 1,
                    "database": "d",
                    "user": "u",
                    "ssl": "disable",
                    "readOnly": false,
                    "production": false,
                    "aiAccess": "read",
                    "managed": true,
                    "createdAt": "2024-01-01T00:00:00.000Z"
                }]
            }),
        );
        std::fs::write(
            context.config_file.clone(),
            "connections:\n  - id: a\n    ai_access: nope\n",
        )
        .expect("config");
        let all = list_connections_in(&context).expect("list");
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, "prod");
        cleanup(&context);
    }

    #[test]
    fn a_missing_config_removes_managed_entries() {
        let context = context("missing-config");
        write_store(
            &context,
            &json!({
                "version": 1,
                "connections": [{
                    "id": "prod",
                    "name": "Prod",
                    "color": "blue",
                    "host": "h",
                    "port": 1,
                    "database": "d",
                    "user": "u",
                    "ssl": "disable",
                    "readOnly": false,
                    "production": false,
                    "aiAccess": "read",
                    "managed": true,
                    "createdAt": "2024-01-01T00:00:00.000Z"
                }]
            }),
        );
        assert!(list_connections_in(&context).expect("list").is_empty());
        cleanup(&context);
    }

    #[test]
    fn seed_connections_are_encrypted_and_load_again() {
        let mut context = context("seed");
        context.seed = Some("Shop=postgresql://app:s3cret@db.invalid:5432/shop".to_owned());
        let first = list_connections_in(&context).expect("seed");
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].name, "Shop");
        assert!(!first[0].production);
        assert_eq!(first[0].ai_access, AiAccess::Read);
        let stored = first[0].password.clone().expect("password");
        assert!(stored.starts_with(SECRET_PREFIX));
        assert_eq!(
            resolve_password_in(&context, &first[0], |_| None).expect("resolves"),
            Some("s3cret".to_owned())
        );

        let mut restarted = context.clone();
        restarted.seed = None;
        let loaded = list_connections_in(&restarted).expect("restart");
        assert_eq!(loaded[0].id, first[0].id);
        assert_eq!(loaded[0].name, "Shop");
        cleanup(&context);
    }

    #[test]
    fn invalid_seed_entries_are_ignored_without_writing_a_file() {
        let context = StoreContext {
            seed: Some("postgres://app:s3cret/pw@db:notaport/app".to_owned()),
            ..context("invalid-seed")
        };
        assert!(list_connections_in(&context).expect("list").is_empty());
        assert!(!context.connections_file().exists());
        cleanup(&context);
    }

    #[test]
    fn a_failed_write_does_not_block_later_writes() {
        let context = context("failed-write");
        let blocker = context.data_dir.join("blocker-file");
        std::fs::write(&blocker, "not a directory").expect("blocker");
        let broken = StoreContext {
            data_dir: blocker.join("sub"),
            config_file: blocker.join("powview.yaml"),
            seed: None,
            secret: Some("0123456789abcdef".to_owned()),
        };
        create_connection_in(&broken, input("Lost")).expect_err("write fails");

        let saved = create_connection_in(&context, input("Saved after failure")).expect("create");
        let on_disk: Value = serde_json::from_str(
            &std::fs::read_to_string(context.connections_file()).expect("read"),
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
        let created = create_connection_in(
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
        let info = to_info_with_env(&created, |_| None);
        assert_eq!(
            info.ssh.expect("ssh info"),
            crate::types::SshInfo {
                host: "bastion.example.com".to_owned(),
                port: 22,
                user: "deploy".to_owned(),
                auth: SshAuth::Password,
                has_password: true,
                has_key: false,
                host_key: None,
            }
        );
        remember_host_key_in(&context, &created.id, "SHA256:first").expect("remember");
        remember_host_key_in(&context, &created.id, "SHA256:second").expect("remember");
        let saved = get_connection_in(&context, &created.id).expect("get");
        assert_eq!(
            saved.ssh.as_ref().and_then(|ssh| ssh.host_key.as_deref()),
            Some("SHA256:first")
        );
        let previous = saved.last_used_at.clone();
        touch_connection_in(&context, &created.id).expect("touch");
        let touched = get_connection_in(&context, &created.id).expect("get");
        assert!(touched.last_used_at.is_some());
        assert_ne!(touched.last_used_at, previous);

        let without_ssh = create_connection_in(&context, input("No ssh")).expect("create");
        remember_host_key_in(&context, &without_ssh.id, "SHA256:nope").expect("remember");
        assert!(
            get_connection_in(&context, &without_ssh.id)
                .expect("get")
                .ssh
                .is_none()
        );
        cleanup(&context);
    }

    #[test]
    fn resolve_password_refuses_clear_text_and_prefers_the_environment() {
        let context = context("resolve");
        let mut connection = create_connection_in(
            &context,
            ConnectionInput {
                password: Some("s3cret".to_owned()),
                ..input("Resolve")
            },
        )
        .expect("create");
        assert_eq!(
            resolve_password_in(&context, &connection, |_| None).expect("resolves"),
            Some("s3cret".to_owned())
        );

        connection.password = Some("plain-text".to_owned());
        let error = resolve_password_in(&context, &connection, |_| None).expect_err("refused");
        assert_eq!(
            error.to_string(),
            "A stored secret is not encrypted. Save it again."
        );

        connection.password_env = Some("SHOP_PASSWORD".to_owned());
        assert_eq!(
            resolve_password_in(&context, &connection, |name| {
                (name == "SHOP_PASSWORD").then(|| "from-env".to_owned())
            })
            .expect("env"),
            Some("from-env".to_owned())
        );
        assert_eq!(
            resolve_password_in(&context, &connection, |_| Some(String::new())).expect("empty env"),
            None
        );
        cleanup(&context);
    }

    #[test]
    fn connection_urls_match_the_reference() {
        let parsed = parse_connection_url("postgres://user:pass@host:5433/db?sslmode=verify-full")
            .expect("parses");
        assert_eq!(parsed.host, "host");
        assert_eq!(parsed.port, 5433);
        assert_eq!(parsed.database, "db");
        assert_eq!(parsed.user, "user");
        assert_eq!(parsed.password, "pass");
        assert_eq!(parsed.ssl, SslMode::VerifyFull);

        let parsed = parse_connection_url("postgres://u:p@ss/w@h/d").expect("parses");
        assert_eq!(parsed.user, "u");
        assert_eq!(parsed.password, "p@ss/w");
        assert_eq!(parsed.host, "h");

        let parsed = parse_connection_url("postgresql://h/d").expect("parses");
        assert_eq!(parsed.user, "postgres");
        assert_eq!(parsed.password, "");
        assert_eq!(parsed.port, 5432);
        assert_eq!(parsed.ssl, SslMode::Disable);

        assert_eq!(
            parse_connection_url("postgres://h:80/d")
                .expect("parses")
                .port,
            5432,
            "http's default port falls back to 5432, like the reference"
        );
        assert_eq!(
            parse_connection_url("postgres://h/d?sslmode=verify-ca")
                .expect("parses")
                .ssl,
            SslMode::VerifyFull
        );
        assert_eq!(
            parse_connection_url("postgres://h/d?sslmode=disable&ssl=true")
                .expect("parses")
                .ssl,
            SslMode::Require
        );
        assert_eq!(
            parse_connection_url("postgres://h/d?ssl=1")
                .expect("parses")
                .ssl,
            SslMode::Require
        );
        assert_eq!(
            parse_connection_url("postgres://[::1]/d")
                .expect("parses")
                .host,
            "::1"
        );
        assert_eq!(
            parse_connection_url("postgres://h/%E2%82%AC")
                .expect("parses")
                .database,
            "€"
        );
        assert_eq!(
            parse_connection_url("postgres://h:notaport/d"),
            None,
            "invalid port"
        );
        assert_eq!(parse_connection_url("mysql://h/d"), None);
        assert_eq!(parse_connection_url("postgres:///"), None);
        assert_eq!(parse_connection_url("postgres://"), None);
        assert_eq!(parse_connection_url("postgres://:5432/db"), None);
        assert_eq!(
            parse_connection_url("postgres:///db").expect("parses").host,
            "db"
        );
        assert_eq!(
            parse_connection_url("postgres://h")
                .expect("parses")
                .database,
            "postgres"
        );
    }

    #[test]
    fn config_parser_matches_the_reference() {
        const VALID: &str = r#"
connections:
  - id: prod
    url: postgresql://app_ro:secret@db.internal:5432/app?sslmode=require
    password_env: PROD_PG_PASSWORD
    read_only: true
  - id: stage_1
    name: Staging
    url: postgres://reader@stage.internal/shop
    color: amber
    ai_access: write
"#;
        let parsed = parse_config_text(VALID, "powview.yaml").expect("valid");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].id, "prod");
        assert_eq!(parsed[0].name, "app @ db.internal");
        assert_eq!(parsed[0].color, ConnectionColor::Neutral);
        assert_eq!(parsed[0].port, 5432);
        assert_eq!(parsed[0].password.as_deref(), Some("secret"));
        assert_eq!(parsed[0].password_env.as_deref(), Some("PROD_PG_PASSWORD"));
        assert_eq!(parsed[0].ssl, SslMode::Require);
        assert!(parsed[0].read_only);
        assert!(!parsed[0].production);
        assert_eq!(parsed[0].ai_access, AiAccess::Read);
        assert!(parsed[0].managed);
        assert_eq!(parsed[1].name, "Staging");
        assert_eq!(parsed[1].color, ConnectionColor::Amber);
        assert_eq!(parsed[1].password, None);
        assert_eq!(parsed[1].password_env, None);
        assert_eq!(parsed[1].ai_access, AiAccess::Write);

        let error = parse_config_text(
            "connections:\n  - id: shop\n    url: postgres://u@h/shop\n    databases: [warehouse]\n",
            "powview.yaml",
        )
        .expect_err("unknown key");
        assert_eq!(
            error.to_string(),
            "connections.0: Unrecognized key: \"databases\""
        );

        let error = parse_config_text("connections:\n  - id: a\n", "powview.yaml")
            .expect_err("missing url");
        assert_eq!(
            error.to_string(),
            "connections.0.url: Invalid input: expected string, received undefined"
        );

        assert!(
            parse_config_text("", "powview.yaml")
                .expect("empty")
                .is_empty()
        );
        assert!(
            parse_config_text("connections: []", "powview.yaml")
                .expect("empty list")
                .is_empty()
        );
        let json = r#"{"connections":[{"id":"a","url":"postgres://u@h/d"}]}"#;
        assert_eq!(
            parse_config_text(json, "powview.json").expect("json")[0].database,
            "d"
        );

        for yaml in [
            "connections:\n  - id: Bad Id\n    url: postgres://u@h/d",
            "connections:\n  - id: \"\"\n    url: postgres://u@h/d",
            "connections:\n  - id: a\n    url: postgres://u@h/d\n    ai_access: admin",
            "connections:\n  - id: a\n    url: mysql://u@h/d",
            "connections:\n  - id: a\n    url: postgres://u@h/d\n    read-only: true",
            "connections:\n  - id: a\n    url: postgres://u@h/d\n    password_env: \"not a name\"",
            "connections:\n  - id: a\n    url: postgres://u@h/d\n  - id: a\n    url: postgres://u@h/e",
        ] {
            assert!(
                parse_config_text(yaml, "powview.yaml").is_err(),
                "must reject: {yaml}"
            );
        }

        // Bun's YAML.parse follows YAML 1.2: `on` is a string, not a boolean.
        assert!(
            parse_config_text(
                "connections:\n  - id: a\n    url: postgres://u@h/d\n    read_only: on\n",
                "powview.yaml"
            )
            .is_err(),
            "YAML 1.1 booleans must not be accepted"
        );

        // Bun's YAML.parse keeps the last of duplicate keys.
        let duplicate = parse_config_text(
            "connections:\n  - id: a\n    url: postgres://u@h/d\n    read_only: true\n    read_only: false\n",
            "powview.yaml",
        )
        .expect("duplicate keys keep the last value");
        assert!(!duplicate[0].read_only);
    }

    #[test]
    fn yaml_anchors_aliases_and_merge_keys_match_bun() {
        // Aliases resolve while loading; the anchor definition itself is just
        // another top-level key, which the non-strict file schema ignores.
        let parsed = parse_config_text(
            "common: &url postgres://app@db.internal/app\n\
             connections:\n  - id: prod\n    url: *url\n",
            "powview.yaml",
        )
        .expect("alias resolves");
        assert_eq!(parsed[0].database, "app");

        // Merged keys fill in what is not set explicitly.
        let parsed = parse_config_text(
            "base: &base\n  read_only: true\n  production: true\n\
             connections:\n  - id: prod\n    url: postgres://u@h/d\n    <<: *base\n",
            "powview.yaml",
        )
        .expect("merge applies");
        assert!(parsed[0].read_only);
        assert!(parsed[0].production);

        // Explicit keys win over merged ones.
        let parsed = parse_config_text(
            "base: &base\n  read_only: true\n\
             connections:\n  - id: prod\n    url: postgres://u@h/d\n    read_only: false\n    <<: *base\n",
            "powview.yaml",
        )
        .expect("explicit wins");
        assert!(!parsed[0].read_only);

        // Earlier mappings in a merge sequence win.
        let parsed = parse_config_text(
            "a: &a\n  read_only: true\nb: &b\n  read_only: false\n  production: true\n\
             connections:\n  - id: prod\n    url: postgres://u@h/d\n    <<: [*a, *b]\n",
            "powview.yaml",
        )
        .expect("sequence merges");
        assert!(parsed[0].read_only);
        assert!(parsed[0].production);

        // A non-mapping merge stays a literal key and fails strict validation.
        let error = parse_config_text(
            "connections:\n  - id: prod\n    url: postgres://u@h/d\n    <<: 5\n",
            "powview.yaml",
        )
        .expect_err("scalar merge is not merged");
        assert!(
            error.to_string().contains("Unrecognized key: \"<<\""),
            "{error}"
        );

        // An alias without an anchor invalidates the file, like Bun.
        assert!(
            parse_config_text(
                "connections:\n  - id: prod\n    url: postgres://u@h/d\n    name: *missing\n",
                "powview.yaml",
            )
            .is_err()
        );
    }

    #[test]
    fn config_ssh_blocks_match_the_reference() {
        const BASE: &str =
            "connections:\n  - id: prod\n    url: postgresql://app@db.internal:5432/app\n";
        let parsed = parse_config_text(
            &format!("{BASE}    ssh:\n      host: bastion.example.com\n      user: deploy\n      password_env: BASTION_PW\n"),
            "powview.yaml",
        )
        .expect("ssh");
        assert_eq!(
            parsed[0].ssh,
            Some(SshSettings {
                host: "bastion.example.com".to_owned(),
                port: 22,
                user: "deploy".to_owned(),
                auth: SshAuth::Password,
                password: None,
                private_key: None,
                passphrase: None,
                host_key: None,
                password_env: Some("BASTION_PW".to_owned()),
                private_key_env: None,
                private_key_file: None,
                passphrase_env: None,
            })
        );

        let parsed = parse_config_text(
            &format!(
                "{BASE}    ssh:\n      host: bastion.example.com\n      port: 2222\n      user: deploy\n      private_key_file: /run/secrets/bastion_key\n      passphrase_env: BASTION_KEY_PASS\n      host_key: SHA256:abcDEF123+/\n"
            ),
            "powview.yaml",
        )
        .expect("ssh key");
        assert_eq!(
            parsed[0].ssh,
            Some(SshSettings {
                host: "bastion.example.com".to_owned(),
                port: 2222,
                user: "deploy".to_owned(),
                auth: SshAuth::Key,
                password: None,
                private_key: None,
                passphrase: None,
                host_key: Some("SHA256:abcDEF123+/".to_owned()),
                password_env: None,
                private_key_env: None,
                private_key_file: Some("/run/secrets/bastion_key".to_owned()),
                passphrase_env: Some("BASTION_KEY_PASS".to_owned()),
            })
        );

        assert_eq!(
            parse_config_text(BASE, "powview.yaml").expect("no ssh")[0].ssh,
            None
        );

        let error = parse_config_text(
            &format!("{BASE}    ssh:\n      host: b\n      user: u\n"),
            "powview.yaml",
        )
        .expect_err("no login method");
        assert_eq!(
            error.to_string(),
            "connections.0.ssh: give exactly one of password_env, private_key_file or private_key_env"
        );

        let error = parse_config_text(
            &format!("{BASE}    ssh:\n      host: b\n      password_env: A\n"),
            "powview.yaml",
        )
        .expect_err("missing user");
        assert_eq!(
            error.to_string(),
            "connections.0.ssh.user: Invalid input: expected string, received undefined"
        );

        for ssh_lines in [
            "      host: b\n      user: u\n",
            "      host: b\n      user: u\n      password_env: A\n      private_key_file: /k\n",
            "      host: b\n      user: u\n      password_env: A\n      private_key_env: K\n",
            "      host: b\n      user: u\n      password_env: A\n      passphrase_env: P\n",
            "      user: u\n      password_env: A\n",
            "      host: b\n      password_env: A\n",
            "      host: b\n      user: u\n      port: 70000\n      password_env: A\n",
            "      host: b\n      user: u\n      password_env: A\n      host_key: abc\n",
            "      host: b\n      user: u\n      password_envv: A\n",
            "      host: b\n      user: u\n      password_env: \"not a name\"\n",
        ] {
            assert!(
                parse_config_text(&format!("{BASE}    ssh:\n{ssh_lines}"), "powview.yaml").is_err(),
                "must reject ssh block: {ssh_lines}"
            );
        }
    }

    #[test]
    fn ssh_refine_checks_match_the_reference_abort_order() {
        const BASE: &str =
            "connections:\n  - id: prod\n    url: postgresql://app@db.internal:5432/app\n";
        // A range problem (continuable) does not skip the login-method check.
        let error = parse_config_text(
            &format!("{BASE}    ssh:\n      host: b\n      user: u\n      port: 70000\n"),
            "powview.yaml",
        )
        .expect_err("bad port and no login method");
        assert_eq!(
            error.to_string(),
            "connections.0.ssh.port: Too big: expected number to be <=65535; \
             connections.0.ssh: give exactly one of password_env, private_key_file or private_key_env"
        );
        // A type problem aborts the refine checks.
        let error = parse_config_text(
            &format!("{BASE}    ssh:\n      host: b\n      user: u\n      port: much\n"),
            "powview.yaml",
        )
        .expect_err("bad port type");
        assert_eq!(
            error.to_string(),
            "connections.0.ssh.port: Invalid input: expected number, received string"
        );
        // Empty strings are falsy, like the reference: no passphrase complaint.
        let error = parse_config_text(
            &format!(
                "{BASE}    ssh:\n      host: b\n      user: u\n      password_env: \"\"\n      passphrase_env: P\n"
            ),
            "powview.yaml",
        )
        .expect_err("empty password_env");
        assert!(
            !error.to_string().contains("passphrase_env only applies"),
            "{error}"
        );
    }

    #[test]
    fn load_managed_connections_handles_missing_valid_and_invalid_files() {
        let context = context("load-config");
        assert_eq!(
            load_managed_connections(&context).expect("missing is empty"),
            Vec::new()
        );
        std::fs::write(
            context.config_file.clone(),
            "connections:\n  - id: a\n    url: postgres://u@h/d\n",
        )
        .expect("config");
        assert_eq!(
            load_managed_connections(&context)
                .expect("valid")
                .iter()
                .map(|connection| connection.id.as_str())
                .collect::<Vec<_>>(),
            vec!["a"]
        );
        std::fs::write(
            context.config_file.clone(),
            "connections:\n  - id: a\n    ai_access: nope\n",
        )
        .expect("config");
        assert!(load_managed_connections(&context).is_none());
        cleanup(&context);
    }

    #[test]
    fn redaction_matches_the_reference() {
        assert_eq!(
            redact_secrets("connect postgres://app:s3cret/pw@db:5432/shop failed", &[]),
            "connect postgres://app:***@db:5432/shop failed"
        );
        assert_eq!(
            redact_secrets("url postgresql://u:p@ss@h/d", &[]),
            "url postgresql://u:***@h/d"
        );
        assert_eq!(
            redact_secrets("password=hunter2 and PGPASSWORD=x", &[]),
            "password=*** and PGPASSWORD=***"
        );
        assert_eq!(
            redact_secrets("{\"password\": \"two words\"}", &[]),
            "{\"password\": ***}"
        );
        assert_eq!(
            redact_secrets("password: 'quoted secret' rest", &[]),
            "password: *** rest"
        );
        assert_eq!(redact_secrets("no secret here", &[]), "no secret here");
        assert_eq!(
            redact_secrets("value s3cret stays nowhere", &["s3cret"]),
            "value *** stays nowhere"
        );
    }
}
