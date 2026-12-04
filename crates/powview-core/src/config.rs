//! Environment configuration, ported from the TypeScript reference.
//!
//! Every function here is pure: the caller reads the environment variable and
//! passes its value, so the semantics can be tested without touching process
//! state. The variables and their reference locations are:
//!
//! | Variable | Reference |
//! | --- | --- |
//! | `PORT` | `src/lib/port.ts`, `server.ts` |
//! | `HOST` | `server.ts` |
//! | `POWVIEW_ALLOWED_HOSTS` | `server.ts` |
//! | `POWVIEW_MAX_IMPORT_MB` | `src/lib/server-options.ts`, `import-csv.server.ts` |
//! | `POWVIEW_MAX_RESTORE_MB` | `src/lib/server-options.ts`, `restore.server.ts` |
//! | `POWVIEW_SESSION_DAYS` | `src/server/auth.server.ts` |
//!
//! Auth-domain values (`POWVIEW_AUTH`, `POWVIEW_ADMIN_*`, `POWVIEW_SECRET`)
//! are parsed by their behavior owners (`auth`, `session`, `secret`) instead
//! of here, so each rule has exactly one implementation.
//! | `POWVIEW_CONFIG` | `src/server/config.server.ts` |
//! | `POWVIEW_CONNECTIONS` | `src/server/store.server.ts` |
//! | `POWVIEW_PG_DUMP` | `src/server/dump.server.ts` |
//! | `POWVIEW_PG_BIN` | `src/server/restore.server.ts` |
//! | `POWVIEW_MAX_JOBS` | `src/server/jobs.server.ts` |
//! | `POWVIEW_JOB_RETENTION_HOURS` | `src/server/jobs.server.ts` |
//! | `POWVIEW_SECURE_COOKIES` | `src/server/http/util.server.ts` |
//! | `POWVIEW_TRUST_PROXY` | `src/server/http/util.server.ts` |
//! | `POWVIEW_INSTALL` | `src/server/update-check.server.ts` |
//! | `POWVIEW_UPDATE_CHECK` | `src/server/update-check.server.ts` |
//! | `POWVIEW_UPDATE_URL` | `src/server/update-check.server.ts` |
//!
//! `POWVIEW_DATA_DIR` lives in [`crate::dirs`]. The CLI-only `POWVIEW_URL` and
//! `POWVIEW_TOKEN` are not read by the server (`src/`), and the test harness
//! variable `POWVIEW_HTTP_ISOLATED` is not configuration.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use crate::text::{javascript_trim, javascript_trim_start};

/// The port pow/view listens on when `PORT` is not set.
pub const DEFAULT_PORT: u16 = 3333;

/// The address pow/view listens on when `HOST` is not set.
pub const DEFAULT_HOST: &str = "127.0.0.1";

/// Bun's idle timeout, in seconds. Bun cannot exceed 255; long streams opt out
/// per request through [`is_long_running_path`].
pub const IDLE_TIMEOUT_SECONDS: u16 = 255;

/// Default for `POWVIEW_MAX_IMPORT_MB`.
pub const DEFAULT_MAX_IMPORT_MB: f64 = 200.0;

/// Default for `POWVIEW_MAX_RESTORE_MB`.
pub const DEFAULT_MAX_RESTORE_MB: f64 = 2048.0;

/// Default for `POWVIEW_SESSION_DAYS`.
pub const DEFAULT_SESSION_DAYS: f64 = 30.0;

/// Default for `POWVIEW_MAX_JOBS`.
pub const DEFAULT_MAX_JOBS: u64 = 3;

/// The reference clamps `POWVIEW_MAX_JOBS` to this value.
pub const MAX_RUNNING_JOBS: u64 = 10;

/// Default for `POWVIEW_JOB_RETENTION_HOURS`.
pub const DEFAULT_JOB_RETENTION_HOURS: u64 = 24;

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
pub struct ConnectionSeed {
    /// The entry's 1-based position among the non-empty entries, used by the
    /// reference's "ignoring invalid connection #N" warning.
    pub number: usize,
    /// The `Name=` prefix, trimmed, or `None` for a bare URL.
    pub name: Option<String>,
    /// The URL text. The caller validates it with the connection URL parser.
    pub url: String,
}

