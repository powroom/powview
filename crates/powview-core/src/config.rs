//! Environment configuration.
//!
//! The caller reads an environment variable with [`env_value`] and passes its
//! value to the function that parses it, so the rules can be tested without
//! touching process state. Every setting is parsed in this module, and the
//! server parses them once at startup. The variables and their owners are:
//!
//! | Variable | Owner |
//! | --- | --- |
//! | `PORT`, `HOST`, `POWVIEW_ALLOWED_HOSTS` | server listener |
//! | `POWVIEW_AUTH`, `POWVIEW_ADMIN_USER`, `POWVIEW_ADMIN_PASSWORD` | sign-in |
//! | `POWVIEW_DATA_DIR`, `POWVIEW_SECRET` | data folder and saved-password key |
//! | `POWVIEW_MAX_IMPORT_MB` | CSV import |
//! | `POWVIEW_MAX_RESTORE_MB` | restore |
//! | `POWVIEW_SESSION_DAYS` | sessions |
//! | `POWVIEW_CONFIG`, `POWVIEW_CONNECTIONS` | config and store |
//! | `POWVIEW_PG_DUMP`, `POWVIEW_PG_BIN` | dump and restore |
//! | `POWVIEW_MAX_JOBS`, `POWVIEW_JOB_RETENTION_HOURS` | jobs |
//! | `POWVIEW_SECURE_COOKIES`, `POWVIEW_TRUST_PROXY` | HTTP utilities |
//! | `POWVIEW_INSTALL`, `POWVIEW_UPDATE_CHECK`, `POWVIEW_UPDATE_URL` | update check |
//!
//! The CLI-only `POWVIEW_URL` and `POWVIEW_TOKEN` are not read here.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::net::{IpAddr, Ipv6Addr};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use crate::auth::password::checked_username;
use crate::connections::url::has_connection_url_scheme;

/// The port pow/view listens on when `PORT` is not set.
pub const DEFAULT_PORT: u16 = 3333;

/// The address pow/view listens on when `HOST` is not set.
pub(crate) const DEFAULT_HOST: &str = "127.0.0.1";

/// Default for `POWVIEW_MAX_IMPORT_MB`, in whole megabytes.
pub const DEFAULT_MAX_IMPORT_MB: u64 = 200;

/// Default for `POWVIEW_MAX_RESTORE_MB`, in whole megabytes.
pub const DEFAULT_MAX_RESTORE_MB: u64 = 2048;

/// The import limit when `POWVIEW_MAX_IMPORT_MB` is not set.
pub const DEFAULT_IMPORT_LIMIT: UploadLimit = UploadLimit {
    setting: IMPORT_LIMIT_SETTING,
    megabytes: DEFAULT_MAX_IMPORT_MB,
    bytes: DEFAULT_MAX_IMPORT_MB as usize * MEBIBYTE as usize,
};

/// The restore limit when `POWVIEW_MAX_RESTORE_MB` is not set.
pub const DEFAULT_RESTORE_LIMIT: UploadLimit = UploadLimit {
    setting: RESTORE_LIMIT_SETTING,
    megabytes: DEFAULT_MAX_RESTORE_MB,
    bytes: DEFAULT_MAX_RESTORE_MB as usize * MEBIBYTE as usize,
};

const IMPORT_LIMIT_SETTING: &str = "POWVIEW_MAX_IMPORT_MB";
const RESTORE_LIMIT_SETTING: &str = "POWVIEW_MAX_RESTORE_MB";

/// Default for `POWVIEW_SESSION_DAYS`.
pub const DEFAULT_SESSION_DAYS: u32 = 30;

/// Default for `POWVIEW_MAX_JOBS`.
pub const DEFAULT_MAX_JOBS: NonZeroUsize = NonZeroUsize::new(3).unwrap();

/// The largest value `POWVIEW_MAX_JOBS` accepts.
pub const MAX_RUNNING_JOBS: NonZeroUsize = NonZeroUsize::new(10).unwrap();

/// Default for `POWVIEW_JOB_RETENTION_HOURS`.
pub const DEFAULT_JOB_RETENTION_HOURS: u64 = 24;

/// How long a finished job is kept when `POWVIEW_JOB_RETENTION_HOURS` is not set.
pub const DEFAULT_JOB_RETENTION: Duration = Duration::from_hours(DEFAULT_JOB_RETENTION_HOURS);

/// `POWVIEW_UPDATE_URL` when it is unset or empty.
pub const DEFAULT_RELEASE_URL: &str =
    "https://api.github.com/repos/powroom/powview/releases/latest";

/// How `POWVIEW_SECURE_COOKIES` treats the `Secure` cookie attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecureCookieMode {
    /// `auto` (the default): `Secure` follows the request protocol and
    /// `X-Forwarded-Proto`.
    Auto,
    /// `true`: always send `Secure`.
    Always,
    /// `false`: never send `Secure`.
    Never,
}

/// How pow/view was installed, from `POWVIEW_INSTALL`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallMethod {
    /// The Docker image sets this.
    Docker,
    /// The npm launcher sets this.
    Npm,
    /// Anything else, including unset.
    Source,
}

/// One entry of `POWVIEW_CONNECTIONS`, split but not URL-validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConnectionSeed {
    /// The entry's 1-based position among the non-empty entries, used by the
    /// "ignoring invalid connection #N" warning.
    pub number: usize,
    /// The `Name=` prefix, trimmed, or `None` for a bare URL.
    pub name: Option<String>,
    /// The URL text. The caller validates it with the connection URL parser.
    pub url: String,
}

/// Reads a setting from the process environment.
///
/// Unset or empty gives `None`, so every setting falls back to its default
/// when it is set to the empty string. A value that is not valid Unicode is an
/// error, never `None`. The message does not quote it, because this function
/// also reads secrets.
///
/// # Errors
/// [`SettingError`] when the value is not valid Unicode.
pub fn env_value(variable: &str) -> Result<Option<String>, SettingError> {
    text_value(variable, std::env::var_os(variable))
}

/// The text of `value`, which was read from `variable`. The rules are those of [`env_value`].
pub(crate) fn text_value(
    variable: &str,
    value: Option<OsString>,
) -> Result<Option<String>, SettingError> {
    match value {
        None => Ok(None),
        Some(value) if value.is_empty() => Ok(None),
        Some(value) => match value.into_string() {
            Ok(text) => Ok(Some(text)),
            Err(_) => Err(SettingError::without_value(
                variable,
                "valid Unicode text".to_owned(),
            )),
        },
    }
}

/// Whether a read with [`env_value`] found a value. A variable that is set but not Unicode counts:
/// it does hold a value, and the caller reports why that value cannot be used.
pub(crate) fn env_is_set(read: &Result<Option<String>, SettingError>) -> bool {
    !matches!(read, Ok(None))
}

/// `PORT`: a whole number from 1 to 65535, default [`DEFAULT_PORT`].
///
/// # Errors
/// [`SettingError`] when the value is not such a number.
pub fn port(value: Option<&str>) -> Result<u16, SettingError> {
    whole_number(
        "PORT",
        value,
        DEFAULT_PORT,
        (1, u16::MAX),
        "a whole number from 1 to 65535",
    )
}

/// The `HOST` setting, defaulting to [`DEFAULT_HOST`]. The value is not checked here: the listener
/// refuses an address that it cannot use.
pub fn hostname(value: Option<&str>) -> &str {
    value.unwrap_or(DEFAULT_HOST)
}

