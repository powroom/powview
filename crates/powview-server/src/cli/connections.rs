//! `powview conn ...` commands.

use std::io::IsTerminal as _;

use serde_json::{Map, Value};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _};

use crate::cli::args::Parsed;
use crate::cli::context::{AuthMode, Context, read_key_file};
use crate::cli::error::Error;
use crate::cli::http::{self, conn_path};
use crate::cli::output::{Output, js_value, yes_no};

/// `powview conn list [--json]`.
pub(crate) async fn list(context: &Context, output: &Output, parsed: &Parsed) -> Result<u8, Error> {
    parsed.positionals(&[])?;
    let rows = http::api(
        context,
        "GET",
        "/api/v1/connections",
        AuthMode::Default,
        None,
    )
    .await?;
    if parsed.boolean("json") {
        output.json(&rows);
        return Ok(0);
    }
    let Some(rows) = rows.as_array() else {
        return Err(Error::NotJson);
    };
    if rows.is_empty() {
        output.line("No connections yet. Add one with: powview conn add <url>");
        return Ok(0);
    }
    let headers = [
        "ID",
        "NAME",
        "HOST",
        "DATABASE",
        "USER",
        "AI",
        "READ ONLY",
        "PROD",
        "ACCESS",
        "MANAGED",
    ]
    .map(ToOwned::to_owned)
    .to_vec();
    let table: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            vec![
                field(row, "id"),
                field(row, "name"),
                format!("{}:{}", field(row, "host"), field(row, "port")),
                field(row, "database"),
                field(row, "user"),
                field(row, "aiAccess"),
                yes_no(
                    row.get("readOnly")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                )
                .to_owned(),
                yes_no(row.get("production").and_then(Value::as_bool) == Some(true)).to_owned(),
                field(row, "access"),
                yes_no(row.get("managed").and_then(Value::as_bool) == Some(true)).to_owned(),
            ]
        })
        .collect();
    output.line(&crate::cli::output::render_table(&headers, &table));
    Ok(0)
}

/// `powview conn add <url> ...`.
pub(crate) async fn add(context: &Context, output: &Output, parsed: &Parsed) -> Result<u8, Error> {
    let values = parsed.positionals(&["url"])?;
    let url = values[0].clone();
    if parsed.boolean("password-stdin") && parsed.boolean("ssh-password-stdin") {
        return Err(Error::message(
            "Pass either --password-stdin or --ssh-password-stdin, not both. Both read stdin.",
        ));
    }
    let mut body = Map::new();
    body.insert("url".to_owned(), Value::String(url));
    if let Some(name) = parsed.string("name") {
        body.insert("name".to_owned(), Value::String(name.to_owned()));
    }
    if parsed.boolean("read-only") {
        body.insert("readOnly".to_owned(), Value::Bool(true));
    }
    if parsed.boolean("production") {
        body.insert("production".to_owned(), Value::Bool(true));
    }
    if let Some(ai) = parsed.string("ai") {
        body.insert("aiAccess".to_owned(), Value::String(ai.to_owned()));
    }
    if let Some(color) = parsed.string("color") {
        body.insert("color".to_owned(), Value::String(color.to_owned()));
    }
    if parsed.boolean("password-stdin") {
        body.insert(
            "password".to_owned(),
            Value::String(strip_one_newline(&read_stdin().await?)),
        );
    }
    if let Some(ssh) = read_ssh_body(parsed, None).await? {
        body.insert("ssh".to_owned(), ssh);
    }

    let info = http::api(
        context,
        "POST",
        "/api/v1/connections",
        AuthMode::Default,
        Some(&Value::Object(body)),
    )
    .await?;
    if parsed.boolean("json") {
        output.json(&info);
        return Ok(0);
    }
    output.line(&format!(
        "Added {} (id {}).",
        field(&info, "name"),
        field(&info, "id")
    ));
    Ok(0)
}