/// Parses `PORT`.
///
/// Unset means [`DEFAULT_PORT`]. Otherwise the value is trimmed, must consist
/// only of ASCII digits and must be in `1..=65535`; anything else is `None`,
/// exactly like `parsePort` (empty, `"3.5"`, `"0x10"`, `"1e3"`, `0`, `70000`).
pub fn parse_port(value: Option<&str>) -> Option<u16> {
    let Some(value) = value else {
        return Some(DEFAULT_PORT);
    };
    let text = javascript_trim(value);
    if text.is_empty() {
        return None;
    }
    let mut port = 0_u32;
    for byte in text.bytes() {
        if !byte.is_ascii_digit() {
            return None;
        }
        port = port * 10 + u32::from(byte - b'0');
        // The value only grows, so once it is too large it stays too large.
        if port > u32::from(u16::MAX) {
            return None;
        }
    }
    if port == 0 {
        None
    } else {
        u16::try_from(port).ok()
    }
}

/// The message `server.ts` prints when `PORT` is invalid.
pub fn port_error_message(value: &str) -> String {
    format!(
        "[powview] PORT must be a whole number from 1 to 65535, not \"{value}\". Fix it or unset it."
    )
}

/// The `HOST` setting, defaulting to [`DEFAULT_HOST`].
///
/// The reference has no validation: an empty value stays empty (the reference
/// would pass it to `Bun.serve` unchanged).
pub fn hostname(value: Option<&str>) -> &str {
    value.unwrap_or(DEFAULT_HOST)
}

/// Builds the set of accepted `Host` header names.
///
/// `localhost`, `127.0.0.1` and `[::1]` always work. `POWVIEW_ALLOWED_HOSTS`
/// is split on commas, each value is trimmed, lowercased and empty values are
/// dropped. The listener hostname is added, lowercased, unless it is
/// `127.0.0.1`, `localhost` or `0.0.0.0`.
pub fn allowed_hosts(value: Option<&str>, hostname: &str) -> BTreeSet<String> {
    let mut hosts = BTreeSet::new();
    for host in ["localhost", "127.0.0.1", "[::1]"] {
        hosts.insert(host.to_owned());
    }
    if let Some(value) = value {
        for host in value.split(',') {
            let host = javascript_trim(host).to_lowercase();
            if !host.is_empty() {
                hosts.insert(host);
            }
        }
    }
    if hostname != "127.0.0.1" && hostname != "localhost" && hostname != "0.0.0.0" {
        hosts.insert(hostname.to_lowercase());
    }
    hosts
}

/// Requests whose handlers may stay quiet for minutes: uploads, downloads and
/// jobs. They opt out of the idle timeout.
pub fn is_long_running_path(pathname: &str) -> bool {
    pathname.starts_with("/api/import/")
        || pathname.starts_with("/api/export/")
        || pathname.starts_with("/api/jobs")
}

/// A size in megabytes from an environment value.
///
/// Unset, empty, non-numeric, non-finite or not positive values give the
/// fallback. Fractions are kept; hexadecimal, binary and octal forms are
/// accepted because the reference uses JavaScript's `Number`, which accepts
/// them (`"0x10"` is 16).
pub fn megabytes_from(value: Option<&str>, fallback: f64) -> f64 {
    let Some(value) = value else {
        return fallback;
    };
    let text = javascript_trim(value);
    if text.is_empty() {
        return fallback;
    }
    let number = js_number(text);
    if number.is_finite() && number > 0.0 {
        number
    } else {
        fallback
    }
}

/// `POWVIEW_MAX_IMPORT_MB`: the CSV import limit, default 200 MB.
pub fn import_limit_mb(value: Option<&str>) -> f64 {
    megabytes_from(value, DEFAULT_MAX_IMPORT_MB)
}

/// `POWVIEW_MAX_RESTORE_MB`: the restore upload limit, default 2048 MB.
pub fn restore_limit_mb(value: Option<&str>) -> f64 {
    megabytes_from(value, DEFAULT_MAX_RESTORE_MB)
}

