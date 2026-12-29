# Architecture decisions

The design choices behind the pow/view server and CLI, the trade-offs they
accept, and known follow-ups. The workspace layout and build steps are in
[rust.md](rust.md); the behaviors stored data depends on are in
[compatibility.md](compatibility.md).

## Layout

- `powview-core` is the library layer: auth, the connection store and pools,
  SSH tunnels, query execution, admin and catalog reads, saved queries and
  views, and the transfer jobs (export, dump, restore, CSV import). It knows
  nothing about HTTP.
- `powview-server` is the binary: the axum HTTP server, the CLI and the
  embedded web client. `main.rs` parses the command line with `cli::Cli` and
  runs either `serve` or a client command.
- The React client in `src/` is built with Vite and Bun and embedded at compile
  time (`crates/powview-server/build.rs`). It talks to the server only through
  the same-origin REST routes under `/api`.

## PostgreSQL protocol and driver

The connections to PostgreSQL are a thin layer of its own in
`powview-core/src/postgres/`. It uses `postgres-protocol` for the messages,
`postgres-types` for the value formats, `rustls` with `tokio-rustls` for TLS,
and `deadpool` for the pools.

- A statement of a user, and every query with values, uses the extended
  protocol with an unnamed statement: Parse, Bind, Describe, Execute and Sync.
  PostgreSQL then refuses a text with more than one command, and it reports the
  column types, the command tag and whether a transaction is open. Nothing is
  guessed from the statement text. Only the program's own fixed commands, such
  as `COMMIT`, run as a simple query (`batch`), and one form of `EXPLAIN` that is
  described below.
- A query in a read-only transaction sends the start of the transaction, the
  statement and one Sync together (`run_after` and `read_after`), so it costs
  one round trip. After an error PostgreSQL skips every message up to the Sync,
  so the statement never runs outside of that transaction. The test
  `round_trips.rs` pins the number of round trips of the common requests.
- Statements of the user return their values as text (`Connection::read`), so
  the browser shows what PostgreSQL printed. The program's own catalog queries
  (`query` and `query_all`) return binary values and decode them with
  `postgres-types`.
- A row limit is passed to PostgreSQL as the number of rows to send. `read`
  asks for one row more than the limit, so it knows whether the answer was cut
  off (`Answer::truncated`). Each request closes its portal, so no portal keeps
  its locks open inside a transaction.
- `PooledConnection::stream` hands out rows one at a time. PostgreSQL waits
  while no row is taken, so the result can be larger than the memory.
- Statements with parameters that get no values, such as
  `EXPLAIN (GENERIC_PLAN) SELECT $1`, run as a simple query (`run_unbound`).
  That form runs every command in its text, so PostgreSQL first checks that the
  text is one statement.
- Cancel requests: `CancelToken` opens a new connection with the process id and
  secret key of the backend, and asks PostgreSQL to stop the statement. Dropping
  a pooled connection while its statement still runs sends such a cancel
  request, for example when the browser went away.
- Notices (`RAISE NOTICE` and similar) are kept per connection, up to 1 000.
  More are only counted (`Notices::left_out`). `take_notices` hands them out,
  and the pool clears them when it gives a connection out.
- Errors keep the fields that PostgreSQL sent, including the position of the
  error in the statement. The editor maps that position back to its text.
- A connection that a user statement ran on is cleaned before it goes back to
  its pool. `reset` rolls back an open transaction and runs `DISCARD ALL`, which
  clears settings, temporary tables, prepared statements and locks. A
  connection that cannot be cleaned is closed. `PooledConnection::release` does
  this in a task, so the answer does not wait for it: with a database that is
  far away this is one message and its answer less.
- Pools (`connections/pool.rs`): one pool per saved connection and database.
  A pool holds at most 10 connections (`MAX_CONNECTIONS`). A connection closes
  after 60 s without use, and the idle connections are checked every 30 s. The
  queue is last in, first out, so the most recent connection is used first and
  the others go idle. The cap of 10 came from a measurement: it gave 28 to 45%
  more throughput than 5 for 16 requests at a time. Revisit it if a deployment
  reaches PostgreSQL's `max_connections`.