/// The canonical form of a host name, as it is kept in the allowlist and compared with a `Host`
/// header.
///
/// The text is lowercased. An IPv6 address, with or without brackets, becomes `[` and `]` around
/// the text of [`Ipv6Addr`], so `[FD00:0:0::1]`, `fd00::1` and `[fd00::1]` are the same host. A
/// name and an IPv4 address are only lowercased.
pub fn canonical_host(host: &str) -> String {
    let lowercase = host.to_lowercase();
    match unbracketed(&lowercase).parse::<Ipv6Addr>() {
        Ok(address) => format!("[{address}]"),
        Err(_) => lowercase,
    }
}

/// The text inside the brackets of `[…]`, or the text itself when it has no brackets.
fn unbracketed(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(host)
}

/// Builds the set of accepted `Host` header names, in canonical form (see [`canonical_host`]).
///
/// `localhost`, `127.0.0.1` and `[::1]` always work. `POWVIEW_ALLOWED_HOSTS`
/// is split on commas, each value is trimmed and empty values are dropped. The
/// listener hostname is trimmed and added, unless it is empty or the unspecified
/// address of either family (`0.0.0.0` or `::`): a client never sends that as
/// its `Host`.
pub fn allowed_hosts(value: Option<&str>, hostname: &str) -> BTreeSet<String> {
    let mut hosts = BTreeSet::new();
    for host in ["localhost", "127.0.0.1", "[::1]"] {
        hosts.insert(host.to_owned());
    }
    if let Some(value) = value {
        for host in value.split(',') {
            let host = host.trim();
            if !host.is_empty() {
                hosts.insert(canonical_host(host));
            }
        }
    }
    let hostname = hostname.trim();
    if !hostname.is_empty() && !is_unspecified(hostname) {
        hosts.insert(canonical_host(hostname));
    }
    hosts
}

/// Whether `host` is `0.0.0.0` or `::`, with or without brackets.
fn is_unspecified(host: &str) -> bool {
    unbracketed(host)
        .parse::<IpAddr>()
        .is_ok_and(|address| address.is_unspecified())
}

/// A setting whose value cannot be used.
///
/// Its `Display` text is the message printed at startup: it names the
/// variable and says what is wrong. A value that must stay secret is not
/// quoted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingError {
    variable: String,
    problem: Problem,
}

/// What is wrong with a setting.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Problem {
    /// The value is refused. `value` is `None` when it must not be quoted.
    Rejected {
        value: Option<String>,
        expected: String,
    },
    /// A relative value cannot be made absolute, because the working directory cannot be read.
    WorkingDirectory { error: String },
}

impl SettingError {
    fn new(variable: &str, value: &str, expected: String) -> Self {
        Self {
            variable: variable.to_owned(),
            problem: Problem::Rejected {
                value: Some(value.to_owned()),
                expected,
            },
        }
    }

    /// An error for a rejected value that is not quoted in the message.
    fn without_value(variable: &str, expected: String) -> Self {
        Self {
            variable: variable.to_owned(),
            problem: Problem::Rejected {
                value: None,
                expected,
            },
        }
    }

    /// An error for a setting whose relative value cannot be made absolute.
    fn working_directory(variable: &str, error: &std::io::Error) -> Self {
        Self {
            variable: variable.to_owned(),
            problem: Problem::WorkingDirectory {
                error: error.to_string(),
            },
        }
    }
}

impl std::fmt::Display for SettingError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let variable = &self.variable;
        match &self.problem {
            Problem::Rejected {
                value: Some(value),
                expected,
            } => write!(
                formatter,
                "[powview] {variable} must be {expected}, not \"{value}\". Fix it or unset it."
            ),
            Problem::Rejected {
                value: None,
                expected,
            } => write!(
                formatter,
                "[powview] {variable} must be {expected}. Fix it or unset it."
            ),
            Problem::WorkingDirectory { error } => write!(
                formatter,
                "[powview] {variable} cannot be made absolute, because the working directory cannot be read ({error}). Set {variable} to an absolute path."
            ),
        }
    }
}

impl std::error::Error for SettingError {}

/// One mebibyte in bytes.
const MEBIBYTE: u64 = 1024 * 1024;

/// The fewest characters `POWVIEW_SECRET` may have when it is set.
pub const MIN_SECRET_CHARACTERS: usize = 16;

/// The largest whole number of megabytes whose byte count fits in `usize`.
pub const MAX_UPLOAD_MEGABYTES: u64 = usize::MAX as u64 / MEBIBYTE;

/// The largest whole number of hours that a [`Duration`] can hold.
const MAX_RETENTION_HOURS: u64 = Duration::MAX.as_secs() / (60 * 60);

/// An upload size limit: whole megabytes and the byte count they make, which
/// is a `usize` so it can be used directly as a body limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploadLimit {
    setting: &'static str,
    megabytes: u64,
    bytes: usize,
}

impl UploadLimit {
    /// The name of the setting that changes the limit.
    pub fn setting(self) -> &'static str {
        self.setting
    }

    /// The limit in whole megabytes.
    pub fn megabytes(self) -> u64 {
        self.megabytes
    }

    /// The limit in bytes, `megabytes * 1024 * 1024`.
    pub fn bytes(self) -> usize {
        self.bytes
    }

    /// Whether a size in bytes is over the limit. A size too large for `usize`
    /// is over every limit.
    pub fn exceeded_by(self, size: u64) -> bool {
        usize::try_from(size).map_or(true, |size| size > self.bytes)
    }
}

/// The shared rule for whole-number settings.
///
/// Unset, or empty after `str::trim`, gives `default`. Any other value must
/// parse as `T` (an optional sign and decimal digits) and lie in `min..=max`;
/// otherwise the error tells the user they must give `expected`.
fn whole_number<T>(
    variable: &'static str,
    value: Option<&str>,
    default: T,
    (min, max): (T, T),
    expected: &str,
) -> Result<T, SettingError>
where
    T: FromStr + PartialOrd + Copy,
{
    let Some(raw) = value else {
        return Ok(default);
    };
    let text = raw.trim();
    if text.is_empty() {
        return Ok(default);
    }
    match text.parse::<T>() {
        Ok(number) if (min..=max).contains(&number) => Ok(number),
        _ => Err(SettingError::new(variable, raw, expected.to_owned())),
    }
}

/// Reads an upload limit in whole megabytes and converts its byte count to
/// `usize`.
fn upload_limit(
    variable: &'static str,
    value: Option<&str>,
    default: u64,
) -> Result<UploadLimit, SettingError> {
    let expected = format!("a whole number of megabytes from 1 to {MAX_UPLOAD_MEGABYTES}");
    let megabytes = whole_number(
        variable,
        value,
        default,
        (1, MAX_UPLOAD_MEGABYTES),
        &expected,
    )?;
    // `megabytes` is at most `usize::MAX / MEBIBYTE`, so the product fits; the
    // conversion is still checked rather than assumed.
    let bytes = usize::try_from(megabytes * MEBIBYTE)
        .map_err(|_| SettingError::new(variable, &megabytes.to_string(), expected))?;
    Ok(UploadLimit {
        setting: variable,
        megabytes,
        bytes,
    })
}