/// Bun's `maxRequestBodySize` in bytes: the larger of the import and restore
/// limits, rounded up to a whole byte.
///
/// Values above `u64::MAX` saturate; they are already far beyond any real
/// upload and the reference treats them as effectively unlimited.
pub fn request_body_limit_bytes(max_import_mb: Option<&str>, max_restore_mb: Option<&str>) -> u64 {
    let import = import_limit_mb(max_import_mb);
    let restore = restore_limit_mb(max_restore_mb);
    let bytes = import.max(restore) * 1_048_576.0;
    bytes.ceil() as u64
}

/// `POWVIEW_SESSION_DAYS`: a finite positive number of days, else 30.
///
/// The single source for the session lifetime; `session` calls this instead of
/// keeping its own copy, so hexadecimal and exponent forms behave like the
/// reference's `Number` everywhere.
///
/// Fractions are allowed, like the reference (`0.5` is half a day).
pub fn session_days(value: Option<&str>) -> f64 {
    let days = value.map(js_number).unwrap_or(f64::NAN);
    if days.is_finite() && days > 0.0 {
        days
    } else {
        DEFAULT_SESSION_DAYS
    }
}

/// `POWVIEW_SECURE_COOKIES`: `true`, `false` or `auto` (the default), with
/// surrounding whitespace and case ignored. Any other value behaves as `auto`.
pub fn secure_cookie_mode(value: Option<&str>) -> SecureCookieMode {
    match javascript_trim(value.unwrap_or("auto"))
        .to_lowercase()
        .as_str()
    {
        "true" => SecureCookieMode::Always,
        "false" => SecureCookieMode::Never,
        _ => SecureCookieMode::Auto,
    }
}

/// `POWVIEW_TRUST_PROXY`: only the value `true`, trimmed and case-insensitive,
/// turns it on.
pub fn trust_proxy(value: Option<&str>) -> bool {
    javascript_trim(value.unwrap_or("")).to_lowercase() == "true"
}

/// `POWVIEW_INSTALL`: `docker` and `npm`, trimmed and case-insensitive;
/// anything else is a source checkout.
pub fn install_method(value: Option<&str>) -> InstallMethod {
    match javascript_trim(value.unwrap_or("")).to_lowercase().as_str() {
        "docker" => InstallMethod::Docker,
        "npm" => InstallMethod::Npm,
        _ => InstallMethod::Source,
    }
}

/// `POWVIEW_UPDATE_CHECK`: off only for `off`, `false` or `0`, trimmed and
/// case-insensitive. Unset and empty mean on.
pub fn update_check_enabled(value: Option<&str>) -> bool {
    let value = javascript_trim(value.unwrap_or("")).to_lowercase();
    value != "off" && value != "false" && value != "0"
}

/// `POWVIEW_UPDATE_URL`, trimmed, or [`DEFAULT_RELEASE_URL`] when unset or
/// empty.
pub fn update_url(value: Option<&str>) -> &str {
    match value.map(javascript_trim) {
        Some(url) if !url.is_empty() => url,
        _ => DEFAULT_RELEASE_URL,
    }
}

/// `POWVIEW_PG_DUMP`, trimmed; empty means "find `pg_dump` on `PATH`".
pub fn pg_dump(value: Option<&str>) -> Option<&str> {
    value.map(javascript_trim).filter(|value| !value.is_empty())
}

/// `POWVIEW_PG_BIN`, trimmed; empty means "look next to `pg_dump`, then on
/// `PATH`".
pub fn pg_bin(value: Option<&str>) -> Option<&str> {
    value.map(javascript_trim).filter(|value| !value.is_empty())
}

/// The job-store `envInt` rule: a positive integer, else the fallback.
///
/// JavaScript's `Number` accepts fractions, exponents and radix prefixes;
/// `Number.isInteger` then rejects fractional results. Values that are too
/// large for `u64` saturate, because the reference has no 64-bit bound.
fn positive_integer(value: Option<&str>, fallback: u64) -> u64 {
    let Some(value) = value else {
        return fallback;
    };
    let number = js_number(value);
    if !number.is_finite() || number <= 0.0 || number.fract() != 0.0 {
        return fallback;
    }
    number as u64
}

