//! PostgreSQL connection URLs: `postgres://` and `postgresql://`, read as people paste them. The
//! reader is more tolerant than libpq's "Connection URIs" grammar: a password may hold `/`, `?` and
//! `@` without percent-encoding. The client reads the same URLs, and both sides run the shared
//! cases in `tests/fixtures/connection-urls.json`.
//!
//! The `url` crate is not used. It follows the WHATWG URL grammar, which ends the authority at the
//! first `/`, `?` or `#`, so a pasted password with one of those characters would be cut or refused.
//! [`split_credentials`] says where the credentials end here.

use std::borrow::Cow;

use percent_encoding::percent_decode_str;

use crate::connections::types::SslMode;

/// The port when a URL gives none.
pub const DEFAULT_PORT: u16 = 5432;

/// The user when neither the URL nor the request names one.
pub const DEFAULT_USER: &str = "postgres";

/// The TLS mode when neither the URL nor the request names one.
pub const DEFAULT_SSL: SslMode = SslMode::Disable;

/// The parts of a PostgreSQL connection URL, as [`parse_connection_url`] returns them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedConnectionUrl {
    /// The host name or address, without IPv6 brackets. Percent-decoded, or kept as typed when
    /// it is not valid percent-encoding. `localhost` when the URL gives none.
    pub host: String,
    /// The port: the `port` parameter, else the port before `?`, else 5432.
    pub port: u16,
    /// The database: the `dbname` parameter, else the path, else `postgres`. Decoded like `host`.
    pub database: String,
    /// The user name. `None` when the URL gives none or an empty one. Decoded like `host`.
    pub user: Option<String>,
    /// The password. `None` when the URL gives none or an empty one. Decoded like `host`.
    pub password: Option<String>,
    /// The TLS mode. `sslmode` decides; `ssl=true` or `ssl=1` turns TLS on when `sslmode` is
    /// empty or `disable`. `None` when the URL gives neither.
    pub ssl: Option<SslMode>,
}

/// True when `value` starts with `postgres://` or `postgresql://`, in any case.
pub fn has_connection_url_scheme(value: &str) -> bool {
    strip_scheme(value).is_some()
}

/// Reads a PostgreSQL connection URL, or returns `None` when the text is not one or one of its
/// parts is not valid. Text that is refused is never read in part.
///
/// The text is trimmed. The scheme is `postgres://` or `postgresql://`, in any case. The rest is
/// `[credentials@]host[:port][/database][?parameters]`, where the credentials are found by
/// [`split_credentials`]:
///
/// - The first `:` in the credentials ends the user name.
/// - A host that starts with `[` is an IPv6 address and ends at the first `]`. Any other host
///   ends at the first `:`.
/// - A port is ASCII digits, from 1 to 65535. An empty or missing port is 5432.
/// - Parameters are `name=value` pairs split at `&`. `host`, `port`, `dbname`, `user`, `password`,
///   `sslmode` and `ssl` are read as libpq reads a repeated key word: the last value that is not
///   empty counts. `host`, `port`, `dbname`, `user` and `password` replace the same part in front
///   of `?`. Other parameters are ignored. See [`tls_mode`] for the TLS values.
/// - An empty host is `localhost` and an empty database is `postgres`. A user or password that
///   is not given, or is empty, is `None`, and so is a TLS mode that the URL does not set.
/// - A value that is not one of the listed TLS values, or a port that is not valid, refuses the
///   text. A refused text is never sent to a host that the text does not name.
///
/// User, password, host, database and parameters are percent-decoded with [`percent_decode`].
/// Text that is not valid percent-encoding is kept as typed. A `+` is never read as a space.
pub fn parse_connection_url(value: &str) -> Option<ParsedConnectionUrl> {
    let rest = strip_scheme(value.trim())?;
    let (credentials, address) = split_credentials(rest);
    let (address, query) = address.split_once('?').unwrap_or((address, ""));
    let (authority, path_database) = address.split_once('/').unwrap_or((address, ""));
    let (authority_host, authority_port) = split_host_and_port(authority)?;
    let (raw_user, raw_password) = credentials.split_once(':').unwrap_or((credentials, ""));
    let parameters = parameters_of(query);

    let host = last_parameter(&parameters, "host")
        .map(str::to_owned)
        .unwrap_or_else(|| decoded_or(authority_host, "localhost"));
    let port = match last_parameter(&parameters, "port") {
        Some(text) => parse_port(text)?,
        None => authority_port,
    };
    let database = last_parameter(&parameters, "dbname")
        .map(str::to_owned)
        .unwrap_or_else(|| decoded_or(path_database, "postgres"));
    let user = last_parameter(&parameters, "user")
        .map(str::to_owned)
        .or_else(|| given(raw_user));
    let password = last_parameter(&parameters, "password")
        .map(str::to_owned)
        .or_else(|| given(raw_password));

    let ssl = tls_mode(
        last_parameter(&parameters, "sslmode"),
        last_parameter(&parameters, "ssl"),
    )?;

    Some(ParsedConnectionUrl {
        host,
        port,
        database,
        user,
        password,
        ssl,
    })
}

