//! Command definitions and the reference argument parser.
//!
//! The TypeScript CLI has a hand-written parser with exact messages:
//! `Unknown option: --x`, `--x needs a value.`, `--x does not take a value.`,
//! `Missing <name>. Run powview help for usage.` and
//! `Unexpected argument: x`. Clap owns the command tree (so the orchestrator
//! can mount the subcommands next to `serve`), but clap is configured to
//! accept anything the reference accepts; [`parse_tokens`] then applies the
//! reference rules to the recovered tokens. That keeps the errors and exit
//! codes byte-identical while the help text stays one constant.

use std::collections::{BTreeMap, BTreeSet};

use clap::{ArgMatches, Args, Command, CommandFactory, FromArgMatches, Parser, Subcommand};

use crate::cli::error::Error;
use crate::cli::help::USAGE;

/// The value clap uses for a flag that was given without one. A NUL byte
/// cannot occur in a process argument, so it cannot collide with real input.
const MISSING: &str = "\0";

/// The raw tail every command carries: ordinary arguments and everything
/// after `--`. Both are hidden; the reference help text is one constant.
#[derive(Debug, Default, Args)]
struct Tail {
    #[arg(num_args = 0.., allow_hyphen_values = true, hide = true, value_name = "ARGS")]
    raw: Vec<String>,
    #[arg(last = true, num_args = 0.., hide = true, value_name = "AFTER")]
    after_dash: Vec<String>,
}

/// The root of the reference command tree (`serve` belongs to `main.rs`).
#[derive(Debug, Args)]
struct RootArgs {
    #[command(subcommand)]
    command: Option<TopCommand>,
    #[command(flatten)]
    tail: Tail,
}

/// Every top-level command except `serve`.
#[derive(Debug, Subcommand)]
enum TopCommand {
    /// Show server status.
    Status(StatusArgs),
    /// Connection commands.
    Conn(ConnArgs),
    /// List tables.
    Tables(TablesArgs),
    /// Describe a table.
    Describe(DescribeArgs),
    /// Run SQL.
    Query(QueryArgs),
    /// Export a table.
    Export(ExportArgs),
    /// Back up a database.
    Dump(DumpArgs),
    /// Restore a backup.
    Restore(RestoreArgs),
    /// API token commands.
    Token(TokenArgs),
    /// Show the audit log.
    Audit(AuditArgs),
    /// Admin commands.
    Admin(AdminArgs),
    /// Run the MCP stdio bridge.
    Mcp(McpArgs),
    /// Show help.
    Help(HelpArgs),
}

/// `status` arguments.
#[derive(Debug, Args)]
struct StatusArgs {
    #[arg(long = "json", num_args = 0..=1, require_equals = true, default_missing_value = MISSING, hide = true)]
    json: Vec<String>,
    #[command(flatten)]
    tail: Tail,
}

/// `conn` and its subcommands.
#[derive(Debug, Args)]
#[command(allow_external_subcommands = true)]
struct ConnArgs {
    #[command(subcommand)]
    command: Option<ConnCommand>,
    #[command(flatten)]
    tail: Tail,
}

/// `conn list|add|edit|remove|test`.
#[derive(Debug, Subcommand)]
enum ConnCommand {
    /// List connections.
    List(ConnListArgs),
    /// Add a connection.
    Add(ConnAddArgs),
    /// Edit a connection.
    Edit(ConnEditArgs),
    /// Remove a connection.
    Remove(ConnRemoveArgs),
    /// Test a connection.
    Test(ConnTestArgs),
}

/// `conn list` arguments.
#[derive(Debug, Args)]
struct ConnListArgs {
    #[arg(long = "json", num_args = 0..=1, require_equals = true, default_missing_value = MISSING, hide = true)]
    json: Vec<String>,
    #[command(flatten)]
    tail: Tail,
}

/// `conn add` arguments.
#[derive(Debug, Args)]
struct ConnAddArgs {
    #[arg(long = "name", num_args = 0..=1, allow_hyphen_values = true, default_missing_value = MISSING, hide = true)]
    name: Vec<String>,
    #[arg(long = "read-only", num_args = 0..=1, require_equals = true, default_missing_value = MISSING, hide = true)]
    read_only: Vec<String>,
    #[arg(long = "production", num_args = 0..=1, require_equals = true, default_missing_value = MISSING, hide = true)]
    production: Vec<String>,
    #[arg(long = "ai", num_args = 0..=1, allow_hyphen_values = true, default_missing_value = MISSING, hide = true)]
    ai: Vec<String>,
    #[arg(long = "color", num_args = 0..=1, allow_hyphen_values = true, default_missing_value = MISSING, hide = true)]
    color: Vec<String>,
    #[arg(long = "password-stdin", num_args = 0..=1, require_equals = true, default_missing_value = MISSING, hide = true)]
    password_stdin: Vec<String>,
    #[arg(long = "ssh", num_args = 0..=1, allow_hyphen_values = true, default_missing_value = MISSING, hide = true)]
    ssh: Vec<String>,
    #[arg(long = "ssh-key", num_args = 0..=1, allow_hyphen_values = true, default_missing_value = MISSING, hide = true)]
    ssh_key: Vec<String>,
    #[arg(long = "ssh-password-stdin", num_args = 0..=1, require_equals = true, default_missing_value = MISSING, hide = true)]
    ssh_password_stdin: Vec<String>,
    #[arg(long = "json", num_args = 0..=1, require_equals = true, default_missing_value = MISSING, hide = true)]
    json: Vec<String>,
    #[command(flatten)]
    tail: Tail,
}

