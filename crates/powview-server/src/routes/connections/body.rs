//! The wire shapes of `/api/connections` and their zod-backed parsing.
//!
//! Handlers receive [`ConnectionWriteRequest`] and [`TestConnectionRequest`];
//! the `serde` deserializers run the reference validators in `validators.ts`
//! (`connectionInput`, `testConnection`) so a failure keeps the exact
//! `path: message` text.

use powview_core::types::{
    AiAccess, CONNECTION_COLORS, ConnectionColor, ConnectionInput, SshAuth, SshInput,
    SshInputUpdate, SslMode,
};
use serde::Deserialize;

use crate::http::error::ApiError;
use crate::routes::{input, zod};

/// The validated `connectionInput` body of `POST` and `PUT`.
#[derive(Debug, Deserialize)]
#[serde(try_from = "input::Json")]
pub(crate) struct ConnectionWriteRequest(pub ConnectionInput);

impl TryFrom<input::Json> for ConnectionWriteRequest {
    type Error = ApiError;

    fn try_from(value: input::Json) -> Result<Self, Self::Error> {
        connection_input_from_json(&value.0, "").map(Self)
    }
}

/// The validated `testConnectionFn` envelope.
#[derive(Debug, Deserialize)]
#[serde(try_from = "input::Json")]
pub(crate) struct TestConnectionRequest {
    pub id: Option<String>,
    pub input: ConnectionInput,
}

impl TryFrom<input::Json> for TestConnectionRequest {
    type Error = ApiError;

    fn try_from(value: input::Json) -> Result<Self, Self::Error> {
        let (id, input) = test_input_from_json(&value.0)?;
        Ok(Self { id, input })
    }
}

/// The `testConnectionFn` envelope: an optional saved id and the input object.
pub(crate) fn test_input_from_json(
    value: &serde_json::Value,
) -> Result<(Option<String>, ConnectionInput), ApiError> {
    let object = zod::object(value, "")?;
    let id = zod::optional_string(object, "id", "")?.map(str::to_owned);
    let input_value = object.get("input").ok_or_else(|| {
        ApiError::bad_request("input: Invalid input: expected object, received undefined")
    })?;
    let input = connection_input_from_json(input_value, "input")?;
    Ok((id, input))
}

/// The `connectionInput` schema, field for field in `validators.ts` order.
pub(crate) fn connection_input_from_json(
    value: &serde_json::Value,
    path: &str,
) -> Result<ConnectionInput, ApiError> {
    let object = zod::object(value, path)?;
    let name = zod::string(object, "name", path)?;
    zod::max_chars(name, 120, &zod::join(path, "name"))?;

    let color = connection_color(
        zod::string(object, "color", path)?,
        &zod::join(path, "color"),
    )?;

    let host = zod::trimmed(zod::string(object, "host", path)?);
    zod::min_chars(host, 1, &zod::join(path, "host"), Some("Host is required"))?;

    let port = match object.get("port") {
        Some(value) => zod::int_range_api(value, &zod::join(path, "port"), 1, 65535)?,
        None => {
            return Err(ApiError::bad_request(format!(
                "{}: Invalid input: expected number, received undefined",
                zod::join(path, "port")
            )));
        }
    } as u16;

    let database = zod::trimmed(zod::string(object, "database", path)?);
    zod::min_chars(
        database,
        1,
        &zod::join(path, "database"),
        Some("Database is required"),
    )?;

    let user = zod::trimmed(zod::string(object, "user", path)?);
    zod::min_chars(user, 1, &zod::join(path, "user"), Some("User is required"))?;

    let password = zod::optional_string(object, "password", path)?.map(str::to_owned);

    let clear_password = zod::optional_boolean(object, "clearPassword", path)?.unwrap_or(false);

    let ssl = ssl_mode(zod::string(object, "ssl", path)?, &zod::join(path, "ssl"))?;

    let read_only = zod::boolean(object, "readOnly", path)?;

    let production = zod::optional_boolean(object, "production", path)?;

    let ai_access =
        match zod::optional_enum_field(object, "aiAccess", &["off", "read", "write"], path)? {
            Some("off") => Some(AiAccess::Off),
            Some("read") => Some(AiAccess::Read),
            Some("write") => Some(AiAccess::Write),
            Some(_) => None,
            None => None,
        };

    let ssh = match object.get("ssh") {
        None => SshInputUpdate::Keep,
        Some(serde_json::Value::Null) => SshInputUpdate::Remove,
        Some(value) => SshInputUpdate::Set(ssh_input_from_json(value, &zod::join(path, "ssh"))?),
    };

    Ok(ConnectionInput {
        name: name.to_owned(),
        color,
        host: host.to_owned(),
        port,
        database: database.to_owned(),
        user: user.to_owned(),
        password,
        clear_password,
        ssl,
        read_only,
        ai_access,
        production,
        ssh,
    })
}

