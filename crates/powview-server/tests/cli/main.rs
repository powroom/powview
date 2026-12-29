//! End-to-end tests of the `powview` command-line program.
//!
//! Each test starts `powview serve` as a child process with its own data
//! folder and runs client commands with the real binary. Every expected text is
//! what the program prints. Times and durations are replaced with placeholders
//! by the helpers; ids and tokens are read from the output of the same run.

#[path = "../support/mod.rs"]
mod support;

mod common;
mod connections;
mod downloads;
mod fake;
mod live;
mod mcp_bridge;
mod servers;
/// The signals of these tests are sent with `kill`, which Unix has.
#[cfg(unix)]
mod stop;

use common::{Server, json_id};
use fake::Route;
use serde_json::Value;
use support::TestDir;

/// A connection URL that nothing listens on, so a connect fails at once.
const UNREACHABLE_URL: &str = "postgresql://app:secret@127.0.0.1:1/shop";
