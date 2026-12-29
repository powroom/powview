# pow/view access: login, API tokens, AI agents (MCP), CLI, config file

This is the contract every part of pow/view follows: the server (`crates/powview-core` and
`crates/powview-server`), the CLI in the same binary, and the browser client in `src/`. Do not change names,
paths or shapes here without updating this file.

Principles

- The UI needs a login. First start: create the admin account (or seed it from env).
- AI agents never see database passwords. They name a connection; pow/view runs the query.
- AI access is limited by default: every connection starts as **read-only for AI**.
- One core, three doors: REST API (`/api/v1`), MCP (`/mcp`), CLI (`powview`, talks to the REST API). The browser UI uses the same-origin REST routes under `/api` through `src/api/client.ts` and the one module per area in `src/api/`. All of them call the same `powview-core` code.
- Everything also works with zero config in Docker.

## 1. Data directory (`POWVIEW_DATA_DIR`, default `./.data`, `/data` in Docker)

| File               | Content                                                                                   | Mode   |
| ------------------ | ----------------------------------------------------------------------------------------- | ------ |
| `connections.json` | connection store; saved passwords are encrypted (`enc:v1:…`)                              | 0600   |
| `encryption.key`   | random 32-byte key for saved passwords (base64); not created when `POWVIEW_SECRET` is set | 0600   |
| `auth.json`        | admin account, HMAC secret, local key, API tokens                                         | 0600   |
| `audit.jsonl`      | one JSON line per agent query; rotated to `audit.1.jsonl` at 5 MB                         | 0600   |
| `audit.1.jsonl`    | the previous audit file; each rotation replaces it                                        | 0600   |
| `baselines/`       | one JSON file for each baseline of `compare_baseline`, at most 50 (folder mode 0700)      | 0600   |
| `powview.yaml`     | optional declarative connections (path overridable with `POWVIEW_CONFIG`)                 | user's |

The npx launcher uses `~/.powview` as the data folder unless `--data-dir` or `POWVIEW_DATA_DIR` says otherwise.

## 2. Environment variables

| Name                     | Default                          | Meaning                                                                                                                                                                                      |
| ------------------------ | -------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `PORT`                   | `3333`                           | listen port. An invalid value makes `powview serve` exit with a message                                                                                                                      |
| `HOST`                   | `127.0.0.1`                      | listen address (the Docker image sets `0.0.0.0`). The address is added to the accepted `Host` names, unless it is `0.0.0.0` or `::`. An IPv6 address is kept in brackets                     |
| `POWVIEW_DATA_DIR`       | `./.data`                        | data folder (section 1). The Docker image sets `/data`; the npx launcher uses `~/.powview`                                                                                                   |
| `POWVIEW_ALLOWED_HOSTS`  | unset                            | extra accepted `Host` names, comma separated, IPv6 with or without brackets. Other names get 403. `localhost`, `127.0.0.1` and `[::1]` always work                                           |
| `POWVIEW_CONNECTIONS`    | unset                            | seed connections, used only when `connections.json` does not exist yet. One per line or `;`-separated: `Name=postgresql://...` or a bare URL. Seeded connections start with AI access `read` |
| `POWVIEW_AUTH`           | `on`                             | `off` disables the login entirely (trusted local use only). Agents still need a token for `/mcp` unless the local key is used.                                                               |
| `POWVIEW_ADMIN_USER`     | `admin`                          | username used when seeding the admin from env                                                                                                                                                |
| `POWVIEW_ADMIN_PASSWORD` | unset                            | if set and no admin exists yet, create the admin at start. Fewer than 8 characters is a start error then                                                                                     |
| `POWVIEW_SESSION_DAYS`   | `30`                             | session lifetime                                                                                                                                                                             |
| `POWVIEW_SECURE_COOKIES` | `auto`                           | `true`/`false`; `auto` = Secure when the request is https (also `x-forwarded-proto: https`)                                                                                                  |
| `POWVIEW_TRUST_PROXY`    | `false`                          | `true`: behind a reverse proxy. The client IP for the login rate limit is the last entry of the last `X-Forwarded-For` header (then `X-Real-IP`). `false`: only the socket address is used   |
| `POWVIEW_SECRET`         | unset                            | Key source for saved connection passwords (at least 16 characters). When set, it replaces `encryption.key`. Keep it outside the data volume                                                  |
| `POWVIEW_CONFIG`         | `$POWVIEW_DATA_DIR/powview.yaml` | declarative connections file                                                                                                                                                                 |
| `POWVIEW_URL`            | `http://127.0.0.1:$PORT`         | CLI only: where the server is. Use `https` for another machine; the token and the local key go with every request                                                                            |
| `POWVIEW_TOKEN`          | unset                            | CLI only: API token to use instead of the local key                                                                                                                                          |
| `POWVIEW_PG_DUMP`        | unset                            | path or command name of `pg_dump` for database export; unset = `pg_dump` on `PATH`. The Docker image sets `/usr/lib/postgresql/19/bin/pg_dump`                                               |
| `POWVIEW_MAX_IMPORT_MB`  | `200`                            | largest accepted CSV import body, in MB; larger uploads get 413 `too_large`                                                                                                                  |
| `POWVIEW_PG_BIN`         | unset                            | folder holding `psql` and `pg_restore` for database restore; unset = the folder of the located `pg_dump`, then `PATH`. A missing tool gives 501 `pg_tools_missing`                           |
| `POWVIEW_MAX_RESTORE_MB` | `2048`                           | largest accepted restore upload, in MB; larger uploads get 413 `too_large`                                                                                                                   |