/// `POWVIEW_MAX_IMPORT_MB`: a whole number of megabytes from 1, default 200.
///
/// # Errors
/// [`SettingError`] when the value is not a whole number of megabytes.
pub fn import_limit(value: Option<&str>) -> Result<UploadLimit, SettingError> {
    upload_limit(IMPORT_LIMIT_SETTING, value, DEFAULT_MAX_IMPORT_MB)
}

/// `POWVIEW_MAX_RESTORE_MB`: a whole number of megabytes from 1, default 2048.
///
/// # Errors
/// [`SettingError`] when the value is not a whole number of megabytes.
pub fn restore_limit(value: Option<&str>) -> Result<UploadLimit, SettingError> {
    upload_limit(RESTORE_LIMIT_SETTING, value, DEFAULT_MAX_RESTORE_MB)
}

/// `POWVIEW_SESSION_DAYS`: a whole number of days, at least 1, default 30.
///
/// # Errors
/// [`SettingError`] when the value is not a whole number of days.
pub fn session_days(value: Option<&str>) -> Result<u32, SettingError> {
    whole_number(
        "POWVIEW_SESSION_DAYS",
        value,
        DEFAULT_SESSION_DAYS,
        (1, u32::MAX),
        "a whole number of days, at least 1",
    )
}

/// `POWVIEW_SECURE_COOKIES`: `true`, `false` or `auto` (the default), trimmed
/// and case-insensitive.
///
/// # Errors
/// [`SettingError`] for any other non-empty value.
pub fn secure_cookie_mode(value: Option<&str>) -> Result<SecureCookieMode, SettingError> {
    choice(
        "POWVIEW_SECURE_COOKIES",
        value,
        SecureCookieMode::Auto,
        &[
            ("true", SecureCookieMode::Always),
            ("false", SecureCookieMode::Never),
            ("auto", SecureCookieMode::Auto),
        ],
        "true, false or auto",
    )
}

/// `POWVIEW_TRUST_PROXY`: `true` or `false` (the default), trimmed and
/// case-insensitive.
///
/// # Errors
/// [`SettingError`] for any other non-empty value.
pub fn trust_proxy(value: Option<&str>) -> Result<bool, SettingError> {
    choice(
        "POWVIEW_TRUST_PROXY",
        value,
        false,
        &[("true", true), ("false", false)],
        "true or false",
    )
}

/// `POWVIEW_INSTALL`: `docker`, `npm` or `source` (the default), trimmed and
/// case-insensitive.
///
/// # Errors
/// [`SettingError`] for any other non-empty value.
pub fn install_method(value: Option<&str>) -> Result<InstallMethod, SettingError> {
    choice(
        "POWVIEW_INSTALL",
        value,
        InstallMethod::Source,
        &[
            ("docker", InstallMethod::Docker),
            ("npm", InstallMethod::Npm),
            ("source", InstallMethod::Source),
        ],
        "docker, npm or source",
    )
}

/// `POWVIEW_AUTH`: `on` (the default) or `off`, trimmed and case-insensitive.
/// `off` turns browser sign-in off completely.
///
/// # Errors
/// [`SettingError`] for any other non-empty value.
pub fn auth_enabled(value: Option<&str>) -> Result<bool, SettingError> {
    choice(
        "POWVIEW_AUTH",
        value,
        true,
        &[("on", true), ("off", false)],
        "on or off",
    )
}

/// `POWVIEW_UPDATE_CHECK`: `on` (the default) or `off`, with `true`/`1` and
/// `false`/`0` as the same choices, trimmed and case-insensitive.
///
/// # Errors
/// [`SettingError`] for any other non-empty value.
pub fn update_check_enabled(value: Option<&str>) -> Result<bool, SettingError> {
    choice(
        "POWVIEW_UPDATE_CHECK",
        value,
        true,
        &[
            ("on", true),
            ("true", true),
            ("1", true),
            ("off", false),
            ("false", false),
            ("0", false),
        ],
        "on, off, true, false, 1 or 0",
    )
}

/// The rule for a setting with a fixed set of words. Unset or empty gives
/// `default`; any other value must match one of `options`, trimmed and
/// case-insensitive.
fn choice<T: Copy>(
    variable: &'static str,
    value: Option<&str>,
    default: T,
    options: &[(&str, T)],
    expected: &str,
) -> Result<T, SettingError> {
    let Some(raw) = value else {
        return Ok(default);
    };
    let text = raw.trim();
    if text.is_empty() {
        return Ok(default);
    }
    let lowered = text.to_ascii_lowercase();
    options
        .iter()
        .find(|(word, _)| *word == lowered)
        .map(|(_, choice)| *choice)
        .ok_or_else(|| SettingError::new(variable, raw, expected.to_owned()))
}

/// `POWVIEW_UPDATE_URL`, trimmed, or [`DEFAULT_RELEASE_URL`] when unset or
/// empty. The value must be an absolute `http` or `https` URL.
///
/// # Errors
/// [`SettingError`] when the value is not an absolute `http` or `https` URL.
pub fn update_url(value: Option<&str>) -> Result<String, SettingError> {
    let Some(raw) = value else {
        return Ok(DEFAULT_RELEASE_URL.to_owned());
    };
    let text = raw.trim();
    if text.is_empty() {
        return Ok(DEFAULT_RELEASE_URL.to_owned());
    }
    match url::Url::parse(text) {
        Ok(parsed) if matches!(parsed.scheme(), "http" | "https") => Ok(text.to_owned()),
        _ => Err(SettingError::new(
            "POWVIEW_UPDATE_URL",
            raw,
            "an absolute http or https URL".to_owned(),
        )),
    }
}

/// Where the PostgreSQL client programs come from: `POWVIEW_PG_DUMP` and
/// `POWVIEW_PG_BIN`. `None` means the default search.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PgToolPaths {
    /// `POWVIEW_PG_DUMP`: a path or a command name for `pg_dump`. Unset means
    /// `pg_dump` on `PATH`.
    pub pg_dump: Option<PathBuf>,
    /// `POWVIEW_PG_BIN`: the folder with `psql` and `pg_restore`. Unset means
    /// the folder of the located `pg_dump`, then `PATH`.
    pub pg_bin: Option<PathBuf>,
}

impl PgToolPaths {
    /// Builds the settings from the raw variable values. Each value is trimmed,
    /// and an empty or blank value counts as unset.
    pub fn from_values(pg_dump: Option<&str>, pg_bin: Option<&str>) -> Self {
        Self {
            pg_dump: non_blank(pg_dump).map(PathBuf::from),
            pg_bin: non_blank(pg_bin).map(PathBuf::from),
        }
    }
}