/// `conn edit` arguments.
#[derive(Debug, Args)]
struct ConnEditArgs {
    #[arg(long = "name", num_args = 0..=1, allow_hyphen_values = true, default_missing_value = MISSING, hide = true)]
    name: Vec<String>,
    #[arg(long = "url", num_args = 0..=1, allow_hyphen_values = true, default_missing_value = MISSING, hide = true)]
    url: Vec<String>,
    #[arg(long = "read-only", num_args = 0..=1, require_equals = true, default_missing_value = MISSING, hide = true)]
    read_only: Vec<String>,
    #[arg(long = "writable", num_args = 0..=1, require_equals = true, default_missing_value = MISSING, hide = true)]
    writable: Vec<String>,
    #[arg(long = "production", num_args = 0..=1, require_equals = true, default_missing_value = MISSING, hide = true)]
    production: Vec<String>,
    #[arg(long = "not-production", num_args = 0..=1, require_equals = true, default_missing_value = MISSING, hide = true)]
    not_production: Vec<String>,
    #[arg(long = "ai", num_args = 0..=1, allow_hyphen_values = true, default_missing_value = MISSING, hide = true)]
    ai: Vec<String>,
    #[arg(long = "ssh", num_args = 0..=1, allow_hyphen_values = true, default_missing_value = MISSING, hide = true)]
    ssh: Vec<String>,
    #[arg(long = "ssh-key", num_args = 0..=1, allow_hyphen_values = true, default_missing_value = MISSING, hide = true)]
    ssh_key: Vec<String>,
    #[arg(long = "ssh-password-stdin", num_args = 0..=1, require_equals = true, default_missing_value = MISSING, hide = true)]
    ssh_password_stdin: Vec<String>,
    #[arg(long = "no-ssh", num_args = 0..=1, require_equals = true, default_missing_value = MISSING, hide = true)]
    no_ssh: Vec<String>,
    #[arg(long = "json", num_args = 0..=1, require_equals = true, default_missing_value = MISSING, hide = true)]
    json: Vec<String>,
    #[command(flatten)]
    tail: Tail,
}

/// `conn remove` arguments.
#[derive(Debug, Args)]
struct ConnRemoveArgs {
    #[arg(long = "yes", num_args = 0..=1, require_equals = true, default_missing_value = MISSING, hide = true)]
    yes: Vec<String>,
    #[command(flatten)]
    tail: Tail,
}

/// `conn test` arguments.
#[derive(Debug, Args)]
struct ConnTestArgs {
    #[command(flatten)]
    tail: Tail,
}

/// `tables` arguments.
#[derive(Debug, Args)]
struct TablesArgs {
    #[arg(long = "schema", num_args = 0..=1, allow_hyphen_values = true, default_missing_value = MISSING, hide = true)]
    schema: Vec<String>,
    #[arg(long = "json", num_args = 0..=1, require_equals = true, default_missing_value = MISSING, hide = true)]
    json: Vec<String>,
    #[command(flatten)]
    tail: Tail,
}

/// `describe` arguments.
#[derive(Debug, Args)]
struct DescribeArgs {
    #[arg(long = "schema", num_args = 0..=1, allow_hyphen_values = true, default_missing_value = MISSING, hide = true)]
    schema: Vec<String>,
    #[arg(long = "json", num_args = 0..=1, require_equals = true, default_missing_value = MISSING, hide = true)]
    json: Vec<String>,
    #[command(flatten)]
    tail: Tail,
}

/// `query` arguments.
#[derive(Debug, Args)]
struct QueryArgs {
    #[arg(long = "write", num_args = 0..=1, require_equals = true, default_missing_value = MISSING, hide = true)]
    write: Vec<String>,
    #[arg(long = "json", num_args = 0..=1, require_equals = true, default_missing_value = MISSING, hide = true)]
    json: Vec<String>,
    #[arg(long = "max-rows", num_args = 0..=1, allow_hyphen_values = true, default_missing_value = MISSING, hide = true)]
    max_rows: Vec<String>,
    #[command(flatten)]
    tail: Tail,
}

/// `export` arguments.
#[derive(Debug, Args)]
struct ExportArgs {
    #[arg(long = "schema", num_args = 0..=1, allow_hyphen_values = true, default_missing_value = MISSING, hide = true)]
    schema: Vec<String>,
    #[arg(long = "format", num_args = 0..=1, allow_hyphen_values = true, default_missing_value = MISSING, hide = true)]
    format: Vec<String>,
    #[arg(long = "where", num_args = 0..=1, allow_hyphen_values = true, default_missing_value = MISSING, hide = true)]
    r#where: Vec<String>,
    #[arg(long = "output", num_args = 0..=1, allow_hyphen_values = true, default_missing_value = MISSING, hide = true)]
    output: Vec<String>,
    #[command(flatten)]
    tail: Tail,
}

/// `dump` arguments.
#[derive(Debug, Args)]
struct DumpArgs {
    #[arg(long = "database", num_args = 0..=1, allow_hyphen_values = true, default_missing_value = MISSING, hide = true)]
    database: Vec<String>,
    #[arg(long = "content", num_args = 0..=1, allow_hyphen_values = true, default_missing_value = MISSING, hide = true)]
    content: Vec<String>,
    #[arg(long = "format", num_args = 0..=1, allow_hyphen_values = true, default_missing_value = MISSING, hide = true)]
    format: Vec<String>,
    #[arg(long = "schema", num_args = 0..=1, allow_hyphen_values = true, default_missing_value = MISSING, hide = true)]
    schema: Vec<String>,
    #[arg(long = "table", num_args = 0..=1, allow_hyphen_values = true, default_missing_value = MISSING, hide = true)]
    table: Vec<String>,
    #[arg(long = "output", num_args = 0..=1, allow_hyphen_values = true, default_missing_value = MISSING, hide = true)]
    output: Vec<String>,
    #[command(flatten)]
    tail: Tail,
}

/// `restore` arguments.
#[derive(Debug, Args)]
struct RestoreArgs {
    #[arg(long = "database", num_args = 0..=1, allow_hyphen_values = true, default_missing_value = MISSING, hide = true)]
    database: Vec<String>,
    #[arg(long = "keep-going", num_args = 0..=1, require_equals = true, default_missing_value = MISSING, hide = true)]
    keep_going: Vec<String>,
    #[arg(long = "clean", num_args = 0..=1, require_equals = true, default_missing_value = MISSING, hide = true)]
    clean: Vec<String>,
    #[command(flatten)]
    tail: Tail,
}