/// `powview conn edit <id|name> ...`.
pub(crate) async fn edit(context: &Context, output: &Output, parsed: &Parsed) -> Result<u8, Error> {
    let values = parsed.positionals(&["id|name"])?;
    let reference = values[0].clone();
    if parsed.boolean("read-only") && parsed.boolean("writable") {
        return Err(Error::message(
            "Pass either --read-only or --writable, not both.",
        ));
    }
    if parsed.boolean("production") && parsed.boolean("not-production") {
        return Err(Error::message(
            "Pass either --production or --not-production, not both.",
        ));
    }
    let ssh_flags = parsed.string("ssh").is_some()
        || parsed.string("ssh-key").is_some()
        || parsed.boolean("ssh-password-stdin");
    if parsed.boolean("no-ssh") && ssh_flags {
        return Err(Error::message(
            "--no-ssh cannot be combined with --ssh, --ssh-key or --ssh-password-stdin.",
        ));
    }
    let mut body = Map::new();
    if let Some(name) = parsed.string("name") {
        body.insert("name".to_owned(), Value::String(name.to_owned()));
    }
    if let Some(url) = parsed.string("url") {
        body.insert("url".to_owned(), Value::String(url.to_owned()));
    }
    if parsed.boolean("read-only") {
        body.insert("readOnly".to_owned(), Value::Bool(true));
    }
    if parsed.boolean("writable") {
        body.insert("readOnly".to_owned(), Value::Bool(false));
    }
    if parsed.boolean("production") {
        body.insert("production".to_owned(), Value::Bool(true));
    }
    if parsed.boolean("not-production") {
        body.insert("production".to_owned(), Value::Bool(false));
    }
    if let Some(ai) = parsed.string("ai") {
        body.insert("aiAccess".to_owned(), Value::String(ai.to_owned()));
    }
    if parsed.boolean("no-ssh") {
        body.insert("ssh".to_owned(), Value::Null);
    } else if ssh_flags {
        let current = find_connection_row(context, &reference, AuthMode::Default).await?;
        let base = current.get("ssh").filter(|value| !value.is_null());
        if let Some(ssh) = read_ssh_body(parsed, base).await? {
            body.insert("ssh".to_owned(), ssh);
        }
    }

    let info = http::api(
        context,
        "PATCH",
        &conn_path(&reference),
        AuthMode::Default,
        Some(&Value::Object(body)),
    )
    .await?;
    if parsed.boolean("json") {
        output.json(&info);
        return Ok(0);
    }
    output.line(&format!("Updated {}.", field(&info, "name")));
    Ok(0)
}

/// `powview conn remove <id|name> [--yes]`.
pub(crate) async fn remove(
    context: &Context,
    output: &Output,
    parsed: &Parsed,
) -> Result<u8, Error> {
    let values = parsed.positionals(&["id|name"])?;
    let reference = values[0].clone();
    if !parsed.boolean("yes") {
        if !std::io::stdin().is_terminal() {
            return Err(Error::message(
                "Pass --yes to remove without a prompt when there is no terminal.",
            ));
        }
        output.text(&format!("Remove {reference}? Type y to confirm: "));
        let mut input = String::new();
        let mut stdin = tokio::io::BufReader::new(tokio::io::stdin());
        let _ = stdin.read_line(&mut input).await;
        let answer = input.trim().to_lowercase();
        if answer != "y" && answer != "yes" {
            output.line("Not removed.");
            return Ok(0);
        }
    }
    let _ = http::api(
        context,
        "DELETE",
        &conn_path(&reference),
        AuthMode::Default,
        None,
    )
    .await?;
    output.line(&format!("Removed {reference}."));
    Ok(0)
}

/// `powview conn test <id|name>`.
pub(crate) async fn test(context: &Context, output: &Output, parsed: &Parsed) -> Result<u8, Error> {
    let values = parsed.positionals(&["id|name"])?;
    let reference = values[0].clone();
    let result = http::api(
        context,
        "POST",
        &format!("{}/test", conn_path(&reference)),
        AuthMode::Default,
        None,
    )
    .await?;
    if result.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        output.line(&format!(
            "OK: {} ({} ms)",
            result
                .get("serverVersion")
                .filter(|value| !value.is_null())
                .map(js_value)
                .unwrap_or_else(|| "unknown version".to_owned()),
            result
                .get("latencyMs")
                .filter(|value| !value.is_null())
                .map(js_value)
                .unwrap_or_else(|| "?".to_owned())
        ));
        return Ok(0);
    }
    output.error_line(&format!(
        "Failed: {}",
        result
            .get("error")
            .filter(|value| !value.is_null())
            .map(js_value)
            .unwrap_or_else(|| "unknown error".to_owned())
    ));
    Ok(1)
}

