//! The `/api/v1` request bodies: their wire shapes and the value rules serde
//! cannot express.
//!
//! [`ConnectionBody`] serves both `POST /api/v1/connections` (where `url` or
//! `host`, `database` and `user` are needed) and `PATCH` (where every field is
//! optional). Its SSH tunnel is the browser route's [`SshInputBody`], so both
//! doors apply the same SSH rules. [`QueryBody`] validates into a
//! [`QueryInput`]. The token create body is the browser route's
//! [`CreateTokenBody`](crate::routes::tokens::CreateTokenBody).
//!
//! Unknown keys are ignored, and an absent optional key stays absent. A `null`
//! for an optional field is a type error; only `ssh` gives `null` a meaning
//! (remove the tunnel).

use powview_core::connections::types::{AiAccess, ConnectionColor, SshInputUpdate, SslMode};
use powview_core::json_fields::{optional_non_null, present_or_null, text_or_none};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::http::error::ApiError;
use crate::http::values::{Identifier, Reference, checked_host, optional_label};
use crate::routes::connections::SshInputBody;
use crate::routes::connections::body::port_number;
use crate::routes::v1::access::QueryInput;

/// The longest connection name, in characters after trimming.
const NAME_MAX_CHARS: usize = 120;

/// Reads the password of a [`ConnectionBody`]: a text, where an empty text means that no password
/// was sent. `null` is a type error, as for every optional field of this body.
fn optional_password<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    String::deserialize(deserializer).map(text_or_none)
}

/// A `POST /api/v1/connections` or `PATCH /api/v1/connections/{id}` body.
#[derive(Debug, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConnectionBody {
    /// A `postgres://` URL. On `POST`, its parts fill the fields the body leaves out: host, port
    /// and database always, and user, password and TLS mode when it gives them (else `postgres`,
    /// no password and `disable`). On `PATCH`, it replaces host, port and database, and replaces
    /// user, password and TLS mode only when it gives them.
    #[schema(nullable = false)]
    #[serde(
        default,
        deserialize_with = "optional_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub url: Option<String>,
    /// Display name, at most 120 characters after trimming.
    #[schema(nullable = false)]
    #[serde(
        default,
        deserialize_with = "optional_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub name: Option<String>,
    /// Color marker; a create without it is `blue`.
    #[schema(nullable = false)]
    #[serde(
        default,
        deserialize_with = "optional_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub color: Option<ConnectionColor>,
    /// Database host; not blank, no white space.
    #[schema(nullable = false)]
    #[serde(
        default,
        deserialize_with = "optional_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub host: Option<String>,
    /// Database port, from 1 to 65535; a create without it is 5432.
    #[schema(nullable = false, minimum = 1, maximum = 65535)]
    #[serde(
        default,
        deserialize_with = "optional_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub port: Option<u32>,
    /// Database name; not empty, used as sent.
    #[serde(
        default,
        deserialize_with = "optional_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<String>, nullable = false)]
    pub database: Option<Identifier>,
    /// Database user; not empty, used as sent.
    #[serde(
        default,
        deserialize_with = "optional_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<String>, nullable = false)]
    pub user: Option<Identifier>,
    /// Database password. An empty text means that no password was sent, so the password of
    /// `url` applies when it has one. Otherwise a create has no password, and a `PATCH` keeps
    /// the stored one.
    #[schema(nullable = false)]
    #[serde(
        default,
        deserialize_with = "optional_password",
        skip_serializing_if = "Option::is_none"
    )]
    pub password: Option<String>,
    /// TLS mode: `disable`, `require` or `verify-full`.
    #[schema(nullable = false)]
    #[serde(
        default,
        deserialize_with = "optional_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub ssl: Option<SslMode>,
    /// Read-only marker.
    #[schema(nullable = false)]
    #[serde(
        default,
        deserialize_with = "optional_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub read_only: Option<bool>,
    /// Production marker.
    #[schema(nullable = false)]
    #[serde(
        default,
        deserialize_with = "optional_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub production: Option<bool>,
    /// How AI agents may use the connection: `off`, `read` or `write`.
    #[schema(nullable = false)]
    #[serde(
        default,
        deserialize_with = "optional_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub ai_access: Option<AiAccess>,
    /// SSH tunnel: absent keeps it, `null` removes it, an object replaces it.
    #[serde(
        default,
        deserialize_with = "present_or_null",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<SshInputBody>)]
    pub ssh: Option<Option<SshInputBody>>,
    /// `PATCH` only: remove the stored password. A create ignores it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clear_password: bool,
}

