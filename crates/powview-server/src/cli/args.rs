//! The client command tree, declared with clap's derive macros.
//!
//! Every command, flag, positional argument and value is declared here. clap
//! parses, validates, reports usage errors (exit 2) and prints the help text
//! from the doc comments. The handlers in the sibling modules receive the
//! struct for their command. The value parsers at the bottom of the file turn
//! the text of `--ssh`, `--expires`, `--table` and similar flags into typed
//! values.

use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};
use powview_core::connections::types::{CONNECTION_COLORS, ConnectionColor};

use crate::http::values::{NameProblem, Reference};
use crate::routes::v1::audit::LIMIT_MAX;

/// Commands that talk to a running pow/view server over HTTP.
#[derive(Debug, Subcommand)]
pub enum ClientCommand {
    /// Show the server URL, whether sign-in is set up, and whether the CLI can connect.
    Status(StatusArgs),
    /// Manage connections.
    #[command(subcommand)]
    Conn(ConnCommand),
    /// List tables, views and other relations.
    Tables(TablesArgs),
    /// Show the columns, keys and indexes of a table. Accepts schema.table.
    Describe(DescribeArgs),
    /// Run SQL. Read-only unless --write is given.
    Query(QueryArgs),
    /// Export a table to a file, or to stdout.
    ///
    /// Exports the whole table, or only the rows matching --where, streamed to a
    /// file. The default file is <table>.<format>. --output - writes to stdout.
    /// Accepts schema.table. Needs the local key: run where POWVIEW_DATA_DIR
    /// points at the data folder, or inside Docker with docker exec.
    Export(ExportArgs),
    /// Dump a database with pg_dump.
    ///
    /// The default file is <database>-<YYYYMMDD-HHmm>.sql, .sql.gz for sql-gz or
    /// .dump for custom. --schema and --table repeat; choose one or the other.
    /// Needs the local key (see export) and pg_dump on the server. Inside Docker,
    /// write to stdout and redirect: docker exec powview powview dump shop --output - > shop.sql
    Dump(DumpArgs),
    /// Restore a backup file into a database.
    ///
    /// Runs a .sql, .sql.gz or pg_dump custom (.dump) file. The format is read
    /// from the file. All or nothing by default: an error stops the run and undoes
    /// it. --keep-going keeps what ran and exits 1 when it counted errors. --clean
    /// drops existing objects first (custom files only). Needs the local key (see
    /// export), psql and pg_restore on the server. Inside Docker, copy the file in
    /// first: docker cp shop.sql powview:/tmp/shop.sql, then docker exec powview
    /// powview restore shop /tmp/shop.sql
    Restore(RestoreArgs),
    /// Manage API tokens.
    #[command(subcommand)]
    Token(TokenCommand),
    /// Show recent queries and who ran them.
    Audit(AuditArgs),
    /// Admin commands.
    #[command(subcommand)]
    Admin(AdminCommand),
    /// Run the stdio MCP bridge for AI agents such as Claude Code or Cursor.
    Mcp(McpArgs),
}

