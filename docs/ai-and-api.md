# AI and API

How to connect AI agents over MCP, create and revoke API tokens, use the REST API, and run the `powview` CLI.

The access rules, field details, and error codes are in [access-spec.md](access-spec.md), the contributor reference.

## AI agents over MCP

AI agents (such as Claude Code, Cursor, and Claude Desktop) never see database passwords. An agent names a connection, and pow/view runs the query with the saved credentials.

Access is limited by default. A new connection has AI access `read`, so agents can only read. Set **AI and API access** for each connection to `off`, `read`, or `write`. Use the connection dialog, or `powview conn edit --ai`.

A write runs only when all four of these are true:

1. the token's scope is `write` or `admin`,
2. the token is allowed to use this connection,
3. the connection's AI access is `write`,
4. the connection is not read-only.

The agent must also pass `write: true` to `run_query` for each write. Without it, the query runs read-only. `test_change` needs the same four, although it keeps nothing.

Set up Claude Code over HTTP, with a token:

```bash
claude mcp add --transport http powview http://127.0.0.1:3333/mcp --header "Authorization: Bearer <token>"
```

Set up Claude Code through the container. No token is needed, because it uses the local key inside Docker:

```bash
claude mcp add powview -- docker exec -i powview powview mcp
```

Add `--write` at the end to allow writes (`... powview mcp --write`). This only opens write access at the agent level. The connection must still have AI access `write`.

For Cursor or Claude Desktop, add this to the MCP config file. Over HTTP:

```json
{
  "mcpServers": {
    "powview": {
      "url": "http://127.0.0.1:3333/mcp",
      "headers": { "Authorization": "Bearer <token>" }
    }
  }
}
```

Through the container:

```json
{
  "mcpServers": {
    "powview": {
      "command": "docker",
      "args": ["exec", "-i", "powview", "powview", "mcp"]
    }
  }
}
```

pow/view speaks the MCP version 2026-07-28 and the older ones back to 2024-11-05, so current and older clients work.

### Tools

| Tool                 | What it does                                                                                                                                                        |
| -------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `list_connections`   | Lists the connections the agent may use, and its access to each: read or write.                                                                                     |
| `list_databases`     | Lists the databases on the server of a connection, with their sizes.                                                                                                |
| `list_tables`        | Lists tables and views by schema, with estimated row counts and comments.                                                                                           |
| `search_objects`     | Finds tables, views, columns, functions, types and other objects by a part of their name.                                                                           |
| `describe_object`    | Describes one table, view, function, type, sequence or index. A table shows its columns, indexes, checks, triggers, and foreign keys both ways.                     |
| `schema_relations`   | Lists every foreign key of a schema or a database, and what a delete does.                                                                                          |
| `run_query`          | Runs SQL, or a saved query by its name. Read-only, unless `write: true` is set and write access is allowed.                                                         |
| `explain`            | Shows the plan of a query, or of a `query_id` from `top_queries`. `analyze` runs and measures it. `try_index` shows the plan with an index that does not exist yet. |
| `test_change`        | Tries changes to data or structure and always undoes them. Shows the rows, errors, time, locks, and the tables that would be rewritten. Needs write access.         |
| `list_saved_queries` | Lists the queries that people saved in pow/view.                                                                                                                    |
| `run_saved_checks`   | Runs the saved queries that are marked as a check, and shows the ones that found something.                                                                         |
| `profile_table`      | Summarizes the contents of a table: NULLs, distinct values, ranges.                                                                                                 |
| `check_data`         | Looks for wrong data: near duplicates, rows that point to nothing, odd amounts, misspelled values, and unusual days.                                                |
| `compare_data`       | Compares the rows of one table between two connections or databases.                                                                                                |
| `compare_schemas`    | Compares the structure of two databases or schemas.                                                                                                                 |
| `database_health`    | Finds missing and duplicate indexes, tables without a primary key, sequences that run out, overdue vacuum, and tables that are read in full.                        |
| `list_activity`      | Shows running queries, open transactions, and which session blocks which.                                                                                           |
| `top_queries`        | Shows the statements that cost the most time.                                                                                                                       |
| `compare_baseline`   | Saves the query statistics of now, and later shows which queries became slower or faster.                                                                           |

