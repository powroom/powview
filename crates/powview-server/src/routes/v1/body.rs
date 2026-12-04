//! Request-body validation for `/api/v1`.
//!
//! Port of the schemas in `src/server/http/v1-api.server.ts` and
//! `src/api/validators.ts`, checked through `src/lib/schema.ts`. Only the first
//! problem is reported, with zod's message and path (`field: message`), like
//! `parseBody`. Unknown keys are ignored; absent optional keys stay absent.
//!
//! The two union fields (`connections`, `expiresInDays`) keep zod's rule for
//! which failure wins: a single option that passed its type check reports its
//! own issue, while a value every option rejects by type is the generic
//! `Invalid input`.

use powview_core::text::javascript_trim;
use powview_core::types::{AiAccess, ConnectionColor, SshAuth, SshInput, SshInputUpdate, SslMode};
use powview_core::{auth_file::TokenScope, token::TokenExpiry};
use serde_json::{Map, Value};

use crate::http::error::ApiError;
use crate::routes::zod;

/// The message for a private key that does not contain `PRIVATE KEY`.
const SSH_KEY_MESSAGE: &str = "That does not look like a private key. Paste the whole key, including the BEGIN and END lines.";

/// The `connections` union after parsing: `all`, or trimmed non-empty refs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TokenConnectionsBody {
    /// Every connection.
    All,
    /// Connection ids or names, in the order sent.
    Ids(Vec<String>),
}

/// A parsed `POST /connections` or `PATCH /connections/:id` body.
#[derive(Debug, Clone)]
pub(crate) struct ConnectionBody {
    /// `postgres://` URL.
    pub url: Option<String>,
    /// Display name.
    pub name: Option<String>,
    /// Color marker.
    pub color: Option<ConnectionColor>,
    /// Database host.
    pub host: Option<String>,
    /// Database port.
    pub port: Option<u16>,
    /// Database name.
    pub database: Option<String>,
    /// Database user.
    pub user: Option<String>,
    /// New database password.
    pub password: Option<String>,
    /// TLS mode.
    pub ssl: Option<SslMode>,
    /// Read-only marker.
    pub read_only: Option<bool>,
    /// Production marker.
    pub production: Option<bool>,
    /// How agents may use the connection.
    pub ai_access: Option<AiAccess>,
    /// SSH tunnel change: absent keeps, null removes, an object replaces.
    pub ssh: SshInputUpdate,
    /// `PATCH` only: remove the stored password.
    pub clear_password: bool,
}

/// A parsed `POST /query` body.
#[derive(Debug, Clone)]
pub(crate) struct QueryBody {
    /// Connection id or exact name.
    pub connection: String,
    /// SQL text, not trimmed.
    pub sql: String,
    /// Database override.
    pub database: Option<String>,
    /// Row cap.
    pub max_rows: Option<i64>,
    /// Whether to run with write access.
    pub write: bool,
}

/// A parsed `POST /tokens` body.
#[derive(Debug, Clone)]
pub(crate) struct TokenBody {
    /// Label, trimmed.
    pub name: String,
    /// Scope, when sent.
    pub scope: Option<TokenScope>,
    /// Connections, when sent.
    pub connections: Option<TokenConnectionsBody>,
    /// Expiry, when sent (`null` means never).
    pub expires_in_days: Option<TokenExpiry>,
}

/// `createConnectionBody` or `patchConnectionBody`.
///
/// # Errors
/// [`ApiError`] 400 `invalid_request` naming the first bad field.
pub(crate) fn connection_body(value: &Value, patch: bool) -> Result<ConnectionBody, ApiError> {
    let object = zod::object(value, "")?;
    let body = ConnectionBody {
        url: trimmed_string(object, "url", "", 1, None)?,
        name: trimmed_string(object, "name", "", 0, Some(120))?,
        color: enum_field(
            object,
            "color",
            "",
            &[
                ("neutral", ConnectionColor::Neutral),
                ("blue", ConnectionColor::Blue),
                ("emerald", ConnectionColor::Emerald),
                ("amber", ConnectionColor::Amber),
                ("rose", ConnectionColor::Rose),
                ("violet", ConnectionColor::Violet),
                ("cyan", ConnectionColor::Cyan),
                ("orange", ConnectionColor::Orange),
            ],
        )?,
        host: trimmed_string(object, "host", "", 1, None)?,
        port: opt_bounded_int(object, "port", "", 1, 65_535)?.map(|value| value as u16),
        database: trimmed_string(object, "database", "", 1, None)?,
        user: trimmed_string(object, "user", "", 1, None)?,
        password: string_field(object, "password", "")?,
        ssl: enum_field(
            object,
            "ssl",
            "",
            &[
                ("disable", SslMode::Disable),
                ("require", SslMode::Require),
                ("verify-full", SslMode::VerifyFull),
            ],
        )?,
        read_only: bool_field(object, "readOnly", "")?,
        production: bool_field(object, "production", "")?,
        ai_access: enum_field(
            object,
            "aiAccess",
            "",
            &[
                ("off", AiAccess::Off),
                ("read", AiAccess::Read),
                ("write", AiAccess::Write),
            ],
        )?,
        ssh: ssh_field(object)?,
        clear_password: if patch {
            bool_field(object, "clearPassword", "")?.unwrap_or(false)
        } else {
            false
        },
    };
    Ok(body)
}