## 3. Types

The wire types, written in TypeScript as the client declares them in `src/lib/types.ts`. The Rust
structs in `powview-core` serialize to exactly these shapes.

```ts
export type AiAccess = 'off' | 'read' | 'write'
export type TokenScope = 'read' | 'write' | 'admin'
export type Access = 'none' | 'read' | 'write'

// ConnectionConfig gains:
aiAccess: AiAccess
production?: boolean      // missing = false. UI shows a Production marker and asks before every change
managed?: boolean         // true when it comes from powview.yaml; absent when false
passwordEnv?: string      // managed only: env var holding the password
ssh?: SshSettings         // SSH tunnel (bastion), see below

// ConnectionInfo (what clients see) gains aiAccess and managed (never password / passwordEnv value).
// ConnectionInfo.ssh is SshInfo: { host, port, user, auth, hasPassword, hasKey, hostKey? } (never a secret,
// never an env var or file name).
// ConnectionInput gains: aiAccess: AiAccess, production?: boolean, and ssh?: SshInput | null
//   production undefined on update = keep; new connections default to false.
//   undefined on update = keep the tunnel; null = remove it.

export type SshAuth = 'password' | 'key'
export interface SshSettings {
  host: string; port: number; user: string; auth: SshAuth
  password?: string        // encrypted (enc:v1:), like the DB password
  privateKey?: string      // encrypted; PEM or OpenSSH text
  passphrase?: string      // encrypted
  hostKey?: string         // "SHA256:<base64>", remembered on first use or pinned in powview.yaml
  passwordEnv?: string; privateKeyEnv?: string; privateKeyFile?: string; passphraseEnv?: string  // managed only
}
// SshInput: { host, port, user, auth, password?, privateKey?, passphrase?, clearPassword?, clearKey? }
// An empty secret on update keeps the stored one (same rule as the DB password). Changing host or port drops
// the pinned hostKey. A new privateKey also drops the old passphrase.
// TestConnectionResult gains hostKey?: string (the SSH host key seen by the test).

export interface ApiTokenInfo {
  id: string              // 8 chars
  name: string
  prefix: string          // first 12 chars of the token, e.g. "powview_a1B2"
  scope: TokenScope
  connections: 'all' | string[]
  createdAt: string
  /** null = never expires */
  expiresAt: string | null
  lastUsedAt?: string
}

export interface AuditEntry {
  at: string              // ISO time
  source: 'mcp' | 'api'   // 'api' is REST, which the CLI also uses
  actor: string           // token name, "local CLI", "local" (auth off) or the admin username
  tokenId?: string
  connectionId: string
  connectionName: string
  database: string
  access: 'read' | 'write'
  sql: string             // truncated to 5000 chars
  ok: boolean
  error?: string
  rowCount: number | null   // always written; null when the server reported no count
  durationMs: number
}

export interface AuthState {
  authEnabled: boolean
  setupRequired: boolean  // no admin yet (and auth enabled)
  authenticated: boolean
  username: string | null
}
```

## 4. Server modules

### `powview_core::auth` (`file`, `password`, `session`, `token`) and `powview_server::http::auth_store`

`auth.json`: `{ version: 1, admin: { username, passwordHash, sessionVersion } | null, secret: string (base64, 32 random bytes), localKey: string (base64url, 32 random bytes), tokens: StoredToken[] }`
with `StoredToken = ApiTokenInfo & { hash: string /* sha256 hex of the full token */ }`.
Created on first use with fresh `secret` and `localKey`. `AuthStore` keeps it in memory and writes it atomically (tmp file + rename, `powview_core::json_file`), like the connection store.

Behavior:

