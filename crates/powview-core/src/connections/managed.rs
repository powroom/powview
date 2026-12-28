//! The connections declared in `powview.yaml`.
//!
//! The store reads this file on every operation and merges its entries into `connections.json`
//! (see [`reconcile_file`]). Each entry is checked on its own. When any entry is not valid, the
//! message names every bad entry with its path, the whole file is ignored, and the connections it
//! declared stay as they are in the store.
//!
//! An entry accepts only the keys listed below. The top level may hold other keys, such as YAML
//! anchors. YAML 1.2 applies: `on` is a string and `id: 123` is refused as a number.

use std::collections::HashSet;

use serde::Deserialize;
use serde_json::Value;

use crate::config::DataSettings;
use crate::connections::store::{self, StoreError};
use crate::connections::types::{
    AiAccess, ConnectionColor, ConnectionConfig, SshAuth, SshSettings, SslMode,
    default_connection_name,
};
use crate::connections::url::{DEFAULT_SSL, DEFAULT_USER, parse_connection_url};
use crate::json_fields::empty_text_as_none;
use crate::json_file::{self, FileError};
use crate::time::Timestamp;

/// TCP port used when an `ssh` block gives none.
const DEFAULT_SSH_PORT: u16 = 22;

/// A connection declared in `powview.yaml`. It has no timestamps: those stay from the stored
/// entry when it is reconciled.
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
}

/// A `powview.yaml` problem.
#[derive(Debug)]
enum ConfigError {
    /// The `.json` variant of the file is not valid JSON.
    Json(serde_json::Error),
    /// The YAML could not be parsed or converted.
    Yaml(YamlError),
    /// One or more entries are not valid. The message lists each problem as `path: message`,
    /// joined with `; `.
    Invalid(String),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Json(error) => write!(formatter, "{error}"),
            Self::Yaml(error) => write!(formatter, "{error}"),
            Self::Invalid(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for ConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Json(error) => Some(error),
            Self::Yaml(error) => Some(error),
            Self::Invalid(_) => None,
        }
    }
}

/// YAML that cannot be read as JSON.
#[derive(Debug)]
enum YamlError {
    /// The parser found text that is not YAML.
    Scan(saphyr_parser::ScanError),
    /// A value that has no JSON form here, such as an alias or a number that is not finite.
    Value(&'static str),
}

impl std::fmt::Display for YamlError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Scan(error) => write!(formatter, "{error}"),
            Self::Value(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for YamlError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Scan(error) => Some(error),
            Self::Value(_) => None,
        }
    }
}

/// A YAML value that JSON cannot hold, with the reason as a fixed text.
fn value_error(message: &'static str) -> ConfigError {
    ConfigError::Yaml(YamlError::Value(message))
}

/// The top level of `powview.yaml`. Other keys are ignored. `connections: null` and a missing key
/// both mean no connections.
#[derive(Deserialize)]
struct RawFile {
    #[serde(default)]
    connections: Option<Vec<Value>>,
}

/// One entry of `connections`. Each entry is read on its own, so one bad entry does not hide
/// the others.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEntry {
    id: String,
    #[serde(default)]
    name: Option<String>,
    url: String,
    #[serde(default, deserialize_with = "empty_text_as_none")]
    password_env: Option<String>,
    #[serde(default)]
    read_only: bool,
    #[serde(default)]
    production: bool,
    #[serde(default)]
    ai_access: Option<AiAccess>,
    #[serde(default)]
    color: Option<ConnectionColor>,
    #[serde(default)]
    ssh: Option<RawSsh>,
}

/// The `ssh` block of an entry.
#[derive(Deserialize)]
#[serde(deny_unknown_fields, expecting = "a mapping")]
struct RawSsh {
    host: String,
    #[serde(default)]
    port: Option<u16>,
    user: String,
    #[serde(default, deserialize_with = "empty_text_as_none")]
    password_env: Option<String>,
    #[serde(default, deserialize_with = "empty_text_as_none")]
    private_key_file: Option<String>,
    #[serde(default, deserialize_with = "empty_text_as_none")]
    private_key_env: Option<String>,
    #[serde(default, deserialize_with = "empty_text_as_none")]
    passphrase_env: Option<String>,
    #[serde(default)]
    host_key: Option<String>,
}