/// Trims a value and returns it as an owned string, or `None` when it is empty.
fn non_blank(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// `POWVIEW_DATA_DIR` resolved to the data folder. Unset or empty means `.data`
/// in the working directory. The result is absolute, see [`absolute_path`].
///
/// # Errors
/// [`SettingError`] when the folder is relative and the working directory cannot be read.
fn resolve_data_dir(value: Option<&str>) -> Result<PathBuf, SettingError> {
    let base = match value {
        Some(value) if !value.is_empty() => value,
        _ => ".data",
    };
    absolute_path("POWVIEW_DATA_DIR", Path::new(base))
}

/// Makes a path absolute with [`std::path::absolute`], the one rule for every
/// folder and file that the settings name. Relative paths start at the working
/// directory, `.` and doubled separators go, and `..` stays: without the file
/// system it cannot be applied correctly, because a symbolic link can make
/// `dir/..` a different folder.
///
/// # Errors
/// [`SettingError`] when the path is relative and the working directory cannot be read.
fn absolute_path(variable: &str, path: &Path) -> Result<PathBuf, SettingError> {
    std::path::absolute(path).map_err(|error| SettingError::working_directory(variable, &error))
}

/// `POWVIEW_SECRET`: the key for saved passwords. Unset or empty means no
/// environment key, so the data folder's `encryption.key` is used. A set value
/// is not trimmed and must have at least [`MIN_SECRET_CHARACTERS`] characters.
///
/// # Errors
/// [`SettingError`] when the value is shorter than the minimum. The message
/// does not quote the value.
fn encryption_secret(value: Option<&str>) -> Result<Option<&str>, SettingError> {
    match value {
        None | Some("") => Ok(None),
        Some(secret) if secret.chars().count() < MIN_SECRET_CHARACTERS => {
            Err(SettingError::without_value(
                "POWVIEW_SECRET",
                format!("at least {MIN_SECRET_CHARACTERS} characters"),
            ))
        }
        Some(secret) => Ok(Some(secret)),
    }
}

/// The data-folder settings: `POWVIEW_DATA_DIR`, `POWVIEW_CONFIG`,
/// `POWVIEW_CONNECTIONS` and `POWVIEW_SECRET`.
///
/// The process reads these once, with [`DataSettings::from_env`], and passes
/// this value to everything that needs a file in the data folder or a saved
/// password key. Nothing else reads these variables.
#[derive(Clone, PartialEq, Eq)]
pub struct DataSettings {
    data_dir: PathBuf,
    config_file: PathBuf,
    connections_seed: Option<String>,
    secret: Option<SecretValue>,
}

impl DataSettings {
    /// Reads the four variables from the process environment.
    ///
    /// # Errors
    /// [`SettingError`] when one of them is not valid Unicode, when
    /// `POWVIEW_SECRET` is set and shorter than [`MIN_SECRET_CHARACTERS`], or
    /// when a relative folder or file cannot be made absolute because the
    /// working directory cannot be read.
    pub fn from_env() -> Result<Self, SettingError> {
        let data_dir = resolve_data_dir(env_value("POWVIEW_DATA_DIR")?.as_deref())?;
        let config_file = config_path(env_value("POWVIEW_CONFIG")?.as_deref(), &data_dir)?;
        let connections_seed = env_value("POWVIEW_CONNECTIONS")?;
        let secret = encryption_secret(env_value("POWVIEW_SECRET")?.as_deref())?
            .map(|secret| SecretValue::new(secret.to_owned()));
        Ok(Self {
            data_dir,
            config_file,
            connections_seed,
            secret,
        })
    }

    /// Settings for a data folder given directly: `powview.yaml` inside it, no
    /// connection seed and no environment secret. Tests use this and then
    /// adjust it with the `with_*` methods.
    pub fn in_dir(data_dir: PathBuf) -> Self {
        let config_file = data_dir.join("powview.yaml");
        Self {
            data_dir,
            config_file,
            connections_seed: None,
            secret: None,
        }
    }

    /// Replaces the `POWVIEW_CONNECTIONS` seed text.
    #[must_use]
    pub fn with_connections_seed(mut self, seed: Option<String>) -> Self {
        self.connections_seed = seed;
        self
    }

    /// Replaces the `POWVIEW_SECRET` key source. An empty value counts as
    /// unset. Unlike [`DataSettings::from_env`], the length is not checked.
    #[must_use]
    pub fn with_secret(mut self, secret: Option<String>) -> Self {
        self.secret = secret
            .filter(|secret| !secret.is_empty())
            .map(SecretValue::new);
        self
    }

    /// The data folder: `POWVIEW_DATA_DIR`, absolute, default `.data` under the
    /// working directory.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// The `powview.yaml` path: `POWVIEW_CONFIG`, else `powview.yaml` in the data folder.
    pub fn config_file(&self) -> &Path {
        &self.config_file
    }

    /// The `POWVIEW_CONNECTIONS` text, used only when `connections.json` does not exist.
    pub fn connections_seed(&self) -> Option<&str> {
        self.connections_seed.as_deref()
    }

    /// The `POWVIEW_SECRET` key source, when set and not empty.
    pub fn secret(&self) -> Option<&str> {
        self.secret.as_ref().map(SecretValue::expose)
    }
}

impl std::fmt::Debug for DataSettings {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DataSettings")
            .field("data_dir", &self.data_dir)
            .field("config_file", &self.config_file)
            .field("connections_seed", &self.connections_seed.is_some())
            .field("secret", &self.secret)
            .finish()
    }
}

/// A setting value that must not appear in logs or debug output.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretValue(String);

impl SecretValue {
    /// Wraps a secret value.
    pub fn new(value: String) -> Self {
        Self(value)
    }

    /// The secret text, for the one place that uses it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SecretValue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SecretValue(<redacted>)")
    }
}

/// The admin username when `POWVIEW_ADMIN_USER` is not set.
pub const DEFAULT_ADMIN_USER: &str = "admin";

/// `POWVIEW_ADMIN_USER`: the name of the admin created from the environment or
/// by a password reset. Unset gives [`DEFAULT_ADMIN_USER`]. A set value is
/// trimmed with the username rule and must be 1 to 64 characters after that.
///
/// # Errors
/// [`SettingError`] when the trimmed value is empty or longer than 64
/// characters. The message quotes the value as given.
pub fn admin_user(value: Option<&str>) -> Result<String, SettingError> {
    let Some(raw) = value else {
        return Ok(DEFAULT_ADMIN_USER.to_owned());
    };
    checked_username(raw.trim()).map_err(|_| {
        SettingError::new(
            "POWVIEW_ADMIN_USER",
            raw,
            "a username of 1 to 64 characters after trimming".to_owned(),
        )
    })
}

/// `POWVIEW_ADMIN_PASSWORD` as read; an empty value means no admin is created
/// from the environment.
pub fn admin_password(value: Option<&str>) -> Option<&str> {
    value.filter(|value| !value.is_empty())
}

/// `POWVIEW_MAX_JOBS`: a whole number from 1 to [`MAX_RUNNING_JOBS`], default 3.
///
/// # Errors
/// [`SettingError`] when the value is not a whole number in that range.
pub fn max_running_jobs(value: Option<&str>) -> Result<NonZeroUsize, SettingError> {
    whole_number(
        "POWVIEW_MAX_JOBS",
        value,
        DEFAULT_MAX_JOBS,
        (NonZeroUsize::MIN, MAX_RUNNING_JOBS),
        &format!("a whole number from 1 to {}", MAX_RUNNING_JOBS.get()),
    )
}

/// `POWVIEW_JOB_RETENTION_HOURS`: a whole number of hours, at least 1, default 24.
///
/// # Errors
/// [`SettingError`] when the value is not a whole number of hours that a [`Duration`] can hold.
pub fn job_retention(value: Option<&str>) -> Result<Duration, SettingError> {
    let hours = whole_number(
        "POWVIEW_JOB_RETENTION_HOURS",
        value,
        DEFAULT_JOB_RETENTION_HOURS,
        (1, MAX_RETENTION_HOURS),
        "a whole number of hours, at least 1",
    )?;
    Ok(Duration::from_hours(hours))
}