/// `POWVIEW_MAX_JOBS`: a positive integer, default 3, then clamped to 1-10
/// like the job store's constructor.
pub fn max_running_jobs(value: Option<&str>) -> u64 {
    positive_integer(value, DEFAULT_MAX_JOBS).clamp(1, MAX_RUNNING_JOBS)
}

/// `POWVIEW_JOB_RETENTION_HOURS`: a positive integer, default 24.
pub fn job_retention_hours(value: Option<&str>) -> u64 {
    positive_integer(value, DEFAULT_JOB_RETENTION_HOURS)
}

/// Where `powview.yaml` lives: `POWVIEW_CONFIG` when it is non-empty, else
/// `<data_dir>/powview.yaml`.
///
/// A relative `POWVIEW_CONFIG` resolves against `cwd`, like `path.resolve`,
/// and the result is lexically normalized like `path.resolve` / `path.join`
/// (`.` and `..` components, duplicate and trailing separators). The value is
/// not trimmed: a single space is a valid relative path in the reference too.
/// `cwd` is expected to be absolute, as `std::env::current_dir` returns.
pub fn config_path(value: Option<&str>, data_dir: &Path, cwd: &Path) -> PathBuf {
    let path = match value {
        Some(value) if !value.is_empty() => {
            let path = Path::new(value);
            if path.has_root() {
                path.to_path_buf()
            } else {
                cwd.join(path)
            }
        }
        _ => data_dir.join("powview.yaml"),
    };
    normalize_path(&path)
}

/// Removes `.` and duplicate separators, applies `..` and drops a trailing
/// separator, like Node's `path.resolve` on a POSIX system.
fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                // `pop` returns false at the root and leaves it in place, which
                // is exactly how `..` above the root behaves.
                normalized.pop();
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    normalized
}

/// Splits `POWVIEW_CONNECTIONS` into entries.
///
/// Entries are separated by newlines or `;`, trimmed, and empty entries are
/// dropped. An entry is either a bare URL or `Name=postgres://...`; the name
/// part is trimmed. URL validity is deliberately not checked here: the store
/// owns the connection URL parser, and drops an invalid entry with a warning
/// that uses [`ConnectionSeed::number`].
pub fn connection_seeds(value: Option<&str>) -> Vec<ConnectionSeed> {
    let Some(value) = value else {
        return Vec::new();
    };
    let value = javascript_trim(value);
    if value.is_empty() {
        return Vec::new();
    }
    value
        .split(['\n', ';'])
        .map(javascript_trim)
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

/// The two URL schemes `parseConnectionUrl` accepts.
const POSTGRES_SCHEME: &str = "postgres://";
const POSTGRESQL_SCHEME: &str = "postgresql://";

/// Matches `^([^=]+?)\s*=\s*(postgres(?:ql)?:\/\/.+)$` from the reference.
fn split_connection_seed(entry: &str) -> Option<(String, &str)> {
    let equals = entry.find('=')?;
    if equals == 0 {
        return None;
    }
    let name = javascript_trim(&entry[..equals]);
    let rest = javascript_trim_start(&entry[equals + 1..]);
    // JavaScript's `.` in the reference regex excludes these line terminators.
    if rest.contains(['\n', '\r', '\u{2028}', '\u{2029}']) {
        return None;
    }
    let has_scheme = |scheme: &str| {
        rest.get(..scheme.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme))
    };
    let scheme_len = if has_scheme(POSTGRES_SCHEME) {
        POSTGRES_SCHEME.len()
    } else if has_scheme(POSTGRESQL_SCHEME) {
        POSTGRESQL_SCHEME.len()
    } else {
        return None;
    };
    // `.+` needs at least one character after the scheme.
    if rest.len() == scheme_len {
        return None;
    }
    Some((name.to_owned(), rest))
}

