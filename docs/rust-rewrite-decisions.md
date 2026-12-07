# Rust rewrite decisions

Accepted divergences from the TypeScript reference, judgment calls, and
follow-ups. Everything not listed here matches the reference exactly (verified
by review, oracle tests, or live runs). Entries are newest-last per area.

## PostgreSQL protocol and driver (sqlx)

- Dynamic result sets go through the simple protocol (`raw_sql`) with
  server-rendered text; parameterized display queries stay extended only when
  every output column is statically `::text` (see `docs/rust-spikes.md`).
- Prepared-statement cache is disabled (`statement_cache_capacity(0)`) and
  `extra_float_digits` is unset: node-postgres uses unnamed statements and
  never sends the option.
- sqlx hardcodes `TimeZone: UTC` in the startup message; node sends nothing
  (server default applies). Timestamptz text therefore always renders in UTC.
  Identical whenever the server default is UTC (all our environments).
  FOLLOW-UP (enhancement, out of scope): a display-timezone setting.
- `EXECUTE` reports the inner statement's tag via a `pg_prepared_statements`
  lookup; `CREATE TABLE/MATERIALIZED VIEW AS` reports `SELECT n`; remaining
  multi-word tags (`END`→`COMMIT`, `DECLARE CURSOR`, `SET CONSTRAINTS`, ...)
  are derived from leading keywords. All verified against PostgreSQL 17.
  Consequence kept deliberately: CTAS reports `SELECT`, so the frontend
  treats it as read-only — exactly like the reference (stale schema panel
  after CTAS included).
- Notices (`RAISE NOTICE`, …) are dropped: sqlx 0.9.1 only logs them through
  `tracing` with no per-connection callback (confirmed in its source).
  FOLLOW-UP: file/lobby a sqlx upstream issue for notice callbacks.
- `$1`-style parameters in raw editor SQL fail with `42P02` (simple protocol)
  instead of `08P01` (extended with no binds). Both are errors; crafting the
  other message would mean fabricating server errors.
- `signal_backend` uses a fresh connection (the pooled call could wait behind
  the queries it must stop). Same outcomes as the reference, better timing.
- `PoolTimedOut` (10 s acquire timeout) is new: node-postgres waits
  indefinitely. Failing fast with sqlx's message beats hanging a worker.