/// `findConnectionRow`: an id, or a name that is unique.
pub(crate) async fn find_connection_row(
    context: &Context,
    reference: &str,
    auth: AuthMode,
) -> Result<Value, Error> {
    let rows = http::api(context, "GET", "/api/v1/connections", auth, None).await?;
    let Some(rows) = rows.as_array() else {
        return Err(Error::NotJson);
    };
    let by_name: Vec<&Value> = rows
        .iter()
        .filter(|row| row.get("name").and_then(Value::as_str) == Some(reference))
        .collect();
    let found = rows
        .iter()
        .find(|row| row.get("id").and_then(Value::as_str) == Some(reference))
        .or_else(|| {
            if by_name.len() == 1 {
                Some(by_name[0])
            } else {
                None
            }
        });
    match found {
        Some(row) => Ok(row.clone()),
        None if by_name.len() > 1 => Err(Error::message(format!(
            "More than one connection is named \"{reference}\". Use its id instead."
        ))),
        None => Err(Error::message(format!(
            "No connection matches \"{reference}\". Run powview conn list."
        ))),
    }
}

/// `readSshBody`: the `ssh` object, or `None` when no SSH flag was given.
async fn read_ssh_body(parsed: &Parsed, base: Option<&Value>) -> Result<Option<Value>, Error> {
    let target = parsed.string("ssh");
    let key_file = parsed.string("ssh-key");
    let password_stdin = parsed.boolean("ssh-password-stdin");
    if key_file.is_some() && password_stdin {
        return Err(Error::message(
            "Pass either --ssh-key or --ssh-password-stdin, not both.",
        ));
    }
    let has_secret = key_file.is_some() || password_stdin;
    if target.is_none() && !has_secret {
        return Ok(None);
    }

    let mut body = Map::new();
    if let Some(target) = target {
        // `parseSshTarget` returns `{ user, host, port }`; the reference
        // spreads that object into the body, so the order is user first.
        let (user, host, port) = parse_ssh_target(target)?;
        body.insert("user".to_owned(), Value::String(user));
        body.insert("host".to_owned(), Value::String(host));
        body.insert("port".to_owned(), Value::Number(port.into()));
    } else if let Some(base) = base {
        // Editing without `--ssh` uses `{ host, port, user }` from the saved
        // tunnel.
        body.insert("host".to_owned(), Value::String(field(base, "host")));
        body.insert(
            "port".to_owned(),
            Value::Number(
                base.get("port")
                    .and_then(Value::as_u64)
                    .and_then(|port| u16::try_from(port).ok())
                    .unwrap_or(22)
                    .into(),
            ),
        );
        body.insert("user".to_owned(), Value::String(field(base, "user")));
    } else {
        return Err(Error::message("Pass --ssh user@host[:port] first."));
    }
    if let Some(key_file) = key_file {
        body.insert("auth".to_owned(), Value::String("key".to_owned()));
        body.insert(
            "privateKey".to_owned(),
            Value::String(read_key_file(std::path::Path::new(key_file)).await?),
        );
    } else if password_stdin {
        body.insert("auth".to_owned(), Value::String("password".to_owned()));
        body.insert(
            "password".to_owned(),
            Value::String(strip_one_newline(&read_stdin().await?)),
        );
    } else {
        let base = base.ok_or_else(|| {
            Error::message(
                "Pass --ssh-key FILE or --ssh-password-stdin to log in to the SSH server.",
            )
        })?;
        body.insert("auth".to_owned(), Value::String(field(base, "auth")));
    }
    Ok(Some(Value::Object(body)))
}