/// Arguments of `status`.
#[derive(Debug, Args)]
pub struct StatusArgs {
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

/// Connection commands.
#[derive(Debug, Subcommand)]
pub enum ConnCommand {
    /// List connections with your access to each one.
    List(ConnListArgs),
    /// Add a connection from a PostgreSQL URL.
    ///
    /// --production marks the connection as production: pow/view asks before every
    /// change in the UI. --ssh connects through an SSH server first; --ssh-key reads
    /// a private key file, and --ssh-password-stdin reads the SSH password from stdin.
    Add(ConnAddArgs),
    /// Change a connection.
    ///
    /// Only the flags you pass are updated. --no-ssh removes the SSH tunnel. Without
    /// a new secret, the saved SSH password or key is kept.
    Edit(ConnEditArgs),
    /// Remove a connection. Asks first unless --yes is given.
    Remove(ConnRemoveArgs),
    /// Check that pow/view can reach the database.
    Test(ConnTestArgs),
}

/// Arguments of `conn list`.
#[derive(Debug, Args)]
pub struct ConnListArgs {
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

/// Arguments of `conn add`.
#[derive(Debug, Args)]
pub struct ConnAddArgs {
    /// PostgreSQL URL, for example postgresql://app:secret@db:5432/shop.
    pub url: String,
    /// Name shown in the UI and in lists.
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,
    /// Make the connection read-only.
    #[arg(long)]
    pub read_only: bool,
    /// Mark the connection as production.
    #[arg(long)]
    pub production: bool,
    /// What AI agents may do on this connection.
    #[arg(long, value_name = "MODE")]
    pub ai: Option<AiAccess>,
    /// Color of the connection in the UI.
    #[arg(long, value_name = "COLOR", value_parser = parse_color)]
    pub color: Option<ConnectionColor>,
    /// Read the database password from stdin.
    #[arg(long, conflicts_with = "ssh_password_stdin")]
    pub password_stdin: bool,
    /// Connect through this SSH server first, as user@host[:port].
    #[arg(long, value_name = "USER@HOST[:PORT]", value_parser = parse_ssh_target, requires = "ssh_secret")]
    pub ssh: Option<SshTarget>,
    /// Private key file for the SSH login. The file is read on the machine that runs the CLI.
    #[arg(long, value_name = "FILE", requires = "ssh", group = "ssh_secret")]
    pub ssh_key: Option<PathBuf>,
    /// Read the SSH password from stdin.
    #[arg(long, requires = "ssh", group = "ssh_secret")]
    pub ssh_password_stdin: bool,
    /// Print the new connection as JSON.
    #[arg(long)]
    pub json: bool,
}

/// Arguments of `conn edit`.
#[derive(Debug, Args)]
pub struct ConnEditArgs {
    /// Connection id, or its name when the name is unique.
    #[arg(value_name = "ID|NAME")]
    pub conn: String,
    /// New name.
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,
    /// New PostgreSQL URL.
    #[arg(long, value_name = "URL")]
    pub url: Option<String>,
    /// Make the connection read-only.
    #[arg(long, conflicts_with = "writable")]
    pub read_only: bool,
    /// Allow writes again.
    #[arg(long)]
    pub writable: bool,
    /// Mark the connection as production.
    #[arg(long, conflicts_with = "not_production")]
    pub production: bool,
    /// Remove the production mark.
    #[arg(long)]
    pub not_production: bool,
    /// What AI agents may do on this connection.
    #[arg(long, value_name = "MODE")]
    pub ai: Option<AiAccess>,
    /// SSH server to connect through, as user@host[:port].
    #[arg(
        long,
        value_name = "USER@HOST[:PORT]",
        value_parser = parse_ssh_target,
    )]
    pub ssh: Option<SshTarget>,
    /// Private key file for the SSH login. The file is read on the machine that runs the CLI.
    #[arg(long, value_name = "FILE", group = "ssh_secret")]
    pub ssh_key: Option<PathBuf>,
    /// Read the SSH password from stdin.
    #[arg(long, group = "ssh_secret")]
    pub ssh_password_stdin: bool,
    /// Remove the SSH tunnel.
    #[arg(long, conflicts_with_all = ["ssh", "ssh_key", "ssh_password_stdin"])]
    pub no_ssh: bool,
    /// Print the updated connection as JSON.
    #[arg(long)]
    pub json: bool,
}

/// Arguments of `conn remove`.
#[derive(Debug, Args)]
pub struct ConnRemoveArgs {
    /// Connection id, or its name when the name is unique.
    #[arg(value_name = "ID|NAME")]
    pub conn: String,
    /// Remove without asking. Required when there is no terminal to ask on.
    #[arg(long)]
    pub yes: bool,
}

/// Arguments of `conn test`.
#[derive(Debug, Args)]
pub struct ConnTestArgs {
    /// Connection id, or its name when the name is unique.
    #[arg(value_name = "ID|NAME")]
    pub conn: String,
}