/// The connection colors, in the reference's order.
fn connection_color(value: &str, path: &str) -> Result<ConnectionColor, ApiError> {
    let colors: Vec<&str> = CONNECTION_COLORS
        .iter()
        .map(|color| color.as_str())
        .collect();
    match zod::enum_value(value, &colors, path)? {
        "neutral" => Ok(ConnectionColor::Neutral),
        "blue" => Ok(ConnectionColor::Blue),
        "emerald" => Ok(ConnectionColor::Emerald),
        "amber" => Ok(ConnectionColor::Amber),
        "rose" => Ok(ConnectionColor::Rose),
        "violet" => Ok(ConnectionColor::Violet),
        "cyan" => Ok(ConnectionColor::Cyan),
        "orange" => Ok(ConnectionColor::Orange),
        _ => Err(ApiError::bad_request(format!(
            "{path}: Invalid option: expected one of \"neutral\"|\"blue\"|\"emerald\"|\"amber\"|\"rose\"|\"violet\"|\"cyan\"|\"orange\""
        ))),
    }
}

/// `ssl`: `disable`, `require` or `verify-full`.
fn ssl_mode(value: &str, path: &str) -> Result<SslMode, ApiError> {
    match zod::enum_value(value, &["disable", "require", "verify-full"], path)? {
        "disable" => Ok(SslMode::Disable),
        "require" => Ok(SslMode::Require),
        "verify-full" => Ok(SslMode::VerifyFull),
        _ => Err(ApiError::bad_request(format!(
            "{path}: Invalid option: expected one of \"disable\"|\"require\"|\"verify-full\""
        ))),
    }
}

/// The nested `sshInputSchema`, including its private-key `superRefine`.
pub(crate) fn ssh_input_from_json(
    value: &serde_json::Value,
    path: &str,
) -> Result<SshInput, ApiError> {
    let object = zod::object(value, path)?;

    let host = zod::trimmed(zod::string(object, "host", path)?);
    zod::min_chars(
        host,
        1,
        &zod::join(path, "host"),
        Some("SSH host is required"),
    )?;
    zod::max_chars(host, 255, &zod::join(path, "host"))?;

    let port = match object.get("port") {
        None => 22,
        Some(value) => zod::int_range_api(value, &zod::join(path, "port"), 1, 65535)? as u16,
    };

    let user = zod::trimmed(zod::string(object, "user", path)?);
    zod::min_chars(
        user,
        1,
        &zod::join(path, "user"),
        Some("SSH user is required"),
    )?;
    zod::max_chars(user, 255, &zod::join(path, "user"))?;

    let auth = match zod::enum_field(object, "auth", &["password", "key"], path)? {
        "password" => SshAuth::Password,
        "key" => SshAuth::Key,
        _ => {
            return Err(ApiError::bad_request(format!(
                "{}: Invalid option: expected one of \"password\"|\"key\"",
                zod::join(path, "auth")
            )));
        }
    };

    let password = zod::optional_string(object, "password", path)?.map(str::to_owned);
    let private_key = zod::optional_string(object, "privateKey", path)?.map(str::to_owned);
    let passphrase = zod::optional_string(object, "passphrase", path)?.map(str::to_owned);
    let clear_password = zod::optional_boolean(object, "clearPassword", path)?.unwrap_or(false);
    let clear_key = zod::optional_boolean(object, "clearKey", path)?.unwrap_or(false);

    if let Some(key) = private_key.as_deref()
        && !key.is_empty()
        && !key.contains("PRIVATE KEY")
    {
        return Err(ApiError::bad_request(format!(
            "{}: That does not look like a private key. Paste the whole key, including the BEGIN and END lines.",
            zod::join(path, "privateKey")
        )));
    }

    Ok(SshInput {
        host: host.to_owned(),
        port,
        user: user.to_owned(),
        auth,
        password,
        private_key,
        passphrase,
        clear_password,
        clear_key,
    })
}

