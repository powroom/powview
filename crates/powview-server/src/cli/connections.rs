//! `powview conn ...` commands.

use std::io::IsTerminal as _;
use std::path::Path;

use powview_core::connections::pool::TestConnectionResult;
use powview_core::connections::types::{AiAccess as CoreAiAccess, SshAuth};
use reqwest::Method;
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _};

use crate::cli::args::{
    AiAccess, ConnAddArgs, ConnEditArgs, ConnListArgs, ConnRemoveArgs, ConnTestArgs, SshTarget,
};
use crate::cli::context::{AuthMode, Context, read_key_file, read_stdin_value, stdin_error};
use crate::cli::error::Error;
use crate::cli::http::{self, Endpoint};
use crate::cli::output::{Output, pretty_raw, render_table, wire_name, yes_no};
use crate::routes::auth::OkResponse;
use crate::routes::connections::SshInputBody;
use crate::routes::v1::access::ConnectionView;
use crate::routes::v1::body::ConnectionBody;

/// The endpoint of one connection, by its id or name.
fn connection_endpoint(reference: &str) -> Endpoint {
    Endpoint::path(&["api", "v1", "connections"]).segment(reference)
}

/// `powview conn list [--json]`.
pub(crate) async fn list(
    context: &Context,
    output: &Output,
    args: &ConnListArgs,
) -> Result<u8, Error> {
    let answer = http::api::<Vec<ConnectionView>>(
        context,
        Method::GET,
        &Endpoint::path(&["api", "v1", "connections"]),
        AuthMode::Default,
    )
    .await?;
    if args.json {
        output.line(&pretty_raw(&answer.raw)?)?;
        return Ok(0);
    }
    let rows = answer.value;
    if rows.is_empty() {
        output.line("No connections yet. Add one with: powview conn add <url>")?;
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
    let table = rows
        .iter()
        .map(|row| {
            let access = match row.access {
                Some(access) => wire_name(&access)?,
                None => "-".to_owned(),
            };
            Ok(vec![
                row.info.id.clone(),
                row.info.name.clone(),
                format!("{}:{}", row.info.host, row.info.port),
                row.info.database.clone(),
                row.info.user.clone(),
                wire_name(&row.info.ai_access)?,
                yes_no(row.info.read_only).to_owned(),
                yes_no(row.info.production).to_owned(),
                access,
                yes_no(row.info.managed).to_owned(),
            ])
        })
        .collect::<Result<Vec<_>, Error>>()?;
    output.line(&render_table(&headers, &table))?;
    Ok(0)
}

/// `powview conn add <url> ...`.
pub(crate) async fn add(
    context: &Context,
    output: &Output,
    args: &ConnAddArgs,
) -> Result<u8, Error> {
    let password = if args.password_stdin {
        Some(read_stdin_value().await?)
    } else {
        None
    };
    let ssh = read_ssh_body(
        args.ssh.as_ref(),
        args.ssh_key.as_deref(),
        args.ssh_password_stdin,
        None,
    )
    .await?;
    let body = ConnectionBody {
        url: Some(args.url.clone()),
        name: args.name.clone(),
        color: args.color,
        host: None,
        port: None,
        database: None,
        user: None,
        password,
        ssl: None,
        read_only: args.read_only.then_some(true),
        production: args.production.then_some(true),
        ai_access: args.ai.map(core_ai_access),
        ssh: ssh.map(Some),
        clear_password: false,
    };
    let answer = http::api_send::<ConnectionView, _>(
        context,
        Method::POST,
        &Endpoint::path(&["api", "v1", "connections"]),
        AuthMode::Default,
        &body,
    )
    .await?;
    if args.json {
        output.line(&pretty_raw(&answer.raw)?)?;
        return Ok(0);
    }
    output.line(&format!(
        "Added {} (id {}).",
        answer.value.info.name, answer.value.info.id
    ))?;
    Ok(0)
}

/// `powview conn edit <id|name> ...`.
pub(crate) async fn edit(
    context: &Context,
    output: &Output,
    args: &ConnEditArgs,
) -> Result<u8, Error> {
    let reference = args.conn.as_str();
    let ssh_flags = args.ssh.is_some() || args.ssh_key.is_some() || args.ssh_password_stdin;
    let ssh = if args.no_ssh {
        Some(None)
    } else if ssh_flags {
        let current = find_connection(context, reference, AuthMode::Default).await?;
        let base = current.info.ssh.as_ref();
        read_ssh_body(
            args.ssh.as_ref(),
            args.ssh_key.as_deref(),
            args.ssh_password_stdin,
            base,
        )
        .await?
        .map(Some)
    } else {
        None
    };
    let body = ConnectionBody {
        url: args.url.clone(),
        name: args.name.clone(),
        color: None,
        host: None,
        port: None,
        database: None,
        user: None,
        password: None,
        ssl: None,
        read_only: if args.read_only {
            Some(true)
        } else if args.writable {
            Some(false)
        } else {
            None
        },
        production: if args.production {
            Some(true)
        } else if args.not_production {
            Some(false)
        } else {
            None
        },
        ai_access: args.ai.map(core_ai_access),
        ssh,
        clear_password: false,
    };
    let answer = http::api_send::<ConnectionView, _>(
        context,
        Method::PATCH,
        &connection_endpoint(reference),
        AuthMode::Default,
        &body,
    )
    .await?;
    if args.json {
        output.line(&pretty_raw(&answer.raw)?)?;
        return Ok(0);
    }
    output.line(&format!("Updated {}.", answer.value.info.name))?;
    Ok(0)
}

/// `powview conn remove <id|name> [--yes]`.
pub(crate) async fn remove(
    context: &Context,
    output: &Output,
    args: &ConnRemoveArgs,
) -> Result<u8, Error> {
    let reference = args.conn.as_str();
    if !args.yes {
        if !std::io::stdin().is_terminal() {
            return Err(Error::message(
                "Pass --yes to remove without a prompt when there is no terminal.",
            ));
        }
        output.text(&format!("Remove {reference}? Type y to confirm: "))?;
        let mut stdin = tokio::io::BufReader::new(tokio::io::stdin());
        if !confirmed(&mut stdin).await? {
            output.line("Not removed.")?;
            return Ok(0);
        }
    }
    let _: http::Answer<OkResponse> = http::api(
        context,
        Method::DELETE,
        &connection_endpoint(reference),
        AuthMode::Default,
    )
    .await?;
    output.line(&format!("Removed {reference}."))?;
    Ok(0)
}

/// Reads the answer to the removal question. Only `y` or `yes`, in any case,
/// confirms it. The end of the input is a "no".
///
/// # Errors
/// [`Error`] when the input cannot be read, including text that is not UTF-8.
async fn confirmed<R: AsyncBufRead + Unpin>(input: &mut R) -> Result<bool, Error> {
    let mut line = String::new();
    input.read_line(&mut line).await.map_err(stdin_error)?;
    let answer = line.trim().to_lowercase();
    Ok(answer == "y" || answer == "yes")
}

/// `powview conn test <id|name>`.
pub(crate) async fn test(
    context: &Context,
    output: &Output,
    args: &ConnTestArgs,
) -> Result<u8, Error> {
    let answer = http::api::<TestConnectionResult>(
        context,
        Method::POST,
        &connection_endpoint(&args.conn).segment("test"),
        AuthMode::Default,
    )
    .await?;
    match answer.value {
        TestConnectionResult {
            ok: true,
            server_version: Some(version),
            latency_ms: Some(latency),
            ..
        } => {
            output.line(&format!("OK: {version} ({latency} ms)"))?;
            Ok(0)
        }
        TestConnectionResult {
            ok: false,
            error: Some(error),
            ..
        } => {
            output.error_line(&format!("Failed: {error}"));
            Ok(1)
        }
        _ => Err(Error::Answer(
            "a test has a version and a latency, or an error".to_owned(),
        )),
    }
}

/// The connection with this id, or the one with this name when the name is
/// unique. An id wins over a name.
///
/// # Errors
/// [`Error`] when no connection matches, or the name is shared by several.
pub(crate) async fn find_connection(
    context: &Context,
    reference: &str,
    auth: AuthMode,
) -> Result<ConnectionView, Error> {
    let rows = http::api::<Vec<ConnectionView>>(
        context,
        Method::GET,
        &Endpoint::path(&["api", "v1", "connections"]),
        auth,
    )
    .await?
    .value;
    let by_name: Vec<&ConnectionView> = rows
        .iter()
        .filter(|row| row.info.name == reference)
        .collect();
    if let Some(row) = rows.iter().find(|row| row.info.id == reference) {
        return Ok(row.clone());
    }
    match by_name.as_slice() {
        [only] => Ok((*only).clone()),
        [] => Err(Error::message(format!(
            "No connection matches \"{reference}\". Run powview conn list."
        ))),
        _ => Err(Error::message(format!(
            "More than one connection is named \"{reference}\". Use its id instead."
        ))),
    }
}

/// The CLI's AI access value as the server's type.
fn core_ai_access(access: AiAccess) -> CoreAiAccess {
    match access {
        AiAccess::Off => CoreAiAccess::Off,
        AiAccess::Read => CoreAiAccess::Read,
        AiAccess::Write => CoreAiAccess::Write,
    }
}

/// The `ssh` object of a connection body, or `None` when no SSH flag was given.
///
/// `base` is the saved connection when editing. Without `target`, the saved
/// host, port and user are kept. Without a key or a password, the saved login
/// method and secret are kept.
async fn read_ssh_body(
    target: Option<&SshTarget>,
    key_file: Option<&Path>,
    password_stdin: bool,
    base: Option<&powview_core::connections::types::SshInfo>,
) -> Result<Option<SshInputBody>, Error> {
    if target.is_none() && key_file.is_none() && !password_stdin {
        return Ok(None);
    }

    let (host, port, user) = if let Some(target) = target {
        (
            target.host.clone(),
            u32::from(target.port),
            target.user.clone(),
        )
    } else if let Some(base) = base {
        // Editing without `--ssh` uses the host, port and user of the saved tunnel.
        (base.host.clone(), u32::from(base.port), base.user.clone())
    } else {
        return Err(Error::message("Pass --ssh user@host[:port] first."));
    };
    let (auth, private_key, password) = if let Some(key_file) = key_file {
        (SshAuth::Key, Some(read_key_file(key_file).await?), None)
    } else if password_stdin {
        (SshAuth::Password, None, Some(read_stdin_value().await?))
    } else {
        let base = base.ok_or_else(|| {
            Error::message(
                "Pass --ssh-key FILE or --ssh-password-stdin to log in to the SSH server.",
            )
        })?;
        (base.auth, None, None)
    };
    Ok(Some(SshInputBody {
        host,
        port,
        user,
        auth,
        password,
        private_key,
        passphrase: None,
        clear_password: false,
        clear_key: false,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_removal_question_reads_one_line() {
        for (input, expected) in [
            (&b"y\n"[..], true),
            (b"YES\r\n", true),
            (b"no\n", false),
            (b"\n", false),
            (b"", false),
            (b"y", true),
        ] {
            let mut reader = tokio::io::BufReader::new(input);
            assert_eq!(confirmed(&mut reader).await.unwrap(), expected, "{input:?}");
        }
    }

    #[tokio::test]
    async fn text_that_is_not_utf8_is_an_error_for_the_removal_question() {
        let mut reader = tokio::io::BufReader::new(&b"\xff\n"[..]);
        assert!(confirmed(&mut reader).await.is_err());
    }

    #[test]
    fn ai_access_maps_to_the_server_type() {
        assert_eq!(core_ai_access(AiAccess::Write), CoreAiAccess::Write);
    }
}