/// `token` and its subcommands.
#[derive(Debug, Args)]
#[command(allow_external_subcommands = true)]
struct TokenArgs {
    #[command(subcommand)]
    command: Option<TokenCommand>,
    #[command(flatten)]
    tail: Tail,
}

/// `token create|list|revoke`.
#[derive(Debug, Subcommand)]
enum TokenCommand {
    /// Create a token.
    Create(TokenCreateArgs),
    /// List tokens.
    List(TokenListArgs),
    /// Revoke a token.
    Revoke(TokenRevokeArgs),
}

/// `token create` arguments.
#[derive(Debug, Args)]
struct TokenCreateArgs {
    #[arg(long = "scope", num_args = 0..=1, allow_hyphen_values = true, default_missing_value = MISSING, hide = true)]
    scope: Vec<String>,
    #[arg(long = "conn", num_args = 0..=1, allow_hyphen_values = true, default_missing_value = MISSING, hide = true)]
    conn: Vec<String>,
    #[arg(long = "expires", num_args = 0..=1, allow_hyphen_values = true, default_missing_value = MISSING, hide = true)]
    expires: Vec<String>,
    #[arg(long = "json", num_args = 0..=1, require_equals = true, default_missing_value = MISSING, hide = true)]
    json: Vec<String>,
    #[command(flatten)]
    tail: Tail,
}

/// `token list` arguments.
#[derive(Debug, Args)]
struct TokenListArgs {
    #[arg(long = "json", num_args = 0..=1, require_equals = true, default_missing_value = MISSING, hide = true)]
    json: Vec<String>,
    #[command(flatten)]
    tail: Tail,
}

/// `token revoke` arguments.
#[derive(Debug, Args)]
struct TokenRevokeArgs {
    #[command(flatten)]
    tail: Tail,
}

/// `audit` arguments.
#[derive(Debug, Args)]
struct AuditArgs {
    #[arg(long = "limit", num_args = 0..=1, allow_hyphen_values = true, default_missing_value = MISSING, hide = true)]
    limit: Vec<String>,
    #[arg(long = "json", num_args = 0..=1, require_equals = true, default_missing_value = MISSING, hide = true)]
    json: Vec<String>,
    #[command(flatten)]
    tail: Tail,
}

/// `admin` and its subcommands.
#[derive(Debug, Args)]
#[command(allow_external_subcommands = true)]
struct AdminArgs {
    #[command(subcommand)]
    command: Option<AdminCommand>,
    #[command(flatten)]
    tail: Tail,
}

/// `admin reset-password`.
#[derive(Debug, Subcommand)]
enum AdminCommand {
    /// Change the admin password.
    ResetPassword(ResetPasswordArgs),
}

/// `admin reset-password` arguments.
#[derive(Debug, Args)]
struct ResetPasswordArgs {
    #[arg(long = "password-stdin", num_args = 0..=1, require_equals = true, default_missing_value = MISSING, hide = true)]
    password_stdin: Vec<String>,
    #[command(flatten)]
    tail: Tail,
}

/// `mcp` arguments.
#[derive(Debug, Args)]
struct McpArgs {
    #[arg(long = "write", num_args = 0..=1, require_equals = true, default_missing_value = MISSING, hide = true)]
    write: Vec<String>,
    #[command(flatten)]
    tail: Tail,
}

/// `help` arguments; the reference ignores whatever follows.
#[derive(Debug, Args)]
struct HelpArgs {
    #[command(flatten)]
    tail: Tail,
}

/// The public command tree: every reference subcommand except `serve`.
///
/// The root has the reference help text as its `about` and a template that
/// prints only that text, so `command().print_help()` is byte-identical.
pub fn command() -> Command {
    let root = RootArgs::augment_args(Command::new("powview"));
    let root = root
        .about(USAGE)
        .help_template("{about}")
        .disable_help_flag(true)
        .disable_version_flag(true)
        .disable_help_subcommand(true)
        .allow_external_subcommands(true);
    configure_nested(root)
}

/// Applies the reference's "no clap help, no version, no help subcommand"
/// settings to every generated nested command.
fn configure_nested(root: Command) -> Command {
    root.mut_subcommands(configure_command)
}

fn configure_command(command: Command) -> Command {
    command
        .disable_help_flag(true)
        .disable_version_flag(true)
        .disable_help_subcommand(true)
        .help_template("{about}")
        .mut_subcommands(configure_command)
}

/// The previewed `Cli`: filled from clap matches by [`Cli::from_arg_matches`].
///
/// The orchestrator can either mount [`command()`] and convert the root
/// matches, or use `Cli` as a `#[command(subcommand)]` field. In both cases
/// [`run`](crate::cli::run) prints reference errors and returns the exit code.
#[derive(Debug)]
pub struct Cli {
    pub(crate) outcome: Outcome,
}

/// What the reference would do for the recovered arguments.
#[derive(Debug)]
pub(crate) enum Outcome {
    /// Run one command.
    Command(ParsedCommand),
    /// Print the usage text to stdout.
    Help,
    /// `Unknown command: ...` plus the usage text on stderr.
    UnknownCommand(String),
    /// One error line on stderr.
    Failure(String),
}