/// Percent-decodes `value` strictly. Every `%` must start two hex digits, and the decoded bytes
/// must be UTF-8. Returns `None` otherwise. A `+` is kept as it is.
pub fn percent_decode(value: &str) -> Option<String> {
    let escapes_are_valid = value.split('%').skip(1).all(|after| {
        after
            .get(..2)
            .is_some_and(|hex| hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
    });
    if !escapes_are_valid {
        return None;
    }
    percent_decode_str(value)
        .decode_utf8()
        .ok()
        .map(Cow::into_owned)
}

/// The text after `postgres://` or `postgresql://`, or `None` for any other scheme.
fn strip_scheme(value: &str) -> Option<&str> {
    let (scheme, rest) = value.split_once("://")?;
    (scheme.eq_ignore_ascii_case("postgres") || scheme.eq_ignore_ascii_case("postgresql"))
        .then_some(rest)
}

/// Splits the text after the scheme into the credentials and the address, which is
/// `host[:port][/database][?parameters]`. Returns `("", rest)` when there are no credentials.
///
/// A password is pasted as it is, so it may hold `/`, `?` and `@`, and a parameter may hold an
/// `@` too (`?application_name=me@work`). Two readings are tried, in this order:
///
/// 1. As it is written. The authority ends at the first `/` or `?`, and the last `@` of it ends
///    the credentials. The reading counts when the host and port are valid, the database holds
///    no `@`, and the parameters hold no `@` or start with a name and `=`.
/// 2. Otherwise the password holds a `/` or a `?`. The credentials end at the last `@` before the
///    first `?` that a name and `=` follow, or at the last `@` of the text when no `@` comes before
///    that `?`. The caller reads the address and refuses it when it is not valid.
///
/// The first reading keeps an `@` in a parameter from moving the host. The second keeps a
/// password that holds `/` or `?` whole.
fn split_credentials(rest: &str) -> (&str, &str) {
    let authority_end = rest.find(['/', '?']).unwrap_or(rest.len());
    let as_written = match rest[..authority_end].rfind('@') {
        Some(at) => (&rest[..at], &rest[at + 1..]),
        None => ("", rest),
    };
    if reads_as_written(as_written.1) {
        return as_written;
    }

    let parameters_start = rest
        .match_indices('?')
        .map(|(index, _)| index)
        .find(|&index| starts_with_name_and_equals(&rest[index + 1..]))
        .unwrap_or(rest.len());
    match rest[..parameters_start]
        .rfind('@')
        .or_else(|| rest.rfind('@'))
    {
        Some(at) => (&rest[..at], &rest[at + 1..]),
        None => ("", rest),
    }
}

/// True when `address` is read as it is written: a valid host and port, a database without `@`,
/// and parameters without `@` unless they start with a name and `=`.
fn reads_as_written(address: &str) -> bool {
    let (before_query, query) = address.split_once('?').unwrap_or((address, ""));
    let (authority, database) = before_query.split_once('/').unwrap_or((before_query, ""));
    split_host_and_port(authority).is_some()
        && !database.contains('@')
        && (!query.contains('@') || starts_with_name_and_equals(query))
}

/// True when `text` starts with a parameter name (ASCII letters and `_`) and then `=`.
fn starts_with_name_and_equals(text: &str) -> bool {
    let name_length = text
        .bytes()
        .take_while(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
        .count();
    name_length > 0 && text.as_bytes().get(name_length) == Some(&b'=')
}

/// Splits `[ipv6][:port]` or `host[:port]` into the host, without brackets, and the port.
/// `None` for an empty or unclosed bracket, text after the bracket that is not a port, or a
/// port that is not a number in range.
fn split_host_and_port(authority: &str) -> Option<(&str, u16)> {
    let (host, port) = if let Some(bracketed) = authority.strip_prefix('[') {
        let (host, after) = bracketed.split_once(']')?;
        if host.is_empty() {
            return None;
        }
        match after {
            "" => (host, ""),
            _ => (host, after.strip_prefix(':')?),
        }
    } else {
        authority.split_once(':').unwrap_or((authority, ""))
    };
    let port = if port.is_empty() {
        DEFAULT_PORT
    } else {
        parse_port(port)?
    };
    Some((host, port))
}

/// A port written in ASCII digits, from 1 to 65535. `None` for anything else, the empty text and
/// 0 too.
fn parse_port(text: &str) -> Option<u16> {
    if text.bytes().all(|byte| byte.is_ascii_digit()) {
        text.parse::<u16>().ok().filter(|port| *port != 0)
    } else {
        None
    }
}

/// The TLS mode that the `sslmode` and `ssl` values of a URL give, each one the last value that is
/// not empty. Both are compared in any letter case. `None` in the result means that the URL gives
/// no TLS mode; the outer `None` refuses the URL, for a value that is not listed here.
///
/// `sslmode`: `disable` is no TLS; `allow`, `prefer`, `require` and `no-verify` are TLS;
/// `verify-ca` and `verify-full` are TLS with verification. `ssl`: `true` and `1` are TLS, and
/// `false` and `0` are no TLS. `ssl` turns TLS on when `sslmode` is empty or `disable`; a
/// `sslmode` that asks for TLS decides by itself.
fn tls_mode(sslmode: Option<&str>, ssl: Option<&str>) -> Option<Option<SslMode>> {
    let sslmode = match sslmode.map(str::to_lowercase).as_deref() {
        None => None,
        Some("disable") => Some(SslMode::Disable),
        Some("allow" | "prefer" | "require" | "no-verify") => Some(SslMode::Require),
        Some("verify-ca" | "verify-full") => Some(SslMode::VerifyFull),
        Some(_) => return None,
    };
    let ssl = match ssl.map(str::to_lowercase).as_deref() {
        None => None,
        Some("true" | "1") => Some(SslMode::Require),
        Some("false" | "0") => Some(SslMode::Disable),
        Some(_) => return None,
    };
    Some(match (sslmode, ssl) {
        (None, None) => None,
        (Some(SslMode::Disable) | None, Some(SslMode::Require)) => Some(SslMode::Require),
        (Some(mode), _) | (None, Some(mode)) => Some(mode),
    })
}

/// The `name=value` pairs of `query`, split at each `&` and then at the first `=`. Every name and
/// value is percent-decoded. A pair without `=` has an empty value.
fn parameters_of(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (decode_or_keep(name), decode_or_keep(value))
        })
        .collect()
}