/// `queryBody`.
///
/// # Errors
/// [`ApiError`] 400 `invalid_request` naming the first bad field.
pub(crate) fn query_body(value: &Value) -> Result<QueryBody, ApiError> {
    let object = zod::object(value, "")?;
    let connection = zod::string(object, "connection", "")?;
    let connection = {
        let trimmed = zod::trimmed(connection);
        zod::min_chars(trimmed, 1, "connection", None)?;
        trimmed.to_owned()
    };
    let sql = zod::string(object, "sql", "")?;
    zod::min_chars(sql, 1, "sql", None)?;
    let sql = sql.to_owned();
    let database = trimmed_string(object, "database", "", 1, None)?;
    let max_rows = opt_bounded_int(object, "maxRows", "", 1, i64::MAX)?;
    let write = bool_field(object, "write", "")?.unwrap_or(false);
    Ok(QueryBody {
        connection,
        sql,
        database,
        max_rows,
        write,
    })
}

/// `tokenValidators().createToken`.
///
/// # Errors
/// [`ApiError`] 400 `invalid_request` naming the first bad field.
pub(crate) fn token_body(value: &Value) -> Result<TokenBody, ApiError> {
    let object = zod::object(value, "")?;
    let name = zod::string(object, "name", "")?;
    let name = {
        let trimmed = zod::trimmed(name);
        zod::min_chars(trimmed, 1, "name", None)?;
        zod::max_chars(trimmed, 80, "name")?;
        trimmed.to_owned()
    };
    let scope = enum_field(
        object,
        "scope",
        "",
        &[
            ("read", TokenScope::Read),
            ("write", TokenScope::Write),
            ("admin", TokenScope::Admin),
        ],
    )?;
    let connections = connections_field(object)?;
    let expires_in_days = expires_field(object)?;
    Ok(TokenBody {
        name,
        scope,
        connections,
        expires_in_days,
    })
}

// ---------------------------------------------------------------------------
// Primitives
// ---------------------------------------------------------------------------

/// An optional `.trim()` then `.min()/.max()` string field.
fn trimmed_string(
    object: &Map<String, Value>,
    name: &str,
    base: &str,
    min: usize,
    max: Option<usize>,
) -> Result<Option<String>, ApiError> {
    let Some(text) = zod::optional_string(object, name, base)? else {
        return Ok(None);
    };
    let trimmed = zod::trimmed(text);
    let path = zod::join(base, name);
    zod::min_chars(trimmed, min, &path, None)?;
    if let Some(max) = max {
        zod::max_chars(trimmed, max, &path)?;
    }
    Ok(Some(trimmed.to_owned()))
}

/// An optional string enum mapped to typed values.
fn enum_field<T: Copy>(
    object: &Map<String, Value>,
    name: &str,
    base: &str,
    options: &[(&str, T)],
) -> Result<Option<T>, ApiError> {
    let labels: Vec<&str> = options.iter().map(|(label, _)| *label).collect();
    let Some(text) = zod::optional_enum_field(object, name, &labels, base)? else {
        return Ok(None);
    };
    Ok(Some(
        options
            .iter()
            .find(|(label, _)| *label == text)
            .expect("validated")
            .1,
    ))
}

/// A required string enum mapped to a typed value.
fn required_enum<T: Copy>(
    object: &Map<String, Value>,
    name: &str,
    base: &str,
    options: &[(&str, T)],
) -> Result<T, ApiError> {
    let labels: Vec<&str> = options.iter().map(|(label, _)| *label).collect();
    let text = zod::enum_field(object, name, &labels, base)?;
    Ok(options
        .iter()
        .find(|(label, _)| *label == text)
        .expect("validated")
        .1)
}

