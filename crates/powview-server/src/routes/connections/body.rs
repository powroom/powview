//! The `/api/connections` bodies: the wire shapes of the connection input and
//! the test envelope, and the value rules serde cannot express.
//!
//! [`ConnectionInputBody`] is what `POST` and `PUT` deserialize, and
//! [`TestConnectionBody`] is what `POST /api/connections/test` deserializes.
//! Their `validate` methods check the labels, the port ranges and the SSH private
//! key, and return the core types the store takes. A label is trimmed once, here. The
//! names and hosts are kept as they were sent. The enumerations (color, TLS mode, AI
//! access, SSH login method) are the core serde enums, so an unknown word is a serde
//! error.

use powview_core::connections::types::{
    AiAccess, ConnectionColor, ConnectionInput, SshAuth, SshInput, SshInputUpdate, SslMode,
};
use powview_core::json_fields::{empty_text_as_none, present_or_null};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::http::error::ApiError;
use crate::http::values::{Identifier, Reference, checked_host, optional_label};

/// The longest connection name, in characters after trimming.
const NAME_MAX_CHARS: usize = 120;

/// The longest SSH host or SSH user, in characters.
const SSH_TEXT_MAX_CHARS: usize = 255;

/// The SSH server port used when `ssh.port` is omitted.
const SSH_DEFAULT_PORT: u32 = 22;

/// The connection input of `POST /api/connections` and `PUT /api/connections/{id}`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConnectionInputBody {
    /// Name shown in the UI; empty falls back to `user@host` on create. At most 120 characters.
    pub name: String,
    /// Color marker: `neutral`, `blue`, `emerald`, `amber`, `rose`, `violet`, `cyan` or `orange`.
    #[schema(value_type = String)]
    pub color: ConnectionColor,
    /// Database host; required, no white space.
    pub host: String,
    /// Database port, from 1 to 65535.
    pub port: u32,
    /// Database name; required, used as sent.
    #[schema(value_type = String)]
    pub database: Identifier,
    /// Database user; required, used as sent.
    #[schema(value_type = String)]
    pub user: Identifier,
    /// New password; empty, `null` or absent keeps the stored one on update.
    #[serde(default, deserialize_with = "empty_text_as_none")]
    pub password: Option<String>,
    /// Explicitly remove the stored database password.
    #[serde(default)]
    pub clear_password: bool,
    /// TLS mode: `disable`, `require` or `verify-full`.
    #[schema(value_type = String)]
    pub ssl: SslMode,
    /// Whether the connection is shown read-only.
    pub read_only: bool,
    /// Production marker; absent on update keeps the stored value.
    pub production: Option<bool>,
    /// How AI agents may use the connection: `off`, `read` or `write`.
    #[schema(value_type = Option<String>)]
    pub ai_access: Option<AiAccess>,
    /// SSH tunnel settings: absent keeps the stored tunnel, `null` removes it.
    #[serde(default, deserialize_with = "present_or_null")]
    #[schema(value_type = Option<SshInputBody>)]
    pub ssh: Option<Option<SshInputBody>>,
}

/// The SSH tunnel settings inside [`ConnectionInputBody`].
#[derive(Debug, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SshInputBody {
    /// Host name or address of the SSH server; required, no white space, at most 255 characters.
    pub host: String,
    /// Port of the SSH server, from 1 to 65535; 22 when omitted.
    #[schema(minimum = 1, maximum = 65535)]
    #[serde(default = "default_ssh_port")]
    pub port: u32,
    /// User to sign in as; required, used as sent, at most 255 characters.
    pub user: String,
    /// Login method: `password` or `key`.
    pub auth: SshAuth,
    /// New password; empty, `null` or absent keeps the stored one.
    #[serde(
        default,
        deserialize_with = "empty_text_as_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub password: Option<String>,
    /// New private key, whole with its BEGIN and END lines; empty, `null` or absent keeps the
    /// stored one.
    #[serde(
        default,
        deserialize_with = "empty_text_as_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub private_key: Option<String>,
    /// New passphrase for the private key; empty, `null` or absent keeps the stored one.
    #[serde(
        default,
        deserialize_with = "empty_text_as_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub passphrase: Option<String>,
    /// Explicitly remove the stored SSH password.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clear_password: bool,
    /// Explicitly remove the stored private key and its passphrase.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clear_key: bool,
}