/// A [`ConnectionBody`] after its value rules: the labels trimmed, the port checked
/// and the SSH tunnel turned into the store's update.
#[derive(Debug)]
pub(crate) struct ValidConnectionBody {
    /// The URL as sent. The connection URL parser trims it.
    pub url: Option<String>,
    /// The name, trimmed.
    pub name: Option<String>,
    /// The color marker.
    pub color: Option<ConnectionColor>,
    /// The host, as sent.
    pub host: Option<String>,
    /// The port.
    pub port: Option<u16>,
    /// The database name, as sent.
    pub database: Option<String>,
    /// The user, as sent.
    pub user: Option<String>,
    /// The password; `None` when the body sent none or an empty text.
    pub password: Option<String>,
    /// The TLS mode.
    pub ssl: Option<SslMode>,
    /// The read-only marker.
    pub read_only: Option<bool>,
    /// The production marker.
    pub production: Option<bool>,
    /// The AI access level.
    pub ai_access: Option<AiAccess>,
    /// The SSH tunnel change.
    pub ssh: SshInputUpdate,
    /// Whether to remove the stored password.
    pub clear_password: bool,
}

impl ConnectionBody {
    /// Applies the value rules to a parsed body.
    ///
    /// # Errors
    /// [`ApiError`] 400 `invalid_request` naming the field whose rule failed:
    /// a blank URL, a host with white space, a name over 120 characters, a
    /// port outside 1 to 65535, or an SSH rule.
    pub(crate) fn validate(self) -> Result<ValidConnectionBody, ApiError> {
        let name = self
            .name
            .map(|name| optional_label("name", &name, NAME_MAX_CHARS))
            .transpose()?;
        let host = self
            .host
            .map(|host| checked_host("host", &host))
            .transpose()?;
        let url = self
            .url
            .map(|url| {
                if url.trim().is_empty() {
                    Err(ApiError::bad_request("`url` is required."))
                } else {
                    Ok(url)
                }
            })
            .transpose()?;
        let ssh = match self.ssh {
            None => SshInputUpdate::Keep,
            Some(None) => SshInputUpdate::Remove,
            Some(Some(ssh)) => SshInputUpdate::Set(ssh.validate()?),
        };
        Ok(ValidConnectionBody {
            url,
            name,
            color: self.color,
            host,
            port: self
                .port
                .map(|port| port_number(port, "port"))
                .transpose()?,
            database: self.database.map(Identifier::into_inner),
            user: self.user.map(Identifier::into_inner),
            password: self.password,
            ssl: self.ssl,
            read_only: self.read_only,
            production: self.production,
            ai_access: self.ai_access,
            ssh,
            clear_password: self.clear_password,
        })
    }
}

/// A `POST /api/v1/query` body.
#[derive(Debug, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QueryBody {
    /// Connection id or exact name; not empty, used as sent.
    #[schema(value_type = String)]
    pub connection: Reference,
    /// One SQL statement, sent as written. It must not be empty.
    pub sql: String,
    /// Database on the connection; not empty, used as sent. Defaults to the
    /// connection's own database.
    #[serde(
        default,
        deserialize_with = "optional_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<String>, nullable = false)]
    pub database: Option<Identifier>,
    /// Row cap, at least 1.
    #[schema(nullable = false, minimum = 1)]
    #[serde(
        default,
        deserialize_with = "optional_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_rows: Option<i64>,
    /// Run with write access. Defaults to `false`.
    #[schema(nullable = false)]
    #[serde(
        default,
        deserialize_with = "optional_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub write: Option<bool>,
}