- `PoolClosed` reuses node-postgres's verbatim text.
- No TCP keepalive option exists in sqlx; the 60 s idle recycling makes it
  moot (node's 2 h OS-default keepalive never fired first either).
- sqlx reads `PGHOSTADDR`/`PGSSLROOTCERT`/`PGSSLCERT`/`PGSSLKEY`/`PGPASSWORD`/
  `PGOPTIONS` from the environment; node-postgres ignores them. Honoring them
  is libpq-conventional (psql and pg_dump do the same); documented, not
  neutralized.

## SSH tunnels (russh)

- `russh` accepts any host key unless a verifier is set: every connection sets
  one (pin check + first-use observation). Verified live, incl. wrong-pin
  rejection with the exact reference message.
- Certificate host keys are fingerprinted by inner key; ssh2 may have hashed
  the certificate blob instead. A cert-host pin from the old build may need
  one re-accept. Plain keys (ED25519 tested, RSA same path) are unaffected.
- Drop detection is polled (`is_closed`) instead of event-driven; steady
  states are identical, warnings may arrive later.
- `close_all` and the `with_tunnels` test seam have no TS equivalent; both
  are additive (shutdown/tests) with no behavior attached.

## Text, numbers and files

- `argon2id` password hashes created by Bun verify byte-identically in Rust;
  new hashes use Bun's observed parameters (`m=65536,t=2,p=1`).
- Fractional or out-of-`u16` ports in a hand-edited `connections.json` fail
  at load; the reference fails at connect time. The write path never stores
  such values (validators enforce int 1–65535).
- Token `expiresAt`/`lastUsedAt` parsing accepts what the service writes
  (ISO-8601); hand-edited non-ISO dates fail instead of following `Date.parse`.
- Settings lists sort by code point, not ICU `localeCompare` (deterministic;
  only differs on punctuation/case-first-difference orderings).
- Truncation that would split a surrogate pair drops the astral character
  instead (Rust strings cannot hold lone surrogates): SQL previews, audit SQL.
- YAML merge keys (`<<`) merge with standard precedence; Bun's quirky merged
  key *order* is not replicated (values and validation outcomes are exact).
- CSV delimiter sniffing reads the first 64K UTF-16 units; beyond a 64K
  first line the reference window is transport-chunk-dependent and cannot
  match exactly.
- A NUL byte in a CSV field or filter value is rejected client-side (the
  simple protocol cannot carry NUL); the reference gets a server error.
  Same 4xx class, different text.
- Filter values and CSV cells are emitted as text literals; PostgreSQL
  coerces and errors exactly as with text parameters (verified live,
  including `LIKE` escapes and multi-row batches).
- CSV import buffers the whole body (limit checked upfront) instead of
  streaming chunks; outcomes (413/422/rollback/inserted) are identical.
- `file_too_large` formats fractional limits with Rust float `Display`,
  identical to JS interpolation for sane values.
- `serde_yaml` is deprecated upstream; YAML 1.2 via `saphyr` matches Bun
  (`on`/`yes` stay strings, duplicate keys keep the last).
- Counts decode to `i64`, not lossy JS `number`: identical below 2^53,
  exact above it (unreachable in practice).
- Activity/health timestamps render in SQL (`to_char(... AT TIME ZONE 'UTC',
  ISO)`), proven byte-identical to `toISOString()` (millis truncation and
  zero-padding included) against PostgreSQL 17.
- `pg_stat_activity` rows with a missing name field cannot happen; `blocked_by`
  decodes non-optional like the reference assumes (an empty array, never null).
- `time` was rejected in favor of the already-used `chrono`; duplicate
  helpers across parallel tasks were unified at integration (`text`,
  `pg_error`, `redact_secrets`, `non_empty`, `io_code`).
- `describe_fields` does not cache `pg_type` rows (the reference caches per
  connection): results are identical, custom types cost one extra catalog
  query per fetch. FOLLOW-UP: measure before optimizing (Phase 8).
- Grid `rows.length` fallback for `rowCount` and the `truncated → null` rule
  are ported exactly, including the cursor `SELECT`/count conventions.

## Dump and restore (pg_dump, psql, pg_restore)

- `pg_dump` 16 does not merely warn against a PostgreSQL 17 server, it
  aborts (`aborting because of server version mismatch`, exit 1, verified).
  The live tests gate all three client tools on major ≥ 17 and print the
  user-space recipe (pgdg `postgresql-client-17` .deb extracted with
  `dpkg-deb -x` into `~/.local/pg17-client`; no root needed). Keep that
  directory or the live tests fail loudly.
- Argument order for `pg_dump`, direct `psql` and the `pg_restore --file=-`
  → `psql --file=-` pipe is byte-identical to the reference, including the
  second `--single-transaction` after `--set=ON_ERROR_STOP` and the
  `--clean --if-exists` position.
- Tokio reports a file write as finished when it is merely queued:
  `run_dump` flushes before dropping the file, otherwise a restore uploaded
  right after a dump could read a truncated file (proven via inode tracing).
- `slice(-200000)` on the stderr log keeps a lone surrogate when it splits
  an astral character; Rust drops the whole character. Unobservable except
  through a pathological error message.
- Signalled child processes report exit code `-1`; Bun's own signalled code
  could not be reproduced here. Only the cancel path sees it and, like the
  reference, does not surface it.
- `format_limit` prints limits of 1e21 MB and above in full instead of JS's
  `1e+21` notation (absurd input, same meaning).
- Multi-member gzip archives are verified live (Phase 6): the decoder
  needed `multiple_members(true)` — without it only the first member's SQL
  ran. Covered by `restore::tests::receive_upload_decompresses_every_gzip_member`
  and `phase4_dump::dump_multi_member_gzip_restores_every_member`.
- `pg_target` over a real SSH tunnel is exercised live by
  `powview-core/tests/phase6_ssh_jobs.rs` (Phase 6 verification): an export
  job and a restore job through a bastion whose PostgreSQL has no host port,
  so the bytes can only have travelled the tunnel. Both job records complete
  and the rows round-trip.
- `async-compression 0.4.54` instead of a flate2-only loop: flate2 is
  synchronous and the upload is a streaming `AsyncRead`; buffering it would
  undo the streaming limit.
- Reused from earlier phases rather than re-ported: `store::redact_secrets`
  (checked against `redact.ts`), `literal::quote_ident`, the `text` JS
  trim and length helpers, `config::{restore_limit_mb, pg_dump, pg_bin,
  js_number}` (more exact than a `Number()` port, e.g. signed hex is NaN),
  `tunnel`, `pool` and `url::form_urlencoded`.

## Agent query, table export and access

- `run_agent_query` enforces READ ONLY in a single normal transaction with
  the database as the arbiter, not a statement classifier: a write inside a
  read query fails at `SET TRANSACTION READ ONLY`, and a failing write rolls
  back. Statement timeout 15 000 ms and `maxRows` 200 (cap 1 000) match the
  reference; all proven live.
- JavaScript number formatting for the JSON export uses `ryu` shortest
  digits. A differential fuzz of 1.5 M doubles against Bun's
  `Number::toString` found one real halfway-tie divergence (since fixed);
  the key cases are locked into unit tests.
- `jsonValue` parsing is a strict custom JSON parser rather than `serde_json`:
  a fuzz of 180 k cases against the reference function found serde
  mis-rounding doubles. Integer-key ordering follows JavaScript, lone
  surrogates round-trip and overflow becomes null, like the reference.
- JSON nesting beyond 1 000 levels falls back to the text form. The reference
  parses deeper until its own stack limit and then also falls back;
  `serde` caps at 128. Locked by a unit test.
- `AgentQueryInput` takes `i64` where the reference floors a JS number;
  validated callers always send integers, so the floor is the identity.
- `AGENT_SCOPE_HEADER` is exported although the reference keeps it private:
  the HTTP phase needs it.
- `access.rs` only re-exports `token::{Access, Principal}` and the header
  constants; no access logic is duplicated.
- HTTP wiring, pool-registry resolution and the cancel path are deferred to
  the HTTP phase by design.

## HTTP server (axum, Phase 5 A)

- Browser sign-in, setup, logout and password change are server-function
  RPC in the reference (`src/api/session.functions.ts`,
  `account.functions.ts`); its own test asserts the old
  `/api/auth/{login,setup,logout,password}` paths answer 404. Phase 5 A
  therefore mounts only `GET /api/auth/state` and
  `POST /api/auth/reset-password`, exactly like `auth-api.server.ts`.
  `AuthStore::{sign_in, set_up_first_admin, change_own_password}` exist
  for the new REST endpoints that replace the RPC (next wave, before the
  frontend port).
- `/healthz` and `/api/v1/openapi.json` are Rust-only (phase 0 decisions);
  the reference answers the OpenAPI path with 401 from its v1 gate.
- ETag is FNV-1a 64 instead of Bun's wyhash; the `"<lowercase hex>"` format,
  strong comparison, `W/`, `*` and 304 semantics match. Verified against
  Bun with real precompressed `.br`/`.gz` bytes (headers and body bytes
  identical).
- No dynamic compression yet: only precompressed static siblings are
  served, and no mounted response exceeded the reference's 1 KB threshold.
  FOLLOW-UP: a tower-http `CompressionLayer` matched to the reference's
  threshold and encodings before the first large dynamic route.
- Bun's global `maxRequestBodySize` (200 MB, 2048 MB when import is allowed)
  and 255 s idle timeout are not enforced; JSON bodies have the exact 1 MB
  `body_too_large` cap. FOLLOW-UP: `DefaultBodyLimit` at the reference's
  value when the upload routes land.
- The environment (`POWVIEW_AUTH`, `POWVIEW_SESSION_DAYS`,
  `POWVIEW_SECURE_COOKIES`, `POWVIEW_TRUST_PROXY`, `POWVIEW_ADMIN_USER`) is
  captured at startup; the reference rereads it per request. Only differs
  when the environment is mutated while running.
- `auth.json` is loaded or created eagerly at startup: a malformed file or
  an invalid `POWVIEW_ADMIN_USER` fails startup with the exact error, where
  the reference starts and answers 500 per auth request. Kept deliberately
  (fail loudly).
- Session-version overflow saturates at `u64::MAX`; unreachable.
- The reference sends no security headers beyond static `Cache-Control` /
  `Vary` and checks only `Origin` (no `Sec-Fetch-Site`); matched.
  FOLLOW-UP (enhancement): opt-in security headers.
- Unknown `/api/*` paths and malformed percent-escapes under `/api/*` answer
  a JSON 404 where the reference's SPA fallback answers an HTML 404 or an
  empty 400.
- `http-body 1.1.0` is pinned: axum otherwise adds `Content-Length: 0` to a
  304. `rust-embed` (pinned since phase 0) is now active for the SPA.
- `store::redact_secrets` became `pub` (visibility only) so 500 bodies are
  redacted the way the reference redacts them.

## Background jobs (Phase 4 D) and the CLI (Phase 5 B)

- The job store (`core::jobs`) keeps the reference's on-disk contract: one
  `jobs/<id>/meta.json` per job with the same key order, 2-space printing, no
  trailing newline, mode 0600 (job dir 0700); export and restore run through the
  Phase 4B `dump::run_dump` / `restore::run_restore`, never
  `export::export_table`.
- `job_store()` is a `OnceLock` singleton and `stop_jobs()` replaces the
  reference's `globalThis[JOBS_STOP]` hook. Rust has no process `exit` hook:
  **the server's signal handler must call `stop_jobs()` on SIGTERM and then
  `stop().await` (or let the process exit)**. `stop_sync` only signals the
  runner; the kill happens on its next poll.
- The write queue is per store, not process-wide like `json-file.server.ts`.
  Jobs metadata keeps the serialized guarantee; other JSON files are unaffected.
- Accepted deviations (from the delegate's report): a killed child records
  `exitCode: -1` where Bun's `proc.kill()` (SIGTERM) records 143 — the shared
  `run.rs` uses `Child::start_kill` (SIGKILL); a restore `meta.json` writes
  `startedAt` before `bytes` (names and values identical, key order is not
  semantic); numeric meta fields are `u64`/`i64`; cleanup parses RFC 3339
  dates only; `list` orders bytewise, not `localeCompare`.
- The CLI (`server::cli`) is a pure HTTP client, like `cli/powview.ts`: it
  reads `POWVIEW_URL` (or `PORT`), `POWVIEW_TOKEN` or the data folder's local
  key, and never imports store logic. `Cli` is a hand-written
  `clap::Subcommand`/`Parser` that reconstructs the original token order from
  clap's matches and then applies the reference `parseArgs` semantics, because
  clap's own diagnostics differ from Bun's in exactly the cases the oracle
  checks (`--name --help`, `-h=x`, `--`, repeated lists, bool-with-value).
- `main.rs` builds the root from `cli::command()` and adds `serve` as one more
  subcommand, instead of flattening the CLI into a derived enum: the reference's
  quirks live on the root command (no clap help/version flags, a hidden
  positional tail), so a derived root prints clap's help for `--help` and
  fails `foo` with clap's own error. Consequences: `powview` with no args and
  `powview --help` print the reference usage (exit 0), `powview --version` is
  `Unknown command: --version.` like the reference, and `serve` carries an
  explicit `--help` because the root disables clap's flag for every subcommand.
  Tracing is initialised only for `serve`, so CLI output stays clean under
  `RUST_LOG`.
- `reqwest` is built without `http2`: the CLI talks HTTP/1.1 to its own server
  and `h2` would only add code. `tower-http` sits at 0.6 for the whole
  workspace (reqwest 0.13 requires `^0.6`; the server only uses `TraceLayer`).
- Not yet verified: interactive TTY prompts (`rpassword` reads `/dev/tty`),
  Ctrl-C → 130, and Windows path normalisation. HTTPS is verified live
  (Phase 6): neither the reference nor the port serves TLS (`serve` is
  HTTP-only; the docs prescribe a reverse proxy), and the Rust CLI behind a
  TLS-terminating proxy accepts the proxy CA and refuses an untrusted CA and
  a wrong-hostname certificate exactly like the reference CLI. SSH-tunneled
  jobs are verified live by `powview-core/tests/phase6_ssh_jobs.rs`.

## Admin, explorer, saved and MCP routes (Phase 5E)

- The remaining TanStack server functions became REST routes under
  `/api/databases`, `/api/roles`, `/api/explorer`, `/api/saved/queries` and
  `/api/saved/views`, following the 5C-1/5C-3 conventions (splat dispatch,
  `guard_mutation` before auth, user principal only, `routes::zod`
  validation with byte-exact reference messages, core errors as 500s like
  the reference throws). Every message was pinned against the reference
  validators through a Bun oracle before the routes were written.
- Query-string numbers validate like deserialized JSON numbers (`?limit=10`
  is the number 10; `?limit=abc` fails the number check), because the
  reference validators never see strings for numeric fields.
- An out-of-`i32` `oid` answers the 500 PostgreSQL itself would surface
  (`value "…" is out of range for type oid`), since the core signature is
  `i32` and the validator accepts any safe integer.
- MCP (`/mcp`) reuses the v1 query path with `AuditSource::Mcp`, including
  a new `explain` input on the shared runner; `GET` is 405, unknown
  credentials are 401 with the `Bearer` challenge, and the six tool input
  schemas plus 305 argument cases replay the reference `schema-compat`
  fixture on every run.
- The v1 body validators were unified onto `routes::zod`, removing the
  second 400-line validation layer. The merge fixed two latent message
  bugs the old code had (required and optional enums now report the enum's
  own message for missing/wrong-type values, and `ssh.port` 1.5 is rejected
  instead of truncated to 1); the existing v1 unit tests pin the behavior.

## Shipping the Rust binary (Phase 10)

- Docker: the image is built from `crates/` in a `rust:1.100-slim` stage (one per target
  architecture), embedding the `dist/spa` built by the Bun client stage. The runtime is
  `gcr.io/distroless/cc-debian13` (same Debian 13 userland as the PostgreSQL 18 tools, no shell
  or package manager) with one 19.8 MB binary. The first Debian-slim runtime was 183 MB; the
  distroless one is 91.6 MB, below the 157 MB published Bun image. The healthcheck uses the
  exec form because distroless has no shell. `CARGO_BUILD_JOBS=2` is baked into the build stage so an arm64 build under
  emulation or a small CI runner does not start one rustc per reported CPU. The healthcheck runs
  `powview status --json` (the binary's own CLI), not a JavaScript one-liner.
- npm: the package is a launcher only (46,365 bytes, 6 files). It resolves `POWVIEW_BINARY`, then
  `~/.powview/bin/v<version>/<asset>`, then downloads from GitHub Releases and verifies the
  SHA-256 from `SHA256SUMS`. `POWVIEW_RELEASE_BASE` points at a mirror. There is no install
  script, so `npm install` never downloads the binary; the first `npx powview` does. The
  package must stay free of `dist/` and `start.js`; `scripts/pack-npm.ts` fails the build if
  either appears or if the package grows past 256 KiB.
- Releases: `release-binaries.yml` builds five raw assets (linux x64/arm64, darwin x64/arm64,
  windows x64) plus `SHA256SUMS`, and refuses a tag that does not match both `package.json` and
  the Cargo workspace version. `publish-image.yml` builds each architecture on its own runner
  (`ubuntu-latest`, `ubuntu-24.04-arm`) and merges the manifests, because compiling Rust under
  QEMU is too slow for a release.
- Trade-offs: the first run needs GitHub reachability (or `POWVIEW_BINARY`); the release assets
  must be published before users run a new npm version; Windows is x64 only; macOS binaries are
  unsigned (no Apple Developer certificate), so Gatekeeper may require an explicit allow on
  first run.

## Rust-native route layer (Phase 11A)

- The browser gate is one function, `require_browser_user`, not an extractor.
  The reference checks the endpoint and method, then `guardMutation`, and only
  then the session; an extractor runs before the handler and would turn an
  unknown path or a wrong method into 401 instead of 404/405/403. The function
  keeps the order and the exact 401 body; 11 copies became one.
- Request DTOs deserialize through `#[serde(try_from = "Value")]` so the zod
  messages and edge semantics (unknown keys ignored, `true`/`false` strings for
  query booleans, integral numbers) stay byte-identical. `routes/input.rs` is
  the only place that reads a JSON body or a query value for these routes.
- `validate.rs` is now a thin owned-value adapter over `zod.rs`; the duplicate
  primitives were deleted rather than kept for call-site convenience.
- `Value` remains where the data is genuinely dynamic: MCP tool arguments, SQL
  result cells, CSV import mappings and job logs. OpenAPI-only fields stay
  `Option<Value>` because changing them would change the generated document.
- No new dependency and no public route change; the refactor is guarded by the
  existing byte fixtures and the live PostgreSQL suite.

## Single implementation and runtime tuning (Phases 12–13)

- The TypeScript server, CLI and oracle tests were removed from the working
  tree and archived at tag `ts-oracle` (`4bd6598`). Every product endpoint and
  CLI command already existed in Rust; the UI still calls the same REST routes.
  Keeping both implementations would have meant maintaining two backends and
  shipping none of the second one. The tag is the recovery path if a future
  change needs a fresh behavioural diff.
- The React UI stays TypeScript: it is 30,885 lines and every screen depends on
  it. "Half the codebase" is only reachable by deleting the UI or the Rust
  tests, both of which trade away function or safety rather than duplication.
- `TCP_NODELAY` is set on accepted sockets through axum's
  `ListenerExt::tap_io`; axum does not do it by default. It is safe and cheap,
  and one run showed auth p95 0.304 → 0.199 ms. Three later runs measured
  0.27–0.31 ms, so no stable latency win is claimed; the setting stays because
  it cannot hurt small responses.
- The PostgreSQL pool cap moved from the reference's 5 to 10. It is a real
  behavioural deviation in resource use (up to 10 connections per saved
  connection/database), accepted because the 16-connection benchmark showed
  1.8–2.2k req/s instead of 1.1–1.5k for the 100-row query. Revisit if a
  deployment hits PostgreSQL's `max_connections`.
- `mimalloc` was tried and rejected: it improved allocation-heavy endpoints but
  raised idle RSS from 20.1 to 37.1 MiB on a tool whose footprint is a feature.
  The measurements are in the metrics doc, not just an opinion.

## Dead-code audit (Phase 14)

- The audit used `cargo machete`, `ts-prune`, an import graph and a dependency
  scan. Neither dependency graph had unused crates; the removals are dead
  exports, unused UI primitives, and duplicate helpers.
- Unused UI exports were removed through the TypeScript AST, not by deleting
  first/last lines, because the UI primitives are dense JSX and a text-pattern
  remover already proved unsafe. Every removal was followed by `bun check`,
  `bun test` and a Vite build.
- The JSON-Schema half of `lib/schema.ts` became dead when the TypeScript
  server and MCP moved to Rust; only validation remains. `PasswordReset` stays
  as an OpenAPI schema even though its field is never read at runtime.
- `tokio` feature narrowing was tested and reverted: it added 8.8 KB to the
  release binary and bought nothing measurable. `full` is kept deliberately.