/// Arguments of `tables`.
#[derive(Debug, Args)]
pub struct TablesArgs {
    /// Connection id, or its name when the name is unique.
    #[arg(value_name = "CONN")]
    pub conn: String,
    /// List only this schema.
    #[arg(long, value_name = "SCHEMA")]
    pub schema: Option<String>,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

/// Arguments of `describe`.
#[derive(Debug, Args)]
pub struct DescribeArgs {
    /// Connection id, or its name when the name is unique.
    #[arg(value_name = "CONN")]
    pub conn: String,
    /// Table name. Accepts schema.table.
    #[arg(value_name = "TABLE")]
    pub table: String,
    /// Schema of the table, when TABLE has no schema prefix.
    #[arg(long, value_name = "SCHEMA")]
    pub schema: Option<String>,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

/// Arguments of `query`.
#[derive(Debug, Args)]
pub struct QueryArgs {
    /// Connection id, or its name when the name is unique.
    #[arg(value_name = "CONN")]
    pub(crate) conn: Reference,
    /// The SQL to run.
    #[arg(value_name = "SQL")]
    pub sql: String,
    /// Allow the statement to change data. Without it the query is read-only.
    #[arg(long)]
    pub write: bool,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
    /// Return at most this many rows.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u64).range(1..))]
    pub max_rows: Option<u64>,
}

/// Arguments of `export`.
#[derive(Debug, Args)]
pub struct ExportArgs {
    /// Connection id, or its name when the name is unique.
    #[arg(value_name = "CONN")]
    pub conn: String,
    /// Table name. Accepts schema.table.
    #[arg(value_name = "TABLE")]
    pub table: String,
    /// Schema of the table, when TABLE has no schema prefix.
    #[arg(long, value_name = "SCHEMA")]
    pub schema: Option<String>,
    /// File format of the export.
    #[arg(long, value_enum, default_value_t = ExportFormat::Csv)]
    pub format: ExportFormat,
    /// Export only the rows that match this SQL condition.
    #[arg(long = "where", value_name = "SQL CONDITION")]
    pub where_clause: Option<String>,
    /// File to write. The default is <table>.<format>. Use - for stdout.
    #[arg(long, value_name = "FILE")]
    pub output: Option<String>,
}

/// Arguments of `dump`.
#[derive(Debug, Args)]
pub struct DumpArgs {
    /// Connection id, or its name when the name is unique.
    #[arg(value_name = "CONN")]
    pub conn: String,
    /// Database to dump. Default: the database of the connection.
    #[arg(long, value_name = "DATABASE")]
    pub database: Option<String>,
    /// What to include in the dump.
    #[arg(long, value_enum, default_value_t = DumpContent::All)]
    pub content: DumpContent,
    /// File format of the dump.
    #[arg(long, value_enum, default_value_t = DumpFormat::Sql)]
    pub format: DumpFormat,
    /// Dump only this schema. Repeat for more schemas.
    #[arg(long, value_name = "SCHEMA", conflicts_with = "table")]
    pub schema: Vec<String>,
    /// Dump only this table, as schema.table. Repeat for more tables.
    #[arg(
        long,
        value_name = "SCHEMA.TABLE",
        value_parser = parse_table_name,
        conflicts_with = "schema"
    )]
    pub table: Vec<TableName>,
    /// File to write. The default is <database>-<YYYYMMDD-HHmm>. Use - for stdout.
    #[arg(long, value_name = "FILE")]
    pub output: Option<String>,
}

/// Arguments of `restore`.
#[derive(Debug, Args)]
pub struct RestoreArgs {
    /// Connection id, or its name when the name is unique.
    #[arg(value_name = "CONN")]
    pub conn: String,
    /// Backup file: .sql, .sql.gz or pg_dump custom (.dump).
    #[arg(value_name = "FILE")]
    pub file: PathBuf,
    /// Database to restore into. Default: the database of the connection.
    #[arg(long, value_name = "DATABASE")]
    pub database: Option<String>,
    /// Keep going after an error instead of undoing the whole run.
    #[arg(long)]
    pub keep_going: bool,
    /// Drop existing objects first. Custom (.dump) files only.
    #[arg(long)]
    pub clean: bool,
}

/// API token commands.
#[derive(Debug, Subcommand)]
pub enum TokenCommand {
    /// Create an API token. It is shown only once.
    ///
    /// The token expires after 90 days unless --expires says otherwise.
    Create(TokenCreateArgs),
    /// List API tokens. Secrets are never shown.
    List(TokenListArgs),
    /// Revoke an API token.
    Revoke(TokenRevokeArgs),
}

/// Arguments of `token create`.
#[derive(Debug, Args)]
pub struct TokenCreateArgs {
    /// Name of the token.
    #[arg(value_name = "NAME")]
    pub name: String,
    /// What the token may do.
    #[arg(long, value_enum)]
    pub scope: Option<TokenScope>,
    /// Connections the token may use, as ids or names separated by commas.
    #[arg(long, value_name = "ID,ID", value_delimiter = ',', value_parser = list_item)]
    pub(crate) conn: Vec<Reference>,
    /// How long the token lasts: 30d, 90d, 1y, never, or a number of days from 1d to 3650d.
    #[arg(long, value_name = "EXPIRY", value_parser = parse_expires)]
    pub expires: Option<Expiry>,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

/// Arguments of `token list`.
#[derive(Debug, Args)]
pub struct TokenListArgs {
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

/// Arguments of `token revoke`.
#[derive(Debug, Args)]
pub struct TokenRevokeArgs {
    /// Id of the token to revoke.
    #[arg(value_name = "ID")]
    pub id: String,
}

/// Arguments of `audit`.
#[derive(Debug, Args)]
pub struct AuditArgs {
    /// Number of entries to show, from 1 to 1000.
    #[arg(long, value_name = "N", default_value_t = 20, value_parser = clap::value_parser!(u16).range(1..=i64::from(LIMIT_MAX)))]
    pub limit: u16,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

/// Admin commands.
#[derive(Debug, Subcommand)]
pub enum AdminCommand {
    /// Set a new admin password.
    ///
    /// Needs the local key, so run it where POWVIEW_DATA_DIR points at the data
    /// folder. Existing sign-ins are signed out.
    ResetPassword(ResetPasswordArgs),
}

/// Arguments of `admin reset-password`.
#[derive(Debug, Args)]
pub struct ResetPasswordArgs {
    /// Read the new password from stdin instead of prompting for it.
    #[arg(long)]
    pub password_stdin: bool,
}

/// Arguments of `mcp`.
#[derive(Debug, Args)]
pub struct McpArgs {
    /// Let the agent write. Without it the agent can only read.
    #[arg(long)]
    pub write: bool,
}

/// AI agent access to a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AiAccess {
    /// AI agents cannot use the connection.
    Off,
    /// AI agents may read.
    Read,
    /// AI agents may read and write.
    Write,
}

/// Format of `export`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ExportFormat {
    /// Comma-separated values.
    Csv,
    /// One JSON array of objects.
    Json,
    /// One JSON object per line.
    Ndjson,
    /// SQL INSERT statements.
    Sql,
}

/// What `dump` includes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum DumpContent {
    /// Schema and data.
    All,
    /// Schema only.
    Schema,
    /// Data only.
    Data,
}