- An acquire waits up to 10 s, the same time as the connect timeout
  (`CONNECT_TIMEOUT`, which also covers the sign-in). Then it fails with
  `PgError::Busy`, which says that every connection to the database is in use.
- The layer reads no `PG*` environment variables. Its connection settings come
  from the saved connection. The variables `PGPASSWORD`, `PGSSLMODE`,
  `PGCONNECT_TIMEOUT` and `PGAPPNAME` are only set for the client programs that
  pow/view starts (`transfer/pg_target.rs`). `PGCONNECT_TIMEOUT` is the
  driver's connect timeout (`CONNECT_TIMEOUT`, 10 seconds), in whole seconds.
- TLS (`postgres/tls.rs`): `require` encrypts without checking the certificate.
  `verify-full` checks the host name and the chain against the operating
  system's trust store. On Linux that store is read by `rustls-native-certs`,
  which uses the file in `SSL_CERT_FILE` instead when the variable is set.
- Why an own layer: the messages of the protocol already say what the program
  needs to know (the column types, the command tag and the transaction state),
  so the program reads them rather than guessing from the SQL. A request that
  is given up leaves the rest of its answer unread, and the layer knows that
  and closes the connection and stops the statement. The layer also decides
  what a user statement leaves behind before a connection is reused. These
  are the reasons in the module comments of `postgres.rs`,
  `postgres/connection.rs` and `postgres/pool.rs`.
- Signals to a backend (`admin/activity.rs`) run their statement on a pooled
  connection like any other statement.

## SSH tunnels (russh)

- `russh` accepts any host key unless a verifier is set: every connection sets
  one (pin check + first-use observation).
- Certificate host keys are fingerprinted by their inner key. Plain keys
  (ED25519 tested, RSA on the same path) are fingerprinted directly.
- A stream of a tunnel is a channel of its SSH session, handed out as a
  `postgres::Passage`. The driver reads and writes that channel, so no socket of
  this machine sits between the driver and the database.
- `pg_dump`, `psql` and `pg_restore` need an address, so each job gives them a
  local port on 127.0.0.1 (`transfer/local_port.rs`) for as long as the program
  runs. libpq uses no TLS on a Unix socket, so only an address keeps the
  certificate check.
- The SSH session opens with its first stream and ends after five minutes
  without one; every session has the whole five minutes. A tunnel that was
  replaced or closed has no timer. It lives until its last user is gone: a
  statement that still runs ends on its own, and a running backup goes on.

## Text, numbers and files