/// The test envelope of `POST /api/connections/test`.
#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct TestConnectionBody {
    /// The saved connection to merge with the input, when editing.
    #[schema(value_type = Option<String>)]
    pub id: Option<Reference>,
    /// The connection to test.
    pub input: ConnectionInputBody,
}

/// The test envelope after its value rules.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ValidTestConnection {
    /// The saved connection id, when the draft edits one.
    pub(crate) id: Option<String>,
    /// The validated input.
    pub(crate) input: ConnectionInput,
}

impl ConnectionInputBody {
    /// Applies the value rules to a parsed body.
    ///
    /// # Errors
    /// [`ApiError`] 400 `invalid_request` naming the field whose rule failed:
    /// the name length, a blank or spaced host, a port outside 1 to 65535, or any SSH
    /// rule from [`SshInputBody::validate`]. A blank database or user is refused while
    /// the body is read.
    pub(crate) fn validate(self) -> Result<ConnectionInput, ApiError> {
        let name = optional_label("name", &self.name, NAME_MAX_CHARS)?;
        let host = checked_host("host", &self.host)?;
        let port = port_number(self.port, "port")?;
        let ssh = match self.ssh {
            None => SshInputUpdate::Keep,
            Some(None) => SshInputUpdate::Remove,
            Some(Some(ssh)) => SshInputUpdate::Set(ssh.validate()?),
        };
        Ok(ConnectionInput {
            name,
            color: self.color,
            host,
            port,
            database: self.database.into_inner(),
            user: self.user.into_inner(),
            password: self.password,
            clear_password: self.clear_password,
            ssl: self.ssl,
            read_only: self.read_only,
            ai_access: self.ai_access,
            production: self.production,
            ssh,
        })
    }
}

/// Whether the text has the lines of one PEM private key: a `-----BEGIN <label>-----` line whose
/// label ends in `PRIVATE KEY`, and after it the `-----END <label>-----` line with the same label.
/// The key itself is not decoded here. The connection decodes it when it connects, so a key that
/// has these lines but cannot be read is reported then.
fn holds_a_whole_private_key(text: &str) -> bool {
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    let begin = lines.iter().enumerate().find_map(|(index, line)| {
        let label = line.strip_prefix("-----BEGIN ")?.strip_suffix("-----")?;
        label.ends_with("PRIVATE KEY").then_some((index, label))
    });
    let Some((index, label)) = begin else {
        return false;
    };
    let end = format!("-----END {label}-----");
    lines[index + 1..].contains(&end.as_str())
}

impl SshInputBody {
    /// Applies the SSH value rules: a host with no white space and a user, both 1 to 255
    /// characters, a port from 1 to 65535, and a private key with its BEGIN and END lines when one
    /// is sent (see [`holds_a_whole_private_key`]).
    ///
    /// # Errors
    /// [`ApiError`] 400 `invalid_request`.
    pub(crate) fn validate(self) -> Result<SshInput, ApiError> {
        let host = checked_host("ssh.host", &self.host)?;
        check_max_chars(&host, SSH_TEXT_MAX_CHARS, "ssh.host")?;
        let port = port_number(self.port, "ssh.port")?;
        let user = Reference::parse("ssh.user", &self.user)?.into_inner();
        check_max_chars(&user, SSH_TEXT_MAX_CHARS, "ssh.user")?;
        // An empty key was read as no key. Any other text must be a whole key, so a key of spaces
        // is refused here.
        if let Some(key) = self.private_key.as_deref()
            && !holds_a_whole_private_key(key)
        {
            return Err(ApiError::bad_request(
                "`ssh.privateKey` must be a whole private key: its BEGIN and matching END lines, such as -----BEGIN OPENSSH PRIVATE KEY----- and -----END OPENSSH PRIVATE KEY-----.",
            ));
        }
        Ok(SshInput {
            host,
            port,
            user,
            auth: self.auth,
            password: self.password,
            private_key: self.private_key,
            passphrase: self.passphrase,
            clear_password: self.clear_password,
            clear_key: self.clear_key,
        })
    }
}

impl TestConnectionBody {
    /// Validates the input of the test; the id is passed on as sent.
    ///
    /// # Errors
    /// [`ApiError`] 400 `invalid_request` from [`ConnectionInputBody::validate`].
    pub(crate) fn validate(self) -> Result<ValidTestConnection, ApiError> {
        Ok(ValidTestConnection {
            id: self.id.map(Reference::into_inner),
            input: self.input.validate()?,
        })
    }
}