#[cfg(test)]
mod tests {
    use powview_core::types::ConnectionColor;
    use serde_json::json;

    use super::*;

    fn base() -> serde_json::Value {
        json!({
            "name": "X",
            "color": "blue",
            "host": " h ",
            "port": 5432,
            "database": " d ",
            "user": " u ",
            "ssl": "disable",
            "readOnly": false
        })
    }

    fn message(value: serde_json::Value) -> String {
        connection_input_from_json(&value, "")
            .expect_err("invalid")
            .to_string()
    }

    /// `base()` with one key replaced.
    fn with(key: &str, value: serde_json::Value) -> serde_json::Value {
        let mut object = base().as_object().cloned().expect("object");
        object.insert(key.to_owned(), value);
        serde_json::Value::Object(object)
    }

    #[test]
    fn trims_and_defaults_like_the_reference() {
        let input = connection_input_from_json(&base(), "").expect("valid");
        assert_eq!(input.host, "h");
        assert_eq!(input.database, "d");
        assert_eq!(input.user, "u");
        assert_eq!(input.color, ConnectionColor::Blue);
        assert!(matches!(input.ssh, SshInputUpdate::Keep));

        let with_ssh = connection_input_from_json(
            &json!({
                "name": "X", "color": "blue", "host": "h", "port": 1, "database": "d", "user": "u",
                "ssl": "disable", "readOnly": false,
                "aiAccess": "write", "production": true,
                "ssh": { "host": " b ", "user": " u ", "auth": "key", "privateKey": "PRIVATE KEY" }
            }),
            "",
        )
        .expect("valid");
        assert_eq!(with_ssh.ai_access, Some(AiAccess::Write));
        assert_eq!(with_ssh.production, Some(true));
        let SshInputUpdate::Set(ssh) = with_ssh.ssh else {
            panic!("ssh set");
        };
        assert_eq!(ssh.port, 22);
        assert_eq!(ssh.host, "b");
        assert_eq!(ssh.user, "u");
    }

    #[test]
    fn messages_match_the_reference_schemas() {
        assert_eq!(
            message(json!({})),
            "name: Invalid input: expected string, received undefined"
        );
        assert_eq!(
            message(with("name", json!("x".repeat(121)))),
            "name: Too big: expected string to have <=120 characters"
        );
        assert_eq!(message(with("host", json!("  "))), "host: Host is required");
        assert_eq!(
            message(with("port", json!(5432.5))),
            "port: Invalid input: expected int, received number"
        );
        assert_eq!(
            message(with("ssl", json!("yes"))),
            "ssl: Invalid option: expected one of \"disable\"|\"require\"|\"verify-full\""
        );
        assert_eq!(
            message(with("password", serde_json::Value::Null)),
            "password: Invalid input: expected string, received null"
        );
        assert_eq!(
            message(with("ssh", json!(5))),
            "ssh: Invalid input: expected object, received number"
        );
        assert_eq!(
            message(with(
                "ssh",
                json!({ "host": "b", "user": "u", "auth": "key", "privateKey": "nope" })
            )),
            "ssh.privateKey: That does not look like a private key. Paste the whole key, including the BEGIN and END lines."
        );
        assert_eq!(
            message(with("ssh", json!({}))),
            "ssh.host: Invalid input: expected string, received undefined"
        );
    }