/// JavaScript's `Number(string)` for the forms the environment settings use.
///
/// Returns NaN where `Number` does, including empty strings being 0 (the
/// callers apply their own positive/finiteness checks). Radix prefixes are
/// unsigned, as in ECMAScript. The radix loop accumulates in `f64`; for absurd
/// inputs it saturates to infinity, which every caller treats as "use the
/// default" or "too large".
///
/// Public since Phase 5D-2 (visibility only): the restore upload's
/// `Content-Length` check is `Number(header)` in the reference and reuses this
/// exact parse.
pub fn js_number(value: &str) -> f64 {
    let text = javascript_trim(value);
    if text.is_empty() {
        return 0.0;
    }
    match text {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        "NaN" => return f64::NAN,
        _ => {}
    }
    for (prefix, radix) in [
        ("0x", 16),
        ("0X", 16),
        ("0b", 2),
        ("0B", 2),
        ("0o", 8),
        ("0O", 8),
    ] {
        if let Some(digits) = text.strip_prefix(prefix) {
            if digits.is_empty() {
                return f64::NAN;
            }
            let mut number = 0.0_f64;
            for character in digits.chars() {
                let Some(digit) = character.to_digit(radix) else {
                    return f64::NAN;
                };
                number = number * f64::from(radix) + f64::from(digit);
            }
            return number;
        }
    }
    if !is_js_decimal(text) {
        return f64::NAN;
    }
    text.parse::<f64>().unwrap_or(f64::NAN)
}