/// Where `powview.yaml` lives: `POWVIEW_CONFIG` when it is non-empty, else
/// `powview.yaml` in `data_dir`. A relative `POWVIEW_CONFIG` is made absolute
/// with [`absolute_path`]. The value is not trimmed: a single space is a valid
/// relative path.
///
/// # Errors
/// [`SettingError`] when `POWVIEW_CONFIG` is relative and the working directory cannot be read.
pub(crate) fn config_path(value: Option<&str>, data_dir: &Path) -> Result<PathBuf, SettingError> {
    match value {
        Some(value) if !value.is_empty() => absolute_path("POWVIEW_CONFIG", Path::new(value)),
        _ => Ok(data_dir.join("powview.yaml")),
    }
}

/// Splits `POWVIEW_CONNECTIONS` into entries.
///
/// Entries are separated by newlines or `;`, trimmed, and empty entries are
/// dropped. An entry is either a bare URL or `Name=postgres://...`; the name
/// part is trimmed. URL validity is deliberately not checked here: the store
/// owns the connection URL parser, and drops an invalid entry with a warning
/// that uses [`ConnectionSeed::number`].
pub(crate) fn connection_seeds(value: Option<&str>) -> Vec<ConnectionSeed> {
    let Some(value) = value else {
        return Vec::new();
    };
    let value = value.trim();
    if value.is_empty() {
        return Vec::new();
    }
    value
        .split(['\n', ';'])
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .enumerate()
        .map(|(index, entry)| match split_connection_seed(entry) {
            Some((name, url)) => ConnectionSeed {
                number: index + 1,
                name: Some(name),
                url: url.to_owned(),
            },
            None => ConnectionSeed {
                number: index + 1,
                name: None,
                url: entry.to_owned(),
            },
        })
        .collect()
}