/// `user@host` or `user@host:port`; IPv6 hosts go in brackets.
fn parse_ssh_target(value: &str) -> Result<(String, String, u16), Error> {
    let invalid = || {
        Error::message(
            "--ssh must be user@host or user@host:port, for example deploy@bastion.example.com:2222.",
        )
    };
    let Some(at) = value.find('@') else {
        return Err(invalid());
    };
    let user = &value[..at];
    let rest = &value[at + 1..];
    if user.is_empty() || user.chars().any(|ch| ch == '@' || ch.is_whitespace()) {
        return Err(invalid());
    }
    let (host, port_text) = if let Some(bracketed) = rest.strip_prefix('[') {
        let Some(end) = bracketed.find(']') else {
            return Err(invalid());
        };
        let host = &bracketed[..end];
        let after = &bracketed[end + 1..];
        if host.is_empty() || host.chars().any(|ch| ch == ']' || ch.is_whitespace()) {
            return Err(invalid());
        }
        let port = if after.is_empty() {
            None
        } else if let Some(port) = after.strip_prefix(':') {
            Some(port)
        } else {
            return Err(invalid());
        };
        (host.to_owned(), port)
    } else {
        let mut parts = rest.splitn(2, ':');
        let host = parts.next().unwrap_or_default();
        let port = parts.next();
        if host.is_empty()
            || host
                .chars()
                .any(|ch| ch == '@' || ch == ':' || ch.is_whitespace())
        {
            return Err(invalid());
        }
        if let Some(port) = port
            && (port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()))
        {
            return Err(invalid());
        }
        (host.to_owned(), port)
    };

    let port = match port_text {
        None => 22,
        Some(text) => {
            if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(invalid());
            }
            text.parse::<u32>()
                .ok()
                .filter(|port| (1..=65535).contains(port))
                .ok_or_else(|| Error::message("The SSH port must be between 1 and 65535."))?
                as u16
        }
    };
    Ok((user.to_owned(), host, port))
}

/// Reads all of stdin as UTF-8 (invalid bytes replaced, like Bun stdin text).
async fn read_stdin() -> Result<String, Error> {
    let mut bytes = Vec::new();
    tokio::io::stdin()
        .read_to_end(&mut bytes)
        .await
        .map_err(Error::Io)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// `stripOneNewline`: one trailing `\r\n` or `\n`.
fn strip_one_newline(text: &str) -> String {
    if let Some(stripped) = text.strip_suffix("\r\n") {
        stripped.to_owned()
    } else if let Some(stripped) = text.strip_suffix('\n') {
        stripped.to_owned()
    } else {
        text.to_owned()
    }
}

fn field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .map(js_value)
        .unwrap_or_else(|| "undefined".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_targets_match_the_reference_regex() {
        assert_eq!(
            parse_ssh_target("deploy@bastion.example.com:2222").unwrap(),
            ("deploy".to_owned(), "bastion.example.com".to_owned(), 2222)
        );
        assert_eq!(
            parse_ssh_target("u@[::1]").unwrap(),
            ("u".to_owned(), "::1".to_owned(), 22)
        );
        assert_eq!(
            parse_ssh_target("u@[2001:db8::1]:2200").unwrap(),
            ("u".to_owned(), "2001:db8::1".to_owned(), 2200)
        );
        for bad in [
            "",
            "host",
            "u@",
            "u@h:",
            "u@h:x",
            "u h@host",
            "u@h:0",
            "u@h:65536",
            "u@h:1:2",
            "u@[]",
        ] {
            assert!(parse_ssh_target(bad).is_err(), "{bad} should fail");
        }
        let error = parse_ssh_target("u@h:0").unwrap_err().to_string();
        assert_eq!(error, "The SSH port must be between 1 and 65535.");
    }

    #[test]
    fn one_newline_is_stripped() {
        assert_eq!(strip_one_newline("a\r\n"), "a");
        assert_eq!(strip_one_newline("a\n"), "a");
        assert_eq!(strip_one_newline("a\n\n"), "a\n");
        assert_eq!(strip_one_newline("a"), "a");
    }
}