/// Parses and validates `powview.yaml` text (or its `.json` variant).
fn parse_config_text(text: &str, file: &str) -> Result<Vec<ManagedConnection>, ConfigError> {
    let raw = if file.ends_with(".json") {
        // A syntax error of serde_json is a fixed text with a position. It quotes no value.
        serde_json::from_str::<Value>(text).map_err(ConfigError::Json)?
    } else {
        yaml_to_value(text)?
    };
    let root: RawFile = match raw {
        Value::Null => return Ok(Vec::new()),
        // serde would also read a sequence as the fields of a struct, in their order.
        Value::Object(_) => serde_path_to_error::deserialize(&raw)
            .map_err(|error| ConfigError::Invalid(path_message("", &error)))?,
        _ => {
            return Err(ConfigError::Invalid(
                "expected a mapping with `connections`".to_owned(),
            ));
        }
    };

    let mut problems = Vec::new();
    let mut accepted = Vec::new();
    for (index, entry) in root.connections.unwrap_or_default().iter().enumerate() {
        let path = format!("connections.{index}");
        if !entry.is_object() {
            problems.push(format!("{path}: expected a mapping"));
            continue;
        }
        let result = serde_path_to_error::deserialize::<_, RawEntry>(entry)
            .map_err(|error| path_message(&path, &error))
            .and_then(|raw| validate_entry(raw, &path));
        match result {
            Ok(connection) => accepted.push((index, connection)),
            Err(problem) => problems.push(problem),
        }
    }

    let mut seen = HashSet::new();
    for (index, connection) in &accepted {
        if !seen.insert(connection.id.as_str()) {
            problems.push(format!(
                "connections.{index}.id: duplicate id \"{}\"",
                connection.id
            ));
        }
    }
    if !problems.is_empty() {
        return Err(ConfigError::Invalid(problems.join("; ")));
    }
    Ok(accepted
        .into_iter()
        .map(|(_, connection)| connection)
        .collect())
}

/// Formats a serde error as `prefix.path: reason`. An empty path is the entry itself, and an empty
/// prefix with an empty path is the file. The reason never shows a value of the file.
fn path_message(prefix: &str, error: &serde_path_to_error::Error<serde_json::Error>) -> String {
    let relative = json_file::error_path(error);
    let path = match (prefix.is_empty(), relative.is_empty()) {
        (true, _) => relative,
        (false, true) => prefix.to_owned(),
        (false, false) => format!("{prefix}.{relative}"),
    };
    json_file::at_path(&path, &json_file::describe_data_error(error.inner()))
}

/// Checks one entry and builds the connection it declares. The message names the first problem.
fn validate_entry(entry: RawEntry, path: &str) -> Result<ManagedConnection, String> {
    let problem = |field: &str, message: &str| format!("{path}.{field}: {message}");
    if !valid_id(&entry.id) {
        return Err(problem(
            "id",
            "use 1 to 40 characters: a-z, 0-9, \"_\" or \"-\"",
        ));
    }
    let url = parse_connection_url(&entry.url).ok_or_else(|| {
        problem(
            "url",
            "use a valid URL such as postgres://user:password@host:5432/database",
        )
    })?;
    let name = match entry.name.as_deref().map(str::trim) {
        Some(name) if !name.is_empty() => {
            if name.chars().count() > 120 {
                return Err(problem("name", "use at most 120 characters"));
            }
            name.to_owned()
        }
        _ => default_connection_name(&url.database, &url.host),
    };
    let password_env = env_name(entry.password_env, &problem, "password_env")?;
    let ssh = match entry.ssh {
        Some(ssh) => Some(validate_ssh(ssh, &format!("{path}.ssh"))?),
        None => None,
    };
    Ok(ManagedConnection {
        id: entry.id,
        name,
        color: entry.color.unwrap_or(ConnectionColor::Neutral),
        host: url.host,
        port: url.port,
        database: url.database,
        user: url.user.unwrap_or_else(|| DEFAULT_USER.to_owned()),
        password: url.password,
        password_env,
        ssl: url.ssl.unwrap_or(DEFAULT_SSL),
        read_only: entry.read_only,
        production: entry.production,
        ai_access: entry.ai_access.unwrap_or(AiAccess::Read),
        ssh,
    })
}

/// Checks an `ssh` block. The message names the first problem.
fn validate_ssh(ssh: RawSsh, path: &str) -> Result<SshSettings, String> {
    let problem = |field: &str, message: &str| format!("{path}.{field}: {message}");
    let host = trimmed_text(&ssh.host, 255).map_err(|message| problem("host", message))?;
    let user = trimmed_text(&ssh.user, 255).map_err(|message| problem("user", message))?;
    let password_env = env_name(ssh.password_env, &problem, "password_env")?;
    let private_key_env = env_name(ssh.private_key_env, &problem, "private_key_env")?;
    let passphrase_env = env_name(ssh.passphrase_env, &problem, "passphrase_env")?;
    let private_key_file = match ssh.private_key_file.map(|file| file.trim().to_owned()) {
        Some(file) if file.is_empty() => {
            return Err(problem("private_key_file", "must not be blank"));
        }
        file => file,
    };
    if let Some(host_key) = &ssh.host_key
        && !valid_host_key(host_key)
    {
        return Err(problem(
            "host_key",
            "must look like SHA256:... (the fingerprint pow/view shows)",
        ));
    }

    let port = ssh.port.unwrap_or(DEFAULT_SSH_PORT);
    if port == 0 {
        return Err(problem("port", "use a port from 1 to 65535"));
    }

    let logins = [
        password_env.is_some(),
        private_key_file.is_some(),
        private_key_env.is_some(),
    ]
    .into_iter()
    .filter(|set| *set)
    .count();
    if logins != 1 {
        return Err(format!(
            "{path}: give exactly one of password_env, private_key_file or private_key_env"
        ));
    }
    if passphrase_env.is_some() && password_env.is_some() {
        return Err(format!(
            "{path}: passphrase_env only applies to a private key"
        ));
    }

    Ok(SshSettings {
        host,
        port,
        user,
        auth: if password_env.is_some() {
            SshAuth::Password
        } else {
            SshAuth::Key
        },
        password: None,
        private_key: None,
        passphrase: None,
        host_key: ssh.host_key,
        password_env,
        private_key_env,
        private_key_file,
        passphrase_env,
    })
}

