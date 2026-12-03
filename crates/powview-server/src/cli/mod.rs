//! The `powview` command-line client.
//!
//! Port of `cli/powview.ts`. The CLI talks to a running pow/view server over
//! HTTP and never imports server state; only the data folder's `auth.json`
//! (the local key) is read directly.
//!
//! The orchestrator mounts this module through two entry points:
//!
//! - [`command()`] returns the clap tree for every subcommand except `serve`;
//! - [`run`] takes the [`Cli`] made from those matches and returns the process
//!   exit code, printing errors exactly as the reference does.
//!
//! ```ignore
//! let matches = cli::command().subcommand(serve_command()).get_matches();
//! if let Some(("serve", serve)) = matches.subcommand() {
//!     // main.rs owns serve
//! } else {
//!     let cli = cli::Cli::from_arg_matches(&matches)?;
//!     std::process::exit(cli::run(cli).await);
//! }
//! ```

#![warn(missing_docs)]

use std::process::ExitCode;

#[cfg(test)]
use clap::FromArgMatches as _;

mod admin;
mod args;
mod connections;
mod context;
mod error;
mod help;
mod http;
mod mcp;
mod output;
mod schema;
mod status;
mod tokens;
mod transfer;

pub use args::{Cli, command};

use crate::cli::args::{Outcome, ParsedCommand};
use crate::cli::context::Context;
use crate::cli::error::Error;
use crate::cli::output::Output;

/// Runs one parsed command line and returns its exit code.
///
/// `main.rs` calls this after clap parsed the arguments. The reference's
/// startup probe (`ensureLocalKey`) runs first, then the command. Errors are
/// printed to stderr and produce exit code 1; the help text goes to stdout and
/// exit code 0; an unknown command prints the help text to stderr.
pub async fn run(cli: Cli) -> ExitCode {
    let output = Output::process();
    match Context::from_env() {
        Ok(context) => {
            context.ensure_local_key().await;
            run_with(context, &output, cli.outcome).await
        }
        Err(error) => {
            output.error_line(&error.to_string());
            ExitCode::FAILURE
        }
    }
}

async fn run_with(context: Context, output: &Output, outcome: Outcome) -> ExitCode {
    match outcome {
        Outcome::Help => {
            print_usage_stdout(output);
            ExitCode::SUCCESS
        }
        Outcome::UnknownCommand(name) => {
            output.error_line(&format!("Unknown command: {name}."));
            print_usage_stderr(output);
            ExitCode::FAILURE
        }
        Outcome::Failure(message) => {
            output.error_line(&message);
            ExitCode::FAILURE
        }
        Outcome::Command(command) => match dispatch(&context, output, command).await {
            Ok(code) => ExitCode::from(code),
            Err(error) => {
                output.error_line(&error.to_string());
                ExitCode::FAILURE
            }
        },
    }
}

async fn dispatch(context: &Context, output: &Output, command: ParsedCommand) -> Result<u8, Error> {
    match command {
        ParsedCommand::Status(parsed) => status::status(context, output, &parsed).await,
        ParsedCommand::ConnList(parsed) => connections::list(context, output, &parsed).await,
        ParsedCommand::ConnAdd(parsed) => connections::add(context, output, &parsed).await,
        ParsedCommand::ConnEdit(parsed) => connections::edit(context, output, &parsed).await,
        ParsedCommand::ConnRemove(parsed) => connections::remove(context, output, &parsed).await,
        ParsedCommand::ConnTest(parsed) => connections::test(context, output, &parsed).await,
        ParsedCommand::Tables(parsed) => schema::tables(context, output, &parsed).await,
        ParsedCommand::Describe(parsed) => schema::describe(context, output, &parsed).await,
        ParsedCommand::Query(parsed) => schema::query(context, output, &parsed).await,
        ParsedCommand::Export(parsed) => transfer::export(context, output, &parsed).await,
        ParsedCommand::Dump(parsed) => transfer::dump(context, output, &parsed).await,
        ParsedCommand::Restore(parsed) => transfer::restore(context, output, &parsed).await,
        ParsedCommand::TokenCreate(parsed) => tokens::create(context, output, &parsed).await,
        ParsedCommand::TokenList(parsed) => tokens::list(context, output, &parsed).await,
        ParsedCommand::TokenRevoke(parsed) => tokens::revoke(context, output, &parsed).await,
        ParsedCommand::Audit(parsed) => tokens::audit(context, output, &parsed).await,
        ParsedCommand::ResetPassword(parsed) => {
            admin::reset_password(context, output, &parsed).await
        }
        ParsedCommand::Mcp(parsed) => mcp::run(context, output, &parsed).await,
    }
}

