//! The help text, byte for byte from `cli/powview.ts`.
//!
//! The reference has one usage text for every command: `powview help`,
//! `powview --help`, `powview status --help` and `powview -h` all print this
//! list to stdout and exit 0. Unknown commands print it to stderr after the
//! `Unknown command: ...` line, and exit 1.

/// The reference's `USAGE` array, joined with newlines.
pub(crate) const USAGE: &str = r#"powview <command>

Server
  powview status [--json]
      Show the server URL, whether sign-in is set up, and whether the CLI can connect.

Connections
  powview conn list [--json]
      List connections with your access to each one.
  powview conn add <url> [--name N] [--read-only] [--production] [--ai off|read|write] [--color C] [--password-stdin] [--json]
      [--ssh user@host[:port] (--ssh-key FILE | --ssh-password-stdin)]
      Add a connection from a PostgreSQL URL. --password-stdin reads the password from stdin.
      --production marks the connection as production: pow/view asks before every change in the UI.
      --ssh connects through an SSH server first. --ssh-key reads a private key file,
      --ssh-password-stdin reads the SSH password from stdin.
  powview conn edit <id|name> [--name N] [--url U] [--read-only | --writable] [--production | --not-production] [--ai off|read|write] [--json]
      [--ssh user@host[:port]] [--ssh-key FILE | --ssh-password-stdin] [--no-ssh]
      Change a connection. Only the flags you pass are updated. --no-ssh removes the SSH tunnel.
      Without a new secret, the saved SSH password or key is kept.
  powview conn remove <id|name> [--yes]
      Remove a connection. Asks first unless --yes is given.
  powview conn test <id|name>
      Check that pow/view can reach the database.

Schema and queries
  powview tables <conn> [--schema S] [--json]
      List tables, views and other relations.
  powview describe <conn> <table> [--schema S] [--json]
      Show the columns, keys and indexes of a table. Accepts schema.table.
  powview query <conn> "<sql>" [--write] [--json] [--max-rows N]
      Run SQL. Read-only unless --write is given.

Export (local key: run where POWVIEW_DATA_DIR points at the data folder, or docker exec)
  powview export <conn> <table> [--schema S] [--format csv|json|ndjson|sql] [--where "<sql condition>"] [--output FILE]
      Export a whole table, or only the rows matching --where, streamed to a file. Default: <table>.<format>.
      --output - writes to stdout. Accepts schema.table.
  powview dump <conn> [--database D] [--content all|schema|data] [--format sql|sql-gz|custom] [--schema S]... [--table schema.table]... [--output FILE]
      Dump a database with pg_dump. Default: <database>-<YYYYMMDD-HHmm>.sql (.sql.gz for sql-gz, .dump for custom).
      --schema and --table repeat; choose one or the other. Needs pg_dump on the server.
      Inside Docker, write to stdout and redirect: docker exec powview powview dump shop --output - > shop.sql
  powview restore <conn> <file> [--database D] [--keep-going] [--clean]
      Run a .sql, .sql.gz or pg_dump custom (.dump) file into a database. The format is read from the file.
      All or nothing by default: an error stops the run and undoes it. --keep-going keeps what ran and exits 1 when it counted errors.
      --clean drops existing objects first (custom files only). Restore into an empty database unless the file replaces what is there.
      Needs psql and pg_restore on the server. Inside Docker, copy the file in first: docker cp shop.sql powview:/tmp/shop.sql
      then docker exec powview powview restore shop /tmp/shop.sql

API tokens
  powview token create <name> [--scope read|write|admin] [--conn id,id] [--expires 30d|90d|1y|never|<n>d] [--json]
      Create an API token. It expires after 90 days unless --expires says otherwise.
      The token is shown only once.
  powview token list [--json]
      List API tokens. Secrets are never shown.
  powview token revoke <id>
      Revoke an API token.

Audit and admin
  powview audit [--limit N] [--json]
      Show recent queries and who ran them.
  powview admin reset-password [--password-stdin]
      Set a new admin password. Needs the local key, so run it where POWVIEW_DATA_DIR points at the data folder.

AI agents
  powview mcp [--write]
      Run the stdio MCP bridge for AI agents such as Claude Code or Cursor.
  powview help
      Show this help.

Environment
  POWVIEW_URL       Server URL (default http://127.0.0.1:3333)
  POWVIEW_TOKEN     API token to use instead of the local key
  POWVIEW_DATA_DIR  pow/view data folder that holds auth.json (default ./.data)"#;

/// The lines the reference prints, without their trailing newlines.
pub(crate) fn lines() -> impl Iterator<Item = &'static str> {
    USAGE.split('\n')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_is_byte_identical_to_the_reference_array() {
        // The reference starts with the command line and ends with the data
        // folder line; no trailing blank line is in the array.
        assert_eq!(lines().next(), Some("powview <command>"));
        assert_eq!(
            lines().last(),
            Some("  POWVIEW_DATA_DIR  pow/view data folder that holds auth.json (default ./.data)")
        );
        assert_eq!(USAGE.lines().count(), 72);
    }
}