- Password hashes are argon2id PHC strings (see
  [compatibility.md](compatibility.md#a-argon2id-password-hashes)).
- Fractional or out-of-`u16` ports in a hand-edited `connections.json` fail at
  load. The write path never stores such values (the validators enforce an
  integer 1–65535).
- Stored times are RFC 3339 text. A file with other text in a time field fails
  at load, and the error names the field.
- Settings lists sort by code point, which is deterministic.
- `powview.yaml` is YAML 1.2 via `saphyr` (`serde_yaml` is deprecated
  upstream): `on`/`yes` stay strings, duplicate keys keep the last, and merge
  keys (`<<`) merge with standard precedence.
- Lengths of names and texts are counted in characters (`chars().count()`).
  Positions that PostgreSQL reports are converted to UTF-16 offsets for the
  editor (`query/sql.rs`).
- A NUL byte in a text cannot be sent to PostgreSQL: the request is refused
  before it is written (`PgError::Request`).
- Filter values are emitted as text literals; PostgreSQL coerces and errors
  exactly as with text parameters (verified live, including `LIKE` escapes).
- CSV import reads the file while it arrives and sends the rows as text
  parameters of one prepared `INSERT` per batch size, in one transaction.
  PostgreSQL decides whether the table, its columns and the values fit. `COPY`
  is not used: it does not invoke rules, and it refuses tables with row-level
  security. Every line must have as many values as the first line; the reader
  does not check that, so the import does. The browser reads the start of the file for its preview; both
  readers share the cases in `tests/fixtures/csv.json`.
- Counts decode to `i64`.
- Activity and health timestamps render in SQL (`to_char(... AT TIME ZONE
'UTC', ISO)`) as ISO-8601 UTC with millisecond precision.

## Dump and restore (pg_dump, psql, pg_restore)

- `pg_dump` refuses a server that is newer than itself (`aborting because of
server version mismatch`, exit code 1), so the image carries the tools of 19.
  The tests need version 17 or newer; `tests/dump_restore.rs` says how to get
  them without root.
- Arguments are always an argument vector, never a shell string, and the
  password only travels in `PGPASSWORD`.
- A dump of `pg_dump` 17 or later sets `transaction_timeout`, which an older
  server does not know. For a plain file the upload leaves that line out. For a
  custom file and an older server, `pg_restore --file=-` writes the script and
  `psql --file=-` runs it.
- `psql --single-transaction` commits when its input ends, also when the input
  was cut off. So `psql` gets the end of its input only after `pg_restore` ended
  with status 0. In every other case it is stopped while its input is still
  open, and the server rolls the transaction back.
- The programs connect with the options of the server's own pools
  (`PoolRegistry::options_for`). For `verify-full` they use the system's
  certificates like the server does (`sslrootcert=system`), which needs a
  PostgreSQL client of version 16 or later.
- Tokio reports a file write as finished when it is merely queued: `run_dump`
  flushes before dropping the file, otherwise a restore uploaded right after a
  dump could read a truncated file (proven via inode tracing).
- A cancelled program gets the interrupt signal, as from Ctrl+C. `psql`,
  `pg_dump` and `pg_restore` then cancel the statement that PostgreSQL runs for
  them. After SIGKILL, PostgreSQL would go on with the statement and hold its
  locks. A program that still runs after 5 seconds is killed. Windows has no such
  signal for a program without a console, so the program is ended at once there.
  The job of a cancelled program leaves `exitCode` out.
- Multi-member gzip archives are verified live: the decoder needs
  `multiple_members(true)`, otherwise only the first member's SQL runs. Covered
  by `upload::tests::every_member_of_a_gzip_file_is_unpacked` and
  `dump_restore::dump_multi_member_gzip_restores_every_member`.
- Transfers through an SSH tunnel are tested in `powview-core/tests/openssh.rs`,
  which runs them through OpenSSH against a TLS PostgreSQL server
  (see [Tests](development.md#tests)).
- `async-compression` rather than a flate2-only loop: flate2 is synchronous and
  the upload is a streaming `AsyncRead`; buffering it would undo the streaming
  limit.

## Grid pages and row edits

- A page is read with `LIMIT` and `OFFSET`, so its order must be complete, or a
  row could come up on two pages and another one on none. A sort is completed
  with the columns of the primary key, or in a table without one with
  `tableoid, ctid` (`query/view.rs`). A view and a foreign table have no known
  key, so rows with equal sort values have no fixed order there.
- An `OFFSET` is a PostgreSQL bigint. A page whose rows before it do not fit one
  (a page number near the largest `u64`, for example) is refused with 400
  `invalid_request` before PostgreSQL runs anything (`query/data.rs`).
- A row is edited by its primary key. In an ordinary table without one it is
  edited by its address: `tableoid`, `ctid` and `xmin` together name one version
  of one row. `ctid` alone does not: after a `VACUUM` another row can take the
  place, and a child table has places of its own. When somebody else changed the
  row in the meantime, the address matches nothing and the edit is refused.
- The addresses are used only when the table and all tables below it are stored
  in `heap`, PostgreSQL's own access method. The access method of an extension
  need not have `ctid` or `xmin`, so a table without a primary key is read-only
  there.
- All edits of one save run in one transaction, and each one must change exactly
  one row.

## Agent query, table export and access

- `run_agent_query` runs a read in a `BEGIN READ ONLY` transaction, so
  PostgreSQL itself refuses a write in it; no classifier of the statement
  decides. A write runs in one transaction, which is rolled back when a
  statement fails. The statement timeout is 15 s. `maxRows` defaults to 200 and
  is capped at 1 000.
- JSON export writes numbers and `json`/`jsonb` values exactly as PostgreSQL
  sent them (`RawValue`). A `number` value is written as a JSON number only when
  its integer part is at most 2⁵³ − 1 (`MAX_SAFE_INTEGER`). RFC 8259 section 6
  says that software agrees exactly on the integers in [−(2⁵³)+1, (2⁵³)−1], so
  a larger whole number is written as a string. The rule looks only at the
  integer part: a value with a fraction keeps all its digits as a JSON number,
  and a reader may round those digits, because the RFC does not promise
  agreement for them. Text that is not valid JSON in a `json` column is written
  as a string.
- NDJSON turns line breaks inside a JSON value into spaces, so every record stays
  on one line.
- Nested JSON of any depth that PostgreSQL sends is written as it is. The unit
  test `deeply_nested_json_is_written_as_it_is` pins depths 127, 128 and 5 000.

## HTTP server (axum)

- Middleware order, from the outside in: tracing, the reader of leftover request
  bodies, the `Host` allowlist, gzip for the answers of the routes, and in the
  groups that a browser calls the cross-site check and the content-type rule for
  cookie requests. The credentials are read by an extractor in each private
  handler. See `build_router` in `powview_server`.
- JSON API groups are axum method routers merged in `json_api_routes()`
  (`lib.rs`): each path lists its methods, so axum answers a wrong method with
  the shared 405 and its `Allow` header (GET also lists HEAD), and an unknown
  path is the JSON 404. The group shares the 1 MB JSON body limit.
- The cross-site check is `tower-http`'s `CsrfLayer`, once per group
  (`cross_site_check`): `GET`, `HEAD` and `OPTIONS` pass, and any other request
  passes when `Sec-Fetch-Site` is `same-origin` or `none`, when it carries
  neither that header nor `Origin` (scripts and the CLI), or when its `Origin`
  names the host of the request. It runs first, so a refused request is a 403
  before a wrong method is a 405 or a missing sign-in is a 401. `/mcp` has it
  too: it takes no cookie, but the protocol asks for the check of the `Origin`.
- Inputs are typed: path parameters through `ApiPath`, query strings through
  `ApiQuery<T>` (serde structs with `Option`, numbers and enums as typed fields),
  bodies through `ApiJson<T>`. A malformed body is 400 `invalid_json`, a wrong
  or missing field is 400 `invalid_request` with serde's message, and a value
  rule serde cannot express is a `validate` method that returns a 400 naming the
  field. A JSON body must be an object: an array or a scalar is refused before
  the struct is read (`ObjectOnly`), because serde would otherwise fill the
  fields of a struct from a JSON array by position. See `http/extract.rs`.
- The browser gate is the `BrowserUser` extractor: 401 without a credential, 403
  for an API token. It runs after axum has matched the path and method, so an
  unknown path or a wrong method is 404 or 405 rather than 401. Routes whose
  message names their action (jobs, import, export, restore) use the same
  extractor with a rule of their own (`SignedInUser<R>`).
- Only the restore (`POST /api/import/restore`) and the CSV import
  (`POST /api/import/csv`) sit outside `json_api_routes()`. Their handlers read
  the raw body up to their own limit, `POWVIEW_MAX_RESTORE_MB` or
  `POWVIEW_MAX_IMPORT_MB`. The other export and transfer routes are JSON routes
  under the 1 MB cap.
- Query-string numbers are typed: `?limit=10` reads as the integer 10 and
  `?limit=1.5` or `?limit=abc` fail the integer parse.
- Requests and answers are structs. `serde_json::Value` is left where the shape is
  not ours: the query plan that PostgreSQL returns, `powview.yaml` before its
  entries are checked, and what the stdio bridge passes on.
- Browser sign-in, setup, logout and password change are `/api/session/*`;
  `/api/auth` only serves `GET /api/auth/state` and
  `POST /api/auth/reset-password` for the CLI.
- `/healthz` and `/api/v1/openapi.json` are public.
- The files of the client are embedded with `rust-embed` and served by
  `tower-http`'s `ServeDir` through a small backend (`http/static_assets.rs`).
  `ServeDir` picks the `.br` or `.gz` copy, and it handles `ETag`, `Range` and
  conditional requests. Files under `/assets/` have a hash in their name and are
  cached for a year; the page is checked again on every visit.
- An answer of a route that is text or JSON and larger than 1 KB is compressed
  with gzip when the client accepts it. The files of the client never pass
  through that layer, because their compressed copies are made at build time.
- What a handler leaves of a request body is read and thrown away
  (`http::request_body`). hyper closes the connection otherwise, and a browser
  that is still sending a refused file then shows a network error instead of the
  reason (seen with Chrome on Windows).
- The environment (`POWVIEW_AUTH`, `POWVIEW_SESSION_DAYS`,
  `POWVIEW_SECURE_COOKIES`, `POWVIEW_TRUST_PROXY`, `POWVIEW_ADMIN_USER`) is
  read once at startup.
- `serve` opens its address before it touches the data folder. A second server on
  the same address therefore ends without a change to the jobs and files of the
  first one. A connection that arrives before the state is ready waits.
- `auth.json` is loaded or created at startup: a malformed file or an invalid
  `POWVIEW_ADMIN_USER` fails startup with the exact error (fail loudly).
- Each session token carries the session version of the admin account, and a
  token with another version is refused (`auth/session.rs`). A password reset
  (`reset_password`) adds to the version with saturation, so it cannot wrap. A
  password change through the browser returns `SessionVersionOverflow` at the
  overflow instead.
- Ordinary responses carry no security headers. The protections are the host
  allowlist, the cross-site check and the cookie attributes.
- Unknown `/api/*` paths answer a JSON 404. A malformed percent-escape is not an
  error of its own: a path parameter is read as text, so `%zz` is the text `%zz`.
  `/api/v1/connections/%zz/schemas` finds no connection of that name and answers
  the JSON 404 `not_found`. `/api/%zz` is an unknown path, so it gets the same 404.
- The text of a 500 goes through `redact_secrets` before it is logged or sent, so a
  password in a connection string does not leave the server. An MCP tool answers a
  500 with a general message and keeps the redacted text for the log only.
- The accept loop (`serve/connections.rs`) serves each connection with hyper's
  HTTP/1 and a head limit of 180 seconds (`HEAD_LIMIT`). A connection that waits
  that long for its next request head, or that sent only part of one, is closed.
  axum's own `serve` gives hyper no timer, so it cannot do that. The same loop
  sets `TCP_NODELAY`, which lets small responses go out at once, and TCP
  keepalive with the system's times, so a client that vanished while the server
  works on a request is noticed after the system's keepalive time. A request body
  that stops arriving is ended by its own 60 s idle limit (`http::request_body`).

## Admin, explorer, saved and MCP routes

- `/api/saved/queries` and `/api/saved/views` are axum method routes: each path
  lists its methods, a browser user principal is required (`BrowserUser`), bodies
  and query strings are typed (`ApiJson`, `ApiQuery`). The core's input errors
  (names, SQL and view limits) are 400s with its message. A duplicate name and
  the limit of views per table are 409s.
- `/api/explorer` is an axum method router like `/api/saved/*`; its reads take
  typed query strings, `reference-labels` a typed JSON body capped at 1 MB. The
  explorer's `oid` is a `u32`: a value that is not one is a 400.
- `/api/databases` and `/api/roles` are axum method routes like `/api/saved/*`:
  each path lists its methods, `BrowserUser` is required, and paths, query
  strings and bodies are typed (`ApiPath`, `ApiQuery`, `ApiJson`). A database or
  role that does not exist is a 404, and what PostgreSQL refuses is a 400 with its
  message. Only items live under
  `/api/databases/{name}` and `/api/roles/{name}`; the collection-level reads are
  `GET /api/databases?scope=all`, `GET /api/database-create-options`,
  `GET /api/server-info` and `GET /api/role-names`, so a database or role may be
  named `all`, `names` or any other word.
- The change routes (`POST /api/databases`, `PUT` and `DELETE /api/databases/{name}`,
  `POST /api/roles`, `PUT` and `DELETE /api/roles/{name}`, and
  `POST /api/roles/{name}/privileges`) take an optional `dryRun` boolean, `false`
  by default. With `true` they plan the statements through the same code as a run
  and answer with the same `AdminResult` (`ran: 0`, no failure); nothing is
  changed and no pool is closed. A refusal is the same 4xx and message as a run.
  The dialogs of databases and roles show this plan while the person types, and ask
  for it once more before they run the change (`src/hooks/use-planned-change.ts`),
  so the client holds no SQL and no rules of its own for them. A new password is
  sent as a mask in a plan.
- MCP (`/mcp`) is the official SDK, `rmcp`, as a stateless Streamable HTTP service.
  The SDK speaks the protocol versions and checks their headers; the route checks
  the credentials first and hands the principal to the tools. `mcp.rs` holds what
  the server says about itself, `mcp/tools/` one module for each tool,
  `mcp/prompts.rs` the prompts, and `mcp/call.rs` how a tool reads a database.
- The work of a tool is in the core (`admin/*`, `query/*`, `saved/*`) and returns
  structs. The tool module only turns them into text. `mcp/text.rs` is the one
  place that builds an answer: `Text` cannot be made without a `Budget`, and a
  value of the database goes through `escape`. So no tool can answer with more
  than its limit, and data cannot look like a line of the answer.
- `run_query`, `explain`, `test_change`, `compare_data` and `run_saved_checks` run
  statements of the agent through `run_audited` of the v1 access module, with
  `AuditSource::Mcp`. The other tools run fixed statements in a read-only
  transaction.
- `query/steps.rs` runs a report that reads whole tables: each statement has a
  read-only transaction and a time limit of its own, so one slow part does not
  lose the others.
- `test_change` (`query/trial.rs`) runs the statements in one transaction, reads
  the locks and the file of each table after each one, and rolls back. The
  extended protocol takes one command at a time and the statements are checked
  for transaction control, so no text can end that transaction.
- A client that goes away stops the statement: the SDK cancels the request, and
  `call_tool` then drops the work of the tool.
- The `/api/v1` bodies are serde structs with `validate` methods. The SSH tunnel
  body and the token create body are the browser routes' own types, so both
  doors apply the same rules.

## Background jobs and the CLI

- The job store (`transfer::jobs`) keeps one folder per job with its files and
  its record, `jobs/<id>/meta.json` (mode 0600 in a folder with mode 0700). It is
  opened before the server accepts requests: a job that was running when the
  server stopped is marked as interrupted then, and a folder whose record cannot
  be read is kept and reported.
- Each job runs in a task of one `TaskTracker`. A semaphore limits how many
  programs run at the same time, and the `CancellationToken` of a job is a child
  of the store's token, so stopping the store stops every job.
- A request that starts a job runs to its end even when the browser goes away
  (`run_to_end`), so no job stays without an owner.
- On SIGTERM or Ctrl-C the server stops accepting requests and stops its jobs at
  the same time. Idle connections close at once. The running requests get 5 s
  (`REQUEST_LIMIT`) to finish by themselves. Then their SQL statements are
  stopped, and the requests get 1 s more to answer (`STATEMENT_LIMIT`). Then the
  connections that are still open are cut, which drops their requests and stops
  their statements. Then the server waits for the work that goes on after its
  request (`ApiState::finish_work`), such as an audit entry or a role change with
  several statements, and closes the pools. Closing a pool waits until PostgreSQL
  has the request that stops each abandoned statement. All of it ends after at
  most 8 s (`SHUTDOWN_LIMIT`).
- The records are written one at a time and always with the newest state.
- The CLI (`powview_server::cli`) is a pure HTTP client: it reads `POWVIEW_URL`
  (or `PORT`), `POWVIEW_TOKEN` or the data folder's local key, and never touches
  store logic directly. It sends the request structs of the routes and reads
  their answer structs, so the two sides always mean the same fields. An answer
  of another shape is an error that names the field. A connect that gets no
  answer gives up after 10 s.
- The whole command line is one clap derive tree: `cli::Cli` has `serve` and the
  client commands from `cli::args`. clap parses, validates and reports usage
  errors (exit 2), prints the help from the doc comments, and provides `--help`,
  `--version` and `help`. Mutually exclusive flags use `conflicts_with`, the SSH
  secret flags are an `ArgGroup`, and numbers and enumerated values are typed at
  parse time. Tracing is initialised only for `serve`, so CLI output stays clean
  under `RUST_LOG`.
- `reqwest` is built without `http2`: the CLI talks HTTP/1.1 to its own server
  and `h2` would only add code. `tower-http` is 0.7 in the workspace
  (`crates/Cargo.toml`).
- `serve` speaks plain HTTP; the docs prescribe a reverse proxy for HTTPS. The
  CLI checks the certificate of an `https` address. Verified live with a proxy
  that ends TLS: the CLI accepts the CA of the proxy, and it refuses an untrusted
  CA and a certificate for another host.
- `rpassword` reads a password from the terminal itself (`/dev/tty`), so a prompt
  works while stdin is a pipe. The automated tests have no terminal: prompts and
  Ctrl-C were checked by hand on Linux, and not on Windows.

## Shipping the binary

- Docker: the image is built from `crates/` in a `lukemathwalker/cargo-chef`
  stage with Rust 1.100 (one per target architecture), embedding the `dist/spa`
  built by the client stage. Dependencies are compiled in their own layer
  (`cargo chef cook`) and stay cached until the recipe changes.
  The runtime is `gcr.io/distroless/cc-debian13` (same Debian 13 userland as
  the PostgreSQL 19 tools, no shell or package manager) with one binary. The
  sizes are in [metrics.md](metrics.md). The
  healthcheck uses the exec form, because distroless has no shell, and runs
  `powview status --json`.
- npm: the package is a launcher only. It resolves
  `POWVIEW_BINARY`, then `~/.powview/bin/v<version>/<asset>`, then downloads
  from GitHub Releases and verifies the SHA-256 from `SHA256SUMS`.
  `POWVIEW_RELEASE_BASE` points at a mirror. There is no install script, so
  `npm install` never downloads the binary; the first `npx powview` does. The
  package must stay free of `dist/` and `node_modules`; `scripts/pack-npm.ts`
  fails the build if either appears or if the package grows past 256 KiB.
- Releases: one workflow, `release.yml`, publishes the image, then the GitHub
  Release, then the npm package. The order matters: the update notice reads the
  GitHub Release, and the npm package downloads its program from it. It refuses
  a tag that does not match `package.json`, and `scripts/guardrails.test.ts`
  compares `package.json` with the Cargo workspace. The five programs (linux
  x64/arm64, darwin x64/arm64, windows x64) are attached as plain files. A Linux
  program needs at least the glibc that it was built with, so those two are built
  in the `manylinux_2_28` images. The launcher checks the glibc version before it
  downloads one. The `platforms` job in `ci.yml` compiles the code for Windows
  and macOS on every change. The image of each architecture is built on a runner
  of that architecture, because compiling Rust under QEMU is too slow.
- Trade-offs: the first run needs GitHub reachability (or `POWVIEW_BINARY`);
  Windows is x64 only; macOS binaries are unsigned (no Apple Developer
  certificate), so Gatekeeper may require an explicit allow on first run.

## Dependencies and runtime tuning

- The server uses the system allocator: no `global_allocator` is set.
- `tokio` uses the `full` feature set (`crates/Cargo.toml`).
- Dates use `chrono` (`crates/Cargo.toml`).