/// An optional bounded integer.
fn opt_bounded_int(
    object: &Map<String, Value>,
    name: &str,
    base: &str,
    min: i64,
    max: i64,
) -> Result<Option<i64>, ApiError> {
    match object.get(name) {
        None => Ok(None),
        Some(value) => zod::int_range_api(value, &zod::join(base, name), min, max).map(Some),
    }
}

/// An optional boolean.
fn bool_field(
    object: &Map<String, Value>,
    name: &str,
    base: &str,
) -> Result<Option<bool>, ApiError> {
    match object.get(name) {
        None => Ok(None),
        Some(_) => zod::boolean(object, name, base).map(Some),
    }
}

/// An optional string.
fn string_field(
    object: &Map<String, Value>,
    name: &str,
    base: &str,
) -> Result<Option<String>, ApiError> {
    zod::optional_string(object, name, base).map(|text| text.map(str::to_owned))
}

// ---------------------------------------------------------------------------
// SSH tunnel
// ---------------------------------------------------------------------------

fn ssh_field(object: &Map<String, Value>) -> Result<SshInputUpdate, ApiError> {
    match object.get("ssh") {
        None => Ok(SshInputUpdate::Keep),
        Some(Value::Null) => Ok(SshInputUpdate::Remove),
        Some(value) => {
            let ssh = zod::object(value, "ssh")?;
            parse_ssh(ssh).map(SshInputUpdate::Set)
        }
    }
}

/// `sshInputSchema`: host/user trimmed with custom min messages, port
/// defaulting to 22, and the private-key marker check.
fn parse_ssh(ssh: &Map<String, Value>) -> Result<SshInput, ApiError> {
    let host = required_trimmed_string(ssh, "host", "ssh", 1, Some(255), "SSH host is required")?;
    let port = opt_bounded_int(ssh, "port", "ssh", 1, 65_535)?.unwrap_or(22) as u16;
    let user = required_trimmed_string(ssh, "user", "ssh", 1, Some(255), "SSH user is required")?;
    let auth = required_enum(
        ssh,
        "auth",
        "ssh",
        &[("password", SshAuth::Password), ("key", SshAuth::Key)],
    )?;
    let password = string_field(ssh, "password", "ssh")?;
    let private_key = string_field(ssh, "privateKey", "ssh")?;
    let passphrase = string_field(ssh, "passphrase", "ssh")?;
    let clear_password = bool_field(ssh, "clearPassword", "ssh")?.unwrap_or(false);
    let clear_key = bool_field(ssh, "clearKey", "ssh")?.unwrap_or(false);

    if let Some(key) = &private_key
        && !key.is_empty()
        && !key.contains("PRIVATE KEY")
    {
        return Err(ApiError::bad_request(zod::at(
            "ssh.privateKey",
            SSH_KEY_MESSAGE,
        )));
    }

    Ok(SshInput {
        host,
        port,
        user,
        auth,
        password,
        private_key,
        passphrase,
        clear_password,
        clear_key,
    })
}

/// A required string with a custom minimum-length message, checked in zod's
/// order: type, trim, min, max.
fn required_trimmed_string(
    object: &Map<String, Value>,
    name: &str,
    base: &str,
    min: usize,
    max: Option<usize>,
    min_message: &str,
) -> Result<String, ApiError> {
    let value = zod::string(object, name, base)?;
    let value = zod::trimmed(value).to_owned();
    let path = zod::join(base, name);
    zod::min_chars(&value, min, &path, Some(min_message))?;
    if let Some(max) = max {
        zod::max_chars(&value, max, &path)?;
    }
    Ok(value)
}

// ---------------------------------------------------------------------------
// Token unions
// ---------------------------------------------------------------------------

/// `s.union([s.literal('all'), s.array(string().trim().min(1)).min(1)])`.
fn connections_field(
    object: &Map<String, Value>,
) -> Result<Option<TokenConnectionsBody>, ApiError> {
    let Some(value) = object.get("connections") else {
        return Ok(None);
    };
    match value {
        Value::String(text) if text == "all" => Ok(Some(TokenConnectionsBody::All)),
        Value::Array(items) => {
            let mut non_string = false;
            let mut first_empty = None;
            let mut ids = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                match item {
                    Value::String(text) => {
                        let trimmed = javascript_trim(text).to_owned();
                        if trimmed.is_empty() && first_empty.is_none() {
                            first_empty = Some(index);
                        }
                        ids.push(trimmed);
                    }
                    _ => non_string = true,
                }
            }
            if items.is_empty() {
                return Err(ApiError::bad_request(zod::at(
                    "connections",
                    "Too small: expected array to have >=1 items",
                )));
            }
            // A non-string element aborts its own run, so no union option got
            // past its type check and zod reports the generic failure.
            if non_string {
                return Err(ApiError::bad_request(zod::at(
                    "connections",
                    "Invalid input",
                )));
            }
            if let Some(index) = first_empty {
                return Err(ApiError::bad_request(zod::at(
                    &format!("connections.{index}"),
                    "Too small: expected string to have >=1 characters",
                )));
            }
            Ok(Some(TokenConnectionsBody::Ids(ids)))
        }
        _ => Err(ApiError::bad_request(zod::at(
            "connections",
            "Invalid input",
        ))),
    }
}