Answers are plain text of a limited size, 6,000 characters by default. The first line says what is shown and what was left out. The agent can ask for up to 16,000 characters with `max_chars`.

Some tools need an extension in the database, and say so when it is missing:

- `top_queries`, `compare_baseline` and `query_id` in `explain` need `pg_stat_statements`. It must also be in `shared_preload_libraries`.
- `try_index` in `explain` needs [HypoPG](https://github.com/HypoPG/hypopg).

### Prompts

Clients offer these as ready-made tasks, for example as a slash command:

| Prompt              | What it does                                                |
| ------------------- | ----------------------------------------------------------- |
| `audit_data`        | Looks for wrong data and reports the real problems.         |
| `find_slow_queries` | Finds the slow queries and proves which index would help.   |
| `review_migration`  | Tries a migration without keeping it, and judges its risks. |

### Checks

A check is a saved query that should return no rows, such as orders without a customer. Turn on **Check** when you save a query in the SQL editor, or later in the menu of the query under **Saved**. An agent runs all checks of a connection with `run_saved_checks`.

### What agents can see and change

- Everything runs read-only on the server, except `run_query` with `write: true` and `test_change`.
- `test_change` always rolls back. Used sequence numbers and effects outside of the database, such as a request that a function sends, are not undone. It takes the same locks as the real change while it runs. On a connection that is marked as production it accepts only changes of data.
- `list_activity` and `top_queries` show the text of statements of other sessions, as far as the role of the connection may see them. A statement can contain values of your data.
- Every statement that an agent writes is recorded in the audit log: `run_query`, `explain`, `test_change`, the condition of `compare_data`, and each check of `run_saved_checks`. The other tools run fixed statements of pow/view and are not recorded. See [Audit log](#audit-log).

Keep the token in the MCP config file like any other secret. Do not commit it to git, for example in `.mcp.json`.

## API tokens

Tokens let agents and scripts call pow/view from outside the browser. Create one in the command palette (Ctrl/⌘+K, then **AI access**), or with `powview token create`.

- **Scope**: `read`, `write`, or `admin`. An `admin` token can also create, change, and delete connections. Even then, an agent cannot raise a connection's AI access, give it AI write access, or make a read-only connection writable. Only the signed-in admin can do those. An agent never reads the audit log, whatever its scope.
- **Connections**: `--conn id,id` limits a token to some connections, by id or exact name. Without it, the token can use every connection that allows AI access, within its scope.
- **Lifetime**: 90 days by default. `--expires` takes `30d`, `90d`, `1y`, `never`, or `<n>d` (1 to 3650 days).
- **Shown once**: copy the token when it is created. pow/view keeps only a hash of it.
- **Expired tokens** are refused, but stay in the list until you revoke them. Revoke with `powview token revoke <id>`, or in **AI access**.
- **Limits**: tokens cannot export a whole table, import CSV, back up a database, or restore one. Those requests get 403. Only the signed-in admin, or the local key, can do them.

Give agents a database role with limited rights, for example one that can only `SELECT` from the tables they need. The read-only check in pow/view is an extra safety net, not the only protection. It stops changes to the data, but not every function: as a superuser, a read-only query can still read and write files on the database server (`pg_read_file`, `lo_export`). Do not give agents a connection with a superuser.

## REST API

The REST API is under `/api/v1`. It takes and returns JSON. Send `Authorization: Bearer <token>`.

| Method | Path                                            | What it does                                |
| ------ | ----------------------------------------------- | ------------------------------------------- |
| GET    | `/api/v1/connections`                           | List connections                            |
| POST   | `/api/v1/connections`                           | Create a connection (needs `admin` scope)   |
| PATCH  | `/api/v1/connections/:id`                       | Change a connection (needs `admin` scope)   |
| DELETE | `/api/v1/connections/:id`                       | Delete a connection (needs `admin` scope)   |
| POST   | `/api/v1/connections/:id/test`                  | Test a connection                           |
| GET    | `/api/v1/connections/:id/schemas`               | List schemas                                |
| GET    | `/api/v1/connections/:id/tables`                | List tables and views                       |
| GET    | `/api/v1/connections/:id/tables/:schema/:table` | Show columns, types, and indexes of a table |
| POST   | `/api/v1/query`                                 | Run SQL                                     |
| GET    | `/api/v1/tokens`                                | List tokens (signed-in admin only)          |
| POST   | `/api/v1/tokens`                                | Create a token (signed-in admin only)       |
| DELETE | `/api/v1/tokens/:id`                            | Revoke a token (signed-in admin only)       |
| GET    | `/api/v1/audit`                                 | Read the audit log (signed-in admin only)   |

Errors use the form `{ "error": { "code": "...", "message": "..." } }`. Every query, through REST or MCP, is written to the audit log. Field details and error codes are in [access-spec.md](access-spec.md).

The names in a query result's `columns` are the keys of its `rows`. A repeated column name gets a number, so `select 1 as id, 2 as id` returns the columns `id` and `id_2`, and both values.

## powview CLI

`powview` is already installed in the Docker image. Inside the container, the CLI reads the local key from `/data/auth.json` by itself, so this is enough:

```bash
docker exec powview powview conn list
```

Outside Docker, use the same binary as the server (build it first, or let `npx powview` download it):

```bash
cd crates && cargo build --release -p powview-server
./target/release/powview conn list
```

Outside the container, set `POWVIEW_URL` (default `http://127.0.0.1:3333`, or the port in `PORT`) and `POWVIEW_TOKEN` to use a token. For a server on another machine, use an `https` address: the token and the local key go with every request. Plain `http` is for this machine or a private network, such as a Docker network. Without `POWVIEW_TOKEN`, the CLI uses the local key from `POWVIEW_DATA_DIR/auth.json` (default `./.data`). Tokens are meant for remote use. Export, dump, restore, and password reset always use the local key. Run them where `POWVIEW_DATA_DIR` points to the data folder, or through `docker exec`.

| Command                                                                                                                                                                                                                            | What it does                                                                                                                                                                                             |
| ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `powview status [--json]`                                                                                                                                                                                                          | Shows the server URL, whether login is set up, and whether the CLI can connect.                                                                                                                          |
| `powview conn list [--json]`                                                                                                                                                                                                       | Lists connections and your access to each one.                                                                                                                                                           |
| `powview conn add <url> [--name N] [--read-only] [--production] [--ai off\|read\|write] [--color C] [--password-stdin] [--json]` `[--ssh user@host[:port] (--ssh-key FILE \| --ssh-password-stdin)]`                               | Adds a connection from a URL. `--password-stdin` reads the password from stdin. `--production` marks it as production.                                                                                   |
| `powview conn edit <id\|name> [--name N] [--url U] [--read-only \| --writable] [--production \| --not-production] [--ai off\|read\|write] [--json]` `[--ssh user@host[:port]] [--ssh-key FILE \| --ssh-password-stdin] [--no-ssh]` | Changes a connection. Only the flags you pass are changed. `--url` replaces host, port and database; user, password and TLS mode change only when the URL gives them. `--no-ssh` removes the SSH tunnel. |
| `powview conn remove <id\|name> [--yes]`                                                                                                                                                                                           | Removes a connection. Asks first unless `--yes` is given.                                                                                                                                                |
| `powview conn test <id\|name>`                                                                                                                                                                                                     | Checks that pow/view can reach the database.                                                                                                                                                             |
| `powview tables <conn> [--schema S] [--json]`                                                                                                                                                                                      | Lists tables, views, and other relations.                                                                                                                                                                |
| `powview describe <conn> <table> [--schema S] [--json]`                                                                                                                                                                            | Shows the columns, keys, and indexes of a table. Accepts `schema.table`.                                                                                                                                 |
| `powview query <conn> "<sql>" [--write] [--json] [--max-rows N]`                                                                                                                                                                   | Runs SQL. Read-only unless `--write` is given.                                                                                                                                                           |
| `powview export <conn> <table> [--schema S] [--format csv\|json\|ndjson\|sql] [--where "<condition>"] [--output FILE]`                                                                                                             | Exports a whole table, or the rows matching `--where`, to a file. Default `<table>.<format>`. `--output -` writes to stdout.                                                                             |
| `powview dump <conn> [--database D] [--content all\|schema\|data] [--format sql\|sql-gz\|custom] [--schema S]... [--table schema.table]... [--output FILE]`                                                                        | Backs up a database with pg_dump. Default `<database>-<YYYYMMDD-HHmm>.sql` (`.sql.gz` or `.dump` for those formats).                                                                                     |
| `powview restore <conn> <file> [--database D] [--keep-going] [--clean]`                                                                                                                                                            | Runs a `.sql`, `.sql.gz`, or `.dump` file into a database. See [Restore](backup-restore.md#restore).                                                                                                     |
| `powview token create <name> [--scope read\|write\|admin] [--conn id,id] [--expires 30d\|90d\|1y\|never\|<n>d] [--json]`                                                                                                           | Creates an API token, shown once. Lasts 90 days unless `--expires` is given.                                                                                                                             |
| `powview token list [--json]`                                                                                                                                                                                                      | Lists tokens, with their expiry. Secrets are never shown.                                                                                                                                                |
| `powview token revoke <id>`                                                                                                                                                                                                        | Revokes an API token.                                                                                                                                                                                    |
| `powview audit [--limit N] [--json]`                                                                                                                                                                                               | Shows recent queries and who ran them. Default 20 entries, from 1 to 1000.                                                                                                                               |
| `powview admin reset-password [--password-stdin]`                                                                                                                                                                                  | Sets a new admin password.                                                                                                                                                                               |
| `powview mcp [--write]`                                                                                                                                                                                                            | Runs the MCP bridge over stdio for agents (Claude Code, Cursor, and similar tools).                                                                                                                      |
| `powview help`                                                                                                                                                                                                                     | Shows help.                                                                                                                                                                                              |

Examples:

```bash
docker exec powview powview conn add "postgresql://app:secret@db:5432/shop" --name Shop --read-only
docker exec powview powview query Shop "select count(*) from orders"
docker exec powview powview token create claude --scope read --conn Shop
docker exec -it powview powview admin reset-password
```

The default output is a table. Use `--json` in scripts. Errors go to stderr, with exit code 1. A usage error (an unknown flag, a missing argument or a bad value) prints clap's message and exits with code 2. Ctrl+C or SIGTERM ends an `export` or a `dump` to a file with exit code 130 or 143. The partial file is removed and the target stays as it was. A backup that the server has started goes on, and stays in its list of backups.

Export examples. Inside the container, write to stdout and redirect the output to a file on your machine (backup examples are in [Backup and restore](backup-restore.md#database-backup)):

```bash
docker exec powview powview export Shop orders --where "status = 'paid'" --format ndjson --output - > paid.ndjson
docker exec powview powview export Shop analytics.page_views --output - > page_views.csv
```

Without `--output`, the file is saved in the working folder with the default name. A `--output` that is a symbolic link to a file that does not exist is refused, because writing it would replace the link. API tokens are refused for export and dump.

## Audit log

Every query an agent runs, through MCP or REST, is written to `POWVIEW_DATA_DIR/audit.jsonl` (mode `0600`). It has one JSON line per query. When the file reaches 5 MB, it is moved to `audit.1.jsonl`, which replaces the previous rotated file.

- See the log in the **AI access** dialog (command palette, then the Activity tab), or with `powview audit`.
- Only the signed-in admin can read the log through REST. API tokens cannot.