/// File format of `dump`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum DumpFormat {
    /// Plain SQL text.
    Sql,
    /// Gzip-compressed SQL text.
    SqlGz,
    /// pg_dump custom format.
    Custom,
}

/// What an API token may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TokenScope {
    /// Read data.
    Read,
    /// Read and write data.
    Write,
    /// Everything, including admin actions.
    Admin,
}

/// How long an API token lasts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expiry {
    /// The token never expires.
    Never,
    /// The token expires after this many days.
    Days(u16),
}

/// An SSH server, from `user@host[:port]`. The port defaults to 22.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshTarget {
    /// Login name on the SSH server.
    pub user: String,
    /// Host name or IP address, an IPv6 address without the brackets it was written in.
    pub host: String,
    /// TCP port of the SSH server.
    pub port: u16,
}

/// A table in `schema.table` form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableName {
    /// Schema name.
    pub schema: String,
    /// Table name.
    pub name: String,
}

impl TableName {
    /// The schema and table a command names. A `--schema` flag gives the
    /// schema and the whole argument is the table name. Without the flag, the
    /// first dot separates the two, and the schema is `public` when there is
    /// no dot.
    pub(crate) fn from_argument(argument: &str, schema_flag: Option<&str>) -> Self {
        if let Some(schema) = schema_flag {
            return Self {
                schema: schema.to_owned(),
                name: argument.to_owned(),
            };
        }
        match argument.split_once('.') {
            Some((schema, name)) => Self {
                schema: schema.to_owned(),
                name: name.to_owned(),
            },
            None => Self {
                schema: "public".to_owned(),
                name: argument.to_owned(),
            },
        }
    }
}

/// Parses `--expires`: `never`, `1y` (365 days) or `<n>d` with n from 1 to 3650.
fn parse_expires(raw: &str) -> Result<Expiry, String> {
    const INVALID: &str = "takes 30d, 90d, 1y, never, or a number of days from 1d to 3650d.";
    let value = raw.trim().to_lowercase();
    if value == "never" {
        return Ok(Expiry::Never);
    }
    if value == "1y" {
        return Ok(Expiry::Days(365));
    }
    let days = value
        .strip_suffix('d')
        .filter(|days| !days.is_empty() && days.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|days| days.parse::<u16>().ok());
    match days {
        Some(days) if (1..=3650).contains(&days) => Ok(Expiry::Days(days)),
        _ => Err(INVALID.to_owned()),
    }
}

/// Parses `--ssh`: `user@host` or `user@host:port`; IPv6 hosts go in brackets.
fn parse_ssh_target(value: &str) -> Result<SshTarget, String> {
    const INVALID: &str =
        "must be user@host or user@host:port, for example deploy@bastion.example.com:2222.";
    let Some(at) = value.find('@') else {
        return Err(INVALID.to_owned());
    };
    let user = &value[..at];
    let rest = &value[at + 1..];
    if user.is_empty() || user.chars().any(char::is_whitespace) {
        return Err(INVALID.to_owned());
    }
    let (host, port_text) = if let Some(bracketed) = rest.strip_prefix('[') {
        let Some(end) = bracketed.find(']') else {
            return Err(INVALID.to_owned());
        };
        let host = &bracketed[..end];
        let after = &bracketed[end + 1..];
        if host.is_empty() || host.chars().any(|ch| ch == ']' || ch.is_whitespace()) {
            return Err(INVALID.to_owned());
        }
        let port = if after.is_empty() {
            None
        } else if let Some(port) = after.strip_prefix(':') {
            Some(port)
        } else {
            return Err(INVALID.to_owned());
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
            return Err(INVALID.to_owned());
        }
        (host.to_owned(), port)
    };

    let port = match port_text {
        None => 22,
        Some(text) => {
            if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(INVALID.to_owned());
            }
            text.parse::<u16>()
                .ok()
                .filter(|port| *port >= 1)
                .ok_or_else(|| "The SSH port must be between 1 and 65535.".to_owned())?
        }
    };
    Ok(SshTarget {
        user: user.to_owned(),
        host,
        port,
    })
}