/// A command with its parsed flags and positionals.
#[derive(Debug)]
pub(crate) enum ParsedCommand {
    /// `status`.
    Status(Parsed),
    /// `conn list`.
    ConnList(Parsed),
    /// `conn add`.
    ConnAdd(Parsed),
    /// `conn edit`.
    ConnEdit(Parsed),
    /// `conn remove`.
    ConnRemove(Parsed),
    /// `conn test`.
    ConnTest(Parsed),
    /// `tables`.
    Tables(Parsed),
    /// `describe`.
    Describe(Parsed),
    /// `query`.
    Query(Parsed),
    /// `export`.
    Export(Parsed),
    /// `dump`.
    Dump(Parsed),
    /// `restore`.
    Restore(Parsed),
    /// `token create`.
    TokenCreate(Parsed),
    /// `token list`.
    TokenList(Parsed),
    /// `token revoke`.
    TokenRevoke(Parsed),
    /// `audit`.
    Audit(Parsed),
    /// `admin reset-password`.
    ResetPassword(Parsed),
    /// `mcp`.
    Mcp(Parsed),
}

/// The reference's parsed flags and arguments.
#[derive(Debug, Default)]
pub(crate) struct Parsed {
    positional: Vec<String>,
    flags: BTreeMap<&'static str, String>,
    bools: BTreeSet<&'static str>,
    lists: BTreeMap<&'static str, Vec<String>>,
}

impl Parsed {
    /// The `--flag value` string, when given.
    pub(crate) fn string(&self, name: &str) -> Option<&str> {
        self.flags.get(name).map(String::as_str)
    }

    /// The `--flag` boolean.
    pub(crate) fn boolean(&self, name: &str) -> bool {
        self.bools.contains(name)
    }

    /// A repeated flag's values in order.
    pub(crate) fn list(&self, name: &str) -> &[String] {
        self.lists.get(name).map(Vec::as_slice).unwrap_or(&[])
    }