/// Prints the reference `USAGE` lines to stdout.
fn print_usage_stdout(output: &Output) {
    for line in help::lines() {
        output.line(line);
    }
}

/// Prints the reference `USAGE` lines to stderr.
fn print_usage_stderr(output: &Output) {
    for line in help::lines() {
        output.error_line(line);
    }
}

// Only used by the module tests; the orchestrator gets its `Cli` from clap.
#[cfg(test)]
fn cli_from_tokens(tokens: &[&str]) -> Cli {
    let mut argv = vec!["powview".to_owned()];
    argv.extend(tokens.iter().map(|value| (*value).to_owned()));
    let matches = command()
        .try_get_matches_from(argv)
        .unwrap_or_else(|error| panic!("clap rejected {tokens:?}: {error}"));
    Cli::from_arg_matches(&matches).unwrap_or_else(|error| panic!("conversion failed: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::args::Outcome;

    #[test]
    fn clap_accepts_every_reference_option_shape() {
        let cases: &[&[&str]] = &[
            &[],
            &["help"],
            &["--help"],
            &["-h"],
            &["status"],
            &["status", "--json"],
            &["status", "--json=1"],
            &["status", "--bogus"],
            &["status", "-x"],
            &["status", "extra"],
            &["conn"],
            &["conn", "bogus"],
            &["conn", "--json", "list"],
            &["conn", "list", "--json"],
            &[
                "conn",
                "add",
                "url",
                "--name",
                "x",
                "--read-only",
                "--production",
            ],
            &["conn", "add", "url", "--ssh", "u@h:22", "--ssh-key", "k"],
            &["conn", "edit", "ref", "--no-ssh", "--writable"],
            &["conn", "remove", "ref", "--yes"],
            &["conn", "test", "ref"],
            &["tables", "c", "--schema", "s"],
            &["describe", "c", "s.t"],
            &["query", "c", "select 1", "--write", "--max-rows", "5"],
            &["export", "c", "t", "--where", "a = 1", "--output", "-"],
            &[
                "dump", "c", "--schema", "a", "--table", "s.t", "--format", "custom",
            ],
            &["restore", "c", "f", "--keep-going", "--clean"],
            &["token", "create", "n", "--conn", "a,b", "--expires", "30d"],
            &["token", "list"],
            &["token", "revoke", "id"],
            &["audit", "--limit", "3"],
            &["admin", "reset-password", "--password-stdin"],
            &["mcp", "--write"],
            &["query", "c", "--", "--json"],
            &["--", "status"],
        ];
        for case in cases {
            let cli = cli_from_tokens(case);
            let _ = cli.outcome;
        }
    }

    #[test]
    fn reconstruction_keeps_the_reference_view() {
        for tokens in [
            &["--help"][..],
            &["-h"][..],
            &["help"][..],
            &["status", "--help"][..],
        ] {
            assert!(matches!(cli_from_tokens(tokens).outcome, Outcome::Help));
        }
        assert!(matches!(
            cli_from_tokens(&["bogus"]).outcome,
            Outcome::UnknownCommand(name) if name == "bogus"
        ));
        assert!(matches!(
            cli_from_tokens(&["status", "--bogus"]).outcome,
            Outcome::Failure(message) if message == "Unknown option: --bogus"
        ));
        assert!(matches!(
            cli_from_tokens(&["conn", "add", "url", "--name"]).outcome,
            Outcome::Failure(message) if message == "--name needs a value."
        ));
        assert!(matches!(
            cli_from_tokens(&["conn", "add", "--name", "x"]).outcome,
            Outcome::Command(ParsedCommand::ConnAdd(parsed))
                if parsed.positionals(&["url"]).is_err()
        ));
    }

    #[test]
    fn help_output_is_the_reference_usage_text() {
        let (output, stdout, _) = Output::buffered();
        print_usage_stdout(&output);
        let printed = String::from_utf8(stdout.lock().unwrap().clone()).unwrap();
        assert_eq!(printed, format!("{}\n", help::USAGE));

        let mut bytes = Vec::new();
        command().write_help(&mut bytes).unwrap();
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            format!("{}\n", help::USAGE)
        );
    }

    #[test]
    fn unknown_command_usage_goes_to_stderr() {
        let (output, stdout, stderr) = Output::buffered();
        output.error_line("Unknown command: wat.");
        print_usage_stderr(&output);
        assert!(stdout.lock().unwrap().is_empty());
        let text = String::from_utf8(stderr.lock().unwrap().clone()).unwrap();
        assert!(text.starts_with("Unknown command: wat.\npowview <command>\n"));
        assert_eq!(text.lines().count(), help::USAGE.lines().count() + 1);
    }
}