/// Trims a text that must not be blank and must fit in `max` characters.
fn trimmed_text(value: &str, max: usize) -> Result<String, &'static str> {
    let text = value.trim();
    if text.is_empty() {
        return Err("must not be blank");
    }
    if text.chars().count() > max {
        return Err("use at most 255 characters");
    }
    Ok(text.to_owned())
}

/// Checks an environment variable name, when one is given.
fn env_name(
    value: Option<String>,
    problem: &impl Fn(&str, &str) -> String,
    field: &str,
) -> Result<Option<String>, String> {
    match value {
        Some(name) if !valid_env_name(&name) => Err(problem(
            field,
            "use an environment variable name: a letter or _, then letters, digits or _",
        )),
        value => Ok(value),
    }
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

/// Reads `powview.yaml`. A missing file means no managed connections. A file that cannot be read
/// or does not validate is logged and returns `None`, so the stored connections stay as they are.
fn load_managed_connections(settings: &DataSettings) -> Option<Vec<ManagedConnection>> {
    let file = settings.config_file().to_string_lossy().into_owned();
    let text = match json_file::read_text(settings.config_file()) {
        Ok(text) => text,
        Err(FileError::Io { error, .. }) if error.kind() == std::io::ErrorKind::NotFound => {
            return Some(Vec::new());
        }
        Err(error) => {
            tracing::warn!(
                "[powview] cannot read {file}, ignoring it: {}",
                error.reason()
            );
            return None;
        }
    };
    match parse_config_text(&text, &file) {
        Ok(managed) => Some(managed),
        Err(error) => {
            // The message is logged as it is, without redaction, because the only value of the file
            // in it is an id that is there twice. Each entry error names its path and its reason,
            // and the reason is either a text of ours or a serde text from `describe_data_error`. The YAML scanner quotes at most
            // one character, in `unexpected character`. serde_json's syntax errors are fixed texts.
            tracing::warn!("[powview] ignoring invalid {file}: {error}");
            None
        }
    }
}

/// Merges `powview.yaml` into the stored connections. Returns true when the list changed and
/// must be written. A file that is not valid changes nothing.
pub(super) fn reconcile_file(
    settings: &DataSettings,
    connections: &mut Vec<ConnectionConfig>,
) -> Result<bool, StoreError> {
    match load_managed_connections(settings) {
        Some(managed) => reconcile_managed(settings, connections, &managed),
        None => Ok(false),
    }
}

/// Makes the managed entries in `connections.json` match `powview.yaml`: add
/// or update the ones in the file, drop the managed ones that are gone.
///
/// Returns true when anything changed. Ids are the key, so a UI connection
/// with the same id becomes managed. Only its times stay.
fn reconcile_managed(
    settings: &DataSettings,
    connections: &mut Vec<ConnectionConfig>,
    managed: &[ManagedConnection],
) -> Result<bool, StoreError> {
    let before = connections.clone();
    let wanted: HashSet<&str> = managed.iter().map(|entry| entry.id.as_str()).collect();
    connections.retain(|connection| !connection.managed || wanted.contains(connection.id.as_str()));
    let now = Timestamp::now();
    for definition in managed {
        let index = connections
            .iter()
            .position(|connection| connection.id == definition.id);
        let previous = index.map(|index| &connections[index]);
        let password = match previous {
            // The same password keeps its stored text. Encrypting it again would give a new text
            // and a write on every read.
            Some(previous)
                if store::same_secret(
                    settings,
                    previous.password.as_deref(),
                    definition.password.as_deref(),
                ) =>
            {
                previous.password.clone()
            }
            _ => store::seal_at_load(settings, definition.password.as_deref())?,
        };
        let next = ConnectionConfig {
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
            ssh: definition.ssh.clone().map(|ssh| {
                with_learned_host_key(ssh, previous.and_then(|previous| previous.ssh.as_ref()))
            }),
            managed: true,
            created_at: previous.map_or(now, |previous| previous.created_at),
            last_used_at: previous.and_then(|previous| previous.last_used_at),
        };
        match index {
            Some(index) => connections[index] = next,
            None => connections.push(next),
        }
    }
    Ok(*connections != before)
}

// ---------------------------------------------------------------------------
// YAML 1.2 to JSON
// ---------------------------------------------------------------------------

fn yaml_to_value(text: &str) -> Result<Value, ConfigError> {
    // Duplicate keys keep the last value instead of rejecting the file.
    let mut parser = saphyr_parser::Parser::new_from_str(text);
    let mut loader = saphyr::YamlLoader::<saphyr::Yaml>::default();
    loader.allow_duplicate_keys(true);
    parser
        .load(&mut loader, true)
        .map_err(|error| ConfigError::Yaml(YamlError::Scan(error)))?;
    if let Some(error) = loader.error() {
        return Err(ConfigError::Yaml(YamlError::Scan(error.clone())));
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
        Yaml::Value(Scalar::FloatingPoint(value)) => serde_json::Number::from_f64(value.0)
            .map(Value::Number)
            .ok_or_else(|| value_error("a number cannot be .inf or .nan")),
        Yaml::Value(Scalar::String(value)) => Ok(Value::String(value.to_string())),
        Yaml::Sequence(sequence) => Ok(Value::Array(
            sequence
                .iter()
                .map(yaml_node_to_value)
                .collect::<Result<_, _>>()?,
        )),
        Yaml::Mapping(mapping) => {
            let mut object = serde_json::Map::new();
            // YAML merge keys (`<<`): a mapping or a sequence of mappings fills in the keys
            // that are not set explicitly, and earlier mappings win.
            let mut merges: Vec<&saphyr::Yaml> = Vec::new();
            for (key, value) in mapping.iter() {
                let name = yaml_key_to_string(key)?;
                if name == "<<" {
                    match value {
                        Yaml::Sequence(sequence) => merges.extend(sequence),
                        _ => merges.push(value),
                    }
                } else {
                    object.insert(name, yaml_node_to_value(value)?);
                }
            }
            for source in merges {
                let Value::Object(resolved) = yaml_node_to_value(source)? else {
                    return Err(value_error(
                        "a merge key (<<) takes a mapping or a list of mappings",
                    ));
                };
                for (key, value) in resolved {
                    object.entry(key).or_insert(value);
                }
            }
            Ok(Value::Object(object))
        }
        Yaml::Tagged(_, value) => yaml_node_to_value(value),
        // The parser gives this only when it does not resolve scalars early, which `yaml_to_value`
        // never asks for. The error keeps a number from becoming text without a message.
        Yaml::Representation(..) => Err(value_error("unresolved YAML scalar")),
        Yaml::Alias(_) => Err(value_error("unresolved YAML alias")),
        Yaml::BadValue => Err(value_error("invalid YAML scalar")),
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
        _ => Err(value_error("YAML mapping keys must be scalars")),
    }
}

/// The SSH settings of a managed entry. A host key in the file wins. Without one, the key that the
/// first sign-in learned stays, as long as the entry still names the SSH host and port that it was
/// learned for. Any other change of host or port drops it.
fn with_learned_host_key(mut ssh: SshSettings, previous: Option<&SshSettings>) -> SshSettings {
    if ssh.host_key.is_none()
        && let Some(previous) = previous
        && previous.host == ssh.host
        && previous.port == ssh.port
    {
        ssh.host_key.clone_from(&previous.host_key);
    }
    ssh
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connections::store::tests::{cleanup, context, saved_connection, write_store};
    use crate::connections::store::{
        encrypt, get_connection, list_connections, resolve_password_with,
    };
    use crate::connections::types::{AiAccess, ConnectionColor, SshAuth, SshSettings, SslMode};
    use crate::json_file::BYTE_ORDER_MARK;
    use serde_json::json;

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
            context.config_file(),
            "connections:\n  - id: prod\n    url: postgres://app:s3cret@db.invalid:5432/app\n",
        )
        .expect("config");
        let loaded = get_connection(&context, "prod").expect("load");
        assert_eq!(loaded.password.as_deref(), Some(stored.as_str()));
        assert_eq!(
            resolve_password_with(&context, &loaded, |_| Ok(None)).expect("resolves"),
            Some("s3cret".to_owned())
        );

        std::fs::write(
            context.config_file(),
            "connections:\n  - id: prod\n    url: postgres://app:changed@db.invalid:5432/app\n",
        )
        .expect("config");
        let changed = get_connection(&context, "prod").expect("load");
        assert_ne!(changed.password.as_deref(), Some(stored.as_str()));
        assert_eq!(
            resolve_password_with(&context, &changed, |_| Ok(None)).expect("resolves"),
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
            context.config_file(),
            "connections:\n  - id: prod\n    name: New\n    url: postgres://app@db.invalid/app\n    read_only: true\n",
        )
        .expect("config");
        let all = list_connections(&context).expect("list");
        assert_eq!(all.len(), 1);
        let prod = &all[0];
        assert_eq!(prod.name, "New");
        assert_eq!(
            prod.created_at,
            "2024-01-01T00:00:00.000Z".parse().expect("a time")
        );
        assert_eq!(
            prod.last_used_at,
            Some("2024-02-01T00:00:00.000Z".parse().expect("a time"))
        );
        assert!(prod.managed);
        cleanup(&context);
    }

    #[test]
    fn a_tunnel_that_is_gone_from_the_file_is_gone_from_the_store() {
        let context = context("ssh-gone");
        let entry = "connections:\n  - id: prod\n    url: postgres://app@localhost/app\n";
        let ssh =
            "    ssh: { host: bastion.invalid, user: jump, password_env: BASTION_PASSWORD }\n";
        std::fs::write(context.config_file(), format!("{entry}{ssh}")).expect("config");
        assert!(list_connections(&context).expect("list")[0].ssh.is_some());
        std::fs::write(context.config_file(), entry).expect("config");
        assert!(list_connections(&context).expect("list")[0].ssh.is_none());
        cleanup(&context);
    }

    #[test]
    fn a_file_with_the_wrong_shape_is_described_without_type_names() {
        for (text, message) in [
            ("- one\n", "expected a mapping with `connections`"),
            ("connections: [one]\n", "connections.0: expected a mapping"),
        ] {
            let error = parse_config_text(text, "powview.yaml").expect_err("not valid");
            assert_eq!(error.to_string(), message);
        }
    }

    #[test]
    fn a_ui_connection_with_the_same_id_becomes_managed() {
        let context = context("adopt");
        write_store(&context, &saved_connection());
        std::fs::write(
            context.config_file(),
            "connections:\n  - id: saved1\n    url: postgres://app@db.invalid/app\n",
        )
        .expect("config");
        let all = list_connections(&context).expect("list");
        assert_eq!(all.len(), 1);
        assert!(all[0].managed);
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
            context.config_file(),
            "connections:\n  - id: a\n    ai_access: nope\n",
        )
        .expect("config");
        let all = list_connections(&context).expect("list");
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
        assert!(list_connections(&context).expect("list").is_empty());
        cleanup(&context);
    }

    #[test]
    fn config_parser_accepts_valid_files_and_lists_problems() {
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
            "connections.0.databases: unknown field `databases`, expected one of `id`, `name`, `url`, `password_env`, `read_only`, `production`, `ai_access`, `color`, `ssh`"
        );

        let error = parse_config_text("connections:\n  - id: a\n", "powview.yaml")
            .expect_err("missing url");
        assert_eq!(error.to_string(), "connections.0: missing field `url`");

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

        // YAML 1.2: `on` is a string, not a boolean.
        assert!(
            parse_config_text(
                "connections:\n  - id: a\n    url: postgres://u@h/d\n    read_only: on\n",
                "powview.yaml"
            )
            .is_err(),
            "YAML 1.1 booleans must not be accepted"
        );

        // Duplicate keys keep the last value.
        let duplicate = parse_config_text(
            "connections:\n  - id: a\n    url: postgres://u@h/d\n    read_only: true\n    read_only: false\n",
            "powview.yaml",
        )
        .expect("duplicate keys keep the last value");
        assert!(!duplicate[0].read_only);
    }

    #[test]
    fn yaml_anchors_aliases_and_merge_keys_resolve() {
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

        // Only mappings merge.
        for source in ["5", "[{ read_only: true }, 5]"] {
            let error = parse_config_text(
                &format!(
                    "connections:\n  - id: prod\n    url: postgres://u@h/d\n    <<: {source}\n"
                ),
                "powview.yaml",
            )
            .expect_err("not a mapping");
            assert_eq!(
                error.to_string(),
                "a merge key (<<) takes a mapping or a list of mappings"
            );
        }

        // An alias without an anchor invalidates the file.
        assert!(
            parse_config_text(
                "connections:\n  - id: prod\n    url: postgres://u@h/d\n    name: *missing\n",
                "powview.yaml",
            )
            .is_err()
        );
    }

    #[test]
    fn a_number_without_a_finite_value_is_refused() {
        for number in [".inf", "-.inf", ".nan"] {
            let error = parse_config_text(
                &format!(
                    "connections:\n  - id: prod\n    url: postgres://u@h/d\n    name: {number}\n"
                ),
                "powview.yaml",
            )
            .expect_err("not a finite number");
            assert_eq!(error.to_string(), "a number cannot be .inf or .nan");
        }
    }

    #[test]
    fn config_ssh_blocks_are_validated() {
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
        assert_eq!(error.to_string(), "connections.0.ssh: missing field `user`");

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
    fn ssh_checks_report_one_problem_per_entry() {
        const BASE: &str =
            "connections:\n  - id: prod\n    url: postgresql://app@db.internal:5432/app\n";
        // A port above 65535 is a type problem: serde stops at the field.
        let error = parse_config_text(
            &format!("{BASE}    ssh:\n      host: b\n      user: u\n      port: 70000\n"),
            "powview.yaml",
        )
        .expect_err("port out of range");
        assert_eq!(
            error.to_string(),
            "connections.0.ssh.port: invalid value, expected u16"
        );
        // Port 0 is refused before the login method is checked, so the first problem is the one named.
        let error = parse_config_text(
            &format!("{BASE}    ssh:\n      host: b\n      user: u\n      port: 0\n"),
            "powview.yaml",
        )
        .expect_err("port zero and no login method");
        assert_eq!(
            error.to_string(),
            "connections.0.ssh.port: use a port from 1 to 65535"
        );
        // A port that is not a number names the field and the type it needs.
        let error = parse_config_text(
            &format!("{BASE}    ssh:\n      host: b\n      user: u\n      port: much\n"),
            "powview.yaml",
        )
        .expect_err("bad port type");
        assert_eq!(
            error.to_string(),
            "connections.0.ssh.port: invalid value, expected u16"
        );
        // An empty text is no value, so the empty password_env is not a login method and the
        // passphrase has no complaint of its own.
        let error = parse_config_text(
            &format!(
                "{BASE}    ssh:\n      host: b\n      user: u\n      password_env: \"\"\n      passphrase_env: P\n"
            ),
            "powview.yaml",
        )
        .expect_err("empty password_env is no login");
        assert_eq!(
            error.to_string(),
            "connections.0.ssh: give exactly one of password_env, private_key_file or private_key_env"
        );
    }

    #[test]
    fn empty_powview_yaml_texts_are_not_sent() {
        const BASE: &str = "connections:\n  - id: prod\n    url: postgres://app@db.internal/app\n";
        // An empty `password_env` is no login, so the key file is the one login method.
        for line in [
            "      password_env: \"\"\n",
            "      password_env: ~\n",
            "      password_env:\n",
        ] {
            let parsed = parse_config_text(
                &format!(
                    "{BASE}    ssh:\n      host: b\n      user: u\n{line}      private_key_file: /run/keys/b\n"
                ),
                "powview.yaml",
            )
            .expect("an empty password_env is not sent");
            let ssh = parsed[0].ssh.as_ref().expect("ssh");
            assert_eq!(ssh.auth, SshAuth::Key, "{line}");
            assert_eq!(ssh.password_env, None, "{line}");
            assert_eq!(ssh.private_key_file.as_deref(), Some("/run/keys/b"));
        }

        // An empty key variable, key file or passphrase variable is no value either.
        let parsed = parse_config_text(
            &format!(
                "{BASE}    ssh:\n      host: b\n      user: u\n      password_env: A\n      private_key_env: \"\"\n      private_key_file: \"\"\n      passphrase_env: \"\"\n"
            ),
            "powview.yaml",
        )
        .expect("empty key texts are not sent");
        let ssh = parsed[0].ssh.as_ref().expect("ssh");
        assert_eq!(ssh.auth, SshAuth::Password);
        assert_eq!(ssh.private_key_env, None);
        assert_eq!(ssh.private_key_file, None);
        assert_eq!(ssh.passphrase_env, None);

        let parsed = parse_config_text(
            &format!(
                "{BASE}    ssh:\n      host: b\n      user: u\n      private_key_env: K\n      passphrase_env: \"\"\n"
            ),
            "powview.yaml",
        )
        .expect("an empty passphrase_env is not sent");
        assert_eq!(parsed[0].ssh.as_ref().expect("ssh").passphrase_env, None);

        // A connection's own `password_env`: an empty text and `null` are no value.
        for line in ["    password_env: \"\"\n", "    password_env: ~\n"] {
            let parsed = parse_config_text(
                &format!("connections:\n  - id: a\n    url: postgres://u@h/d\n{line}"),
                "powview.yaml",
            )
            .expect("not sent");
            assert_eq!(parsed[0].password_env, None, "{line}");
        }

        // A password in the URL: an empty one is no password, one of spaces is a password.
        let parsed = parse_config_text(
            "connections:\n  - id: a\n    url: postgres://u:@h/d\n",
            "powview.yaml",
        )
        .expect("empty URL password");
        assert_eq!(parsed[0].password, None);
        let parsed = parse_config_text(
            "connections:\n  - id: a\n    url: postgres://u:%20@h/d\n",
            "powview.yaml",
        )
        .expect("spaces in the URL password");
        assert_eq!(parsed[0].password.as_deref(), Some(" "));
    }

    #[test]
    fn powview_yaml_texts_of_spaces_are_values_and_refused_when_invalid() {
        const BASE: &str = "connections:\n  - id: prod\n    url: postgres://app@db.internal/app\n";
        let env_name_message =
            "use an environment variable name: a letter or _, then letters, digits or _";
        let error = parse_config_text(
            "connections:\n  - id: a\n    url: postgres://u@h/d\n    password_env: \" \"\n",
            "powview.yaml",
        )
        .expect_err("a space is not a name");
        assert_eq!(
            error.to_string(),
            format!("connections.0.password_env: {env_name_message}")
        );

        let error = parse_config_text(
            &format!(
                "{BASE}    ssh:\n      host: b\n      user: u\n      password_env: A\n      passphrase_env: \" \"\n"
            ),
            "powview.yaml",
        )
        .expect_err("a space is not a name");
        assert_eq!(
            error.to_string(),
            format!("connections.0.ssh.passphrase_env: {env_name_message}")
        );

        let error = parse_config_text(
            &format!(
                "{BASE}    ssh:\n      host: b\n      user: u\n      private_key_file: \" \"\n"
            ),
            "powview.yaml",
        )
        .expect_err("a blank file");
        assert_eq!(
            error.to_string(),
            "connections.0.ssh.private_key_file: must not be blank"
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
            context.config_file(),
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
            context.config_file(),
            "connections:\n  - id: a\n    ai_access: nope\n",
        )
        .expect("config");
        assert!(load_managed_connections(&context).is_none());
        cleanup(&context);
    }

    #[test]
    fn every_bad_entry_is_named_in_one_message() {
        let error = parse_config_text(
            "connections:\n  - id: Bad Id\n    url: postgres://u@h/d\n  - id: good\n    url: postgres://u@h/d\n  - id: good\n    url: postgres://u@h/e\n  - id: other\n    url: mysql://u@h/d\n",
            "powview.yaml",
        )
        .expect_err("three problems");
        assert_eq!(
            error.to_string(),
            "connections.0.id: use 1 to 40 characters: a-z, 0-9, \"_\" or \"-\"; \
             connections.3.url: use a valid URL such as postgres://user:password@host:5432/database; \
             connections.2.id: duplicate id \"good\""
        );
    }

    #[test]
    fn a_number_where_an_id_belongs_is_refused_as_a_number() {
        let error = parse_config_text(
            "connections:\n  - id: 123\n    url: postgres://u@h/d\n",
            "powview.yaml",
        )
        .expect_err("a YAML number is not a string");
        assert_eq!(
            error.to_string(),
            "connections.0.id: invalid value, expected a string"
        );
    }

    #[test]
    fn a_null_connections_key_means_no_connections() {
        assert!(
            parse_config_text("connections:\n", "powview.yaml")
                .expect("null list")
                .is_empty()
        );
        assert!(
            parse_config_text("# only a comment\n", "powview.yaml")
                .expect("empty file")
                .is_empty()
        );
    }

    #[test]
    fn a_message_about_powview_yaml_never_holds_a_value_and_keeps_its_reason() {
        const SECRET: &str = "hunter2";
        // Each case puts the secret where a value is wrong. It is given as YAML and as JSON, and
        // both must give the same message: the path and the reason, and never the secret.
        let cases = [
            (
                "connections:\n  - id: a\n    url: postgres://u@h/d\n    ssh:\n      host: b\n      user: u\n      password_env: A\n      port: hunter2\n",
                r#"{"connections": [{"id": "a", "url": "postgres://u@h/d", "ssh": {"host": "b", "user": "u", "password_env": "A", "port": "hunter2"}}]}"#,
                "connections.0.ssh.port: invalid value, expected u16",
            ),
            (
                "connections:\n  - id: a\n    url: postgres://u@h/d\n    ai_access: hunter2\n",
                r#"{"connections": [{"id": "a", "url": "postgres://u@h/d", "ai_access": "hunter2"}]}"#,
                "connections.0.ai_access: invalid value, expected one of `off`, `read`, `write`",
            ),
            (
                "connections:\n  - id: a\n    url: postgres://u@h/d\n    color: hunter2\n",
                r#"{"connections": [{"id": "a", "url": "postgres://u@h/d", "color": "hunter2"}]}"#,
                "connections.0.color: invalid value, expected one of `neutral`, `blue`, `emerald`, `amber`, `rose`, `violet`, `cyan`, `orange`",
            ),
            (
                "connections:\n  - id: a\n    url: postgres://u@h/d\n    read_only: hunter2\n",
                r#"{"connections": [{"id": "a", "url": "postgres://u@h/d", "read_only": "hunter2"}]}"#,
                "connections.0.read_only: invalid value, expected a boolean",
            ),
            (
                "connections:\n  - id: [hunter2]\n    url: postgres://u@h/d\n",
                r#"{"connections": [{"id": ["hunter2"], "url": "postgres://u@h/d"}]}"#,
                "connections.0.id: invalid value, expected a string",
            ),
            (
                "connections: hunter2\n",
                r#"{"connections": "hunter2"}"#,
                "connections: invalid value, expected a sequence",
            ),
            (
                "connections:\n  - hunter2\n",
                r#"{"connections": ["hunter2"]}"#,
                "connections.0: expected a mapping",
            ),
            (
                "connections:\n  - id: a\n    url: postgres://u@h/d\n    password: hunter2\n",
                r#"{"connections": [{"id": "a", "url": "postgres://u@h/d", "password": "hunter2"}]}"#,
                "connections.0.password: unknown field `password`, expected one of `id`, `name`, `url`, `password_env`, `read_only`, `production`, `ai_access`, `color`, `ssh`",
            ),
            (
                "connections:\n  - id: a\n    url: postgres://u@h/d\n    ssh:\n      host: b\n      user: u\n      password: hunter2\n",
                r#"{"connections": [{"id": "a", "url": "postgres://u@h/d", "ssh": {"host": "b", "user": "u", "password": "hunter2"}}]}"#,
                "connections.0.ssh.password: unknown field `password`, expected one of `host`, `port`, `user`, `password_env`, `private_key_file`, `private_key_env`, `passphrase_env`, `host_key`",
            ),
        ];
        for (yaml, json, expected) in cases {
            for (file, text) in [("powview.yaml", yaml), ("powview.json", json)] {
                let message = parse_config_text(text, file)
                    .expect_err("the value is wrong")
                    .to_string();
                assert_eq!(message, expected, "{file}");
                assert!(!message.contains(SECRET), "{file}: {message}");
            }
        }
    }

    #[test]
    fn a_syntax_error_next_to_a_password_never_quotes_the_line() {
        const SECRET: &str = "hunter2";
        // The line after the URL with the password is the one that fails.
        let yaml = "connections:\n  - id: a\n    url: postgres://app:hunter2@db/app\n  - id: \"b\n    url: x\n";
        let json = "{\"connections\": [{\"id\": \"a\", \"url\": \"postgres://app:hunter2@db/app\"}\n {\"id\": \"b\"}]}";
        let yaml_error = parse_config_text(yaml, "powview.yaml").expect_err("YAML syntax");
        assert!(matches!(yaml_error, ConfigError::Yaml(_)), "{yaml_error}");
        assert!(yaml_error.to_string().contains("line"), "{yaml_error}");
        assert!(!yaml_error.to_string().contains(SECRET), "{yaml_error}");
        let json_error = parse_config_text(json, "powview.json").expect_err("JSON syntax");
        assert!(matches!(json_error, ConfigError::Json(_)), "{json_error}");
        assert!(json_error.to_string().contains("line"), "{json_error}");
        assert!(!json_error.to_string().contains(SECRET), "{json_error}");
    }

    #[test]
    fn a_byte_order_mark_is_skipped_when_powview_yaml_is_read() {
        let context = context("config-bom");
        std::fs::write(
            context.config_file(),
            [
                BYTE_ORDER_MARK,
                b"connections:\n  - id: a\n    url: postgres://u@h/d\n",
            ]
            .concat(),
        )
        .expect("config");
        let managed = load_managed_connections(&context).expect("a mark is skipped");
        assert_eq!(
            managed
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            vec!["a"]
        );
        cleanup(&context);
    }

    #[test]
    fn a_file_of_only_a_byte_order_mark_is_an_empty_powview_yaml() {
        let context = context("config-bom-only");
        std::fs::write(context.config_file(), BYTE_ORDER_MARK).expect("config");
        assert_eq!(
            load_managed_connections(&context).expect("empty"),
            Vec::new()
        );
        cleanup(&context);
    }

    #[test]
    fn a_powview_yaml_that_is_not_utf8_is_ignored() {
        let context = context("config-refused");
        std::fs::write(
            context.config_file(),
            b"connections:\n  - id: a\n    url: postgres://u@h/d\n    name: caf\xff\n",
        )
        .expect("config");
        assert!(load_managed_connections(&context).is_none());
        cleanup(&context);
    }

    #[test]
    fn a_bad_url_is_never_echoed_with_its_password() {
        let error = parse_config_text(
            "connections:\n  - id: a\n    url: mysql://app:hunter2-secret@db/app\n",
            "powview.yaml",
        )
        .expect_err("not a postgres URL");
        assert_eq!(
            error.to_string(),
            "connections.0.url: use a valid URL such as postgres://user:password@host:5432/database"
        );
        assert!(!error.to_string().contains("hunter2"), "{error}");
    }
}
