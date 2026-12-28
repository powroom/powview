//! Entry point of the `powview` binary.
//!
//! `serve` starts the HTTP server ([`powview_server::serve`]); every other
//! command is a client of a running server ([`powview_server::cli`]). clap
//! parses the whole command line, including usage errors and `--help`.

use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use powview_server::cli::{self, Cli, Command};
use powview_server::serve;

/// How long blocking work may run after the server has stopped. Blocking tasks are file writes
/// and tool helpers that cannot be cancelled.
const RUNTIME_SHUTDOWN_LIMIT: Duration = Duration::from_secs(1);

fn main() -> ExitCode {
    let command = Cli::parse().command;
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("[powview] could not start the runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    let code = runtime.block_on(async {
        match command {
            Command::Serve(args) => serve::run(args).await,
            Command::Client(command) => cli::run(command).await,
        }
    });
    // Blocking work that is still running is given a second to finish, then abandoned.
    // Dropping the runtime would wait for it without a limit. An abandoned write does no harm: a
    // JSON file is replaced as a whole, and the audit log starts a new line after a cut entry.
    runtime.shutdown_timeout(RUNTIME_SHUTDOWN_LIMIT);
    code
}