/// Splits an entry at its first `=` into a name and a URL. Both parts are
/// trimmed. The name must not be empty, and the URL must start with a
/// connection URL scheme; otherwise the whole entry is a bare URL.
fn split_connection_seed(entry: &str) -> Option<(String, &str)> {
    let (name, url) = entry.split_once('=')?;
    let (name, url) = (name.trim(), url.trim());
    (!name.is_empty() && has_connection_url_scheme(url)).then(|| (name.to_owned(), url))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_defaults_and_accepts_only_whole_numbers_in_range() {
        for unset in [None, Some(""), Some(" ")] {
            assert_eq!(port(unset), Ok(DEFAULT_PORT), "{unset:?}");
        }
        assert_eq!(DEFAULT_PORT, 3333);
        for (good, expected) in [
            ("1", 1),
            ("8080", 8080),
            (" 8080 ", 8080),
            ("65535", 65535),
            ("0008080", 8080),
            ("+8080", 8080),
            ("\u{00A0}8080\u{3000}", 8080),
        ] {
            assert_eq!(port(Some(good)), Ok(expected), "{good:?}");
        }
        for bad in [
            "0",
            "-1",
            "65536",
            "70000",
            "abc",
            "3.5",
            "3000x",
            "0x10",
            "1e3",
            "\u{FF11}\u{FF12}",
            "8080\n1",
            "999999999999999999999999999",
        ] {
            assert!(port(Some(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn port_error_names_the_setting_and_the_value() {
        assert_eq!(
            port(Some("70000")).expect_err("out of range").to_string(),
            "[powview] PORT must be a whole number from 1 to 65535, not \"70000\". Fix it or unset it."
        );
        assert_eq!(
            port(Some("a\"b")).expect_err("quote").to_string(),
            "[powview] PORT must be a whole number from 1 to 65535, not \"a\"b\". Fix it or unset it."
        );
    }

    #[test]
    fn env_value_reads_unset_text_and_rejects_non_unicode() {
        assert_eq!(env_value("POWVIEW_TEST_UNSET"), Ok(None));
        assert_eq!(text_value("PORT", None), Ok(None));
        assert_eq!(text_value("PORT", Some(OsString::new())), Ok(None));
        assert_eq!(
            text_value("PORT", Some(OsString::from("plain text"))),
            Ok(Some("plain text".to_owned()))
        );
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let raw = OsString::from_vec(b"8080\xff".to_vec());
            assert_eq!(
                text_value("PORT", Some(raw))
                    .expect_err("not unicode")
                    .to_string(),
                "[powview] PORT must be valid Unicode text. Fix it or unset it."
            );
        }
    }

    #[test]
    fn data_dir_defaults_under_the_working_directory_and_makes_relative_values_absolute() {
        let cwd = std::env::current_dir().expect("the test runs in a working directory");
        assert_eq!(resolve_data_dir(None).expect("default"), cwd.join(".data"));
        assert_eq!(
            resolve_data_dir(Some("")).expect("empty is the default"),
            cwd.join(".data")
        );
        assert_eq!(
            resolve_data_dir(Some("/var/lib/powview")).expect("absolute"),
            PathBuf::from("/var/lib/powview")
        );
        assert_eq!(
            resolve_data_dir(Some("relative/dir")).expect("relative"),
            cwd.join("relative/dir")
        );
        // `..` is kept, as std::path::absolute keeps it.
        assert_eq!(
            resolve_data_dir(Some("/data/../x")).expect("dots"),
            PathBuf::from("/data/../x")
        );
    }

    #[test]
    fn a_working_directory_error_names_the_setting_and_what_to_do() {
        let error = SettingError::working_directory(
            "POWVIEW_DATA_DIR",
            &std::io::Error::new(std::io::ErrorKind::NotFound, "gone"),
        );
        assert_eq!(
            error.to_string(),
            "[powview] POWVIEW_DATA_DIR cannot be made absolute, because the working directory cannot be read (gone). Set POWVIEW_DATA_DIR to an absolute path."
        );
    }

    #[test]
    fn env_is_set_counts_text_and_non_unicode_but_not_unset() {
        assert!(env_is_set(&Ok(Some("x".to_owned()))));
        assert!(!env_is_set(&Ok(None)));
        assert!(env_is_set(&Err(SettingError::without_value(
            "POWVIEW_X",
            "valid Unicode text".to_owned()
        ))));
    }

    #[test]
    fn auth_is_on_unless_the_word_off_is_given() {
        assert_eq!(auth_enabled(None), Ok(true));
        assert_eq!(auth_enabled(Some("")), Ok(true));
        assert_eq!(auth_enabled(Some("   ")), Ok(true));
        assert_eq!(auth_enabled(Some("on")), Ok(true));
        assert_eq!(auth_enabled(Some(" off ")), Ok(false));
        assert_eq!(auth_enabled(Some("OFF")), Ok(false));
        for bad in ["false", "0", "no", "disabled"] {
            assert_eq!(
                auth_enabled(Some(bad)).expect_err(bad).to_string(),
                format!(
                    "[powview] POWVIEW_AUTH must be on or off, not \"{bad}\". Fix it or unset it."
                ),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn admin_user_defaults_to_admin_when_unset() {
        assert_eq!(admin_user(None), Ok("admin".to_owned()));
        assert_eq!(DEFAULT_ADMIN_USER, "admin");
    }

    #[test]
    fn admin_user_is_trimmed_and_accepts_one_to_64_characters() {
        assert_eq!(admin_user(Some("boss")), Ok("boss".to_owned()));
        assert_eq!(admin_user(Some("  boss  ")), Ok("boss".to_owned()));
        assert_eq!(
            admin_user(Some("\u{3000}boss\u{00A0}")),
            Ok("boss".to_owned())
        );
        assert_eq!(admin_user(Some("a")), Ok("a".to_owned()));
        assert_eq!(admin_user(Some(&"a".repeat(64))), Ok("a".repeat(64)));
        assert_eq!(
            admin_user(Some(&format!("  {}  ", "é".repeat(64)))),
            Ok("é".repeat(64))
        );
    }

    #[test]
    fn admin_user_rejects_an_empty_name_after_trimming_with_the_exact_message() {
        for blank in ["", " ", "\t \u{3000}"] {
            let error = admin_user(Some(blank)).expect_err("blank name");
            assert_eq!(
                error.to_string(),
                format!(
                    "[powview] POWVIEW_ADMIN_USER must be a username of 1 to 64 characters after trimming, not \"{blank}\". Fix it or unset it."
                ),
                "{blank:?}"
            );
        }
    }

    #[test]
    fn admin_user_counts_characters_after_trimming_and_rejects_65() {
        assert_eq!(
            admin_user(Some(&format!(" {} ", "a".repeat(64)))),
            Ok("a".repeat(64)),
            "padding does not count"
        );
        let too_long = "a".repeat(65);
        let error = admin_user(Some(&too_long)).expect_err("65 characters");
        assert_eq!(
            error.to_string(),
            format!(
                "[powview] POWVIEW_ADMIN_USER must be a username of 1 to 64 characters after trimming, not \"{too_long}\". Fix it or unset it."
            )
        );
    }

    #[test]
    fn encryption_secret_and_admin_password_treat_empty_as_unset() {
        assert_eq!(encryption_secret(None).expect("unset"), None);
        assert_eq!(encryption_secret(Some("")).expect("empty"), None);
        assert_eq!(
            encryption_secret(Some(" a secret, untrimmed ")).expect("set"),
            Some(" a secret, untrimmed ")
        );
        assert_eq!(admin_password(Some("")), None);
        assert_eq!(admin_password(Some("pw")), Some("pw"));
    }

    #[test]
    fn short_encryption_secret_is_refused_without_quoting_it() {
        let error = encryption_secret(Some("too-short")).expect_err("short");
        assert_eq!(
            error.to_string(),
            "[powview] POWVIEW_SECRET must be at least 16 characters. Fix it or unset it."
        );
        assert!(!error.to_string().contains("too-short"));
        // The length counts characters, not UTF-8 bytes.
        assert!(encryption_secret(Some(&"é".repeat(15))).is_err());
        assert_eq!(
            encryption_secret(Some(&"é".repeat(16))).expect("16 characters"),
            Some("éééééééééééééééé")
        );
    }

    #[test]
    fn secret_values_are_redacted_in_debug_output() {
        let secret = SecretValue::new("hunter2 is not a good password".to_owned());
        assert_eq!(format!("{secret:?}"), "SecretValue(<redacted>)");
        assert_eq!(secret.expose(), "hunter2 is not a good password");
    }

    #[test]
    fn pg_tool_paths_are_trimmed_and_blank_means_unset() {
        assert_eq!(PgToolPaths::from_values(None, None), PgToolPaths::default());
        assert_eq!(
            PgToolPaths::from_values(Some("  "), Some("")),
            PgToolPaths::default()
        );
        assert_eq!(
            PgToolPaths::from_values(Some(" /usr/bin/pg_dump "), Some(" /opt/pg/bin ")),
            PgToolPaths {
                pg_dump: Some(PathBuf::from("/usr/bin/pg_dump")),
                pg_bin: Some(PathBuf::from("/opt/pg/bin")),
            }
        );
    }

    #[test]
    fn hostname_defaults_without_validation() {
        assert_eq!(hostname(None), DEFAULT_HOST);
        assert_eq!(DEFAULT_HOST, "127.0.0.1");
        assert_eq!(hostname(Some("0.0.0.0")), "0.0.0.0");
        assert_eq!(hostname(Some(" LOCALHOST ")), " LOCALHOST ");
    }

    #[test]
    fn allowed_hosts_lowercases_trims_and_drops_empty_values() {
        let defaults = allowed_hosts(None, "127.0.0.1");
        assert_eq!(
            defaults.into_iter().collect::<Vec<_>>(),
            ["127.0.0.1", "[::1]", "localhost"]
        );

        let hosts = allowed_hosts(Some(" Example.COM , ,localhost, [::2] "), "0.0.0.0");
        assert_eq!(
            hosts.into_iter().collect::<Vec<_>>(),
            ["127.0.0.1", "[::1]", "[::2]", "example.com", "localhost"]
        );

        let with_listener = allowed_hosts(None, "db.example.com");
        assert!(with_listener.contains("db.example.com"));
        let with_uppercase = allowed_hosts(None, "LOCALHOST");
        assert_eq!(
            with_uppercase.into_iter().collect::<Vec<_>>(),
            ["127.0.0.1", "[::1]", "localhost"]
        );

        // Any listener hostname other than the unspecified address is added, in canonical form.
        assert!(allowed_hosts(None, "::1").contains("[::1]"));
        assert!(!allowed_hosts(None, "::1").contains("::1"));
        // A listener name that is blank after trimming adds nothing.
        assert_eq!(allowed_hosts(None, " "), allowed_hosts(None, ""));
        assert!(!allowed_hosts(None, "").contains(""));
        assert!(!allowed_hosts(None, "0.0.0.0").contains("0.0.0.0"));
    }

    #[test]
    fn canonical_host_gives_one_form_per_address() {
        assert_eq!(canonical_host("[FD00:0:0::1]"), "[fd00::1]");
        assert_eq!(canonical_host("fd00::1"), "[fd00::1]");
        assert_eq!(canonical_host("[fd00::1]"), "[fd00::1]");
        assert_eq!(canonical_host("0:0:0:0:0:0:0:1"), "[::1]");
        assert_eq!(canonical_host("[2001:DB8:0:0:0:0:0:1]"), "[2001:db8::1]");
        assert_eq!(canonical_host("Example.COM"), "example.com");
        assert_eq!(canonical_host("127.0.0.1"), "127.0.0.1");
        assert_eq!(canonical_host("LOCALHOST"), "localhost");
        // Text that is not an address is only lowercased.
        assert_eq!(canonical_host("[fd00::1"), "[fd00::1");
        assert_eq!(canonical_host("[1.2.3.4]"), "[1.2.3.4]");
        assert_eq!(canonical_host("fd00::1:x"), "fd00::1:x");
    }

    #[test]
    fn the_listener_address_is_allowed_in_canonical_form() {
        let bare = allowed_hosts(None, "fd00::1");
        assert!(bare.contains("[fd00::1]"));
        assert!(!bare.contains("fd00::1"));
        assert_eq!(bare, allowed_hosts(None, "[FD00:0:0::1]"));
        assert_eq!(bare, allowed_hosts(None, "[fd00::1]"));
    }

    #[test]
    fn an_unspecified_listener_address_adds_nothing_in_either_family() {
        for hostname in ["0.0.0.0", "::", "[::]", "0:0:0:0:0:0:0:0"] {
            assert_eq!(
                allowed_hosts(None, hostname)
                    .into_iter()
                    .collect::<Vec<_>>(),
                ["127.0.0.1", "[::1]", "localhost"],
                "{hostname}"
            );
        }
    }

    #[test]
    fn the_allowed_host_list_is_kept_in_canonical_form() {
        let hosts = allowed_hosts(Some("fd00::2, [FD00:0:0::3], Db.Example.com"), "127.0.0.1");
        assert!(hosts.contains("[fd00::2]"));
        assert!(hosts.contains("[fd00::3]"));
        assert!(hosts.contains("db.example.com"));
        assert!(!hosts.contains("fd00::2"));
    }

    #[test]
    fn upload_limits_default_and_accept_whole_megabytes() {
        const MIB: usize = 1024 * 1024;

        assert_eq!(DEFAULT_IMPORT_LIMIT.megabytes(), 200);
        assert_eq!(DEFAULT_IMPORT_LIMIT.bytes(), 200 * MIB);
        assert_eq!(DEFAULT_RESTORE_LIMIT.megabytes(), 2048);
        assert_eq!(DEFAULT_RESTORE_LIMIT.bytes(), 2048 * MIB);

        assert_eq!(import_limit(None), Ok(DEFAULT_IMPORT_LIMIT));
        assert_eq!(import_limit(Some("")), Ok(DEFAULT_IMPORT_LIMIT));
        assert_eq!(import_limit(Some("   ")), Ok(DEFAULT_IMPORT_LIMIT));
        assert_eq!(restore_limit(None), Ok(DEFAULT_RESTORE_LIMIT));
        assert_eq!(restore_limit(Some("\t")), Ok(DEFAULT_RESTORE_LIMIT));

        assert_eq!(
            import_limit(Some(" 512 ")).map(UploadLimit::bytes),
            Ok(512 * MIB)
        );
        assert_eq!(restore_limit(Some("1")).map(UploadLimit::bytes), Ok(MIB));
        assert_eq!(import_limit(Some("+7")).map(UploadLimit::megabytes), Ok(7));
        assert_eq!(MAX_UPLOAD_MEGABYTES, 17_592_186_044_415);
        assert_eq!(
            restore_limit(Some("17592186044415")).map(UploadLimit::bytes),
            Ok(MAX_UPLOAD_MEGABYTES as usize * MIB)
        );
    }

    #[test]
    fn upload_limits_reject_non_whole_and_out_of_range_values() {
        for bad in [
            "0",
            "-5",
            "0.5",
            "1.0",
            "1e3",
            "0x10",
            "inf",
            "nan",
            "lots",
            "1_000",
            "17592186044416",
            "99999999999999999999",
        ] {
            let expected = format!(
                "[powview] POWVIEW_MAX_IMPORT_MB must be a whole number of megabytes from 1 to {MAX_UPLOAD_MEGABYTES}, not \"{bad}\". Fix it or unset it."
            );
            assert_eq!(
                import_limit(Some(bad)).expect_err(bad).to_string(),
                expected,
                "{bad:?}"
            );
        }
        assert_eq!(
            restore_limit(Some("0x10")).expect_err("hex").to_string(),
            format!(
                "[powview] POWVIEW_MAX_RESTORE_MB must be a whole number of megabytes from 1 to {MAX_UPLOAD_MEGABYTES}, not \"0x10\". Fix it or unset it."
            )
        );
    }

    #[test]
    fn session_days_are_whole_days_from_one_with_a_default_of_30() {
        assert_eq!(DEFAULT_SESSION_DAYS, 30);
        assert_eq!(session_days(None), Ok(30));
        assert_eq!(session_days(Some("")), Ok(30));
        assert_eq!(session_days(Some(" 7 ")), Ok(7));
        assert_eq!(session_days(Some("4294967295")), Ok(u32::MAX));
        for bad in [
            "0",
            "-1",
            "7.5",
            "1e2",
            "0x10",
            "inf",
            "nan",
            "4294967296",
            "nope",
        ] {
            let expected = format!(
                "[powview] POWVIEW_SESSION_DAYS must be a whole number of days, at least 1, not \"{bad}\". Fix it or unset it."
            );
            assert_eq!(
                session_days(Some(bad)).expect_err(bad).to_string(),
                expected,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn secure_cookie_mode_accepts_three_words_and_rejects_others() {
        assert_eq!(
            secure_cookie_mode(None).expect("unset"),
            SecureCookieMode::Auto
        );
        assert_eq!(
            secure_cookie_mode(Some("")).expect("empty"),
            SecureCookieMode::Auto
        );
        assert_eq!(
            secure_cookie_mode(Some("auto")).expect("auto"),
            SecureCookieMode::Auto
        );
        assert_eq!(
            secure_cookie_mode(Some(" TRUE ")).expect("true"),
            SecureCookieMode::Always
        );
        assert_eq!(
            secure_cookie_mode(Some("false")).expect("false"),
            SecureCookieMode::Never
        );
        for bad in ["yes", "on", "1"] {
            let error = secure_cookie_mode(Some(bad)).expect_err(bad);
            assert_eq!(
                error.to_string(),
                format!(
                    "[powview] POWVIEW_SECURE_COOKIES must be true, false or auto, not \"{bad}\". Fix it or unset it."
                )
            );
        }
    }

    #[test]
    fn trust_proxy_accepts_true_and_false_only() {
        assert!(!trust_proxy(None).expect("unset"));
        assert!(!trust_proxy(Some("")).expect("empty"));
        assert!(trust_proxy(Some(" True ")).expect("true"));
        assert!(!trust_proxy(Some("FALSE")).expect("false"));
        for bad in ["1", "yes", "on"] {
            assert!(trust_proxy(Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn install_method_accepts_three_words_and_rejects_others() {
        assert_eq!(install_method(None).expect("unset"), InstallMethod::Source);
        assert_eq!(
            install_method(Some("docker")).expect("docker"),
            InstallMethod::Docker
        );
        assert_eq!(
            install_method(Some(" docker ")).expect("docker"),
            InstallMethod::Docker
        );
        assert_eq!(
            install_method(Some("NPM")).expect("npm"),
            InstallMethod::Npm
        );
        assert_eq!(
            install_method(Some("source")).expect("source"),
            InstallMethod::Source
        );
        assert!(install_method(Some("brew")).is_err());
    }

    #[test]
    fn update_check_accepts_on_and_off_words_and_rejects_others() {
        assert!(update_check_enabled(None).expect("unset"));
        assert!(update_check_enabled(Some("")).expect("empty"));
        assert!(update_check_enabled(Some("on")).expect("on"));
        assert!(update_check_enabled(Some("1")).expect("1"));
        assert!(!update_check_enabled(Some("off")).expect("off"));
        assert!(!update_check_enabled(Some("OFF")).expect("OFF"));
        assert!(!update_check_enabled(Some(" false ")).expect("false"));
        assert!(!update_check_enabled(Some(" 0 ")).expect("0"));
        assert!(update_check_enabled(Some("no")).is_err());
    }

    #[test]
    fn update_url_is_an_absolute_http_or_https_url() {
        assert_eq!(update_url(None).expect("unset"), DEFAULT_RELEASE_URL);
        assert_eq!(update_url(Some("")).expect("empty"), DEFAULT_RELEASE_URL);
        assert_eq!(update_url(Some("   ")).expect("blank"), DEFAULT_RELEASE_URL);
        assert_eq!(
            update_url(Some(" http://127.0.0.1:9999/latest ")).expect("http"),
            "http://127.0.0.1:9999/latest"
        );
        for bad in ["ftp://example.com/latest", "/relative", "not a url"] {
            assert!(update_url(Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn job_settings_are_whole_numbers_in_range_with_defaults() {
        assert_eq!(DEFAULT_MAX_JOBS.get(), 3);
        assert_eq!(MAX_RUNNING_JOBS.get(), 10);
        assert_eq!(DEFAULT_JOB_RETENTION_HOURS, 24);

        let count = |value: Option<&str>| max_running_jobs(value).map(NonZeroUsize::get);
        assert_eq!(count(None), Ok(3));
        assert_eq!(count(Some("")), Ok(3));
        assert_eq!(count(Some(" 1 ")), Ok(1));
        assert_eq!(count(Some("10")), Ok(10));
        for bad in ["0", "11", "-2", "2.5", "2.0", "1e1", "0x3", "lots"] {
            let expected = format!(
                "[powview] POWVIEW_MAX_JOBS must be a whole number from 1 to 10, not \"{bad}\". Fix it or unset it."
            );
            assert_eq!(
                max_running_jobs(Some(bad)).expect_err(bad).to_string(),
                expected,
                "{bad:?}"
            );
        }

        assert_eq!(job_retention(None), Ok(Duration::from_hours(24)));
        assert_eq!(job_retention(Some("")), Ok(Duration::from_hours(24)));
        assert_eq!(job_retention(Some("1")), Ok(Duration::from_hours(1)));
        assert_eq!(job_retention(Some("48")), Ok(Duration::from_hours(48)));
        let largest = MAX_RETENTION_HOURS.to_string();
        assert_eq!(
            job_retention(Some(largest.as_str())),
            Ok(Duration::from_hours(MAX_RETENTION_HOURS))
        );
        let too_large = (MAX_RETENTION_HOURS + 1).to_string();
        assert!(job_retention(Some(too_large.as_str())).is_err());
        for bad in ["0", "-1", "1.5", "1e3", "0x10", "lots"] {
            let expected = format!(
                "[powview] POWVIEW_JOB_RETENTION_HOURS must be a whole number of hours, at least 1, not \"{bad}\". Fix it or unset it."
            );
            assert_eq!(
                job_retention(Some(bad)).expect_err(bad).to_string(),
                expected,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn config_path_prefers_a_non_empty_override_and_makes_it_absolute() {
        let cwd = std::env::current_dir().expect("the test runs in a working directory");
        let data = Path::new("/data");
        assert_eq!(
            config_path(None, data).expect("default"),
            Path::new("/data/powview.yaml")
        );
        assert_eq!(
            config_path(Some(""), data).expect("empty is the default"),
            Path::new("/data/powview.yaml")
        );
        assert_eq!(
            config_path(Some("conf/powview.yaml"), data).expect("relative"),
            cwd.join("conf/powview.yaml")
        );
        assert_eq!(
            config_path(Some("/etc/powview.yaml"), data).expect("absolute"),
            Path::new("/etc/powview.yaml")
        );
        // The value is not trimmed: a single space is a path.
        assert_eq!(
            config_path(Some(" "), data).expect("a space").as_os_str(),
            cwd.join(" ").as_os_str()
        );
        // `.` and doubled separators go, but `..` stays: it is not resolved without the file
        // system, because a symbolic link can make `conf/..` a different folder.
        assert_eq!(
            config_path(Some("./conf//../conf/powview.yaml"), data).expect("dots"),
            cwd.join("conf/../conf/powview.yaml")
        );
        assert_eq!(
            config_path(Some("../powview.yaml"), data).expect("parent"),
            cwd.join("../powview.yaml")
        );
        // The default folder is already absolute, and its `..` stays too.
        assert_eq!(
            config_path(None, Path::new("/data/../x")).expect("default dots"),
            Path::new("/data/../x/powview.yaml")
        );
        // A trailing separator is kept. Path equality ignores it, so compare the text.
        assert_eq!(
            config_path(Some("a/"), data)
                .expect("trailing separator")
                .as_os_str(),
            cwd.join("a/").as_os_str()
        );
    }

    #[test]
    fn connection_seeds_split_trim_and_extract_names() {
        assert!(connection_seeds(None).is_empty());
        assert!(connection_seeds(Some("")).is_empty());
        assert!(connection_seeds(Some(" \n ; \n; ")).is_empty());

        let seeds = connection_seeds(Some(
            " Shop = postgresql://app:s3cret@db.invalid:5432/shop\n\
             postgres://plain@host/db;\n\
             x=b=postgres://u@h/d",
        ));
        assert_eq!(
            seeds,
            vec![
                ConnectionSeed {
                    number: 1,
                    name: Some("Shop".to_owned()),
                    url: "postgresql://app:s3cret@db.invalid:5432/shop".to_owned(),
                },
                ConnectionSeed {
                    number: 2,
                    name: None,
                    url: "postgres://plain@host/db".to_owned(),
                },
                ConnectionSeed {
                    number: 3,
                    name: None,
                    url: "x=b=postgres://u@h/d".to_owned(),
                },
            ]
        );

        let uppercase = connection_seeds(Some("X=POSTGRES://h/d"));
        assert_eq!(uppercase[0].name.as_deref(), Some("X"));
        assert_eq!(uppercase[0].url, "POSTGRES://h/d");

        // Each entry is trimmed first. A blank name is no name, so the entry is
        // a bare URL, which the store then refuses.
        let empty_name = connection_seeds(Some("   =postgres://h/d"));
        assert_eq!(empty_name[0].name, None);
        assert_eq!(empty_name[0].url, "=postgres://h/d");

        let leading_equals = connection_seeds(Some("=postgres://h/d"));
        assert_eq!(leading_equals[0].name, None);
        assert_eq!(leading_equals[0].url, "=postgres://h/d");

        // `postgres://` alone is a valid URL: every part takes its default.
        let empty_url = connection_seeds(Some("x=postgres://"));
        assert_eq!(empty_url[0].name.as_deref(), Some("x"));
        assert_eq!(empty_url[0].url, "postgres://");

        // The first `=` splits, so a bare URL with a query keeps all its text.
        let query = connection_seeds(Some("postgres://h/d?sslmode=require"));
        assert_eq!(query[0].name, None);
        assert_eq!(query[0].url, "postgres://h/d?sslmode=require");

        let not_url = connection_seeds(Some("x=http://h/d"));
        assert_eq!(not_url[0].name, None);
        assert_eq!(not_url[0].url, "x=http://h/d");

        let numbers = connection_seeds(Some("a\n\n;b"));
        assert_eq!(
            numbers.iter().map(|seed| seed.number).collect::<Vec<_>>(),
            [1, 2]
        );
    }

    #[test]
    fn whole_numbers_reject_radix_exponent_inf_nan_and_fraction_forms() {
        for bad in [
            "0x10", "0b1", "0o7", "1e3", "inf", "-inf", "nan", "1_0", "+", ".5", "5.",
        ] {
            assert!(session_days(Some(bad)).is_err(), "{bad:?}");
            assert!(max_running_jobs(Some(bad)).is_err(), "{bad:?}");
            assert!(import_limit(Some(bad)).is_err(), "{bad:?}");
        }
        // The integer parser accepts a leading plus sign, which is still decimal.
        assert_eq!(max_running_jobs(Some("+2")).map(NonZeroUsize::get), Ok(2));
    }
}
