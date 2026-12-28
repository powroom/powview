//! The `powview` command-line program.
//!
//! [`Cli`] is the root of the clap command tree. `serve` starts the HTTP server
//! ([`crate::serve`]); every other command is a client of a running pow/view
//! server over HTTP and never imports server state; only the data folder's
//! `auth.json` (the local key) is read directly. `main.rs` parses a [`Cli`] and
//! hands the client commands to [`run`], which returns the exit code.

#![warn(missing_docs)]

use std::process::ExitCode;

use clap::{Parser, Subcommand};

mod admin;
mod args;
mod connections;
mod context;
mod error;
mod http;
mod mcp;
mod output;
mod schema;
mod status;
mod tokens;
mod transfer;

pub use args::ClientCommand;

use crate::cli::context::Context;
use crate::cli::error::Error;
use crate::cli::output::Output;
use crate::serve::ServeArgs;

/// Run the pow/view server, or manage it from the command line.
#[derive(Debug, Parser)]
#[command(name = "powview", version, after_help = ENVIRONMENT)]
pub struct Cli {
    /// The command to run.
    #[command(subcommand)]
    pub command: Command,
}

/// Every top-level command.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Start the HTTP server.
    Serve(ServeArgs),
    /// Commands that talk to a running pow/view server over HTTP.
    #[command(flatten)]
    Client(ClientCommand),
}

/// The environment variables the client commands read.
const ENVIRONMENT: &str = "Environment:
  POWVIEW_URL       Server URL (default http://127.0.0.1:3333)
  POWVIEW_TOKEN     API token to use instead of the local key
  POWVIEW_DATA_DIR  pow/view data folder that holds auth.json (default ./.data;
                    ~/.powview with npx, /data in Docker)";

/// Runs one client command and returns its exit code.
///
/// Errors are printed to stderr and produce exit code 1, or the code of the
/// signal that stopped an export or a dump (130 for Ctrl+C, 143 for SIGTERM). A reader
/// that closed stdout early (`| head`, for example) is not a failure, so that
/// case ends with exit code 0 and no message. Usage errors never reach this
/// function: clap has already printed them and exited.
pub async fn run(command: ClientCommand) -> ExitCode {
    let output = Output::process();
    let result = match Context::from_env() {
        Ok(context) => dispatch(&context, &output, command).await,
        Err(error) => Err(error),
    };
    match result {
        Ok(code) => ExitCode::from(code),
        Err(Error::Write { error, .. }) if error.kind() == std::io::ErrorKind::BrokenPipe => {
            ExitCode::SUCCESS
        }
        Err(error) => {
            output.error_line(&error.to_string());
            ExitCode::from(error.exit_code())
        }
    }
}

async fn dispatch(context: &Context, output: &Output, command: ClientCommand) -> Result<u8, Error> {
    match command {
        ClientCommand::Status(args) => status::status(context, output, &args).await,
        ClientCommand::Conn(command) => match command {
            args::ConnCommand::List(args) => connections::list(context, output, &args).await,
            args::ConnCommand::Add(args) => connections::add(context, output, &args).await,
            args::ConnCommand::Edit(args) => connections::edit(context, output, &args).await,
            args::ConnCommand::Remove(args) => connections::remove(context, output, &args).await,
            args::ConnCommand::Test(args) => connections::test(context, output, &args).await,
        },
        ClientCommand::Tables(args) => schema::tables(context, output, &args).await,
        ClientCommand::Describe(args) => schema::describe(context, output, &args).await,
        ClientCommand::Query(args) => schema::query(context, output, &args).await,
        ClientCommand::Export(args) => transfer::export(context, output, &args).await,
        ClientCommand::Dump(args) => transfer::dump(context, output, &args).await,
        ClientCommand::Restore(args) => transfer::restore(context, output, &args).await,
        ClientCommand::Token(command) => match command {
            args::TokenCommand::Create(args) => tokens::create(context, output, &args).await,
            args::TokenCommand::List(args) => tokens::list(context, output, &args).await,
            args::TokenCommand::Revoke(args) => tokens::revoke(context, output, &args).await,
        },
        ClientCommand::Audit(args) => tokens::audit(context, output, &args).await,
        ClientCommand::Admin(command) => match command {
            args::AdminCommand::ResetPassword(args) => {
                admin::reset_password(context, output, &args).await
            }
        },
        ClientCommand::Mcp(args) => mcp::run(context, output, &args).await,
    }
}