    /// `positionals(p, labels)`: exact missing/extra messages.
    pub(crate) fn positionals(&self, labels: &[&str]) -> Result<Vec<String>, Error> {
        if self.positional.len() < labels.len() {
            return Err(Error::message(format!(
                "Missing <{}>. Run powview help for usage.",
                labels[self.positional.len()]
            )));
        }
        if let Some(extra) = self.positional.get(labels.len()) {
            return Err(Error::message(format!("Unexpected argument: {extra}")));
        }
        Ok(self.positional[..labels.len()].to_vec())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlagKind {
    Bool,
    Value,
    List,
}

struct FlagSpec {
    name: &'static str,
    kind: FlagKind,
}

const fn flag(name: &'static str, kind: FlagKind) -> FlagSpec {
    FlagSpec { name, kind }
}

const STATUS: &[FlagSpec] = &[flag("json", FlagKind::Bool)];
const CONN_LIST: &[FlagSpec] = &[flag("json", FlagKind::Bool)];
const CONN_ADD: &[FlagSpec] = &[
    flag("name", FlagKind::Value),
    flag("read-only", FlagKind::Bool),
    flag("production", FlagKind::Bool),
    flag("ai", FlagKind::Value),
    flag("color", FlagKind::Value),
    flag("password-stdin", FlagKind::Bool),
    flag("ssh", FlagKind::Value),
    flag("ssh-key", FlagKind::Value),
    flag("ssh-password-stdin", FlagKind::Bool),
    flag("json", FlagKind::Bool),
];
const CONN_EDIT: &[FlagSpec] = &[
    flag("name", FlagKind::Value),
    flag("url", FlagKind::Value),
    flag("read-only", FlagKind::Bool),
    flag("writable", FlagKind::Bool),
    flag("production", FlagKind::Bool),
    flag("not-production", FlagKind::Bool),
    flag("ai", FlagKind::Value),
    flag("ssh", FlagKind::Value),
    flag("ssh-key", FlagKind::Value),
    flag("ssh-password-stdin", FlagKind::Bool),
    flag("no-ssh", FlagKind::Bool),
    flag("json", FlagKind::Bool),
];
const CONN_REMOVE: &[FlagSpec] = &[flag("yes", FlagKind::Bool)];
const CONN_TEST: &[FlagSpec] = &[];
const TABLES: &[FlagSpec] = &[
    flag("schema", FlagKind::Value),
    flag("json", FlagKind::Bool),
];
const DESCRIBE: &[FlagSpec] = &[
    flag("schema", FlagKind::Value),
    flag("json", FlagKind::Bool),
];
const QUERY: &[FlagSpec] = &[
    flag("write", FlagKind::Bool),
    flag("json", FlagKind::Bool),
    flag("max-rows", FlagKind::Value),
];
const EXPORT: &[FlagSpec] = &[
    flag("schema", FlagKind::Value),
    flag("format", FlagKind::Value),
    flag("where", FlagKind::Value),
    flag("output", FlagKind::Value),
];
const DUMP: &[FlagSpec] = &[
    flag("database", FlagKind::Value),
    flag("content", FlagKind::Value),
    flag("format", FlagKind::Value),
    flag("schema", FlagKind::List),
    flag("table", FlagKind::List),
    flag("output", FlagKind::Value),
];
const RESTORE: &[FlagSpec] = &[
    flag("database", FlagKind::Value),
    flag("keep-going", FlagKind::Bool),
    flag("clean", FlagKind::Bool),
];
const TOKEN_CREATE: &[FlagSpec] = &[
    flag("scope", FlagKind::Value),
    flag("conn", FlagKind::Value),
    flag("expires", FlagKind::Value),
    flag("json", FlagKind::Bool),
];
const TOKEN_LIST: &[FlagSpec] = &[flag("json", FlagKind::Bool)];
const TOKEN_REVOKE: &[FlagSpec] = &[];
const AUDIT: &[FlagSpec] = &[flag("limit", FlagKind::Value), flag("json", FlagKind::Bool)];
const RESET_PASSWORD: &[FlagSpec] = &[flag("password-stdin", FlagKind::Bool)];
const MCP: &[FlagSpec] = &[flag("write", FlagKind::Bool)];

/// Parses the recovered tokens exactly like `run()` and `parseArgs()`.
pub(crate) fn parse_tokens(tokens: &[String]) -> Outcome {
    // `bun cli/powview.ts` consumes one leading `--` before the script sees
    // its arguments; the Rust binary sees it. Drop the same token so the
    // product behaves like the reference entry point.
    let tokens = tokens.strip_prefix(&["--".to_owned()]).unwrap_or(tokens);
    if tokens
        .iter()
        .any(|token| token == "--help" || token == "-h")
    {
        return Outcome::Help;
    }
    let Some(command) = tokens.first().map(String::as_str) else {
        return Outcome::Help;
    };
    if command == "help" {
        return Outcome::Help;
    }
    let rest = &tokens[1..];
    let parsed = |spec: &[FlagSpec]| parse_args(rest, spec).map_err(|error| error.to_string());
    let parsed_at =
        |spec: &[FlagSpec]| parse_args(&tokens[2..], spec).map_err(|error| error.to_string());
    match command {
        "status" => match parsed(STATUS) {
            Ok(value) => Outcome::Command(ParsedCommand::Status(value)),
            Err(message) => Outcome::Failure(message),
        },
        "tables" => match parsed(TABLES) {
            Ok(value) => Outcome::Command(ParsedCommand::Tables(value)),
            Err(message) => Outcome::Failure(message),
        },
        "describe" => match parsed(DESCRIBE) {
            Ok(value) => Outcome::Command(ParsedCommand::Describe(value)),
            Err(message) => Outcome::Failure(message),
        },
        "query" => match parsed(QUERY) {
            Ok(value) => Outcome::Command(ParsedCommand::Query(value)),
            Err(message) => Outcome::Failure(message),
        },
        "export" => match parsed(EXPORT) {
            Ok(value) => Outcome::Command(ParsedCommand::Export(value)),
            Err(message) => Outcome::Failure(message),
        },
        "dump" => match parsed(DUMP) {
            Ok(value) => Outcome::Command(ParsedCommand::Dump(value)),
            Err(message) => Outcome::Failure(message),
        },
        "restore" => match parsed(RESTORE) {
            Ok(value) => Outcome::Command(ParsedCommand::Restore(value)),
            Err(message) => Outcome::Failure(message),
        },
        "audit" => match parsed(AUDIT) {
            Ok(value) => Outcome::Command(ParsedCommand::Audit(value)),
            Err(message) => Outcome::Failure(message),
        },
        "mcp" => match parsed(MCP) {
            Ok(value) => Outcome::Command(ParsedCommand::Mcp(value)),
            Err(message) => Outcome::Failure(message),
        },
        "conn" => {
            let Some(sub) = tokens.get(1).map(String::as_str) else {
                return Outcome::UnknownCommand("conn".to_owned());
            };
            match sub {
                "list" => match parsed_at(CONN_LIST) {
                    Ok(value) => Outcome::Command(ParsedCommand::ConnList(value)),
                    Err(message) => Outcome::Failure(message),
                },
                "add" => match parsed_at(CONN_ADD) {
                    Ok(value) => Outcome::Command(ParsedCommand::ConnAdd(value)),
                    Err(message) => Outcome::Failure(message),
                },
                "edit" => match parsed_at(CONN_EDIT) {
                    Ok(value) => Outcome::Command(ParsedCommand::ConnEdit(value)),
                    Err(message) => Outcome::Failure(message),
                },
                "remove" => match parsed_at(CONN_REMOVE) {
                    Ok(value) => Outcome::Command(ParsedCommand::ConnRemove(value)),
                    Err(message) => Outcome::Failure(message),
                },
                "test" => match parsed_at(CONN_TEST) {
                    Ok(value) => Outcome::Command(ParsedCommand::ConnTest(value)),
                    Err(message) => Outcome::Failure(message),
                },
                other => Outcome::UnknownCommand(format!("conn {other}")),
            }
        }
        "token" => {
            let Some(sub) = tokens.get(1).map(String::as_str) else {
                return Outcome::UnknownCommand("token".to_owned());
            };
            match sub {
                "create" => match parsed_at(TOKEN_CREATE) {
                    Ok(value) => Outcome::Command(ParsedCommand::TokenCreate(value)),
                    Err(message) => Outcome::Failure(message),
                },
                "list" => match parsed_at(TOKEN_LIST) {
                    Ok(value) => Outcome::Command(ParsedCommand::TokenList(value)),
                    Err(message) => Outcome::Failure(message),
                },
                "revoke" => match parsed_at(TOKEN_REVOKE) {
                    Ok(value) => Outcome::Command(ParsedCommand::TokenRevoke(value)),
                    Err(message) => Outcome::Failure(message),
                },
                other => Outcome::UnknownCommand(format!("token {other}")),
            }
        }
        "admin" => {
            let Some(sub) = tokens.get(1).map(String::as_str) else {
                return Outcome::UnknownCommand("admin".to_owned());
            };
            if sub == "reset-password" {
                match parsed_at(RESET_PASSWORD) {
                    Ok(value) => Outcome::Command(ParsedCommand::ResetPassword(value)),
                    Err(message) => Outcome::Failure(message),
                }
            } else {
                Outcome::UnknownCommand(format!("admin {sub}"))
            }
        }
        other => Outcome::UnknownCommand(other.to_owned()),
    }
}

/// The reference's `parseArgs`.
fn parse_args(tokens: &[String], spec: &[FlagSpec]) -> Result<Parsed, Error> {
    let mut parsed = Parsed::default();
    let mut only_positional = false;
    let mut index = 0;
    while index < tokens.len() {
        let token = &tokens[index];
        if only_positional || token == "-" || !token.starts_with('-') {
            parsed.positional.push(token.clone());
            index += 1;
            continue;
        }
        if token == "--" {
            only_positional = true;
            index += 1;
            continue;
        }
        if !token.starts_with("--") {
            return Err(Error::message(format!("Unknown option: {token}")));
        }
        let split = token.find('=');
        let (name, inline) = match split {
            Some(at) => (&token[2..at], Some(token[at + 1..].to_owned())),
            None => (&token[2..], None),
        };
        let Some(flag) = spec.iter().find(|flag| flag.name == name) else {
            return Err(Error::message(format!("Unknown option: --{name}")));
        };
        match flag.kind {
            FlagKind::Bool => {
                if inline.is_some() {
                    return Err(Error::message(format!("--{name} does not take a value.")));
                }
                parsed.bools.insert(flag.name);
                index += 1;
            }
            FlagKind::Value | FlagKind::List => {
                let value = if let Some(value) = inline {
                    value
                } else {
                    let Some(next) = tokens.get(index + 1) else {
                        return Err(Error::message(format!("--{name} needs a value.")));
                    };
                    index += 1;
                    next.clone()
                };
                if flag.kind == FlagKind::List {
                    parsed.lists.entry(flag.name).or_default().push(value);
                } else {
                    parsed.flags.insert(flag.name, value);
                }
                index += 1;
            }
        }
    }
    Ok(parsed)
}

impl FromArgMatches for Cli {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        let definition = command();
        let tokens = reconstruct(&definition, matches);
        Ok(Self {
            outcome: parse_tokens(&tokens),
        })
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

impl CommandFactory for Cli {
    fn command() -> Command {
        crate::cli::command()
    }

    fn command_for_update() -> Command {
        crate::cli::command()
    }
}

impl Parser for Cli {}

impl Subcommand for Cli {
    fn augment_subcommands(command: Command) -> Command {
        TopCommand::augment_subcommands(command).mut_subcommands(configure_command)
    }

    fn augment_subcommands_for_update(command: Command) -> Command {
        TopCommand::augment_subcommands_for_update(command).mut_subcommands(configure_command)
    }

    fn has_subcommand(name: &str) -> bool {
        <TopCommand as Subcommand>::has_subcommand(name)
    }
}

/// Recovers the original token order from clap's matches.
///
/// Clap consumes flags it recognizes (including flags with `=value`) and keeps
/// everything else in the hidden positional tail. Rendering consumed flags
/// back as `--flag` / `--flag=value` preserves the reference parser's view;
/// tokens clap did not consume stay byte-identical. Arguments after `--` are
/// appended behind a fresh `--`.
fn reconstruct(definition: &Command, matches: &ArgMatches) -> Vec<String> {
    let mut tokens: Vec<(usize, usize, String)> = Vec::new();
    let mut order = 0;
    walk(definition, matches, &mut tokens, &mut order);
    tokens.sort_by_key(|left| (left.0, left.1));
    tokens.into_iter().map(|(_, _, text)| text).collect()
}

fn walk(
    definition: &Command,
    matches: &ArgMatches,
    tokens: &mut Vec<(usize, usize, String)>,
    order: &mut usize,
) {
    if let Some((name, sub_matches)) = matches.subcommand() {
        tokens.push((0, *order, name.to_owned()));
        *order += 1;
        if let Some(sub_definition) = definition.find_subcommand(name) {
            walk(sub_definition, sub_matches, tokens, order);
        } else {
            collect_arguments(definition, sub_matches, tokens, order);
        }
        return;
    }
    collect_arguments(definition, matches, tokens, order);
}

fn collect_arguments(
    definition: &Command,
    matches: &ArgMatches,
    tokens: &mut Vec<(usize, usize, String)>,
    order: &mut usize,
) {
    let mut after: Vec<String> = Vec::new();
    for argument in definition.get_arguments() {
        let id = argument.get_id().as_str();
        if argument.is_last_set() {
            if let Ok(Some(values)) = matches.try_get_many::<String>(id) {
                after.extend(values.cloned());
            }
            continue;
        }
        let Ok(Some(values)) = matches.try_get_many::<String>(id) else {
            continue;
        };
        let indices: Vec<usize> = matches
            .indices_of(id)
            .map(|indices| indices.collect())
            .unwrap_or_default();
        let long = argument.get_long().unwrap_or(id);
        for (position, value) in values.enumerate() {
            let index = indices
                .get(position)
                .copied()
                .unwrap_or(usize::MAX.saturating_sub(2));
            let text = if argument.is_positional() {
                value.clone()
            } else if value == MISSING {
                format!("--{long}")
            } else {
                format!("--{long}={value}")
            };
            tokens.push((index, *order, text));
            *order += 1;
        }
    }
    if !after.is_empty() {
        tokens.push((usize::MAX - 1, *order, "--".to_owned()));
        *order += 1;
        for value in after {
            tokens.push((usize::MAX, *order, value));
            *order += 1;
        }
    }
}

/// `parsePositiveInt`: JavaScript `Number(value)`, then a whole number of at
/// least 1. `Number` accepts surrounding whitespace, `0x`/`0o`/`0b` radix
/// prefixes, exponents and a leading `+`, so the port accepts those too.
pub(crate) fn parse_positive_int(value: &str, flag: &str) -> Result<f64, Error> {
    let number = js_number_from_str(value);
    if !number.is_finite() || number.fract() != 0.0 || number < 1.0 {
        return Err(Error::message(format!(
            "{flag} must be a whole number of at least 1."
        )));
    }
    Ok(number)
}

fn js_number_from_str(value: &str) -> f64 {
    let trimmed = value.trim_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}');
    if trimmed.is_empty() {
        return 0.0;
    }
    if trimmed == "Infinity" || trimmed == "+Infinity" {
        return f64::INFINITY;
    }
    if trimmed == "-Infinity" {
        return f64::NEG_INFINITY;
    }
    if let Some(digits) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        return u128::from_str_radix(digits, 16).map_or(f64::NAN, |value| value as f64);
    }
    if let Some(digits) = trimmed
        .strip_prefix("0o")
        .or_else(|| trimmed.strip_prefix("0O"))
    {
        return u128::from_str_radix(digits, 8).map_or(f64::NAN, |value| value as f64);
    }
    if let Some(digits) = trimmed
        .strip_prefix("0b")
        .or_else(|| trimmed.strip_prefix("0B"))
    {
        return u128::from_str_radix(digits, 2).map_or(f64::NAN, |value| value as f64);
    }
    if !decimal_grammar(trimmed) {
        return f64::NAN;
    }
    trimmed.parse::<f64>().unwrap_or(f64::NAN)
}

fn decimal_grammar(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut index = 0;
    if matches!(bytes.first(), Some(b'+' | b'-')) {
        index += 1;
    }
    let mut digits = 0;
    while bytes.get(index).is_some_and(u8::is_ascii_digit) {
        index += 1;
        digits += 1;
    }
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
            digits += 1;
        }
    }
    if digits == 0 {
        return false;
    }
    if matches!(bytes.get(index), Some(b'e' | b'E')) {
        index += 1;
        if matches!(bytes.get(index), Some(b'+' | b'-')) {
            index += 1;
        }
        let start = index;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        if index == start {
            return false;
        }
    }
    index == bytes.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Outcome {
        let tokens: Vec<String> = args.iter().map(|value| (*value).to_owned()).collect();
        parse_tokens(&tokens)
    }

    fn failure(args: &[&str]) -> String {
        match parse(args) {
            Outcome::Failure(message) => message,
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    #[test]
    fn answers_help_like_the_reference() {
        assert!(matches!(parse(&[]), Outcome::Help));
        assert!(matches!(parse(&["help"]), Outcome::Help));
        assert!(matches!(parse(&["--help"]), Outcome::Help));
        assert!(matches!(parse(&["-h"]), Outcome::Help));
        assert!(matches!(parse(&["status", "--help"]), Outcome::Help));
        assert!(matches!(parse(&["status", "-h"]), Outcome::Help));
        assert!(matches!(
            parse(&["conn", "add", "url", "--name", "-h"]),
            Outcome::Help
        ));
        assert!(matches!(
            parse(&["help", "bogus", "--bogus"]),
            Outcome::Help
        ));
    }

    #[test]
    fn reports_unknown_commands_before_flags() {
        assert!(matches!(
            parse(&["bogus", "--x"]),
            Outcome::UnknownCommand(ref name) if name == "bogus"
        ));
        assert!(matches!(
            parse(&["conn"]),
            Outcome::UnknownCommand(ref name) if name == "conn"
        ));
        assert!(matches!(
            parse(&["conn", "bogus", "--x"]),
            Outcome::UnknownCommand(ref name) if name == "conn bogus"
        ));
        assert!(matches!(
            parse(&["token"]),
            Outcome::UnknownCommand(ref name) if name == "token"
        ));
        assert!(matches!(
            parse(&["admin", "nope"]),
            Outcome::UnknownCommand(ref name) if name == "admin nope"
        ));
    }

    #[test]
    fn matches_the_reference_option_errors() {
        assert_eq!(failure(&["status", "--bogus"]), "Unknown option: --bogus");
        assert_eq!(failure(&["status", "-x"]), "Unknown option: -x");
        assert_eq!(failure(&["status", "--bogus=1"]), "Unknown option: --bogus");
        assert_eq!(
            failure(&["status", "--json=1"]),
            "--json does not take a value."
        );
        assert_eq!(
            failure(&["conn", "add", "url", "--name"]),
            "--name needs a value."
        );
        let Outcome::Command(ParsedCommand::ConnAdd(parsed)) =
            parse(&["conn", "add", "--name", "x"])
        else {
            panic!("expected conn add");
        };
        assert_eq!(
            parsed.positionals(&["url"]).unwrap_err().to_string(),
            "Missing <url>. Run powview help for usage."
        );
        let Outcome::Command(ParsedCommand::ConnAdd(parsed)) =
            parse(&["conn", "add", "url", "extra"])
        else {
            panic!("expected conn add");
        };
        assert_eq!(
            parsed.positionals(&["url"]).unwrap_err().to_string(),
            "Unexpected argument: extra"
        );
        let Outcome::Command(ParsedCommand::Query(parsed)) = parse(&["query", "conn"]) else {
            panic!("expected query");
        };
        assert_eq!(
            parsed
                .positionals(&["conn", "sql"])
                .unwrap_err()
                .to_string(),
            "Missing <sql>. Run powview help for usage."
        );
    }

    #[test]
    fn keeps_repeated_lists_and_last_scalar() {
        let Outcome::Command(ParsedCommand::Dump(parsed)) =
            parse(&["dump", "c", "--schema", "a", "--schema=b", "--table", "s.t"])
        else {
            panic!("expected dump");
        };
        assert_eq!(parsed.list("schema"), ["a", "b"]);
        assert_eq!(parsed.list("table"), ["s.t"]);
        assert_eq!(parsed.positionals(&["conn"]).unwrap(), ["c"]);

        let Outcome::Command(ParsedCommand::ConnAdd(parsed)) =
            parse(&["conn", "add", "url", "--name", "a", "--name", "b"])
        else {
            panic!("expected conn add");
        };
        assert_eq!(parsed.string("name"), Some("b"));
    }

    #[test]
    fn double_dash_ends_flags() {
        let Outcome::Command(ParsedCommand::Query(parsed)) = parse(&["query", "c", "--", "--json"])
        else {
            panic!("expected query");
        };
        assert!(!parsed.boolean("json"));
        assert_eq!(
            parsed.positionals(&["conn", "sql"]).unwrap(),
            ["c", "--json"]
        );
    }

    #[test]
    fn positive_integers_use_javascript_number_rules() {
        assert_eq!(parse_positive_int("2", "--limit").unwrap(), 2.0);
        assert_eq!(parse_positive_int(" 2 ", "--limit").unwrap(), 2.0);
        assert_eq!(parse_positive_int("0x10", "--limit").unwrap(), 16.0);
        assert_eq!(parse_positive_int("1e2", "--limit").unwrap(), 100.0);
        assert_eq!(parse_positive_int("2.0", "--limit").unwrap(), 2.0);
        for bad in ["0", "-1", "", "x", "1.5", "Infinity", "1_0"] {
            let error = parse_positive_int(bad, "--limit").unwrap_err().to_string();
            assert_eq!(error, "--limit must be a whole number of at least 1.");
        }
    }

    #[test]
    fn one_leading_double_dash_is_consumed_like_bun() {
        assert!(matches!(parse(&["--", "status", "--help"]), Outcome::Help));
        assert!(matches!(
            parse(&["--", "bogus"]),
            Outcome::UnknownCommand(ref name) if name == "bogus"
        ));
        assert!(matches!(
            parse(&["--", "--", "bogus"]),
            Outcome::UnknownCommand(ref name) if name == "--"
        ));
    }

    #[test]
    fn a_lone_dash_is_a_positional() {
        let Outcome::Command(ParsedCommand::Query(parsed)) = parse(&["query", "c", "-"]) else {
            panic!("expected query");
        };
        assert_eq!(parsed.positionals(&["conn", "sql"]).unwrap(), ["c", "-"]);
    }
    fn command_of(args: &[&str]) -> ParsedCommand {
        match parse(args) {
            Outcome::Command(command) => command,
            other => panic!("expected a command, got {other:?}"),
        }
    }

    #[test]
    fn every_command_reaches_its_handler_with_defaults() {
        let ParsedCommand::Status(parsed) = command_of(&["status"]) else {
            panic!()
        };
        assert!(!parsed.boolean("json"));
        let ParsedCommand::ConnList(parsed) = command_of(&["conn", "list"]) else {
            panic!()
        };
        assert!(!parsed.boolean("json"));
        let ParsedCommand::ConnAdd(parsed) = command_of(&["conn", "add", "url"]) else {
            panic!()
        };
        assert!(parsed.string("name").is_none());
        assert!(!parsed.boolean("read-only"));
        assert!(!parsed.boolean("production"));
        assert!(!parsed.boolean("password-stdin"));
        let ParsedCommand::ConnEdit(parsed) = command_of(&["conn", "edit", "ref"]) else {
            panic!()
        };
        assert!(!parsed.boolean("writable"));
        assert!(!parsed.boolean("no-ssh"));
        let ParsedCommand::ConnRemove(parsed) = command_of(&["conn", "remove", "ref"]) else {
            panic!()
        };
        assert!(!parsed.boolean("yes"));
        assert!(matches!(
            command_of(&["conn", "test", "ref"]),
            ParsedCommand::ConnTest(_)
        ));
        let ParsedCommand::Tables(parsed) = command_of(&["tables", "c"]) else {
            panic!()
        };
        assert!(parsed.string("schema").is_none());
        let ParsedCommand::Describe(parsed) = command_of(&["describe", "c", "t"]) else {
            panic!()
        };
        assert!(parsed.string("schema").is_none());
        let ParsedCommand::Query(parsed) = command_of(&["query", "c", "sql"]) else {
            panic!()
        };
        assert!(!parsed.boolean("write"));
        assert!(parsed.string("max-rows").is_none());
        let ParsedCommand::Export(parsed) = command_of(&["export", "c", "t"]) else {
            panic!()
        };
        assert!(parsed.string("format").is_none());
        assert!(parsed.string("output").is_none());
        let ParsedCommand::Dump(parsed) = command_of(&["dump", "c"]) else {
            panic!()
        };
        assert!(parsed.list("schema").is_empty());
        assert!(parsed.list("table").is_empty());
        let ParsedCommand::Restore(parsed) = command_of(&["restore", "c", "f"]) else {
            panic!()
        };
        assert!(!parsed.boolean("clean"));
        assert!(!parsed.boolean("keep-going"));
        let ParsedCommand::TokenCreate(parsed) = command_of(&["token", "create", "n"]) else {
            panic!()
        };
        assert!(parsed.string("scope").is_none());
        assert!(parsed.string("expires").is_none());
        let ParsedCommand::TokenList(parsed) = command_of(&["token", "list"]) else {
            panic!()
        };
        assert!(!parsed.boolean("json"));
        assert!(matches!(
            command_of(&["token", "revoke", "id"]),
            ParsedCommand::TokenRevoke(_)
        ));
        let ParsedCommand::Audit(parsed) = command_of(&["audit"]) else {
            panic!()
        };
        assert!(parsed.string("limit").is_none());
        let ParsedCommand::ResetPassword(parsed) = command_of(&["admin", "reset-password"]) else {
            panic!()
        };
        assert!(!parsed.boolean("password-stdin"));
        let ParsedCommand::Mcp(parsed) = command_of(&["mcp"]) else {
            panic!()
        };
        assert!(!parsed.boolean("write"));
    }

    #[test]
    fn equals_forms_and_value_consumption_match_the_reference() {
        let ParsedCommand::ConnAdd(parsed) =
            command_of(&["conn", "add", "url", "--name=Shop", "--read-only"])
        else {
            panic!()
        };
        assert_eq!(parsed.string("name"), Some("Shop"));
        // A boolean flag with `=value` is rejected before the body is sent.
        assert_eq!(
            failure(&["conn", "add", "url", "--read-only=true"]),
            "--read-only does not take a value."
        );
        // A value flag consumes the next token even when it looks like a flag.
        let ParsedCommand::ConnAdd(parsed) =
            command_of(&["conn", "add", "url", "--name", "--json"])
        else {
            panic!()
        };
        assert_eq!(parsed.string("name"), Some("--json"));
        assert!(!parsed.boolean("json"));
        let ParsedCommand::ConnAdd(parsed) = command_of(&["conn", "add", "url", "--name="]) else {
            panic!()
        };
        assert_eq!(parsed.string("name"), Some(""));
    }

    #[test]
    fn only_help_has_a_short_alias() {
        assert!(matches!(parse(&["-h"]), Outcome::Help));
        for short in ["-j", "-y", "-x"] {
            assert_eq!(
                failure(&["status", short]),
                format!("Unknown option: {short}")
            );
        }
    }
}