impl QueryBody {
    /// Applies the value rules and builds the query input.
    ///
    /// # Errors
    /// [`ApiError`] 400 `invalid_request` for an empty statement, or a row cap below 1.
    /// A blank connection or database is refused while the body is read.
    pub(crate) fn validate(self) -> Result<QueryInput, ApiError> {
        if self.sql.is_empty() {
            return Err(ApiError::bad_request("`sql` must not be empty."));
        }
        // No upper bound here: a row cap above `MAX_ROWS` is clamped by core, not refused. That is a
        // released contract of `/api/v1`, so the clamp stays.
        let max_rows = self
            .max_rows
            .map(|rows| {
                usize::try_from(rows)
                    .ok()
                    .filter(|rows| *rows >= 1)
                    .ok_or_else(|| ApiError::bad_request("`maxRows` must be at least 1."))
            })
            .transpose()?;
        Ok(QueryInput {
            connection: self.connection.into_inner(),
            sql: self.sql,
            database: self.database.map(Identifier::into_inner),
            max_rows,
            write: self.write.unwrap_or(false),
            explain: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn connection(value: Value) -> Result<ValidConnectionBody, String> {
        serde_json::from_value::<ConnectionBody>(value)
            .map_err(|error| error.to_string())
            .and_then(|body| body.validate().map_err(|error| error.to_string()))
    }

    #[test]
    fn connection_bodies_check_their_rules_and_keep_the_names() {
        let valid =
            connection(json!({ "url": " postgres://u@h/db ", "port": 5433 })).expect("valid");
        // The URL parser trims the text, so the body passes it on as sent.
        assert_eq!(valid.url.as_deref(), Some(" postgres://u@h/db "));
        assert_eq!(valid.port, Some(5433));
        assert!(matches!(valid.ssh, SshInputUpdate::Keep));

        let named = connection(json!({ "name": "  Shop  ", "host": "h", "database": " d " }))
            .expect("valid");
        assert_eq!(named.name.as_deref(), Some("Shop"));
        assert_eq!(named.database.as_deref(), Some(" d "));

        assert_eq!(
            connection(json!({ "url": "  " })).expect_err("blank url"),
            "`url` is required."
        );
        assert_eq!(
            connection(json!({ "host": "" })).expect_err("blank host"),
            "`host` is required."
        );
        assert_eq!(
            connection(json!({ "host": "a b" })).expect_err("host with a space"),
            "`host` must not contain spaces or control characters."
        );
        assert!(
            connection(json!({ "database": "" }))
                .expect_err("empty database")
                .contains("a name must not be empty.")
        );
        assert_eq!(
            connection(json!({ "port": 0 })).expect_err("zero port"),
            "`port` must be from 1 to 65535."
        );
        assert_eq!(
            connection(json!({ "port": 65536 })).expect_err("big port"),
            "`port` must be from 1 to 65535."
        );
        assert_eq!(
            connection(json!({ "name": "x".repeat(121) })).expect_err("long name"),
            "`name` must be at most 120 characters."
        );
        assert_eq!(
            connection(json!({ "color": "pink" })).expect_err("color"),
            "unknown variant `pink`, expected one of `neutral`, `blue`, `emerald`, `amber`, `rose`, `violet`, `cyan`, `orange`"
        );
        assert!(matches!(
            connection(json!({ "ssh": null })).expect("remove").ssh,
            SshInputUpdate::Remove
        ));
        match connection(
            json!({ "ssh": { "host": "h", "user": "u", "auth": "password", "password": "p" } }),
        )
        .expect("ssh")
        .ssh
        {
            SshInputUpdate::Set(input) => {
                assert_eq!(input.host, "h");
                assert_eq!(input.port, 22);
            }
            other => panic!("expected a tunnel, got {other:?}"),
        }
        assert_eq!(
            connection(
                json!({ "ssh": { "host": "h", "user": "u", "auth": "key", "privateKey": "nope" } })
            )
            .expect_err("key"),
            "`ssh.privateKey` must be a whole private key: its BEGIN and matching END lines, such as -----BEGIN OPENSSH PRIVATE KEY----- and -----END OPENSSH PRIVATE KEY-----."
        );
    }

    #[test]
    fn an_absent_or_empty_password_is_not_sent_and_spaces_are_a_password() {
        assert_eq!(
            connection(json!({ "host": "h" })).expect("valid").password,
            None
        );
        assert_eq!(
            connection(json!({ "host": "h", "password": "" }))
                .expect("valid")
                .password,
            None
        );
        assert_eq!(
            connection(json!({ "host": "h", "password": " " }))
                .expect("valid")
                .password
                .as_deref(),
            Some(" ")
        );
    }

    #[test]
    fn a_null_password_is_a_type_error() {
        let error = connection(json!({ "host": "h", "password": null })).expect_err("null");
        assert!(error.contains("invalid type: null"), "{error}");
    }

    #[test]
    fn query_bodies_check_their_rules() {
        let body: QueryBody =
            serde_json::from_value(json!({ "connection": " c ", "sql": " ", "maxRows": 5 }))
                .expect("parses");
        let input = body.validate().expect("a space is a statement");
        assert_eq!(input.connection, " c ");
        assert_eq!(input.sql, " ");
        assert_eq!(input.max_rows, Some(5));
        assert!(!input.write);

        let blank_connection =
            serde_json::from_value::<QueryBody>(json!({ "connection": "", "sql": "x" }))
                .expect_err("an empty connection");
        assert!(
            blank_connection
                .to_string()
                .contains("a reference must not be empty."),
            "{blank_connection}"
        );

        let empty: QueryBody =
            serde_json::from_value(json!({ "connection": "c", "sql": "" })).expect("parses");
        assert_eq!(
            empty.validate().expect_err("empty sql").to_string(),
            "`sql` must not be empty."
        );
        let rows: QueryBody =
            serde_json::from_value(json!({ "connection": "c", "sql": "x", "maxRows": 0 }))
                .expect("parses");
        assert_eq!(
            rows.validate().expect_err("rows").to_string(),
            "`maxRows` must be at least 1."
        );
        let fraction = serde_json::from_value::<QueryBody>(
            json!({ "connection": "c", "sql": "x", "maxRows": 1.5 }),
        )
        .expect_err("fraction");
        assert!(fraction.to_string().contains("invalid type"), "{fraction}");
    }
}