- `config::auth_enabled(value)`: `POWVIEW_AUTH` is `on` (the default) or `off`; any other value stops startup.
- `AuthStore::open` loads or creates the file at startup and seeds the admin from the environment on first load (`password::seed_admin`, with the admin settings read at startup).
- `AuthStore::is_setup_required`: no admin yet (and auth enabled).
- `password::setup_admin(username, password)`: fails if an admin exists; password >= 8 chars; hashed with argon2id (`password::hash_password`, see [compatibility.md](compatibility.md#a-argon2id-password-hashes)).
- `AuthStore::state(session)`: the `AuthState` the sign-in page and the root guard need.
- `AuthStore::sign_in(username, password, address)`: rate limit, then the password check; `Wrong username or password.` on a miss. Returns a new session. The limit counts an IPv4 address, or the `/64` network of an IPv6 address (`ClientNetwork`). Password checks run one after another, because each one needs 64 MiB of memory.
- `AuthStore::set_up_first_admin(username, password)`: only while no admin exists; starts a session.
- `AuthStore::change_own_password(session, current, next)`: needs a valid session and the current password; the new session replaces the old one.
- `password::LoginLimiter`: 10 failures / 15 min / ip, then `RateLimitError`. Failures are kept in memory only, so a restart clears them.
- `password::change_password` and `AuthStore::reset_password`: both bump `sessionVersion` (logs everyone out). Resetting also creates the admin, named by `POWVIEW_ADMIN_USER`, when none exists.
- `session::issue_session`: token `${expiresMs}.${sessionVersion}.${nonce}.${sig}`, sig = HMAC-SHA256(secret, the first three parts), base64url.
- `session::verify_session`: signature, expiry, sessionVersion; constant-time compare.
- `token::create_token`: token = `powview_` + 32 random base62 chars, store sha256 only. `expiresInDays`: a positive whole number of days, or `null` (never); 0 is refused. The REST API accepts 1 to 3650. Omitted = 90. `expiresAt = createdAt + days`.
- `token::list_tokens`, `token::revoke_token`.
- `token::verify_api_token`: none when unknown, or when `expiresAt` has passed. Expired tokens stay listed until revoked. It changes nothing: `token::mark_used` writes `lastUsedAt`, at most once per minute.
- `token::is_local_key`: constant-time compare with the stored local key.
- Cookie name constant `session::SESSION_COOKIE = "powview_session"`.

### `powview_core::auth::token` (principals and access) and `powview_server::http::principal`

```rust
pub enum Principal {
    /// Signed-in admin (session), or the local CLI key on REST.
    User { label: String },
    Agent { label: String, scope: TokenScope, connections: TokenConnections, token_id: Option<String> },
}

pub fn authenticate(
    data: &AuthFile,
    presented: PresentedCredential<'_>,
    options: AuthenticateOptions<'_>,
    now: DateTime<Utc>,
) -> Authentication
```

`presented_credential` picks the first credential the request carries; `AuthenticateOptions` says
whether the request is for `/mcp`, whether sign-in is enabled, and the `X-PowView-Agent-Scope`
value.

- `Authorization: Bearer powview_…` → agent principal from the token.
- `X-PowView-Local-Key: <localKey>` → on REST: `user` ("local CLI"); with `options.mcp`: agent with scope from header `X-PowView-Agent-Scope` (`read` default, `write` allowed), label "local CLI".
- Cookie `powview_session` valid → `user` (label = admin username). With auth disabled every request without other credentials is `user` "local", except `/mcp` which still needs a token or the local key.
- The checks stop at the first credential present. A Bearer header or a local key header that does not match gives no principal, and the session cookie is not tried.

`Principal::effective_access(connection_id, read_only, ai_access) -> Access`

- user: `read` when `read_only`, otherwise `write`. The AI setting is ignored.
- agent: `none` if `ai_access` is `off` or the token is limited to other connections; otherwise the lowest of (scope: read→read, write/admin→write), `ai_access` (`read` caps at read), and `read` when `read_only`.

`Principal::can_manage_connections`: user, or agent with scope `admin`.
`Principal::can_manage_tokens`: user only.

### `powview_core::connections::secret`

- `encrypt_secret(settings, plain)` → `enc:v1:<base64 iv, 12 bytes>:<base64 ciphertext + 16-byte GCM tag>` (AES-256-GCM).
- `decrypt_secret(settings, stored)`: a value without the `enc:v1:` prefix is refused with "A stored secret is not encrypted. Save it again.". A bad key or tampered value fails with the message "This saved password cannot be decrypted. …".
- Key: `POWVIEW_SECRET` (at least 16 characters, else the server does not start) → SHA-256 over a fixed domain string and the secret. Otherwise `encryption.key` in the data folder, created on first use.

### `powview_core::query::agent`

- `check_read_only_sql(sql)`: the SQL is split into statements (`powview_core::query::sql::split_statements`). Read access needs exactly one statement whose first word is one of `SELECT WITH EXPLAIN SHOW VALUES TABLE`. Otherwise the error is "Only one read-only statement (SELECT, WITH, EXPLAIN, SHOW, VALUES, TABLE) is allowed with read access."
- `run_agent_query(pool, &AgentQueryInput { sql, access, max_rows }) -> AgentQueryResult`. The caller resolves the connection and its pool; `max_rows` defaults to 200 and is clamped to 1 to 1000. Each statement can run for 15 seconds (`statement_timeout`). This is a default, not a limit: a script with write access can change it.
  - `read`: the statement is sent together with `BEGIN READ ONLY` and `SET LOCAL statement_timeout = '15s'`, in one round trip. The transaction is not committed. Releasing the connection to the pool rolls it back.
  - `write`: transaction control statements (BEGIN, COMMIT, ROLLBACK, SAVEPOINT and similar) and `COPY ... FROM STDIN` / `TO STDOUT` are refused. The statements run after `BEGIN; SET LOCAL statement_timeout = '15s'`, and a successful run ends with `COMMIT`. An error rolls the transaction back when the connection is released.
  - Each statement returns at most `max_rows` rows. The result is the last statement's columns and rows, and `rowCount` is the sum over all statements (`null` when a statement was truncated or reported no count).
  - values as the text PostgreSQL prints (see [compatibility.md](compatibility.md#b-lossless-text-values)); booleans are `"true"` / `"false"`, and `NULL` stays `null`.
  - `AgentQueryResult = { columns: { name: string; type: string }[]; rows: Record<string, string | null>[]; rowCount: number | null; truncated: boolean; durationMs: number; command: string | null }`
- `agent_schemas`, `agent_tables` and `agent_describe` (same module) return the compact shapes that REST uses. They are built on `powview_core::admin::introspect`.

### `powview_core::auth::audit`

`AuditLog::append(entry)` (a failure is logged, never returned to the caller), `AuditLog::read(limit)` (newest first).

### `powview_core::connections::store` and `connections::managed` (powview.yaml)

`ConnectionStore` is the one way to read or change `connections.json`. Its async methods (`list`, `get`, `create`, `update`, `delete`, `touch` and the SSH host key pin) each run on a blocking thread and hold one lock per data folder until the file is written. Clones share the lock, and the lock is held even when the caller has gone away, so two changes never overwrite each other. `update` builds the new input from the connection as it is saved, under the lock. `match_reference` resolves a reference: an id wins, and otherwise an exact name must match exactly one connection. Errors: `StoreError::NotFound` ("Connection not found. It may have been deleted."), `StoreError::Interrupted` ("The connection store shut down before the change was saved.") and `StoreError::Managed`. A missing id on delete is not an error.

```yaml
connections:
  - id: prod # required, [a-z0-9_-]{1,40}, stable
    name: Production # optional
    url: postgresql://app_ro@db.internal:5432/app?sslmode=require # password in URL optional
    password_env: PROD_PG_PASSWORD # optional, read at connect time
    read_only: true # optional, default false
    production: false # optional, default false (Production marker, confirm before changes)
    ai_access: read # off | read | write, default read
    color: blue # optional, one of CONNECTION_COLORS
    ssh: # optional SSH tunnel
      host: bastion.example.com
      port: 22 # default 22
      user: deploy
      password_env: BASTION_PW # exactly one of password_env, private_key_file, private_key_env
      # private_key_file: /run/secrets/bastion_key   (path inside the container)
      # private_key_env: BASTION_KEY
      # passphrase_env: BASTION_KEY_PASS             (key logins only)
      # host_key: SHA256:...                         (pinned fingerprint, optional)
```

The `ssh` block holds references only; the secrets are read when the tunnel starts.

The file is read as YAML 1.2 with `saphyr` (a `.json` file with `serde_json`) and checked field by field. Each entry is checked on its own: one message names every bad entry with its path (`connections.1.url: ...`), entries joined by `; `, and duplicate ids are reported too. Unknown keys in a connection or its `ssh` block are refused. A number where a string belongs is refused (`id: 123`). On every connection store load: managed connections are upserted by id (keep `lastUsedAt`), managed ones no longer in the file are removed. Invalid file: log a warning and ignore the whole file, so its connections stay as they are in the store (never crash). The log and the messages never show a value of the file. A byte order mark at the start is skipped, as for the JSON files. Managed connections cannot be edited or deleted through the UI, API or CLI: they fail with `Managed by powview.yaml. Change the file and restart pow/view.` (`store::MANAGED_ERROR`).

`store::resolve_password` gives the password to connect with: the variable named by `passwordEnv` when the connection names one, otherwise the stored password.

### `powview_core::connections::tunnel` and `powview_core::connections::ssh`

One russh client per connection with an SSH tunnel. `TunnelManager::ensure_tunnel` starts its SSH session when a stream needs it (concurrent callers share the start) and returns the `Tunnel`, a `postgres::Passage` whose `open` gives a stream: a channel of the session to the database. A changed setting gives a new tunnel. A dropped SSH connection is re-opened on the next use. `close_tunnel(id)` runs when a connection is saved or removed; it takes the tunnel out of the map, and the tunnel lives on until its last user is gone. `Tunnel::for_test` is the temporary tunnel for "Test connection" of a connection that may not be saved yet; dropping it closes the tunnel once its test is over. The host key is checked during key exchange with a SHA-256 fingerprint in OpenSSH's format (see [compatibility.md](compatibility.md#c-ssh-host-key-pinning)). `connections::ssh` holds the pure parts (cache key, `merge_ssh_input`, `ssh_info`). Clients reach PostgreSQL through `PoolRegistry::pool_for` (pools and the SQL editor), whose options come from `PoolRegistry::options_for`. Client programs use `transfer::pg_target::Target`: through a tunnel it holds a `transfer::local_port::LocalPort`, and the program connects to `hostaddr=127.0.0.1` with the port of that local port, so the certificate is checked against the real name.

### `powview_server::http` and `powview_server::routes`

- `routes::v1::access`: the rules REST and MCP share. Which connections a principal sees, the access check, the create and edit rules for agents, and `run_query`, the one audited path that runs a query.
- `http::error`, `http::extract` and `http::util`: JSON and error responses, the typed extractors (1 MB cap for JSON bodies), cookie helpers and the check for requests from another site (`tower_http::csrf`).
- `routes::v1`, `routes::auth` and `routes::mcp`: the handlers for `/api/v1`, `/api/auth` and `/mcp`. The browser routes live in the other `routes::*` modules.

## 5. HTTP

All JSON. Errors: `{ "error": { "code": string, "message": string } }`. Status codes in use: 400, 401, 403, 404, 405, 408, 409, 410, 413, 422, 429, 500, 501 and 503.
A request that is not valid HTTP (a malformed `Content-Length`, or a header line without a colon) never reaches the API: the server answers with an empty 400, `Content-Length: 0` and no body.
A POST, PUT, PATCH or DELETE from another site is refused with 403 `cross_origin`, before the answers for a wrong method (405) and a missing sign-in (401). `Sec-Fetch-Site` must be `same-origin` or `none`; without that header, `Origin` must name exactly the host in the `Host` header. A request with neither header passes, because a browser always sends one of them with such a request. A request that carries the session cookie must also send `Content-Type: application/json` (400 `content_type`). A request without that cookie may send any content type: its body is read as JSON all the same, so `curl -d` with a JSON body works. An empty body, or one of white space only, is read as `{}`.

### `/api/auth/*` (`routes::auth`; for the CLI only)

- `GET  /api/auth/state` → `AuthState` (the CLI uses it to find the server)
- `POST /api/auth/reset-password` `{ password }` (local key only) → `{ ok: true }`. A password the rules refuse is 400 `invalid_input`; a failure to store it is 500.

Sign-in, first-time setup, sign-out and password change are the browser's `/api/session/*` routes (`GET /api/session`, `POST /api/session/login`, `POST /api/session/setup`, `POST /api/session/logout`, `POST /api/session/password`), wrapped by `src/api/session.ts` and `src/api/account.ts` and implemented by `routes::session` on top of `AuthStore`. They set the same session cookie. The cookie is `HttpOnly; SameSite=Lax; Path=/; Max-Age=<session length in seconds>`, with `Secure` when the request is https (or `POWVIEW_SECURE_COOKIES` says so). Sign-out sends `Max-Age=0`.

### `/api/v1/*` (`routes::v1`, one method router per path)

Each path is an explicit axum route. A path the API does not have is the JSON 404 `not_found`; a wrong method is the JSON 405 `method_not_allowed` with axum's `Allow` header (GET also lists HEAD). Path parameters are decoded once. Authentication is an extractor, and it runs before the body is read: the token and audit routes refuse any API token, and the connection-changing routes refuse an API token without the admin scope.

- `GET    /api/v1/connections` → `(ConnectionInfo & { access: Access })[]` (agents: only `access !== 'none'`)
- `POST   /api/v1/connections` `{ url?, name?, host?, port?, database?, user?, password?, ssl?, readOnly?, production?, aiAccess?, color?, ssh? }` (url or host+database+user; a URL gives host, port and database, and user, password and ssl when it gives them, else `postgres`, no password and `disable`; its `sslmode` accepts disable, allow, prefer, require, no-verify, verify-ca and verify-full, its `ssl` accepts true, 1, false and 0, and any other value refuses the URL; `ssh` is an `SshInput`, see section 3) → 201 `ConnectionInfo`
- `PATCH  /api/v1/connections/:id` same fields, all optional; a `url` replaces host, port and database, and replaces user, password and ssl only when it gives them; `ssh: null` removes the tunnel, an omitted `ssh` keeps it; `clearPassword: true` removes the stored password → `ConnectionInfo`
- SSH settings without a login secret → 400 `invalid_connection`. A key that is not a whole private key (its `-----BEGIN ... PRIVATE KEY-----` line and a matching `-----END ...-----` line after it) → 400 `invalid_request`. The key text is not decoded: only these lines are checked.
- `DELETE /api/v1/connections/:id` → `{ ok: true }`
- `POST   /api/v1/connections/:id/test` → `{ ok, latencyMs, serverVersion }`, or `{ ok: false, error }`. This route does not return `hostKey`. The app's own test does.
- `GET    /api/v1/connections/:id/schemas?database=` → `{ name, isSystem }[]`
- `GET    /api/v1/connections/:id/tables?schema=public&database=` → `{ schema, name, kind, estimatedRows, comment }[]`
- `GET    /api/v1/connections/:id/tables/:schema/:table?database=` → `{ schema, name, kind, comment, columns: { name, type, nullable, default, primaryKey, references }[], indexes: { name, definition }[] }`
- `POST   /api/v1/query` `{ connection, sql, database?, maxRows?, write? }` → `AgentQueryResult`; `write: true` needs effective `write` (else 403 `write_denied`); otherwise runs with `read`. A query of a signed-in user runs the same way here, and is audited too (source `api`). A query that the server stops during its shutdown ends with 503 `server_stopping`, and its audit entry says so.
- `GET    /api/v1/tokens` · `POST /api/v1/tokens` `{ name, scope?, connections?, expiresInDays? }` → `{ token, info }` · `DELETE /api/v1/tokens/:id`
  - `expiresInDays`: integer 1..3650, or `null` for a token that never expires. Omitted = 90. Expired tokens get 401 and stay listed until revoked.
- `GET    /api/v1/audit?limit=100` → `AuditEntry[]` (`limit` from 1 to 1000; other values get 400 `invalid_request`)
- On `/api/v1`, an empty query value (`database=`, `schema=`, `limit=`) is the same as no value. A value that is there and wrong is a 400 `invalid_request` that names the parameter.
- The browser's AI access page uses `GET/POST /api/tokens` and `DELETE /api/tokens/:id` (`src/api/tokens.ts`) and `GET /api/audit?limit=` (`src/api/activity.ts`), which call the same `powview_core::auth::token` and `powview_core::auth::audit` functions as these routes.
- Connection management needs `can_manage_connections`, tokens and audit need `can_manage_tokens`.
- An agent with `admin` scope can manage connections, but cannot set AI access to `write`, raise AI access, or make a read-only connection writable. Those return 403 `agent_loosening`. A connection an agent creates starts with AI access `read` (or `off`), and is read-only only if asked.
- `connection` / `:id` accepts the id or the exact connection name. A name shared by more than one connection gives 409 `ambiguous_connection`.

### `/api/export/*` and `/api/import/*` (`routes::transfer`, `routes::import`)

The route modules are thin. The logic is in `powview_core::transfer`: `export` (table export), `dump` (database export), `import_csv` and `restore`. Calls without credentials get 401 `unauthenticated`.

Signed-in users and the local key only (`authenticate`). API tokens and agents get 403. A table export and a job download answer with attachments (`Content-Disposition: attachment`, `Cache-Control: no-store`), not JSON. Backup and restore start a job and answer with JSON. An error before the first byte is the usual JSON error body. A failure after the body has started ends the stream early and is logged on the server.

- `GET /api/export/table?connection=&schema=&table=&format=csv|json|ndjson|sql` plus optional `database=`, `where=`, `q=`, `filters=`, `sort=` → the rows as a streamed file, `<table>.<ext>`. `connection` takes the id or the exact name. `database` defaults to the connection's database. `filters` (JSON array of `{column, op, value?}`, at most 100), `sort` (JSON array of `{column, direction}`, at most 20), `where` (at most 10,000 characters) and `q` (at most 1,000 characters) are the grid's own, so the export matches the grid. The rows are streamed: each piece of about 64 KB is read when the client takes it, inside one read-only transaction with no statement timeout. Errors: 400 `invalid_request` (missing or bad parameter), 400 `query_failed` (bad WHERE or SQL), 404 `not_found` (connection or table).
- `POST /api/export/database` with a JSON body `{ connection, database, content: all|schema|data, format: sql|sql-gz|custom, schemas?: string[], tables?: { schema, name }[] }` → 202 `{ job }`, a backup job that runs in the background (`job.kind` is `export`, and `status` is `queued` or `running`). `connection` must be the id: a name is not accepted. `content` and `format` are required. `schemas` and `tables` are exclusive, and each takes at most 1000 items; a repeated item counts once. Names are taken exactly as they are sent: not empty, at most 63 bytes and without NUL. Download the finished file with `GET /api/jobs/{id}/download`. Errors: 400 `invalid_request` (a rule above failed), 400 `invalid_json` / `content_type` / `body_too_large` (the usual JSON body rules), 403 `forbidden` (token or agent), 403 `cross_origin`, 404 `not_found` (connection id), 501 `pg_dump_missing` (no job is created). A pg_dump failure after the job starts is not an HTTP error: the job ends with `status: "failed"` and a `message`.
- `POST /api/import/csv?connection=&database=&schema=&table=&header=0|1&nullEmpty=0|1&delimiter=&mapping=` with the raw CSV file as the body (not multipart) → `{ inserted: number }`. `connection` is the id. `delimiter` is one ASCII character, and not a quote or a line break. `mapping` is a JSON array of `{ column, source }`, where `source` is the 0-based column of the file; the other columns of the table get their default. The file is UTF-8 text, with or without a byte order mark. Empty values become NULL when `nullEmpty=1`. The rows go in while the file arrives, up to 500 at a time, inside one transaction, so a failure or a client that goes away leaves the table as it was. PostgreSQL decides whether the table, the columns and the values fit; a view that it can write through works too. The body is limited to `POWVIEW_MAX_IMPORT_MB` (default 200). Errors: 400 `invalid_request` (a wrong parameter, no mapped column, no data rows, text that is not UTF-8, a line with a different number of values than the first line, or a mapped column that the first line lacks), 400 `database_error` (PostgreSQL refuses the table or a column), 400 `aborted` (the upload broke off), 403 `forbidden` (token or agent), 403 `cross_origin`, 403 `read_only`, 404 `not_found` (connection), 413 `too_large`, 422 `import_failed` (PostgreSQL refuses a row; the message starts with `Line n:` or `Lines a-b:`).
- `POST /api/import/restore?connection=&database=&format=sql|sql-gz|custom&atomic=0|1&clean=0|1` with the raw backup file as the body (not multipart) → 202 `{ job }` once the upload is complete and the restore is queued. `connection` is the id. `format` is required. `clean=1` is only for `custom` files (400 otherwise). The format must match the file's first bytes: `custom` starts with `PGDMP`, `sql-gz` with gzip magic `1f 8b`, `sql` is neither; a mismatch is 400 `invalid_request` ("The file looks like X, not Y."). `atomic=1` runs psql with `ON_ERROR_STOP=1` inside `--single-transaction`, or pg_restore with `--single-transaction --exit-on-error`; `atomic=0` keeps going past errors. A custom file for a server older than PostgreSQL 17 goes through `pg_restore --file=-` into psql with the same rules, because the server does not know the `transaction_timeout` setting in the file. `clean=1` runs pg_restore with `--clean --if-exists`. The upload is written to the folder of the job, which only the user of the server can read; `sql-gz` is decompressed on the way. The file is removed after the restore. The arguments are an array, the password only travels in `PGPASSWORD`, and a cancelled job stops the tool. The restore job's `status` is `done` when the tool exits 0 (`errors` may still be above 0 when `atomic=0`), and `failed` otherwise, with a `message` that starts "The restore stopped with an error. Nothing was changed." (atomic) or "The restore finished with errors. Some changes may have been applied." and then the first error. Each job also has `exitCode`, `errors` (the count of error lines in stderr) and `log` (the last 60 lines of stderr, in `GET /api/jobs/{id}` only). Errors before the job starts: 400 `invalid_request` (connection or database rules, `clean` without `custom`, a format mismatch, an empty file or a damaged gzip; a failed upload is recorded as a failed job), 403 `forbidden` (token or agent), 403 `cross_origin`, 403 `read_only`, 404 `not_found` (connection), 413 `too_large` (over `POWVIEW_MAX_RESTORE_MB`), 501 `pg_tools_missing` (no job is created).
- `GET /api/export/database/status` → `{ version: string | null, problem: string | null }`: pg_dump's version (for example `"18.1"`), or why backups cannot run. Same auth as the database export. `Cache-Control: no-store`.
- Jobs (`routes::jobs`): signed-in users and the local key only; API tokens and agents get 403 `forbidden`. A malformed job id is 404.
  - `GET /api/jobs` → `{ jobs }`, the job objects without `log`, newest first.
  - `GET /api/jobs/{id}` → `{ job }`, with `log` when the job has one. An unknown id is 404 `not_found`.
  - `POST /api/jobs/{id}/cancel` → `{ job }`, the job after the cancel.
  - `DELETE /api/jobs/{id}` → 204, removing a finished job and its files. A job that is still running or queued is 409 `not_finished`. An unknown id is 404 `not_found`.
  - `GET /api/jobs/{id}/download` → the export file, served by tower-http's `ServeFile`: 200; 206 for one `Range: bytes=` range; 416 for a range that cannot be served, and for several ranges (that answer carries tower-http's text, not the file). Headers: `Content-Type: application/octet-stream`, `Content-Disposition: attachment; filename="<name>"; filename*=UTF-8''<name>`, `Cache-Control: no-store`, `X-Content-Type-Options: nosniff`, and the `ServeFile` headers `Accept-Ranges`, `ETag` and `Last-Modified`. A job that is not a finished export is 409 `not_ready`. A file that is no longer on the server is 410 `file_gone`.
  - Job fields: `id`, `kind` (`export` or `restore`), `status` (`uploading`, `queued`, `running`, `done`, `failed`, `cancelled` or `interrupted`), `connectionId`, `connectionName`, `database`, `format`, `createdAt`, and when set `content` (export), `atomic` and `clean` (restore), `filename`, `startedAt`, `bytes`, `errors`, `exitCode` (missing when the program was stopped by a signal), `message`, `finishedAt`, and `log` (`GET /api/jobs/{id}` only). The keys are the same in every answer.

### `/mcp` (`routes::mcp`)

Streamable HTTP, stateless, JSON answers only, through the official Rust SDK (`rmcp`). `POST` takes one JSON-RPC 2.0 message; there are no batches. `GET` and `DELETE` → 405.

- **Credentials**: an API token or the local key (`Surface::Mcp`). Without one the answer is 401 with `WWW-Authenticate: Bearer`, before the message is read. The session cookie is not accepted here.
- **Other sites**: a request whose `Origin` is another site is 403 `cross_origin`.
- **Versions**: 2026-07-28 (`server/discover`, the version in `_meta` of each request, and the headers `MCP-Protocol-Version`, `Mcp-Method` and `Mcp-Name`, which must match the body), and 2025-11-25, 2025-06-18, 2025-03-26 and 2024-11-05, which start with `initialize`. `initialize` with another version agrees on 2025-11-25.
- **HTTP errors**: `Accept` must name `application/json` and `text/event-stream` (406), the body must be JSON by its content type (415) and at most 1 MB (413). A message that is not valid is 400 with a JSON-RPC error.
- **Lists**: `tools/list` and `prompts/list` are the same for every caller. A client of 2026-07-28 may keep them for five minutes (`ttlMs`).
- **Results**: every tool answers with one text and no `structuredContent`. A failure that the agent can act on (no access, wrong arguments, an SQL error) is a result with `isError: true`. Only an unknown tool is a JSON-RPC error.

The tools are in `powview_server::mcp::tools`, one module for each, with their arguments and descriptions. [ai-and-api.md](ai-and-api.md#tools) lists what they do. The rules that all of them share:

- **Access**: the connection is resolved for the principal with the rules of `routes::v1::access`, so a connection that a token may not use does not exist for it. `run_query` with `write` and `test_change` need the write rule. Everything else runs in a read-only transaction with the time limits of agent queries.
- **Size**: `max_chars` is 6,000 by default and from 500 to 16,000. Only `mcp::text` can build an answer, so none is longer. Long values and lines are cut first, each with the number of characters that were left out, and then the last lines. The status line says how many are shown and how to see the others.
- **Data is data**: a value from the database is escaped before it becomes part of a line, so it cannot look like another line of the answer.
- **Reports that read tables** (`profile_table` with `exact`, `check_data`) give each statement 15 seconds and all of them 45. A part that takes too long is named and the others still count. `compare_data` reads each side with one or two statements of 15 seconds each. When that is not enough, its error says to compare a part of the rows with `where`.
- **Audit**: a statement of the agent is recorded with source `mcp`: `run_query`, `explain`, `test_change`, `compare_data` (one entry for each side) and `run_saved_checks` (one for each check). The other tools run only fixed statements of pow/view, also `check_data` and `profile_table`, which read rows. Those are not recorded.

### Browser routes (UI)

The browser calls these private REST routes: `/api/connections`, `/api/session/*`, `/api/tokens`, `/api/activity`, `/api/audit`, `/api/databases`, `/api/database-create-options`, `/api/server-info`, `/api/roles`, `/api/role-names`, `/api/explorer/*`, `/api/grid`, `/api/count`, `/api/apply`, `/api/query`, `/api/explain`, `/api/cancel`, `/api/database-health`, `/api/saved/queries`, `/api/saved/views`, `/api/update-info`. `src/api/client.ts` is the transport; the other modules in `src/api/` have one function for each route.

Each database and role change takes an optional `dryRun` boolean, `false` by default: `POST /api/databases`, `PUT` and `DELETE /api/databases/{name}`, `POST /api/roles`, `PUT` and `DELETE /api/roles/{name}`, and `POST /api/roles/{name}/privileges`. With `dryRun: true` the server reads the catalog, applies every rule and plans the statements exactly as a real run does, then answers with the same `AdminResult`: `ok: true`, `statements` (the plan), `ran: 0` and no failure. Nothing is changed and no pool is closed. A change that a real run refuses is refused the same way with `dryRun`: the same 4xx and the same message. The password of a role is masked in the plan, as in a real run. `GET /api/database-create-options` gives `supports`, which lists the locale providers, builtin locales and options that this server takes.

The routes are private: without a credential they answer 401 `unauthenticated`. They serve signed-in users and the local key, so an API token gets 403 `forbidden`; a token works on `/api/v1` and `/mcp` only. The browser transport throws an `ApiError` with status 401 and the server's code. The query client sends the user to sign-in on it; the sign-in page shows the server's own message (a wrong password is also a 401). `GET /api/session`, `POST /api/session/login` and `POST /api/session/setup` are the only public ones.

Mutations carry the rules above: no request from another site (403 `cross_origin`), and a request with the session cookie must send `Content-Type: application/json` (400 `content_type`).

## 6. CLI `powview` (`powview_server::cli`, in the same binary as the server, installed as `/usr/local/bin/powview` in the image)

Talks to `/api/v1`, `/mcp`, and the export and import routes. Auth: `POWVIEW_TOKEN` if set, else the local key read from `$POWVIEW_DATA_DIR/auth.json` (works inside the container: `docker exec powview powview …`).

```
powview status [--json]
powview conn list [--json]
powview conn add <url> [--name N] [--read-only] [--production] [--ai off|read|write] [--color C] [--password-stdin] [--json] [--ssh user@host[:port] (--ssh-key FILE | --ssh-password-stdin)]
powview conn edit <id|name> [--name N] [--url U] [--read-only | --writable] [--production | --not-production] [--ai off|read|write] [--json] [--ssh user@host[:port]] [--ssh-key FILE | --ssh-password-stdin] [--no-ssh]
powview conn remove <id|name> [--yes]
powview conn test <id|name>
powview tables <conn> [--schema S] [--json]
powview describe <conn> <table> [--schema S] [--json]
powview query <conn> "<sql>" [--write] [--json] [--max-rows N]
powview export <conn> <table> [--schema S] [--format csv|json|ndjson|sql] [--where "<sql condition>"] [--output FILE]
powview dump <conn> [--database D] [--content all|schema|data] [--format sql|sql-gz|custom] [--schema S]... [--table schema.table]... [--output FILE]
powview token create <name> [--scope read|write|admin] [--conn id,id] [--expires 30d|90d|1y|never|<n>d] [--json]   (default 90d)
powview token list [--json]
powview token revoke <id>
powview audit [--limit N] [--json]
powview admin reset-password [--password-stdin]
powview mcp [--write]          # stdio MCP bridge for agents (Claude Code, Cursor, …)
powview help
```

Human-readable tables by default, `--json` for scripts. Exit code 1 on errors with the API message on stderr; usage errors exit with code 2.
`--ssh-key FILE` reads the key file on the machine running the CLI and sends its text. `--ssh-password-stdin` cannot be combined with `--password-stdin`. On `conn edit`, `--ssh` alone keeps the saved login method and secret (and `--ssh-key`/`--ssh-password-stdin` alone keeps the saved host, port and user); `--no-ssh` removes the tunnel.
`powview export` and `powview dump` use the local key only (`POWVIEW_TOKEN` is not sent; the export routes refuse tokens). They stream the response body to the file (or to stdout with `--output -`) and print `Saved <file> (<size>)` to stderr. `export` takes `schema.table` or `--schema`, defaults to `--format csv` and writes `<table>.<format>` in the working directory. `dump` resolves the connection id through `GET /api/v1/connections` (the dump route takes an id, not a name), checks `GET /api/export/database/status` first (when pg_dump is missing it prints the server's pg_dump message and exits 1), then calls `POST /api/export/database`, waits for the job, downloads `GET /api/jobs/{id}/download` and removes the job with `DELETE /api/jobs/{id}`. Its `--schema` and `--table` repeat and cannot be combined. Default output `<database>-<YYYYMMDD-HHmm>.sql` (`.sql.gz` for `sql-gz`, `.dump` for `custom`).

`powview restore <conn> <file> [--database D] [--keep-going] [--clean]` runs a `.sql`, `.sql.gz` or `.dump` file into a database. The format is read from the file's first bytes, the same way the UI does it. It uses the local key and the restore route above, waits for the restore job, prints the job's log to stderr, and prints `Restored <file> into <database>.` on success. `--keep-going` turns off all or nothing; exit code 1 when the run counted errors or failed.
`powview mcp`: reads newline-delimited JSON-RPC from stdin, POSTs each line to `/mcp` with the local key (or token) and `X-PowView-Agent-Scope: read|write`, writes each response as one line to stdout; notifications produce no output. Requests run at the same time, at most 32. `notifications/cancelled` closes the HTTP request that it names, which stops its statement in PostgreSQL. Never print anything else to stdout.

## 7. UI

- `/setup` (first start) and `/login` pages; a guard in the root route sends people there. A 401 from the API client (an `ApiError` with status 401) sends the user to `/login`, except on those two pages.
- Settings dialog has two tabs: **General** (current content) and **Account** (signed in as, change password, sign out).
- **AI access** is a separate dialog, opened from the command palette. Its **Tokens** tab creates tokens (name, scope, connections; shown once, with copy buttons and ready-to-paste MCP setup for Claude Code and Cursor), and lists and revokes them. Its **Activity** tab shows recent agent queries from the audit log.
- Connection dialog: "AI and API access" select: Off / Read only (default) / Read and write, with a one-line hint.
- Sidebar: the database Select lists every database on the server. Command palette "Switch to …" lists them too.
- Managed connections (from powview.yaml): a "Managed" badge; edit and delete are disabled with a tooltip.
- All copy natural English, no em dashes.
