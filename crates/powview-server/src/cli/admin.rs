//! `powview admin reset-password`.

use std::io::IsTerminal as _;

use reqwest::Method;

use crate::cli::args::ResetPasswordArgs;
use crate::cli::context::{AuthMode, Context, read_stdin_value};
use crate::cli::error::Error;
use crate::cli::http::{self, Endpoint};
use crate::cli::output::Output;
use crate::routes::auth::{OkResponse, PasswordReset};

/// `powview admin reset-password [--password-stdin]`.
pub(crate) async fn reset_password(
    context: &Context,
    output: &Output,
    args: &ResetPasswordArgs,
) -> Result<u8, Error> {
    // Fail early when there is no local key, before asking for a password.
    context.auth_headers(AuthMode::Local)?;

    let password = if args.password_stdin {
        read_stdin_value().await?
    } else {
        if !std::io::stdin().is_terminal() {
            return Err(Error::message(
                "Pass --password-stdin to read the new password from stdin when there is no terminal.",
            ));
        }
        // `rpassword` writes the terminating newline to the terminal itself,
        // after Enter and after Ctrl-C; exactly one newline per prompt is
        // wanted, so nothing is added here.
        output.text("New password: ")?;
        let password = match rpassword::read_password() {
            Ok(password) => password,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
                return Ok(130);
            }
            Err(error) => return Err(password_error(&error)),
        };
        output.text("Repeat password: ")?;
        let repeat = match rpassword::read_password() {
            Ok(repeat) => repeat,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
                return Ok(130);
            }
            Err(error) => return Err(password_error(&error)),
        };
        if repeat != password {
            return Err(Error::message("The passwords do not match."));
        }
        password
    };

    http::api_send::<OkResponse, _>(
        context,
        Method::POST,
        &Endpoint::path(&["api", "auth", "reset-password"]),
        AuthMode::Local,
        &PasswordReset { password },
    )
    .await?;
    output.line("Admin password changed. Existing sign-ins are signed out.")?;
    Ok(0)
}

/// The error of a password that could not be read from the terminal.
fn password_error(error: &std::io::Error) -> Error {
    Error::message(format!("Could not read the password: {error}"))
}