/// `s.union([s.null(), s.number().int().min(1).max(3650)])`.
fn expires_field(object: &Map<String, Value>) -> Result<Option<TokenExpiry>, ApiError> {
    const PATH: &str = "expiresInDays";
    const BARE: &str = "Invalid input";
    let Some(value) = object.get(PATH) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(Some(TokenExpiry::Never));
    }
    // A non-integer aborts the number run, so neither option passes its type
    // check and the union reports `Invalid input`; a bound failure passes
    // through instead.
    let number = match zod::integer(value, PATH) {
        Ok(number) => number,
        Err(issue) if issue.cont => return Err(issue.into_error()),
        Err(_) => return Err(ApiError::bad_request(zod::at(PATH, BARE))),
    };
    if number < 1 {
        return Err(ApiError::bad_request(zod::at(
            PATH,
            "Too small: expected number to be >=1",
        )));
    }
    if number > 3650 {
        return Err(ApiError::bad_request(zod::at(
            PATH,
            "Too big: expected number to be <=3650",
        )));
    }
    Ok(Some(TokenExpiry::Days(number as u32)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn message(error: ApiError) -> String {
        error.to_string()
    }

    #[test]
    fn connection_bodies_use_the_zod_messages() {
        let valid = json!({ "url": "postgres://u@h/db", "extra": true });
        assert_eq!(
            connection_body(&valid, false)
                .expect("valid")
                .url
                .as_deref(),
            Some("postgres://u@h/db")
        );

        for (body, text) in [
            (json!([]), "Invalid input: expected object, received array"),
            (
                json!({ "port": "5432" }),
                "port: Invalid input: expected number, received string",
            ),
            (
                json!({ "port": 1.5 }),
                "port: Invalid input: expected int, received number",
            ),
            (
                json!({ "port": 0 }),
                "port: Too small: expected number to be >=1",
            ),
            (
                json!({ "port": 65536 }),
                "port: Too big: expected number to be <=65535",
            ),
            (
                json!({ "url": "  " }),
                "url: Too small: expected string to have >=1 characters",
            ),
            (
                json!({ "color": "pink" }),
                "color: Invalid option: expected one of \"neutral\"|\"blue\"|\"emerald\"|\"amber\"|\"rose\"|\"violet\"|\"cyan\"|\"orange\"",
            ),
            (
                json!({ "name": "x".repeat(121) }),
                "name: Too big: expected string to have <=120 characters",
            ),
            (
                json!({ "ssh": 5 }),
                "ssh: Invalid input: expected object, received number",
            ),
            (
                json!({ "ssh": { "host": "  " } }),
                "ssh.host: SSH host is required",
            ),
            (
                json!({ "ssh": { "port": 0 } }),
                "ssh.host: Invalid input: expected string, received undefined",
            ),
            (
                json!({ "ssh": { "host": "h", "port": 0 } }),
                "ssh.port: Too small: expected number to be >=1",
            ),
            (
                json!({ "ssh": { "host": "h", "user": "u" } }),
                "ssh.auth: Invalid option: expected one of \"password\"|\"key\"",
            ),
            (
                json!({ "ssh": { "host": "h", "user": "u", "auth": "password", "password": 5 } }),
                "ssh.password: Invalid input: expected string, received number",
            ),
            (
                json!({ "ssh": { "host": "h", "user": "u", "auth": "x" } }),
                "ssh.auth: Invalid option: expected one of \"password\"|\"key\"",
            ),
            (
                json!({ "ssh": { "host": "h", "user": "u", "auth": "key", "privateKey": "nope" } }),
                "ssh.privateKey: That does not look like a private key. Paste the whole key, including the BEGIN and END lines.",
            ),
            (
                json!({ "clearPassword": "yes" }),
                "clearPassword: Invalid input: expected boolean, received string",
            ),
        ] {
            assert_eq!(
                message(connection_body(&body, true).expect_err("rejects")),
                text,
                "{body}"
            );
        }

        let ssh = connection_body(
            &json!({ "ssh": { "host": " h ", "user": "u", "auth": "password", "password": "p" } }),
            false,
        )
        .expect("ssh parses")
        .ssh;
        match ssh {
            SshInputUpdate::Set(input) => {
                assert_eq!(input.host, "h");
                assert_eq!(input.port, 22);
            }
            other => panic!("expected a set tunnel, got {other:?}"),
        }
    }

    #[test]
    fn query_bodies_use_the_zod_messages() {
        let body = query_body(&json!({ "connection": "c", "sql": "select 1", "maxRows": 5 }))
            .expect("valid");
        assert_eq!(body.max_rows, Some(5));
        assert!(!body.write);
        assert_eq!(
            message(query_body(&json!({ "connection": "c" })).expect_err("missing sql")),
            "sql: Invalid input: expected string, received undefined"
        );
        assert_eq!(
            message(query_body(&json!({ "connection": "c", "sql": "" })).expect_err("empty sql")),
            "sql: Too small: expected string to have >=1 characters"
        );
        // `sql` is not trimmed: a single space has length 1 and passes.
        assert_eq!(
            query_body(&json!({ "connection": " c ", "sql": " " }))
                .expect("space is a statement")
                .sql,
            " "
        );
        assert_eq!(
            query_body(&json!({ "connection": " c ", "sql": "x" }))
                .expect("trimmed connection")
                .connection,
            "c"
        );
        assert_eq!(
            message(
                query_body(&json!({ "connection": "c", "sql": "x", "maxRows": 0 }))
                    .expect_err("rows")
            ),
            "maxRows: Too small: expected number to be >=1"
        );
        assert_eq!(
            message(
                query_body(&json!({ "connection": "c", "sql": "x", "write": "yes" }))
                    .expect_err("write")
            ),
            "write: Invalid input: expected boolean, received string"
        );
    }

    #[test]
    fn token_bodies_keep_the_union_rules() {
        let body = token_body(&json!({ "name": " cli " })).expect("valid");
        assert_eq!(body.name, "cli");
        assert_eq!(body.connections, None);
        assert_eq!(body.expires_in_days, None);

        assert_eq!(
            message(token_body(&json!({ "name": "  " })).expect_err("empty")),
            "name: Too small: expected string to have >=1 characters"
        );
        assert_eq!(
            message(token_body(&json!({ "name": "x".repeat(81) })).expect_err("long")),
            "name: Too big: expected string to have <=80 characters"
        );
        assert_eq!(
            message(token_body(&json!({ "name": "x", "scope": "root" })).expect_err("scope")),
            "scope: Invalid option: expected one of \"read\"|\"write\"|\"admin\""
        );
        assert_eq!(
            message(
                token_body(&json!({ "name": "x", "connections": [] })).expect_err("empty list")
            ),
            "connections: Too small: expected array to have >=1 items"
        );
        assert_eq!(
            message(
                token_body(&json!({ "name": "x", "connections": ["a", 2] }))
                    .expect_err("number ref")
            ),
            "connections: Invalid input"
        );
        assert_eq!(
            message(
                token_body(&json!({ "name": "x", "connections": ["a", " "] }))
                    .expect_err("blank ref")
            ),
            "connections.1: Too small: expected string to have >=1 characters"
        );
        assert_eq!(
            message(
                token_body(&json!({ "name": "x", "connections": "every" })).expect_err("string")
            ),
            "connections: Invalid input"
        );
        assert_eq!(
            message(
                token_body(&json!({ "name": "x", "expiresInDays": 0 })).expect_err("zero days")
            ),
            "expiresInDays: Too small: expected number to be >=1"
        );
        assert_eq!(
            message(
                token_body(&json!({ "name": "x", "expiresInDays": 3651 })).expect_err("too long")
            ),
            "expiresInDays: Too big: expected number to be <=3650"
        );
        assert_eq!(
            message(
                token_body(&json!({ "name": "x", "expiresInDays": 1.5 })).expect_err("fraction")
            ),
            "expiresInDays: Invalid input"
        );
        assert_eq!(
            token_body(&json!({ "name": "x", "expiresInDays": null }))
                .expect("never")
                .expires_in_days,
            Some(TokenExpiry::Never)
        );
        assert_eq!(
            token_body(&json!({ "name": "x", "connections": "all", "scope": "admin" }))
                .expect("all")
                .connections,
            Some(TokenConnectionsBody::All)
        );
    }
}
