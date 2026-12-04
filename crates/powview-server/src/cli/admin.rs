//! `powview admin reset-password`.

use std::io::IsTerminal as _;

use serde_json::{Value, json};
use tokio::io::AsyncReadExt as _;

use crate::cli::args::Parsed;
use crate::cli::context::{AuthMode, Context};
use crate::cli::error::Error;
use crate::cli::http;
use crate::cli::output::Output;

/// `powview admin reset-password [--password-stdin]`.
pub(crate) async fn reset_password(
    context: &Context,
    output: &Output,
    parsed: &Parsed,
) -> Result<u8, Error> {
    parsed.positionals(&[])?;
    // Fail early when there is no local key, before asking for a password.
    let _ = context.auth_headers(AuthMode::Local).await?;

    let password = if parsed.boolean("password-stdin") {
        let mut bytes = Vec::new();
        tokio::io::stdin()
            .read_to_end(&mut bytes)
            .await
            .map_err(Error::Io)?;
        strip_one_newline(&String::from_utf8_lossy(&bytes))
    } else {
        if !std::io::stdin().is_terminal() {
            return Err(Error::message(
                "Pass --password-stdin to read the new password from stdin when there is no terminal.",
            ));
        }
        // `rpassword` writes the terminating newline to the terminal itself,
        // after Enter and after Ctrl-C; the reference prints exactly one
        // newline per prompt, so nothing is added here.
        output.text("New password: ");
        let password = match rpassword::read_password() {
            Ok(password) => password,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
                return Ok(130);
            }
            Err(error) => return Err(Error::Io(error)),
        };
        output.text("Repeat password: ");
        let repeat = match rpassword::read_password() {
            Ok(repeat) => repeat,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
                return Ok(130);
            }
            Err(error) => return Err(Error::Io(error)),
        };
        if repeat != password {
            return Err(Error::message("The passwords do not match."));
        }
        password
    };

    let _ = http::api(
        context,
        "POST",
        "/api/auth/reset-password",
        AuthMode::Local,
        Some(&json!({ "password": Value::String(password) })),
    )
    .await?;
    output.line("Admin password changed. Existing sign-ins are signed out.");
    Ok(0)
}

fn strip_one_newline(text: &str) -> String {
    if let Some(stripped) = text.strip_suffix("\r\n") {
        stripped.to_owned()
    } else if let Some(stripped) = text.strip_suffix('\n') {
        stripped.to_owned()
    } else {
        text.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newline_stripping_matches_the_reference() {
        assert_eq!(strip_one_newline("pw\r\n"), "pw");
        assert_eq!(strip_one_newline("pw\n"), "pw");
        assert_eq!(strip_one_newline("pw\n\n"), "pw\n");
    }
}