/// The last non-empty value of `name`. libpq takes the last value of a repeated key word that is
/// not empty, so a later empty value does not replace an earlier one.
fn last_parameter<'a>(parameters: &'a [(String, String)], name: &str) -> Option<&'a str> {
    parameters
        .iter()
        .rev()
        .find(|(key, value)| key == name && !value.is_empty())
        .map(|(_, value)| value.as_str())
}

/// `raw` decoded, or `None` when `raw` is empty.
fn given(raw: &str) -> Option<String> {
    (!raw.is_empty()).then(|| decode_or_keep(raw))
}

/// `raw` decoded, or `fallback` when `raw` is empty.
fn decoded_or(raw: &str, fallback: &str) -> String {
    if raw.is_empty() {
        fallback.to_owned()
    } else {
        decode_or_keep(raw)
    }
}

/// `raw` percent-decoded, or `raw` as typed when it is not valid percent-encoding.
fn decode_or_keep(raw: &str) -> String {
    percent_decode(raw).unwrap_or_else(|| raw.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    /// One entry of `tests/fixtures/connection-urls.json`.
    #[derive(Deserialize)]
    struct Case {
        name: String,
        url: String,
        parsed: Option<Expected>,
    }

    /// The expected parts of a case; `null` in the fixture means the text is refused. A `null`
    /// user, password or ssl means the URL does not give it.
    #[derive(Deserialize)]
    struct Expected {
        host: String,
        port: u16,
        database: String,
        user: Option<String>,
        password: Option<String>,
        ssl: Option<SslMode>,
    }

    #[test]
    fn shared_cases_parse_as_the_fixture_says() {
        let cases: Vec<Case> =
            serde_json::from_str(include_str!("../../tests/fixtures/connection-urls.json"))
                .expect("the shared fixture is a JSON array of cases");
        for case in cases {
            let expected = case.parsed.map(|parsed| ParsedConnectionUrl {
                host: parsed.host,
                port: parsed.port,
                database: parsed.database,
                user: parsed.user,
                password: parsed.password,
                ssl: parsed.ssl,
            });
            assert_eq!(
                parse_connection_url(&case.url),
                expected,
                "case {:?} with URL {:?}",
                case.name,
                case.url
            );
        }
    }

    #[test]
    fn percent_decoding_is_strict() {
        assert_eq!(percent_decode("/a%20b").as_deref(), Some("/a b"));
        assert_eq!(percent_decode("/%73tate").as_deref(), Some("/state"));
        assert_eq!(percent_decode("/%zz"), None);
        assert_eq!(percent_decode("/%2"), None);
        assert_eq!(percent_decode("/%FF"), None);
        assert_eq!(percent_decode("/%é"), None);
        assert_eq!(percent_decode("/a+b").as_deref(), Some("/a+b"));
    }
}