    /// Every message the Bun oracle printed for `validate.ts` on this schema.
    #[test]
    fn messages_match_the_bun_oracle_table() {
        let mut missing_database = base().as_object().cloned().expect("object");
        missing_database.remove("database");
        let cases = vec![
            (
                json!({}),
                "name: Invalid input: expected string, received undefined",
            ),
            (
                with("name", json!(5)),
                "name: Invalid input: expected string, received number",
            ),
            (
                with("color", json!("pink")),
                "color: Invalid option: expected one of \"neutral\"|\"blue\"|\"emerald\"|\"amber\"|\"rose\"|\"violet\"|\"cyan\"|\"orange\"",
            ),
            (with("host", json!("   ")), "host: Host is required"),
            (
                with("port", json!(5432.5)),
                "port: Invalid input: expected int, received number",
            ),
            (
                with("port", json!(0)),
                "port: Too small: expected number to be >=1",
            ),
            (
                with("port", json!(70000)),
                "port: Too big: expected number to be <=65535",
            ),
            (
                with("port", json!("5432")),
                "port: Invalid input: expected number, received string",
            ),
            (
                serde_json::Value::Object(missing_database),
                "database: Invalid input: expected string, received undefined",
            ),
            (
                with("password", serde_json::Value::Null),
                "password: Invalid input: expected string, received null",
            ),
            (
                with("ssl", json!("yes")),
                "ssl: Invalid option: expected one of \"disable\"|\"require\"|\"verify-full\"",
            ),
            (
                with(
                    "ssh",
                    json!({ "port": 22, "user": "u", "auth": "password", "password": "p" }),
                ),
                "ssh.host: Invalid input: expected string, received undefined",
            ),
            (
                with("ssh", json!({})),
                "ssh.host: Invalid input: expected string, received undefined",
            ),
            (
                with(
                    "ssh",
                    json!({ "host": "b", "port": 0, "user": "u", "auth": "password", "password": "p" }),
                ),
                "ssh.port: Too small: expected number to be >=1",
            ),
            (
                with(
                    "ssh",
                    json!({ "host": "b", "port": 22, "user": "u", "auth": "x" }),
                ),
                "ssh.auth: Invalid option: expected one of \"password\"|\"key\"",
            ),
            (
                with("ssh", json!(5)),
                "ssh: Invalid input: expected object, received number",
            ),
        ];
        for (value, expected) in cases {
            assert_eq!(message(value), expected);
        }
        // Unknown keys are dropped, like s.object (never strict).
        assert!(connection_input_from_json(&with("bogus", json!(1)), "").is_ok());
        // ssh: null removes the tunnel; the fields trim.
        let null_ssh = connection_input_from_json(&with("ssh", serde_json::Value::Null), "")
            .expect("null ssh");
        assert!(matches!(null_ssh.ssh, SshInputUpdate::Remove));
        let ssh = connection_input_from_json(
            &with(
                "ssh",
                json!({ "host": " b ", "port": 22, "user": " u ", "auth": "key", "privateKey": "PRIVATE KEY" }),
            ),
            "",
        )
        .expect("key ssh");
        let SshInputUpdate::Set(ssh) = ssh.ssh else {
            panic!("ssh set");
        };
        assert_eq!(ssh.host, "b");
        assert_eq!(ssh.user, "u");
    }

    #[test]
    fn test_envelopes_match_the_reference() {
        assert_eq!(
            test_input_from_json(&json!({}))
                .expect_err("missing input")
                .to_string(),
            "input: Invalid input: expected object, received undefined"
        );
        assert_eq!(
            test_input_from_json(&json!({ "id": null, "input": base() }))
                .expect_err("null id")
                .to_string(),
            "id: Invalid input: expected string, received null"
        );
        let (id, input) = test_input_from_json(&json!({ "input": base() })).expect("valid");
        assert!(id.is_none());
        assert_eq!(input.host, "h");
    }

    #[test]
    fn nested_validation_uses_the_input_path_for_tests() {
        let error = connection_input_from_json(&json!({ "name": "X" }), "input")
            .expect_err("invalid")
            .to_string();
        assert_eq!(
            error,
            "input.color: Invalid input: expected string, received undefined"
        );
        let error = connection_input_from_json(&json!(1), "").expect_err("object");
        assert_eq!(
            error.to_string(),
            "Invalid input: expected object, received number"
        );
    }
}