/// Matches ECMAScript's `StrDecimalLiteral` (no `Infinity`, no radix prefixes).
fn is_js_decimal(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0;
    if matches!(bytes.first(), Some(b'+') | Some(b'-')) {
        index += 1;
    }

    let mut mantissa_digits = 0;
    while matches!(bytes.get(index), Some(byte) if byte.is_ascii_digit()) {
        index += 1;
        mantissa_digits += 1;
    }
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        while matches!(bytes.get(index), Some(byte) if byte.is_ascii_digit()) {
            index += 1;
            mantissa_digits += 1;
        }
    }
    if mantissa_digits == 0 {
        return false;
    }

    if matches!(bytes.get(index), Some(b'e') | Some(b'E')) {
        index += 1;
        if matches!(bytes.get(index), Some(b'+') | Some(b'-')) {
            index += 1;
        }
        let exponent_start = index;
        while matches!(bytes.get(index), Some(byte) if byte.is_ascii_digit()) {
            index += 1;
        }
        if index == exponent_start {
            return false;
        }
    }

    index == bytes.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_defaults_and_validates_like_the_reference() {
        assert_eq!(parse_port(None), Some(DEFAULT_PORT));
        assert_eq!(DEFAULT_PORT, 3333);
        for (good, expected) in [
            ("1", 1),
            ("8080", 8080),
            (" 8080 ", 8080),
            ("65535", 65535),
            ("0008080", 8080),
            ("\u{00A0}8080\u{FEFF}", 8080),
        ] {
            assert_eq!(parse_port(Some(good)), Some(expected), "{good:?}");
        }
        for bad in [
            "",
            " ",
            "0",
            "-1",
            "65536",
            "70000",
            "abc",
            "3.5",
            "3000x",
            "0x10",
            "1e3",
            "+8080",
            "\u{FF11}\u{FF12}",
            "8080\n1",
        ] {
            assert_eq!(parse_port(Some(bad)), None, "{bad:?}");
        }
        assert_eq!(parse_port(Some("999999999999999999999999999")), None);
    }

    #[test]
    fn port_error_message_names_the_value() {
        assert_eq!(
            port_error_message("70000"),
            "[powview] PORT must be a whole number from 1 to 65535, not \"70000\". Fix it or unset it."
        );
        assert_eq!(
            port_error_message("a\"b"),
            "[powview] PORT must be a whole number from 1 to 65535, not \"a\"b\". Fix it or unset it."
        );
    }

    #[test]
    fn hostname_defaults_without_validation() {
        assert_eq!(hostname(None), DEFAULT_HOST);
        assert_eq!(DEFAULT_HOST, "127.0.0.1");
        assert_eq!(hostname(Some("0.0.0.0")), "0.0.0.0");
        assert_eq!(hostname(Some("")), "");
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

        // The reference adds anything that is not one of the three literals.
        assert!(allowed_hosts(None, "::1").contains("::1"));
        assert!(allowed_hosts(None, "").contains(""));
        assert!(!allowed_hosts(None, "0.0.0.0").contains("0.0.0.0"));
    }

    #[test]
    fn long_running_paths_match_the_reference_prefixes() {
        for path in [
            "/api/import/csv",
            "/api/import/restore",
            "/api/export/database",
            "/api/export/table",
            "/api/jobs",
            "/api/jobs/11111111-1111-4111-8111-111111111111/download",
            "/api/jobsanything",
            "/api/export/database/status",
        ] {
            assert!(is_long_running_path(path), "{path}");
        }
        for path in [
            "/api/auth/state",
            "/api/v1/connections",
            "/mcp",
            "/login",
            "/api/importer",
            "/api/import",
            "/api/export",
            "",
        ] {
            assert!(!is_long_running_path(path), "{path}");
        }
        assert_eq!(IDLE_TIMEOUT_SECONDS, 255);
    }

    #[test]
    fn megabytes_follow_javascript_number_rules() {
        assert_eq!(DEFAULT_MAX_IMPORT_MB, 200.0);
        assert_eq!(DEFAULT_MAX_RESTORE_MB, 2048.0);

        for fallback in [7.0, 2048.0] {
            for bad in [
                None,
                Some(""),
                Some("   "),
                Some("abc"),
                Some("0"),
                Some("-5"),
                Some("NaN"),
                Some("Infinity"),
                Some("-Infinity"),
                Some("0x"),
                Some("1_000"),
            ] {
                assert_eq!(megabytes_from(bad, fallback), fallback, "{bad:?}");
            }
        }

        assert_eq!(megabytes_from(Some("512"), 7.0), 512.0);
        assert_eq!(megabytes_from(Some(" 12.5 "), 7.0), 12.5);
        assert_eq!(megabytes_from(Some("+12.5"), 7.0), 12.5);
        assert_eq!(megabytes_from(Some(".5"), 7.0), 0.5);
        assert_eq!(megabytes_from(Some("5."), 7.0), 5.0);
        assert_eq!(megabytes_from(Some("1e3"), 7.0), 1000.0);
        assert_eq!(megabytes_from(Some("0x10"), 7.0), 16.0);
        assert_eq!(megabytes_from(Some("0b100"), 7.0), 4.0);
        assert_eq!(megabytes_from(Some("0o10"), 7.0), 8.0);
        assert_eq!(megabytes_from(Some("\u{00A0}64\u{00A0}"), 7.0), 64.0);

        assert_eq!(import_limit_mb(None), 200.0);
        assert_eq!(import_limit_mb(Some("512")), 512.0);
        assert_eq!(import_limit_mb(Some("lots")), 200.0);
        assert_eq!(restore_limit_mb(None), 2048.0);
        assert_eq!(restore_limit_mb(Some("512")), 512.0);
        assert_eq!(restore_limit_mb(Some("0")), 2048.0);
    }

    #[test]
    fn request_body_limit_is_the_larger_of_import_and_restore() {
        const MB: u64 = 1024 * 1024;

        assert_eq!(request_body_limit_bytes(None, None), 2048 * MB);
        assert_eq!(request_body_limit_bytes(None, Some("4096")), 4096 * MB);
        assert_eq!(
            request_body_limit_bytes(Some("5000"), Some("512")),
            5000 * MB
        );
        assert_eq!(request_body_limit_bytes(None, Some("64")), 200 * MB);
        assert_eq!(
            request_body_limit_bytes(Some("-1"), Some("lots")),
            2048 * MB
        );
        assert_eq!(
            request_body_limit_bytes(Some("0.1"), Some("0.01")),
            (0.1 * 1_048_576.0_f64).ceil() as u64
        );
    }

    #[test]
    fn session_days_accepts_finite_positives_and_falls_back() {
        assert_eq!(session_days(None), 30.0);
        for bad in [
            "",
            "  ",
            "0",
            "-1",
            "abc",
            "nope",
            "NaN",
            "Infinity",
            "-Infinity",
        ] {
            assert_eq!(session_days(Some(bad)), 30.0, "{bad:?}");
        }
        assert_eq!(session_days(Some("7")), 7.0);
        assert_eq!(session_days(Some("7.5")), 7.5);
        assert_eq!(session_days(Some(" 1.5 ")), 1.5);
        assert_eq!(session_days(Some(" 12 ")), 12.0);
        assert_eq!(session_days(Some("0.5")), 0.5);
        assert_eq!(session_days(Some("1e2")), 100.0);
        assert_eq!(DEFAULT_SESSION_DAYS, 30.0);
    }

    #[test]
    fn secure_cookie_mode_trims_and_lowercases() {
        assert_eq!(secure_cookie_mode(None), SecureCookieMode::Auto);
        assert_eq!(secure_cookie_mode(Some("")), SecureCookieMode::Auto);
        assert_eq!(secure_cookie_mode(Some("auto")), SecureCookieMode::Auto);
        assert_eq!(secure_cookie_mode(Some(" TRUE ")), SecureCookieMode::Always);
        assert_eq!(secure_cookie_mode(Some("false")), SecureCookieMode::Never);
        assert_eq!(secure_cookie_mode(Some("yes")), SecureCookieMode::Auto);
    }

    #[test]
    fn trust_proxy_accepts_only_true() {
        assert!(!trust_proxy(None));
        assert!(!trust_proxy(Some("")));
        assert!(trust_proxy(Some(" True ")));
        assert!(trust_proxy(Some("TRUE")));
        assert!(!trust_proxy(Some("1")));
        assert!(!trust_proxy(Some("yes")));
        assert!(!trust_proxy(Some("on")));
    }

    #[test]
    fn install_method_and_update_check_settings() {
        assert_eq!(install_method(None), InstallMethod::Source);
        assert_eq!(install_method(Some("docker")), InstallMethod::Docker);
        assert_eq!(install_method(Some(" docker ")), InstallMethod::Docker);
        assert_eq!(install_method(Some("NPM")), InstallMethod::Npm);
        assert_eq!(install_method(Some("brew")), InstallMethod::Source);

        assert!(update_check_enabled(None));
        assert!(update_check_enabled(Some("")));
        assert!(update_check_enabled(Some("on")));
        assert!(!update_check_enabled(Some("off")));
        assert!(!update_check_enabled(Some("OFF")));
        assert!(!update_check_enabled(Some(" false ")));
        assert!(!update_check_enabled(Some(" 0 ")));
        assert!(update_check_enabled(Some("no")));

        assert_eq!(update_url(None), DEFAULT_RELEASE_URL);
        assert_eq!(update_url(Some("")), DEFAULT_RELEASE_URL);
        assert_eq!(update_url(Some("   ")), DEFAULT_RELEASE_URL);
        assert_eq!(
            update_url(Some(" http://127.0.0.1:9999/latest ")),
            "http://127.0.0.1:9999/latest"
        );
    }

    #[test]
    fn tool_paths_are_trimmed_and_empty_means_none() {
        assert_eq!(pg_dump(None), None);
        assert_eq!(pg_dump(Some("")), None);
        assert_eq!(pg_dump(Some("   ")), None);
        assert_eq!(
            pg_dump(Some(" /usr/bin/pg_dump ")),
            Some("/usr/bin/pg_dump")
        );
        assert_eq!(pg_bin(None), None);
        assert_eq!(pg_bin(Some("")), None);
        assert_eq!(pg_bin(Some(" /opt/pg/bin ")), Some("/opt/pg/bin"));
    }

    #[test]
    fn job_settings_are_positive_integers_with_reference_defaults() {
        assert_eq!(DEFAULT_MAX_JOBS, 3);
        assert_eq!(MAX_RUNNING_JOBS, 10);
        assert_eq!(DEFAULT_JOB_RETENTION_HOURS, 24);

        assert_eq!(max_running_jobs(None), 3);
        assert_eq!(max_running_jobs(Some("")), 3);
        assert_eq!(max_running_jobs(Some("0")), 3);
        assert_eq!(max_running_jobs(Some("-2")), 3);
        assert_eq!(max_running_jobs(Some("2.5")), 3);
        assert_eq!(max_running_jobs(Some("2.0")), 2);
        assert_eq!(max_running_jobs(Some("1e1")), 10);
        assert_eq!(max_running_jobs(Some("999")), 10);
        assert_eq!(max_running_jobs(Some("0x10")), 10);

        assert_eq!(job_retention_hours(None), 24);
        assert_eq!(job_retention_hours(Some("0")), 24);
        assert_eq!(job_retention_hours(Some("lots")), 24);
        assert_eq!(job_retention_hours(Some("1.5")), 24);
        assert_eq!(job_retention_hours(Some("48")), 48);
        assert_eq!(job_retention_hours(Some("0x10")), 16);
        assert_eq!(job_retention_hours(Some("1e3")), 1000);
        assert_eq!(job_retention_hours(Some("1e300")), u64::MAX);
    }

    #[test]
    fn config_path_prefers_a_non_empty_override() {
        assert_eq!(
            config_path(None, Path::new("/data"), Path::new("/work")),
            Path::new("/data/powview.yaml")
        );
        assert_eq!(
            config_path(Some(""), Path::new("/data"), Path::new("/work")),
            Path::new("/data/powview.yaml")
        );
        assert_eq!(
            config_path(
                Some("conf/powview.yaml"),
                Path::new("/data"),
                Path::new("/work")
            ),
            Path::new("/work/conf/powview.yaml")
        );
        assert_eq!(
            config_path(
                Some("/etc/powview.yaml"),
                Path::new("/data"),
                Path::new("/work")
            ),
            Path::new("/etc/powview.yaml")
        );
        // The reference does not trim the value: a space is truthy.
        assert_eq!(
            config_path(Some(" "), Path::new("/data"), Path::new("/work")),
            Path::new("/work/ ")
        );
        // Both path.resolve and path.join normalize the result.
        assert_eq!(
            config_path(
                Some("./conf//../conf/powview.yaml"),
                Path::new("/data"),
                Path::new("/work")
            ),
            Path::new("/work/conf/powview.yaml")
        );
        assert_eq!(
            config_path(
                Some("../powview.yaml"),
                Path::new("/data"),
                Path::new("/work")
            ),
            Path::new("/powview.yaml")
        );
        assert_eq!(
            config_path(None, Path::new("/data/../x"), Path::new("/work")),
            Path::new("/x/powview.yaml")
        );
        assert_eq!(
            config_path(Some("a/"), Path::new("/data"), Path::new("/work")),
            Path::new("/work/a")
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

        // The whole value is trimmed first, so an empty name loses its spaces
        // and stops matching the reference regex.
        let empty_name = connection_seeds(Some("   =postgres://h/d"));
        assert_eq!(empty_name[0].name, None);
        assert_eq!(empty_name[0].url, "=postgres://h/d");

        let leading_equals = connection_seeds(Some("=postgres://h/d"));
        assert_eq!(leading_equals[0].name, None);
        assert_eq!(leading_equals[0].url, "=postgres://h/d");

        let empty_url = connection_seeds(Some("x=postgres://"));
        assert_eq!(empty_url[0].name, None);
        assert_eq!(empty_url[0].url, "x=postgres://");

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
    fn javascript_number_parsing_covers_the_reference_forms() {
        assert_eq!(js_number(""), 0.0);
        assert_eq!(js_number("   "), 0.0);
        assert_eq!(js_number("\u{FEFF}12\u{00A0}"), 12.0);
        assert_eq!(js_number("5."), 5.0);
        assert_eq!(js_number(".5"), 0.5);
        assert_eq!(js_number("+.5"), 0.5);
        assert_eq!(js_number("1e3"), 1000.0);
        assert_eq!(js_number("0x10"), 16.0);
        assert_eq!(js_number("0b100"), 4.0);
        assert_eq!(js_number("0o10"), 8.0);
        assert_eq!(js_number("Infinity"), f64::INFINITY);
        assert_eq!(js_number("+Infinity"), f64::INFINITY);
        assert_eq!(js_number("-Infinity"), f64::NEG_INFINITY);
        assert!(js_number("NaN").is_nan());
        assert!(js_number("infinity").is_nan());
        assert!(js_number("0x").is_nan());
        assert!(js_number("-0x10").is_nan());
        assert!(js_number("1_0").is_nan());
        assert!(js_number("1e").is_nan());
        assert!(js_number("1e+").is_nan());
        assert!(js_number(".").is_nan());
        assert!(js_number("+").is_nan());
        assert!(js_number("1 2").is_nan());
    }
}