/// The SSH port when the body leaves it out.
fn default_ssh_port() -> u32 {
    SSH_DEFAULT_PORT
}

/// A text field of at most `max` characters.
pub(crate) fn check_max_chars(value: &str, max: usize, field: &str) -> Result<(), ApiError> {
    if value.chars().count() > max {
        return Err(ApiError::bad_request(format!(
            "`{field}` must be at most {max} characters."
        )));
    }
    Ok(())
}

/// A port number from 1 to 65535.
pub(crate) fn port_number(value: u32, field: &str) -> Result<u16, ApiError> {
    u16::try_from(value)
        .ok()
        .filter(|port| *port >= 1)
        .ok_or_else(|| ApiError::bad_request(format!("`{field}` must be from 1 to {}.", u16::MAX)))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    /// A valid body with every required field.
    fn base() -> Value {
        json!({
            "name": "X",
            "color": "blue",
            "host": "h",
            "port": 5432,
            "database": "d",
            "user": "u",
            "ssl": "disable",
            "readOnly": false
        })
    }

    /// `base()` with one key replaced.
    fn with(key: &str, value: Value) -> Value {
        let mut object = base().as_object().cloned().expect("object");
        object.insert(key.to_owned(), value);
        Value::Object(object)
    }

    /// Parses and validates a body, returning the first failure's message.
    fn validate(value: Value) -> Result<ConnectionInput, String> {
        serde_json::from_value::<ConnectionInputBody>(value)
            .map_err(|error| error.to_string())
            .and_then(|body| body.validate().map_err(|error| error.to_string()))
    }

    /// The serde failure for a body that does not deserialize.
    fn parse_message(value: Value) -> String {
        serde_json::from_value::<ConnectionInputBody>(value)
            .expect_err("invalid body")
            .to_string()
    }

    #[test]
    fn the_name_is_trimmed_and_the_other_names_are_kept_as_sent() {
        let input = validate(with("name", json!("  X  "))).expect("valid");
        assert_eq!(input.name, "X");
        assert_eq!(input.host, "h");
        assert_eq!(input.database, "d");
        assert_eq!(input.user, "u");
        assert_eq!(input.color, ConnectionColor::Blue);
        assert_eq!(input.port, 5432);
        assert!(matches!(input.ssh, SshInputUpdate::Keep));

        let spaced = validate(with("database", json!(" d "))).expect("valid");
        assert_eq!(spaced.database, " d ");
        let spaced_user = validate(with("user", json!("u "))).expect("valid");
        assert_eq!(spaced_user.user, "u ");
    }

    /// A private key with its lines. The text is not a real key: the rule checks the lines only.
    const KEY_TEXT: &str =
        "-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\n-----END OPENSSH PRIVATE KEY-----";

    #[test]
    fn a_private_key_needs_its_begin_and_matching_end_lines() {
        assert!(holds_a_whole_private_key(KEY_TEXT));
        assert!(holds_a_whole_private_key(
            "-----BEGIN PRIVATE KEY-----\r\nAAAA\r\n-----END PRIVATE KEY-----\r\n"
        ));
        // Two words are not a key: the lines must be there.
        assert!(!holds_a_whole_private_key("PRIVATE KEY"));
        // A BEGIN line without its END line, or with another label, is not a whole key.
        assert!(!holds_a_whole_private_key(
            "-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA"
        ));
        assert!(!holds_a_whole_private_key(
            "-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\n-----END RSA PRIVATE KEY-----"
        ));
        // The END line must come after the BEGIN line.
        assert!(!holds_a_whole_private_key(
            "-----END OPENSSH PRIVATE KEY-----\n-----BEGIN OPENSSH PRIVATE KEY-----"
        ));
        // A certificate is not a private key.
        assert!(!holds_a_whole_private_key(
            "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----"
        ));
    }

    #[test]
    fn ssh_absent_keeps_null_removes_and_an_object_sets() {
        let null_ssh = validate(with("ssh", Value::Null)).expect("null ssh");
        assert!(matches!(null_ssh.ssh, SshInputUpdate::Remove));

        let ssh = validate(with(
            "ssh",
            json!({ "host": "b", "user": "u", "auth": "key", "privateKey": KEY_TEXT }),
        ))
        .expect("key ssh");
        let SshInputUpdate::Set(ssh) = ssh.ssh else {
            panic!("ssh set");
        };
        assert_eq!(ssh.host, "b");
        assert_eq!(ssh.user, "u");
        assert_eq!(ssh.port, 22);
        assert_eq!(ssh.auth, SshAuth::Key);
    }

    #[test]
    fn optional_fields_default_when_omitted() {
        let input = validate(base()).expect("valid");
        assert_eq!(input.password, None);
        assert!(!input.clear_password);
        assert_eq!(input.production, None);
        assert_eq!(input.ai_access, None);
    }

    #[test]
    fn serde_names_the_missing_field_and_the_wrong_type() {
        assert!(parse_message(json!({})).contains("missing field `name`"));
        assert!(parse_message(with("name", json!(5))).contains("invalid type"));
        assert!(parse_message(with("port", json!(5432.5))).contains("expected u32"));
        assert!(parse_message(with("ssh", json!(5))).contains("invalid type"));
        assert!(parse_message(with("ssh", json!({}))).contains("missing field `host`"));
    }

    #[test]
    fn serde_rejects_unknown_enumeration_words() {
        assert!(parse_message(with("color", json!("pink"))).contains("unknown variant `pink`"));
        assert!(parse_message(with("ssl", json!("yes"))).contains("unknown variant `yes`"));
        assert!(parse_message(with("aiAccess", json!("admin"))).contains("unknown variant"));
        assert!(
            parse_message(with(
                "ssh",
                json!({ "host": "b", "user": "u", "auth": "x" })
            ))
            .contains("unknown variant `x`")
        );
    }

    #[test]
    fn validation_names_the_failing_field() {
        let long_name = "x".repeat(NAME_MAX_CHARS + 1);
        let cases = [
            (
                with("name", json!(long_name)),
                "`name` must be at most 120 characters.",
            ),
            (with("host", json!("")), "`host` is required."),
            (
                with("host", json!(" h")),
                "`host` must not contain spaces or control characters.",
            ),
            (
                with("host", json!("h\u{0}")),
                "`host` must not contain spaces or control characters.",
            ),
            (with("port", json!(0)), "`port` must be from 1 to 65535."),
            (
                with("port", json!(70000)),
                "`port` must be from 1 to 65535.",
            ),
            (
                with(
                    "ssh",
                    json!({ "host": "", "user": "u", "auth": "password" }),
                ),
                "`ssh.host` is required.",
            ),
            (
                with(
                    "ssh",
                    json!({ "host": "b", "port": 0, "user": "u", "auth": "password" }),
                ),
                "`ssh.port` must be from 1 to 65535.",
            ),
            (
                with(
                    "ssh",
                    json!({ "host": "b", "user": "", "auth": "password" }),
                ),
                "`ssh.user` must not be empty.",
            ),
            (
                with(
                    "ssh",
                    json!({ "host": "h".repeat(256), "user": "u", "auth": "password" }),
                ),
                "`ssh.host` must be at most 255 characters.",
            ),
            (
                with(
                    "ssh",
                    json!({ "host": "b", "user": "u", "auth": "key", "privateKey": "nope" }),
                ),
                "`ssh.privateKey` must be a whole private key: its BEGIN and matching END lines, such as -----BEGIN OPENSSH PRIVATE KEY----- and -----END OPENSSH PRIVATE KEY-----.",
            ),
        ];
        for (body, expected) in cases {
            assert_eq!(validate(body).expect_err("invalid"), expected);
        }
    }

    #[test]
    fn a_blank_database_or_user_is_refused_while_the_body_is_read() {
        assert!(parse_message(with("database", json!(""))).contains("a name must not be empty."));
        assert!(parse_message(with("user", json!(""))).contains("a name must not be empty."));
        assert!(
            parse_message(with("database", json!("sh\u{0}op")))
                .contains("a name must not contain a NUL character.")
        );
    }

    #[test]
    fn the_name_limit_counts_characters() {
        // 120 multi-byte characters are within the limit, although they are
        // more than 120 bytes.
        let name = "é".repeat(NAME_MAX_CHARS);
        assert!(validate(with("name", json!(name))).is_ok());
    }

    #[test]
    fn an_empty_name_is_allowed_for_the_store_to_fill_in() {
        assert_eq!(validate(with("name", json!(""))).expect("valid").name, "");
        assert_eq!(
            validate(with("name", json!("   "))).expect("valid").name,
            ""
        );
    }

    /// The SSH settings that a body with this `ssh` value validates to.
    fn ssh_input(ssh: Value) -> Result<SshInput, String> {
        match validate(with("ssh", ssh))?.ssh {
            SshInputUpdate::Set(input) => Ok(input),
            other => Err(format!("expected a tunnel, got {other:?}")),
        }
    }

    #[test]
    fn an_absent_null_or_empty_password_is_not_sent() {
        assert_eq!(validate(base()).expect("valid").password, None);
        assert_eq!(
            validate(with("password", Value::Null))
                .expect("valid")
                .password,
            None
        );
        assert_eq!(
            validate(with("password", json!("")))
                .expect("valid")
                .password,
            None
        );
        assert_eq!(
            validate(with("password", json!(" ")))
                .expect("valid")
                .password
                .as_deref(),
            Some(" ")
        );
    }

    #[test]
    fn an_absent_null_or_empty_ssh_secret_is_not_sent() {
        for field in ["password", "passphrase", "privateKey"] {
            for value in [Value::Null, json!("")] {
                let mut ssh = json!({ "host": "b", "user": "u", "auth": "password" })
                    .as_object()
                    .cloned()
                    .expect("object");
                ssh.insert(field.to_owned(), value);
                let input = ssh_input(Value::Object(ssh)).expect("valid");
                assert_eq!(
                    (input.password, input.private_key, input.passphrase),
                    (None, None, None),
                    "{field}"
                );
            }
        }
        let input =
            ssh_input(json!({ "host": "b", "user": "u", "auth": "password" })).expect("valid");
        assert_eq!(
            (input.password, input.private_key, input.passphrase),
            (None, None, None)
        );
    }

    #[test]
    fn an_ssh_secret_of_spaces_is_a_secret() {
        let input = ssh_input(json!({
            "host": "b", "user": "u", "auth": "password", "password": " ", "passphrase": " "
        }))
        .expect("valid");
        assert_eq!(input.password.as_deref(), Some(" "));
        assert_eq!(input.passphrase.as_deref(), Some(" "));
    }

    #[test]
    fn an_empty_private_key_is_not_sent_and_one_of_spaces_is_refused() {
        let input = ssh_input(json!({
            "host": "b", "user": "u", "auth": "key", "privateKey": ""
        }))
        .expect("an empty key is not sent");
        assert_eq!(input.private_key, None);

        assert_eq!(
            validate(with(
                "ssh",
                json!({ "host": "b", "user": "u", "auth": "key", "privateKey": "   " })
            ))
            .expect_err("spaces are no key"),
            "`ssh.privateKey` must be a whole private key: its BEGIN and matching END lines, such as -----BEGIN OPENSSH PRIVATE KEY----- and -----END OPENSSH PRIVATE KEY-----."
        );
    }

    #[test]
    fn test_envelope_requires_input_and_passes_the_id_on() {
        let body: TestConnectionBody =
            serde_json::from_value(json!({ "input": base() })).expect("valid");
        let valid = body.validate().expect("valid");
        assert_eq!(valid.id, None);
        assert_eq!(valid.input.host, "h");

        let missing: Result<TestConnectionBody, _> = serde_json::from_value(json!({}));
        assert!(
            missing
                .expect_err("missing input")
                .to_string()
                .contains("missing field `input`")
        );

        let body: TestConnectionBody =
            serde_json::from_value(json!({ "id": "saved01", "input": base() })).expect("valid");
        assert_eq!(
            body.validate().expect("valid").id.as_deref(),
            Some("saved01")
        );

        let empty_id: Result<TestConnectionBody, _> =
            serde_json::from_value(json!({ "id": "", "input": base() }));
        assert!(
            empty_id
                .expect_err("an empty id")
                .to_string()
                .contains("a reference must not be empty.")
        );
    }

    #[test]
    fn test_envelope_validates_the_input() {
        let body: TestConnectionBody =
            serde_json::from_value(json!({ "input": with("host", json!("")) })).expect("parses");
        assert_eq!(
            body.validate().expect_err("invalid").to_string(),
            "`host` is required."
        );
    }
}