/// Parses `--table`: `schema.table`; the first dot separates the two names.
fn parse_table_name(value: &str) -> Result<TableName, String> {
    let invalid = || format!("takes schema.table (got \"{value}\").");
    let Some((schema, name)) = value.split_once('.') else {
        return Err(invalid());
    };
    if schema.is_empty() || name.is_empty() {
        return Err(invalid());
    }
    Ok(TableName {
        schema: schema.to_owned(),
        name: name.to_owned(),
    })
}

/// Parses one connection of `--conn`. White space around it belongs to the list, not to the name.
fn list_item(value: &str) -> Result<Reference, NameProblem> {
    value.trim().parse()
}

/// Parses `--color`: one of the color names the server accepts.
fn parse_color(value: &str) -> Result<ConnectionColor, String> {
    CONNECTION_COLORS
        .into_iter()
        .find(|color| color.as_str() == value)
        .ok_or_else(|| {
            let names: Vec<&str> = CONNECTION_COLORS
                .iter()
                .map(|color| color.as_str())
                .collect();
            format!("takes one of {} (got \"{value}\").", names.join(", "))
        })
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory, Parser};

    use super::*;
    use crate::cli::{Cli, ClientCommand, Command};

    /// Parses argv (the program name is added here) with clap's own parser.
    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("powview").chain(args.iter().copied()))
    }

    /// The error kind clap reports for argv; panics when argv parses.
    fn kind(args: &[&str]) -> clap::error::ErrorKind {
        match parse(args) {
            Ok(_) => panic!("expected {args:?} to be rejected"),
            Err(error) => error.kind(),
        }
    }

    /// The client command of argv; panics for `serve` or a rejected line.
    fn client(args: &[&str]) -> ClientCommand {
        match parse(args)
            .unwrap_or_else(|error| panic!("{args:?}: {error}"))
            .command
        {
            Command::Client(command) => command,
            Command::Serve(_) => panic!("expected a client command for {args:?}"),
        }
    }

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn every_command_parses_with_its_flags() {
        let cases: &[&[&str]] = &[
            &["status"],
            &["status", "--json"],
            &["conn", "list", "--json"],
            &["conn", "add", "postgresql://u:p@h/db"],
            &[
                "conn",
                "add",
                "url",
                "--name",
                "Shop",
                "--read-only",
                "--production",
                "--ai",
                "read",
                "--color",
                "blue",
                "--password-stdin",
                "--json",
            ],
            &[
                "conn",
                "add",
                "url",
                "--ssh",
                "u@h:22",
                "--ssh-key",
                "key.pem",
            ],
            &["conn", "add", "url", "--ssh", "u@h", "--ssh-password-stdin"],
            &[
                "conn",
                "edit",
                "ref",
                "--name",
                "x",
                "--url",
                "u",
                "--writable",
            ],
            &[
                "conn",
                "edit",
                "ref",
                "--not-production",
                "--ai",
                "off",
                "--json",
            ],
            &["conn", "edit", "ref", "--ssh-key", "key.pem"],
            &["conn", "edit", "ref", "--no-ssh"],
            &["conn", "remove", "ref", "--yes"],
            &["conn", "test", "ref"],
            &["tables", "c", "--schema", "s", "--json"],
            &["describe", "c", "s.t", "--json"],
            &[
                "query",
                "c",
                "select 1",
                "--write",
                "--max-rows",
                "5",
                "--json",
            ],
            &[
                "export", "c", "t", "--format", "ndjson", "--where", "a = 1", "--output", "-",
            ],
            &[
                "dump",
                "c",
                "--database",
                "d",
                "--content",
                "data",
                "--format",
                "sql-gz",
            ],
            &[
                "dump", "c", "--schema", "a", "--schema", "b", "--output", "out.sql",
            ],
            &[
                "dump", "c", "--table", "s.t", "--table", "s.u", "--format", "custom",
            ],
            &[
                "restore",
                "c",
                "file.dump",
                "--database",
                "d",
                "--keep-going",
                "--clean",
            ],
            &[
                "token",
                "create",
                "n",
                "--scope",
                "admin",
                "--conn",
                "a,b",
                "--expires",
                "30d",
            ],
            &["token", "list", "--json"],
            &["token", "revoke", "id"],
            &["audit", "--limit", "3", "--json"],
            &["admin", "reset-password", "--password-stdin"],
            &["mcp", "--write"],
            &["serve", "--host", "0.0.0.0", "--port", "8080"],
        ];
        for case in cases {
            parse(case).unwrap_or_else(|error| panic!("{case:?} should parse: {error}"));
        }
    }

    #[test]
    fn flags_reach_the_command_structs() {
        let ClientCommand::Conn(ConnCommand::Add(args)) = client(&[
            "conn",
            "add",
            "url",
            "--name",
            "Shop",
            "--read-only",
            "--ai",
            "write",
        ]) else {
            panic!("expected conn add");
        };
        assert_eq!(args.url, "url");
        assert_eq!(args.name.as_deref(), Some("Shop"));
        assert!(args.read_only);
        assert_eq!(args.ai, Some(AiAccess::Write));
        assert!(!args.production);

        let ClientCommand::Dump(args) = client(&["dump", "c", "--table", "s.t"]) else {
            panic!("expected dump");
        };
        assert_eq!(
            args.table,
            [TableName {
                schema: "s".to_owned(),
                name: "t".to_owned()
            }]
        );
        assert_eq!(args.format, DumpFormat::Sql);
        assert_eq!(args.content, DumpContent::All);

        let ClientCommand::Query(args) = client(&["query", "c", "--", "--json"]) else {
            panic!("expected query");
        };
        assert_eq!(args.sql, "--json");
        assert!(!args.json);
    }

    #[test]
    fn defaults_match_the_documented_values() {
        let ClientCommand::Audit(args) = client(&["audit"]) else {
            panic!("expected audit");
        };
        assert_eq!(args.limit, 20);
        let ClientCommand::Export(args) = client(&["export", "c", "t"]) else {
            panic!("expected export");
        };
        assert_eq!(args.format, ExportFormat::Csv);
        let ClientCommand::Token(TokenCommand::Create(args)) = client(&["token", "create", "n"])
        else {
            panic!("expected token create");
        };
        assert_eq!(args.expires, None);
        assert_eq!(args.scope, None);
        assert!(args.conn.is_empty());
    }

    #[test]
    fn token_connections_are_a_list_separated_by_commas() {
        let ClientCommand::Token(TokenCommand::Create(args)) = client(&[
            "token",
            "create",
            "n",
            "--conn",
            "a, my shop",
            "--conn",
            "c",
        ]) else {
            panic!("expected token create");
        };
        let names: Vec<&str> = args.conn.iter().map(|name| &**name).collect();
        assert_eq!(names, ["a", "my shop", "c"]);
        for list in ["", "a,,b", "a,"] {
            assert_eq!(
                kind(&["token", "create", "n", "--conn", list]),
                clap::error::ErrorKind::ValueValidation,
                "{list:?}"
            );
        }
    }

    #[test]
    fn a_lone_dash_is_a_value() {
        let ClientCommand::Export(args) = client(&["export", "c", "t", "--output", "-"]) else {
            panic!("expected export");
        };
        assert_eq!(args.output.as_deref(), Some("-"));
    }

    #[test]
    fn help_and_version_are_clap_displays() {
        assert_eq!(kind(&["--help"]), clap::error::ErrorKind::DisplayHelp);
        assert_eq!(kind(&["-h"]), clap::error::ErrorKind::DisplayHelp);
        assert_eq!(
            kind(&["status", "--help"]),
            clap::error::ErrorKind::DisplayHelp
        );
        assert_eq!(kind(&["help"]), clap::error::ErrorKind::DisplayHelp);
        assert_eq!(kind(&["help", "conn"]), clap::error::ErrorKind::DisplayHelp);
        assert_eq!(kind(&["--version"]), clap::error::ErrorKind::DisplayVersion);
    }

    #[test]
    fn unknown_flags_and_commands_are_usage_errors() {
        assert_eq!(
            kind(&["status", "--bogus"]),
            clap::error::ErrorKind::UnknownArgument
        );
        assert_eq!(
            kind(&["status", "-x"]),
            clap::error::ErrorKind::UnknownArgument
        );
        assert_eq!(kind(&["bogus"]), clap::error::ErrorKind::InvalidSubcommand);
        assert_eq!(
            kind(&["conn", "bogus"]),
            clap::error::ErrorKind::InvalidSubcommand
        );
    }

    #[test]
    fn missing_values_and_positionals_are_usage_errors() {
        assert_eq!(
            kind(&["conn", "add"]),
            clap::error::ErrorKind::MissingRequiredArgument
        );
        assert_eq!(
            kind(&["conn", "add", "url", "--name"]),
            clap::error::ErrorKind::InvalidValue
        );
        assert_eq!(
            kind(&["query", "c"]),
            clap::error::ErrorKind::MissingRequiredArgument
        );
        assert_eq!(
            kind(&["status", "extra"]),
            clap::error::ErrorKind::UnknownArgument
        );
        assert_eq!(
            kind(&["status", "--json=1"]),
            clap::error::ErrorKind::TooManyValues
        );
    }

    #[test]
    fn conflicting_flags_are_rejected() {
        let conflicts: &[&[&str]] = &[
            &["conn", "edit", "r", "--read-only", "--writable"],
            &["conn", "edit", "r", "--writable", "--read-only"],
            &["conn", "edit", "r", "--production", "--not-production"],
            &["conn", "edit", "r", "--no-ssh", "--ssh", "u@h"],
            &["conn", "edit", "r", "--ssh", "u@h", "--no-ssh"],
            &["conn", "edit", "r", "--no-ssh", "--ssh-key", "k"],
            &["conn", "edit", "r", "--ssh-password-stdin", "--no-ssh"],
            &[
                "conn",
                "edit",
                "r",
                "--ssh-key",
                "k",
                "--ssh-password-stdin",
            ],
            &[
                "conn",
                "add",
                "u",
                "--password-stdin",
                "--ssh",
                "a@h",
                "--ssh-password-stdin",
            ],
            &[
                "conn",
                "add",
                "u",
                "--ssh",
                "a@h",
                "--ssh-key",
                "k",
                "--ssh-password-stdin",
            ],
            &["dump", "c", "--schema", "s", "--table", "s.t"],
            &["dump", "c", "--table", "s.t", "--schema", "s"],
        ];
        for case in conflicts {
            assert_eq!(
                kind(case),
                clap::error::ErrorKind::ArgumentConflict,
                "{case:?}"
            );
        }
    }

    #[test]
    fn ssh_secrets_need_an_ssh_target() {
        assert_eq!(
            kind(&["conn", "add", "u", "--ssh-key", "k"]),
            clap::error::ErrorKind::MissingRequiredArgument
        );
        assert_eq!(
            kind(&["conn", "add", "u", "--ssh-password-stdin"]),
            clap::error::ErrorKind::MissingRequiredArgument
        );
        assert_eq!(
            kind(&["conn", "add", "u", "--ssh", "a@h"]),
            clap::error::ErrorKind::MissingRequiredArgument
        );
    }

    #[test]
    fn whole_numbers_must_be_at_least_one() {
        assert_eq!(
            kind(&["audit", "--limit", "0"]),
            clap::error::ErrorKind::ValueValidation
        );
        assert_eq!(
            kind(&["audit", "--limit", "-1"]),
            clap::error::ErrorKind::UnknownArgument
        );
        assert_eq!(
            kind(&["audit", "--limit", "1.5"]),
            clap::error::ErrorKind::ValueValidation
        );
        assert_eq!(
            kind(&["audit", "--limit", "x"]),
            clap::error::ErrorKind::ValueValidation
        );
        assert_eq!(
            kind(&["query", "c", "s", "--max-rows", "0"]),
            clap::error::ErrorKind::ValueValidation
        );
        assert_eq!(
            kind(&["serve", "--port", "0"]),
            clap::error::ErrorKind::ValueValidation
        );
        assert_eq!(
            kind(&["serve", "--port", "65536"]),
            clap::error::ErrorKind::ValueValidation
        );
        // Surrounding spaces are not trimmed: clap parses the argument as written.
        assert_eq!(
            kind(&["audit", "--limit", " 2"]),
            clap::error::ErrorKind::ValueValidation
        );
        let ClientCommand::Audit(args) = client(&["audit", "--limit", "2"]) else {
            panic!("expected audit");
        };
        assert_eq!(args.limit, 2);
    }

    #[test]
    fn enumerated_values_are_checked_by_clap() {
        assert_eq!(
            kind(&["conn", "add", "u", "--ai", "maybe"]),
            clap::error::ErrorKind::InvalidValue
        );
        assert_eq!(
            kind(&["export", "c", "t", "--format", "xml"]),
            clap::error::ErrorKind::InvalidValue
        );
        assert_eq!(
            kind(&["dump", "c", "--format", "custom-gz"]),
            clap::error::ErrorKind::InvalidValue
        );
        assert_eq!(
            kind(&["dump", "c", "--content", "none"]),
            clap::error::ErrorKind::InvalidValue
        );
        assert_eq!(
            kind(&["token", "create", "n", "--scope", "root"]),
            clap::error::ErrorKind::InvalidValue
        );
    }

    #[test]
    fn value_parsers_report_their_messages() {
        assert_eq!(
            kind(&["token", "create", "n", "--expires", "3651d"]),
            clap::error::ErrorKind::ValueValidation
        );
        assert_eq!(
            kind(&["conn", "edit", "r", "--ssh", "u@h:0"]),
            clap::error::ErrorKind::ValueValidation
        );
    }

    #[test]
    fn expires_accepts_never_years_and_day_counts() {
        assert_eq!(parse_expires("never"), Ok(Expiry::Never));
        assert_eq!(parse_expires("1y"), Ok(Expiry::Days(365)));
        assert_eq!(parse_expires(" 1Y "), Ok(Expiry::Days(365)));
        assert_eq!(parse_expires("30d"), Ok(Expiry::Days(30)));
        assert_eq!(parse_expires("3650d"), Ok(Expiry::Days(3650)));
        for bad in ["0d", "3651d", "1w", "", "d", "-1d", "1.5d"] {
            assert_eq!(
                parse_expires(bad).unwrap_err(),
                "takes 30d, 90d, 1y, never, or a number of days from 1d to 3650d."
            );
        }
    }

    #[test]
    fn ssh_targets_parse_user_host_and_port() {
        assert_eq!(
            parse_ssh_target("deploy@bastion.example.com:2222").unwrap(),
            SshTarget {
                user: "deploy".to_owned(),
                host: "bastion.example.com".to_owned(),
                port: 2222
            }
        );
        assert_eq!(
            parse_ssh_target("u@[::1]").unwrap(),
            SshTarget {
                user: "u".to_owned(),
                host: "::1".to_owned(),
                port: 22
            }
        );
        assert_eq!(
            parse_ssh_target("u@[2001:db8::1]:2200").unwrap(),
            SshTarget {
                user: "u".to_owned(),
                host: "2001:db8::1".to_owned(),
                port: 2200
            }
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
        assert_eq!(
            parse_ssh_target("u@h:0").unwrap_err(),
            "The SSH port must be between 1 and 65535."
        );
    }

    #[test]
    fn audit_limit_stops_at_the_server_maximum() {
        assert_eq!(
            kind(&["audit", "--limit", "1001"]),
            clap::error::ErrorKind::ValueValidation
        );
        let ClientCommand::Audit(args) = client(&["audit", "--limit", "1000"]) else {
            panic!("expected audit");
        };
        assert_eq!(args.limit, 1000);
    }

    #[test]
    fn table_names_use_the_first_dot() {
        assert_eq!(
            parse_table_name("analytics.page_views").unwrap(),
            TableName {
                schema: "analytics".to_owned(),
                name: "page_views".to_owned()
            }
        );
        assert_eq!(
            parse_table_name("a.b.c").unwrap(),
            TableName {
                schema: "a".to_owned(),
                name: "b.c".to_owned()
            }
        );
        for bad in ["", "table", ".name", "schema."] {
            assert!(parse_table_name(bad).is_err(), "{bad}");
        }
        assert_eq!(
            parse_table_name("a,b.c").unwrap(),
            TableName {
                schema: "a,b".to_owned(),
                name: "c".to_owned()
            }
        );
    }

    #[test]
    fn table_argument_splits_at_the_first_dot_unless_a_schema_is_given() {
        assert_eq!(
            TableName::from_argument("a.b.c", None),
            TableName {
                schema: "a".to_owned(),
                name: "b.c".to_owned()
            }
        );
        assert_eq!(
            TableName::from_argument("plain", None),
            TableName {
                schema: "public".to_owned(),
                name: "plain".to_owned()
            }
        );
        assert_eq!(
            TableName::from_argument("a.b", Some("s")),
            TableName {
                schema: "s".to_owned(),
                name: "a.b".to_owned()
            }
        );
    }

    #[test]
    fn colors_are_checked_by_the_value_parser() {
        assert_eq!(parse_color("blue"), Ok(ConnectionColor::Blue));
        assert_eq!(
            parse_color("pink").unwrap_err(),
            "takes one of neutral, blue, emerald, amber, rose, violet, cyan, orange (got \"pink\")."
        );
    }

    #[test]
    fn names_with_a_comma_are_kept_whole() {
        let Ok(Cli {
            command: Command::Client(ClientCommand::Dump(args)),
        }) = parse(&["dump", "c", "--schema", "a,b"])
        else {
            panic!("dump with a comma in --schema should parse");
        };
        assert_eq!(args.schema, vec!["a,b".to_owned()]);
    }
}
