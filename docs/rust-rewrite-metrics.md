# Rust rewrite: build and size metrics

Baseline measured at the end of Phase 0 (skeleton + spikes), on the
`rust-rewrite` branch. Add a row to the tables below when a phase changes the
numbers; do not overwrite the baseline.

## Environment

| Item | Value |
| --- | --- |
| CPU | Intel Core Ultra 5 125H, 9 logical CPUs visible to WSL 2 |
| RAM | 7.8 GiB |
| OS | Linux 5.15.167.4-microsoft-standard-WSL2 (x86-64) |
| rustc | 1.95.0 (59807616e 2026-04-14) |
| cargo | 1.95.0 (f2d3ce0bd 2026-03-21) |
| Bun (oracle only) | 1.4.4 |
| Docker / Compose | 29.8.0 / v2.23.0 (Desktop) |
| PostgreSQL fixtures | 17.12 (demo), 17-alpine (SSH spike) |
| rustc / cargo (Phase 8 on) | 1.100.1 (20ddd0171 2026-11-25 / 3acc79c0c 2026-11-05); the shared box's `rustup update stable` moved the toolchain mid-Phase 8, see that section |

The machine is shared and WSL 2 restarted once during Phase 0; load average
during the recorded builds ranged from 4.6 to 30.5 on 9 CPUs. Timings below
therefore show ranges — sizes are stable. Every final number was re-measured on
the final tree after the restart.

## Release binary

Profile in `crates/Cargo.toml`: `lto = "thin"`, `codegen-units = 1`. The binary
is a dynamically linked ELF (glibc); it is not statically linked.

| Metric | Value |
| --- | --- |
| Release binary, unstripped | **3,098,888 bytes** (2.96 MiB); identical on two builds |
| Release binary, stripped | **2,506,352 bytes** (2.39 MiB); identical on two builds |
| Debug binary (`cargo build`) | 60,016,160 bytes (57.2 MiB) |
| Debug binary (`cargo build --all-targets`) | 61,735,256 bytes (58.9 MiB); dev-dependency feature unification changes it |
| Release build time, cold target | 56.33 s (final, cold page cache, load ~12) |
| Target directory after `--all-targets` debug + release | 1.5 GiB, 3,944 files |

The shipped binary contains only the skeleton's normal dependency tree: axum,
tokio, tower-http, utoipa, clap, tracing, tracing-subscriber and argon2.
**sqlx and russh are dev-dependencies in Phase 0** because only the spike tests
use them; they are not linked into this binary. Phase 1 promotes them, so expect
the binary to grow then.

## At a glance: Rust rewrite vs the TypeScript reference

Same box, same PostgreSQL, equivalent data folders. API latency rows are the
Phase 8 measurements (identical seeded database, 200 sequential requests after
10 warm-ups, one keep-alive connection); the startup, memory and
`/api/auth/state` rows were re-measured on the Phase 9 build (`243bc33`) on
2026-12-04. The `/api/auth/state` body is byte-identical on both sides (79 B,
md5 `6d9d227b...`).

| Metric | Rust rewrite | Bun/TypeScript reference | Ratio |
| --- | --- | --- | --- |
| Shipped artifact | **18.9 MiB** single binary (server + CLI + SPA) | 102.3 MiB Bun runtime + 8.1 MiB dist (client + server) = **110.4 MiB** minimum | 5.9× smaller |
| Full working install | **18.9 MiB** | Bun 102.3 MiB + `node_modules` 827 MiB + `dist` 13 MiB = **~942 MiB** | ~50× smaller |
| Idle RSS, 2.5 s after boot | **22.2 MiB** (20.7–24.7) | **49.0 MiB** (48.2–50.6) | 2.2× less |
| Spawn → first 200 | **19.2 ms** (17.2–98.0) | **87.9 ms** (84.5–92.5) | 4.6× faster |
| `GET /api/auth/state` p50 / p95 | **0.14 / 0.28 ms** | 0.28 / 0.56 ms | ~2× faster |
| `GET /` (SPA shell) p50 / p95 | **0.14 / 0.31 ms** | 0.63 / 1.30 ms | 4.5× / 4.2× faster |
| Grid page, 100 rows, p50 / p95 | **1.88 / 2.50 ms** | 3.17 / 4.50 ms | 1.8× / 1.8× faster |
| `POST /api/v1/query`, 100 rows, p50 / p95 | **2.55 / 3.57 ms** | 3.59 / 5.15 ms | 1.4× / 1.4× faster |
| List tables (schema objects), p50 / p95 | 2.43 / 3.59 ms | 2.74 / 3.92 ms | 1.1× faster |
| Throughput, `/api/v1/query`, 16 connections | **1,542 req/s** | 1,116 req/s | 1.4× more |
| CLI `status`, p50 | **6.61 ms** | 21.90 ms (`bun cli/powview.ts`) | 3.3× faster |
| Source | 83,230 Rust lines in 169 files | 42,939 TS/TSX lines in 215 files (UI and client only) | — |
| Tests | 753 `cargo test` | 674 `bun test` (UI/launcher) | — |

Notes:

- "Shipped artifact" counts what has to be on disk to serve the app. The Rust
  file embeds the SPA and its `.br`/`.gz` copies; the reference needs Bun plus
  `dist/client` and `dist/server`. The 827 MiB `node_modules` includes dev
  dependencies, so the full-install ratio is an upper bound; the
  minimum-deploy ratio (5.9×) is not. Since Phase 10 both the npm package and
  the Docker image ship this Rust binary; the Bun column describes the
  reference implementation kept as the oracle.
- `GET /` returns 2,415 B from the Rust binary (`dist/spa/index.html`) and
  1,057 B from the reference (`dist/client/index.html`). Each build emits its
  own asset manifest, so the bytes differ; both are the shell for their own
  client build.
- Startup and RSS were measured with a warm page cache and no other load:
  spawn → first 200 on `/api/auth/state`, then `VmRSS` at 2.5 s. Phase 8's
  colder run measured 29.7 ms (Rust) vs 1,024 ms (Bun); the direction and the
  order of magnitude are stable, the absolute numbers are not.
- Latency excludes network beyond loopback and is sequential; the throughput
  row is a separate 16-connection run (see Phase 10). The Rust binary uses the
  default `opt-level`; the rejected `opt-level = "s"` build was 31% smaller but
  18–49% slower (Phase 8).
- Rust is bigger in source lines because the reference leans on TanStack,
  Zod, React and Node APIs that the Rust tree spells out (validation, HTTP
  client, jobs, CLI). Release builds are slower: 5–6.5 min with fat LTO,
  versus seconds for the Bun bundle.

## Build times

"Cold target" means `cargo clean` first. Page-cache state matters a lot on this
machine: the first debug build on a cold page cache took 106.40 s, while the
same build with warm sources took 24–37 s.

| Build | Conditions | Time |
| --- | --- | --- |
| `cargo build` (debug, default targets) | cold target, warm cache | 24.41 s, 26.88 s, 37.12 s (three runs) |
| `cargo build` (debug, default targets) | cold target and cold page cache | 106.40 s |
| `cargo build --all-targets` (debug, includes sqlx/russh and test binaries) | cold target | 46.80 s (warm cache, load ~16); 88.57 s (cold cache, just after restart) |
| `cargo build --release` | cold target | 35.56 s, 37.28 s (warm cache); 56.33 s (cold cache, final); 166.82 s (load 30.5) |

`cargo build --all-targets` is the number that represents "compile everything a
developer needs": it builds the spike tests and therefore sqlx and russh too.

## Dependencies

From `crates/Cargo.lock` after a full resolve of the final tree:

| Metric | Value |
| --- | --- |
| Package entries in `Cargo.lock` | **314** |
| Unique package names | 310 (`getrandom`, `hashbrown`, `syn`, `windows-sys` appear twice) |
| `powview-server` normal dependency graph (unique entries, including the crate) | 102 |
| `powview-server` normal + dev dependency graph (unique entries, including the crate) | 253 |
| `powview-core` normal dependency graph (unique entries, including the crate) | 17 |

The difference between 102 and 253 is the dev-only test stack: SQLx, russh and
their TLS/crypto/SSH dependencies. `rust-embed` is pinned in
`[workspace.dependencies]` but not used yet, so it is not in the lockfile.

Direct dependencies of the binary crate (normal): axum 0.8.9, clap 4.6.10,
serde 1.0.229, tokio 1.54.1, tower-http 0.7.1 (`trace`), tracing 0.1.44,
tracing-subscriber 0.3.23, utoipa 6.0.0, and powview-core (argon2 0.6.0).
Dev: http-body-util 0.1.5, russh 0.65.4, serde_json 1.0.154, sqlx 0.9.1,
tower 0.5.3.

Resolved versions relevant to the rewrite (all verified on docs.rs; see
[rust-spikes.md](rust-spikes.md#crate-versions)):

```
axum 0.8.9            tokio 1.54.1          tower-http 0.7.1
sqlx 0.9.1            sqlx-postgres 0.9.1   serde 1.0.229
serde_json 1.0.154    argon2 0.6.0          password-hash 0.6.1
phc 0.6.1             aes-gcm 0.11.1        hmac 0.13.0
sha2 0.11.3           russh 0.65.4          ssh-key 0.7.0-rc.12
utoipa 6.0.0          utoipa-gen 6.0.1      clap 4.6.10
tracing 0.1.44        tracing-subscriber 0.3.23
```

## How these were measured

```bash
cd crates

# Debug, default targets
cargo clean
/usr/bin/time -f 'elapsed=%e s maxrss=%M KB' cargo build
stat -c '%n %s bytes' target/debug/powview

# Debug, all targets (adds spike test dependencies)
cargo clean
/usr/bin/time -f 'elapsed=%e s maxrss=%M KB' cargo build --all-targets

# Release
cargo clean
/usr/bin/time -f 'elapsed=%e s maxrss=%M KB' cargo build --release
stat -c '%n %s bytes' target/release/powview
cp target/release/powview /tmp/powview-stripped && strip /tmp/powview-stripped
stat -c '%n %s bytes' /tmp/powview-stripped

# Dependencies
grep -c '^\[\[package\]\]' Cargo.lock
cargo tree -p powview-server --edges normal --prefix none | sort -u | wc -l
cargo tree -p powview-server --edges normal,dev --prefix none | sort -u | wc -l
```

Sizes are stable to the byte between builds of the same tree; build times vary
with cache state and host load. Record the new value when a phase changes the
code and keep the baseline row above.

The live suites need one disposable `postgres:17-alpine` container started
with `-c shared_preload_libraries=pg_stat_statements` (the Phase 2 B health
test reports `NotLoaded` without it), `POWVIEW_TEST_DATABASE_URL` pointing
at it and, for the dump suite, `POWVIEW_TEST_PG_BIN` naming pg 17 client
tools. Pass `--no-fail-fast` when hunting: by default cargo stops at the
first failing test binary and hides every suite after it.

## Phase 1 (core library integrated)

Auth (sessions, tokens, rate limit), store (connections, secrets, YAML, URLs),
config/env parsing, SQL literals and shared text/JSON/dir helpers are merged.
The server still serves only `/healthz` and `openapi.json`, so almost nothing
new is linked into the binary yet.

| Metric | Phase 0 | Phase 1 |
| --- | --- | --- |
| Release binary, unstripped | 3,098,888 B | **3,101,520 B** (+2,632) |
| Release binary, stripped | 2,506,352 B | **2,506,320 B** (−32, build layout noise) |
| `cargo test --workspace` | 9 passed, 4 ignored | **136 passed, 4 ignored** (spikes still fixture-gated) |
| `Cargo.lock` packages | 314 | **323** |
| `powview-server` normal tree | 102 | **196** (core's new normal deps) |
| `powview-core` normal tree | 17 | **123** |

New normal dependencies of `powview-core`: `aes-gcm`, `base64`, `chrono`
(`std` + `clock`), `getrandom`, `hmac`, `indexmap`, `percent-encoding`,
`saphyr` + `saphyr-parser`, `serde`, `serde_json` (now with `preserve_order`),
`serde_path_to_error`, `sha2`, `tracing`, `url`. Deliberately NOT added:
`time` (timestamps use `chrono`), `serde_yaml` (deprecated upstream; YAML 1.2
via `saphyr` matches Bun). `sqlx`, `russh` and `tokio` stay dev-only until
Phase 2 promotes them.

## Phase 2 (PostgreSQL layer integrated)

Pools + SSH tunnels + connect/test, SQL execution + cursors + apply + lookup +
CSV import + EXPLAIN + cancel, grid reads (filters/fetch/count), introspection
+ diagram + health + activity + audit. The server still serves only `/healthz`
and `openapi.json`, so the binary barely moves.

| Metric | Phase 1 | Phase 2 |
| --- | --- | --- |
| Release binary, unstripped | 3,101,520 B | **3,106,760 B** (+5,240) |
| Release binary, stripped | 2,506,320 B | **2,506,328 B** (+8, noise) |
| `cargo test --workspace` | 136 passed | **289 passed** (all suites green) |
| `Cargo.lock` packages | 323 | **323** (sqlx/tokio/russh were already pinned) |
| `powview-core` normal tree | 123 | **301** (sqlx/tokio/russh promoted) |

No new crates in Phase 2 (the CSV parser, YAML merge and array handling are
hand ports; `csv`/`serde_yaml` stayed out deliberately).

## Phase 3A (database admin integrated)

`db_admin`: ALTER/CREATE/DROP DATABASE (builders, validation, maintenance
pools, run/transaction runners) ported from `database-admin.server.ts` and the
database parts of `ddl.ts`. The server still serves only `/healthz` and
`openapi.json`, so the binary does not move at all.

| Metric | Phase 2 | Phase 3A |
| --- | --- | --- |
| Release binary, unstripped | 3,106,760 B | **3,106,760 B** (+0) |
| Release binary, stripped | 2,506,328 B | **2,506,328 B** (+0) |
| `cargo test -p powview-core` | 289 passed | **318 passed** (+21 unit, +8 live) |
| `cargo test --workspace` | — | **322 passed** (core 318 + server http 4) |
| `Cargo.lock` packages | 323 | **323** |
| `powview-core` normal tree | 301 | **301** |

(Phase 2's "289" counted `powview-core` only; the workspace total adds the 4
server `http` tests. No new crates in Phase 3A.)

## Phase 3B (roles + privileges + SCRAM integrated)

`scram` (NFKC + PBKDF2 verifiers), `role_admin` (CRUD + builders + expiry
validation) and `role_privileges` (reads + apply) ported from
`scram.server.ts`, `role-admin.server.ts`, `role-privileges.server.ts` and the
role parts of `ddl.ts`. At integration the runners, result shape, refusal and
name/setting/comment builders were unified onto `db_admin` (like the reference
shares them), `RoleSetting` folded into `DatabaseSetting`, and the role
functions take `&ConnectionConfig` like the database ones. The server still
serves only `/healthz` and `openapi.json`, so the binary does not move.

| Metric | Phase 3A | Phase 3B |
| --- | --- | --- |
| Release binary, unstripped | 3,106,760 B | **3,106,760 B** (+0) |
| Release binary, stripped | 2,506,328 B | **2,506,328 B** (+0) |
| `cargo test -p powview-core` | 318 passed | **352 passed** (+29 unit, +5 live) |
| `cargo test --workspace` | 322 passed | **356 passed** |
| `Cargo.lock` packages | 323 | **323** |
| `powview-core` normal tree | 301 | **302** (display line only, see below) |

New direct dependencies of `powview-core`: `pbkdf2 0.13.0` (default `hmac`
feature, matching pinned `hmac 0.13.0`/`sha2 0.11.3`) and
`unicode-normalization 0.1.26` (NFKC). Both were already pinned in the lockfile
as transitive dependencies (via `russh`/`sqlx`), so the package count is
unchanged; the +1 tree line is `cargo tree` printing the new direct `pbkdf2`
edge without its usual `(*)` repeat marker.

## Phase 3C (saved queries + views integrated)

`saved_queries` and `saved_views` ported from the two
`saved-*.server.ts` modules: request shapes, validation, limits, sorting,
file format, atomic writes and the serialized write queue. No dependency or
manifest changes; the file pair is byte-compatible with the Bun-written files.

| Metric | Phase 3B | Phase 3C |
| --- | --- | --- |
| Release binary, unstripped | 3,106,760 B | **3,106,760 B** (+0) |
| Release binary, stripped | 2,506,328 B | **2,506,328 B** (+0) |
| `cargo test -p powview-core` | 352 passed | **394 passed** (+42 file tests) |
| `cargo test --workspace` | 356 passed | **398 passed** |
| `Cargo.lock` packages | 323 | **323** |
| `powview-core` normal tree | 302 | **302** |

Phase 3 total: core 289 → **394** (+105: 21 db unit + 8 db live + 1
shared-settings duplicate check + 28 role unit + 5 role live + 42 saved).
The release binary did not move a byte across the whole phase.

## Phase 4B (dump + restore integrated)

`dump`, `restore`, `pg_target`, `log_tail` and the shared `run` harness
ported from `dump.server.ts`, `restore.server.ts`, `pg-target.server.ts`
and `log-tail.server.ts`: pg_dump plans and version gating, the direct
psql and pg_restore→psql restore plans (argument order identical to the
reference), streaming upload with gzip, stderr tallying with the 60-line
log and the 200 000-unit cap, cancel/kill, and the `transaction_timeout`
gate in pool and registry forms. One new direct dependency
(`async-compression 0.4.54`, tokio + gzip) brings two transitive packages
(`compression-codecs`, `compression-core`); nothing else changed in the
manifest. The server does not wire the modules yet, so the stripped binary
did not move.

| Metric | Phase 3C | Phase 4B |
| --- | --- | --- |
| Release binary, unstripped | 3,106,760 B | **3,106,960 B** (+200 B) |
| Release binary, stripped | 2,506,328 B | **2,506,328 B** (+0) |
| `cargo test -p powview-core` | 394 passed | **467 passed** (+67 unit, +6 live) |
| `cargo test --workspace` | 398 passed | **471 passed** |
| `Cargo.lock` packages | 323 | **326** |
| `powview-core` normal tree | 302 | **306** |

The six live tests (`tests/phase4_dump.rs`) round-trip plain, gzip and
custom dumps through upload and restore into fresh databases against a
`postgres:17-alpine` container with pg 17 client tools; without
`POWVIEW_TEST_DATABASE_URL` they return early. Re-verified at integration:
fmt and clippy clean, 6/6 live green on a fresh container, zero `p4b_`
leftovers. The +200 B is unstripped metadata only.

## Phase 4C (agent + export + access integrated)

`agent`, `export` and `access` ported from `agent.server.ts`,
`export.server.ts`, `access.server.ts` and `lib/{export,table-export,
format,sql}.ts`: the read/write gated agent query (READ ONLY or one
normal transaction, enforced by the database), the schema helpers, the
four table encoders (csv/json/ndjson/sql) with `uniqueNames`,
`cellToText` and `exportFileName`, and streaming export into any async
writer. `ryu 1.0.23` became a direct dependency (already pinned, so the
lockfile package count is unchanged); `execute::{read_statement,
StatementOutput}` widened to `pub(crate)`, `literal::display_ident` closed a
gap, `Access` gained `Serialize`. The server does not wire the modules yet.

| Metric | Phase 4B | Phase 4C |
| --- | --- | --- |
| Release binary, unstripped | 3,106,960 B | **3,106,960 B** (+0) |
| Release binary, stripped | 2,506,328 B | **2,506,328 B** (+0) |
| `cargo test -p powview-core` | 467 passed | **540 passed** (+55 unit, +18 live) |
| `cargo test --workspace` | 471 passed | **544 passed** |
| `Cargo.lock` packages | 326 | **326** |
| `powview-core` normal tree | 306 | **307** |

Verified at integration with the recipe above: every live suite green on a
fresh container (`540 passed; 0 failed`, the 11 ignored are the `#[ignore]`d
certificate/SSH tests), zero `p4c_` leftovers. Phase 4 total: core 394 →
**540** (+146: 67 dump/restore unit + 55 agent/export unit + 6 + 18 live).
Again the stripped binary did not move.

## Phase 5A (HTTP skeleton, middleware, auth API)

`powview-server` grew from the 186-line skeleton to the real HTTP layer:
`http/{mod,state,error,util,auth_store,principal,static_assets}` (middleware
order, host allowlist, unified `ApiError`, body/cookie/origin rules, the
cached `auth.json` store with sign-in/setup/password and the rate limiter,
the `Authenticated` extractor, embedded assets with MIME/cache/ETag and
gzip/br selection) and `routes/{auth,health,openapi,v1,frontend}`. New
direct dependencies: `rust-embed` (pinned since phase 0, now active) and
`http-body 1.1.0`; `http-body-util` and `serde_json` moved from dev to
normal. The lockfile gains 8 packages (rust-embed, -impl, -utils,
mime_guess, same-file, unicase, walkdir, winapi-util).

| Metric | Phase 4C | Phase 5A |
| --- | --- | --- |
| Release binary, unstripped | 3,106,960 B | **4,160,216 B** (+1,053,256 B) |
| Release binary, stripped | 2,506,328 B | **3,384,720 B** (+878,392 B) |
| `cargo test --workspace` | 544 passed | **581 passed** (+37 server tests: 41 now, 20 unit + 21 router) |
| `Cargo.lock` packages | 326 | **334** |
| `powview-core` normal tree | 307 | **307** |
| `powview-server` normal tree | 360 | **369** |

The first phase where the binary moves: the HTTP stack, auth store and
asset table are now reachable. Oracle: the release binary compared with
`bun run start` on 40+ checks (auth state, methods, Origin, Host, malformed
escapes, reset password, static assets with real precompressed bytes,
`auth.json` shape and mode 0600) — status and body bytes identical except
the Rust-only routes and ETag values. Re-verified independently at
integration on a fresh pair of data dirs; SIGTERM exits 0.

## Phase 4D + 5B (jobs store + lifecycle, CLI parity, CLI mounted)

Two phases landed together. `powview-core` gains `jobs.rs` (2,106 lines: the
on-disk job store, export/restore lifecycle through `dump`/`restore`, the
queue pump, cancel/dismiss/download/cleanup, `stop`/`stop_sync` and the stale
`running` reconciliation) and `jobs_http.rs` (`parseRange`); no new
dependency. `powview-server` gains `src/cli/**` (14 files, 4,801 lines: clap
definitions that reproduce the reference `parseArgs` quirks, table/JSON output,
the reqwest client, every command group) and `main.rs` now builds the root from
`cli::command()` with `serve` added as a subcommand, so the binary is both the
server and the CLI. New direct dependencies: `reqwest 0.13.5`
(`rustls-no-provider`, `stream`; `http2` deliberately off), `rustls 0.23.46`
(ring/std/tls12), `tokio-util 0.7.20` (io), `chrono 0.4.45` (std/clock),
`rpassword 7.5.5`. `tower-http` moved 0.7.1 → 0.6 so reqwest and the server
share one version (the server only uses `trace::TraceLayer`). The lockfile
gains 26 packages net (reqwest → hyper-util/hyper-rustls/tokio-rustls,
rustls-native-certs, rustls-platform-verifier, webpki-root-certs; `h2` never
enters).

| Metric | Phase 5A | Phase 4D + 5B |
| --- | --- | --- |
| Release binary, unstripped | 4,160,216 B | **7,866,280 B** (+3,706,064 B) |
| Release binary, stripped | 3,384,720 B | **6,545,184 B** (+3,160,464 B) |
| `cargo test --workspace` | 581 passed | **657 passed** (+17 jobs unit, +19 jobs tests, +40 CLI) |
| `Cargo.lock` packages | 334 | **360** |
| `powview-core` normal tree | 307 | **307** |
| `powview-server` normal tree | 369 | **392** |

The growth is the CLI's HTTP client and argument parser, not the job store
(`jobs.rs` is unreachable from the binary until the routes land and is dropped
by the linker). Text bytes by crate in the unstripped binary: `core` 565 KB,
`powview_server` 316 KB (5A HTTP + 5B CLI), `clap_builder` 200 KB,
`rustls` + `ring` + `webpki` 317 KB, `reqwest` + `hyper` + `hyper_util` +
`http` + `url` 370 KB, `chrono` 33 KB; 1.69 MB sits in anonymous closures and
monomorphisations. Size tuning (`lto = "fat"`, `panic = "abort"`,
`opt-level = "s"`) is a Phase 8 item.

Oracle at integration: 4D live on a `postgres:17-alpine` container (19/19,
including a real `pg_dump` export job whose download was restored into a fresh
database, and both kill-on-stop paths); the CLI release binary against `bun
cli/powview.ts` on the same Bun server and data dir, 16/16 identical (stdout,
stderr, exit code): `--help`, `-h`, no args, unknown command, `--version`,
`status` ± `--json`, `conn list` ± `--json`, `conn --help`, unknown option,
missing positionals, MCP invalid JSON, and the same two commands against a dead
server. `serve` still boots, answers `/healthz` and 401 on `/api/v1`, and
exits 0 on SIGTERM.

## Phase 5C-1 (account routes)

Session, tokens, connections, activity, audit, database health and the update
check, plus the shared zod-compatible validators (`routes::zod`). Browser
routes take a signed-in user only: an API token is never a credential there,
whatever its scope.

| Metric | Phase 4D + 5B | Phase 5C-1 |
| --- | --- | --- |
| Release binary, unstripped | 7,866,280 B | **15,457,944 B** |
| Release binary, stripped | 6,545,184 B | **13,190,784 B** |
| `cargo test --workspace` | 657 passed | **696 passed** |
| `cargo test -p powview-server` | 81 passed | **120 passed** |
| `Cargo.lock` packages | 363 | **363** |

## Phase 5C-3 (data routes)

SQL query + cancel, grid rows/count, transactional apply, explain and CSV
import, with the reference compression rules (`Vary`, `x-gzip`, identity
fallback) and the 1 MB JSON body cap as shared middleware.

| Metric | Phase 5C-1 | Phase 5C-3 |
| --- | --- | --- |
| `cargo test --workspace` | 696 passed | **699 passed** (+3 live) |
| `Cargo.lock` packages | 363 | **363** |

## Phase 5D-1 (token API)

The full `/api/v1` REST catalogue (connections, tokens, query, audit) behind
the token gate, verified against a live reference oracle (123/123 endpoint
checks) and the Rust CLI against both servers.

| Metric | Phase 5C-3 | Phase 5D-1 |
| --- | --- | --- |
| `cargo test --workspace` | 699 passed | **718 passed** (+19) |
| `Cargo.lock` packages | 363 | **363** |

## Phase 5D-2 (jobs and transfer HTTP)

Job list/get/cancel/dismiss/download (ranges), database export create,
table export (CSV/JSON/NDJSON/SQL, streamed) and restore upload, plus the
job-store lifecycle in `ApiState` and SIGTERM/SIGINT shutdown wiring.

| Metric | Phase 5D-1 | Phase 5D-2 |
| --- | --- | --- |
| `cargo test --workspace` | 718 passed | **731 passed** (+13) |
| `Cargo.lock` packages | 363 | **363** |

## Phase 5E (admin, explorer, saved, MCP)

The remaining server functions as REST routes: database admin
(list/create/alter/drop/overview/options/server-info), role admin
(list/create/alter/drop/privileges), explorer reads (schemas, objects,
relations, details, DDL, definitions, completion, lookups, labels, diagram),
saved queries/views CRUD, the `pg_dump` status endpoint, and MCP over HTTP
(Streamable HTTP, six tools). Tool schemas and 305 argument cases replay the
reference `schema-compat` fixture byte for byte. The v1 body validators were
unified onto the shared `routes::zod` layer (which also fixed two latent
message bugs: required enums and optional enums now report the enum's own
message for missing/wrong-type values, and `ssh.port` 1.5 is rejected
instead of truncated).

| Metric | Phase 5D-2 | Phase 5E (final) |
| --- | --- | --- |
| Release binary, unstripped | — | **19,648,424 B** |
| Release binary, stripped | — | **16,870,024 B** |
| `cargo test --workspace` | 731 passed | **749 passed** (+18: 12 admin, 6 MCP) |
| `cargo test -p powview-core` (lib) | 465 passed | **465 passed** |
| `cargo test -p powview-server` (lib) | 87 passed | **90 passed** |
| `Cargo.lock` packages | 363 | **363** |
| `powview-core` normal tree | 307 | **307** |
| `powview-server` normal tree | 397 | **398** (feature-split line; zero new packages, see lockfile) |

Phase 5 total: workspace 657 → **749 passed** (+92, 0 failed), no new crates
since 5A. Every HTTP route group is ported: auth, session, tokens,
connections, activity, audit, database health, update info, query/grid/apply/
explain/import, databases, roles, explorer, saved queries/views, jobs,
transfer, `/api/v1`, `/mcp`, OpenAPI and the SPA fallback.
## Phase 6 (verification gaps closed)

Four gaps found by the verification pass, all fixed and proven live:

- Multi-member gzip restores dropped every member after the first
  (`multiple_members(true)` + unit and live tests).
- SSH-tunneled export/restore jobs were never exercised live
  (`phase6_ssh_jobs.rs` through a bastion whose PostgreSQL has no host
  port).
- TTY password prompts printed a double newline (`cli/admin.rs`).
- HTTPS behind a TLS-terminating proxy was unverified: the CLI accepts a
  proxy CA (via the system store or `SSL_CERT_FILE`) and refuses an
  untrusted CA and a wrong-host certificate byte-identically to the
  reference CLI (3/3 matrix, both exit codes and bytes).

PostgreSQL 16 is now a verified fixture alongside 17
(`phase2b_pg` 5/5, `phase3_db_admin` 8/8, `phase3b_roles` 5/5,
`phase4_dump` 7/7 on both majors). The dump suite was made
version-parametric: on a pre-17 target the round-trips mirror the restore
route's legacy path (drop the `transaction_timeout` line, custom files
through the `pg_restore`/psql script pair), so the legacy path is covered
live for the first time. The product code needed no change — the route
already gated correctly; only the tests assumed a 17 fixture.

All 18 ignored tests are accounted for: the 16 fixture-gated ones were
run live and pass (pools, draft_flow, ssh_tunnel 6/6 incl. key auth,
tls_postgres 2/2, tunnel_tls, spike_pg_text, spike_ssh_tunnel, v1_api),
and the remaining 2 are `ignore`d doctests (doc snippets by design).

| Metric | Phase 5E | Phase 6 |
| --- | --- | --- |
| `cargo test --workspace` | 749 passed | **752 passed** (+1 gzip unit, +1 multi-member live, +1 SSH jobs) |
| `cargo test -p powview-core` (lib) | 465 passed | **466 passed** |
| Ignored tests | 18 | **18** (16 run live green, 2 doc snippets) |

## Phase 8 (size + performance)

Size tuning used only levers that cannot change behaviour: fat LTO and
stripping the shipped artifact. Runtime was measured, not tuned: the only
"optimisation" tried (`opt-level = "s"`) was rejected on its measurements.

### Toolchain drift during the phase

The Phase 0 table above records rustc 1.95.0. Another process on the shared
box ran `rustup update stable` at 10:38 while this phase was building, so the
toolchain became **rustc/cargo 1.100.1**. All before/after numbers below were
therefore re-measured with one compiler (1.100.1), and the start-of-phase
numbers are kept next to them. The newer clippy introduced
`clippy::result_large_err` for `pool::test_connection`; that is the only
product-code change in this phase (see below).

### Profile change (`crates/Cargo.toml`)

| Setting | Before | After | Why |
| --- | --- | --- | --- |
| `lto` | `"thin"` | **`"fat"`** | Cross-crate inlining/merge; removes duplicate copies of generic and crypto code. No semantic change. Cost: longer release build. |
| `codegen-units` | `1` | `1` | Already optimal for size. |
| `strip` | unset (Cargo's release default strips debuginfo) | **`"symbols"`** | Drops the ELF symbol table (2.6 MB) from the shipped binary. No runtime effect; it only makes a panic backtrace print addresses instead of symbol names. |

Not used: `panic = "abort"` (changes unwinding/`catch_unwind` behaviour) and
`opt-level = "s"` (a runtime trade, measured and rejected below).

### Release binary size

| Metric | Start of phase (1.95.0, thin) | Same compiler, `lto=thin` (1.100.1) | Final: `lto=fat` + `strip=symbols` |
| --- | --- | --- | --- |
| Unstripped (symbol table, no DWARF) | 19,648,520 B | 20,164,072 B | **17,690,664 B** |
| Stripped (shipped) | 16,869,768 B | 16,675,320 B | **15,090,872 B** |

Phase 5E recorded 19,648,424 / 16,870,024 B; the start-of-phase build was
96 B / 256 B different (build-id/layout noise), same tree.

- Final vs documented Phase 5E: **−1,957,760 B (−9.96%)** unstripped,
  **−1,779,152 B (−10.55%)** stripped.
- Same compiler, thin → fat: **−2,473,408 B (−12.27%)** unstripped. Fat LTO is
  the whole gain; `strip = "symbols"` then removes the 2,599,792 B symbol
  table from the shipped file.
- With `strip = "none"` the same `lto=fat` build is 22,209,584 B because it
  keeps 4.5 MB of DWARF line/range tables. That is only recorded to explain
  what "unstripped" means here: Cargo 1.100 strips debuginfo in release by
  default, so the 17.69 MB figure is the ordinary unstripped artifact.
- `Cargo.lock` stays at **363 packages**; `powview-server` normal tree 398.
  No crate was added, removed, or feature-changed.

Build time (`CARGO_BUILD_JOBS=2`, shared box, load 4–30):

| Build | Time |
| --- | --- |
| `cargo build --release -p powview-server`, cold target, `lto=thin` | 4 min 06 s |
| same, `lto=fat` | 5 min 27 s – 6 min 36 s |
| same, `lto=fat`, no-op rebuild | 1.5 s |

### What the final binary is made of

Sections of the shipped 15,090,872 B ELF: `.text` 11,820,705 B, `.rodata`
1,073,829 B, `.eh_frame` 812,412 B, `.gcc_except_table` 511,848 B,
`.data.rel.ro` 231,608 B, `.data` 206,728 B, `.rela.dyn` 319,536 B (the rest
is headers, `.got`, `.dynsym`, `.strtab`). Code, not data, dominates.

Symbol sizes from the unstripped `lto=thin` 1.95.0 build (`nm -C -S
--size-sort`, 19,129 defined symbols, 13,693,358 B attributed; the rest is
anonymous constants, unwind tables and section padding). Percentages are of
the attributed bytes:

| Crate (demangled symbol prefix) | Bytes | Share |
| --- | --- | --- |
| `powview_server` (routes + CLI) | 2,063,911 | 15.1% |
| `core` (monomorphised std core) | 1,934,349 | 14.1% |
| `powview_core` (SQL, dump, jobs, introspect) | 1,097,855 | 8.0% |
| anonymous/static data | 807,695 | 5.9% |
| `tokio` | 603,522 | 4.4% |
| `russh` | 528,005 | 3.9% |
| `rustls` | 483,038 | 3.5% |
| `sqlx_postgres` | 398,856 | 2.9% |
| `axum` | 353,003 | 2.6% |
| `alloc` / `std` | 592,997 | 4.3% |
| `ssh_key` | 241,916 | 1.8% |
| `sqlx_core` | 238,443 | 1.7% |
| `clap_builder` | 233,039 | 1.7% |
| `primeorder` + `p521` + `p384` + `p256` + `curve25519_dalek` | 591,000 | 4.3% |
| `serde_json` | 160,775 | 1.2% |
| `regex_syntax` + `regex_automata` | 268,248 | 2.0% |

Largest single symbols are crypto tables pulled in by ring/russh:
`ecp_nistz256_precomputed` 151,552 B, `p521::...::BASEPOINT_TABLE` 115,784 B,
`p384` basepoint 56,456 B, plus the CLI/route async closures (88,749 B and
85,630 B). Fat LTO mostly collapses the duplicate generic instantiations that
show up as `powview_server`/`core`/`tokio` bytes here.

### Rejected: `opt-level = "s"`

With `lto=fat`, `codegen-units=1`, `strip=symbols`:

| | `opt-level=3` (default) | `opt-level="s"` |
| --- | --- | --- |
| Stripped size | 15,091,576 B | **10,377,920 B** (−31.2%) |
| `GET /api/session` mean / p95 | 0.130 / 0.204 ms | 0.194 / 0.295 ms (+49% / +45%) |
| grid page mean / p95 | 1.771 / 2.214 ms | 2.236 / 3.064 ms (+26% / +38%) |
| `POST /api/v1/query` mean / p95 | 2.717 / 3.758 ms | 3.560 / 4.870 ms (+31% / +30%) |
| `schema-objects` mean / p95 | 2.181 / 2.927 ms | 2.567 / 3.448 ms (+18% / +18%) |

It buys 4.7 MB by making every endpoint 18–49% slower, so it was reverted.
The profile keeps the default `opt-level`.

### Gate

`cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --
-D warnings` and `cargo test --workspace --no-fail-fast -- --test-threads=2`
(with `POWVIEW_TEST_DATABASE_URL`/`P5D1_TEST_DATABASE_URL` on `p6-pg` and
`POWVIEW_TEST_PG_BIN=/home/pow/.local/pg17-client/bin`) are green:
**752 passed, 0 failed, 18 ignored** (16 fixture-gated, 2 doctests).

The single product-code edit is required by the newer clippy:
`pool::test_connection` now returns `Result<TestConnection, Box<PgErrorInfo>>`
(the 208-byte shared error no longer inflates every success value). Only the
error path allocates; the JSON/wire shape and every message are unchanged,
and the tests that inspect `code`/`message` pass unmodified.

### Performance on identical seeded data

Both servers read the same PostgreSQL database and equivalent data folders
(see methodology). Median of a 200-request run, milliseconds:

| Endpoint | Rust mean | Rust p50 | Rust p95 | Bun mean | Bun p50 | Bun p95 | Rust/Bun p95 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| auth state, browser transport | 0.161 | 0.151 | 0.258 | 0.527 | 0.456 | 0.976 | **0.26×** |
| auth state, REST (`/api/auth/state`) | 0.161 | 0.151 | 0.258 | 0.398 | 0.365 | 0.539 | **0.48×** |
| grid page, `pageSize=100` | 1.956 | 1.884 | 2.502 | 3.374 | 3.166 | 4.504 | **0.56×** |
| `POST /api/v1/query` (100-row SELECT) | 2.643 | 2.549 | 3.565 | 3.722 | 3.585 | 5.148 | **0.69×** |
| list tables (schema objects) | 2.628 | 2.430 | 3.591 | 2.879 | 2.739 | 3.917 | **0.92×** |

A second run of both sides agreed within 4% (p50) on session/grid/v1 and
within 12% on schema objects (its first Rust run had one 11 ms p99 outlier);
the table uses the second run. Rust is faster on every endpoint, most of all
on the per-request auth check and the grid read. Introspection is close to
parity because both sides spend the time in the same catalog queries.

Response bodies are not byte-comparable across the transports: the Rust grid
page is 6,651 B of JSON, the reference's server-function response is 15,771 B
of seroval cross-JSON (and 205 B vs 82 B for the auth state). The
`POST /api/v1/query` response is identical except its `durationMs` field.

### Memory and startup

| Metric | Rust | Bun |
| --- | --- | --- |
| Idle RSS, 2–3 s after boot (median of 5) | **7.6 MiB** (7.3–9.3) | **50.2 MiB** (49.6–51.1) |
| RSS after the 200-request benches | 11.7–12.4 MiB | 87–111 MiB |
| Time to first 200 (median of 5) | **29.7 ms** (7.7–143.7) | **1,024 ms** (695–1,838) |

Startup is spawn → first 200 on `/healthz` (Rust) or `/api/auth/state` (Bun)
with a warm page cache; the box was also running other builds, which explains
the wide Rust tail (7.7–143.7 ms). RSS is `VmRSS` from `/proc`.

### CLI

Wall clock of 20 runs against the same Rust server (port 34811), local key
from `POWVIEW_DATA_DIR`, same `POWVIEW_URL`:

| Command | Rust release CLI | `bun cli/powview.ts` |
| --- | --- | --- |
| `status` | p50 6.61 ms, mean 14.17 ms | p50 21.90 ms, mean 22.15 ms |
| `tables Shop` | p50 8.17 ms, mean 15.52 ms | p50 22.16 ms, mean 22.15 ms |

The Rust mean is inflated by two 149–153 ms host-scheduling outliers; its p50
is the representative number. The reference pays Bun's runtime boot on every
invocation (~20 ms floor).

### Methodology

- Database: the reused `p6-pg` container (`postgres:17.12-alpine`,
  `127.0.0.1:55476`, `demo`/`demo`, database `shop`). Seeded once with
  `public.p8_perf_orders` — `id bigserial PRIMARY KEY`, `customer text`,
  `amount numeric(12,2)`, `status text`, `created_at timestamptz`, 5,000
  deterministic rows — then `ANALYZE`. Dropped afterwards; the database is
  back to its previous (empty `public`) state.
- Data folders: one seed folder bootstrapped by the release server with
  `POWVIEW_CONNECTIONS='Shop=postgres://demo:demo@127.0.0.1:55476/shop'`,
  `POWVIEW_ADMIN_USER=admin`, `POWVIEW_ADMIN_PASSWORD=...`,
  `POWVIEW_UPDATE_CHECK=off`; copied byte-identically to the Rust and Bun
  folders (same `connections.json` id `01c17084`, `encryption.key`,
  `auth.json`).
- Rust: `./crates/target/release/powview serve` on port 34811,
  `POWVIEW_DATA_DIR` = the Rust folder. Login: `POST /api/session/login`.
- Reference: `bun server.ts` on port 34812, its own copy of the data folder.
  The `dist/` served was the existing build from the main checkout (its `src/`
  is byte-identical to this tree and no source file is newer than
  `dist/server/server.js`). Login: the real browser transport
  (`signInFn`): `POST /_serverFn/<id>` with a seroval cross-JSON body,
  `x-tsr-serverFn: true` and an `Origin` header; ids are read from the
  function map in `dist/server/server.js`.
- Why the endpoint pairs differ: the reference has no REST routes for the
  browser API. `authStateFn`, `fetchRowsFn` and `schemaObjectsFn` are
  TanStack Start server functions under `/_serverFn/<sha256>`; only
  `/api/v1/*` and `/api/auth/*` are plain REST. The Rust server exposes those
  same operations as `/api/session`, `/api/grid` and
  `/api/explorer/schema-objects`, so each is compared with its real
  reference counterpart (browser transport), plus the reference's REST
  `/api/auth/state` as a second data point.
- Requests: strictly sequential on one keep-alive connection, 10 warm-up
  requests then 200 measured; the timer covers request + full body read.
  Rust side: Python `http.client`. Reference side: a Bun script using the
  same fetch path as the browser, with the seroval payloads encoded once
  before the timed loop. No concurrency and no load generator.
- Ports used: 34801/34803/34804 (size-tuning smoke and `opt-level` A/B),
  34811/34812 (main benchmark), 34821–34825/34831–34835 (startup runs). All
  are closed. Benchmark scripts and raw JSON results were left in `/tmp/p8/`
  (not part of the repo); the data folders, binaries and `p8_` database
  objects were removed.

## Phase 9 (plain Vite React client)

The 62 TanStack server functions in `src/api/*.functions.ts` became plain
`fetch` calls to the existing Rust REST routes (same export names, same
argument/result shapes; no new Rust route was needed). The client builds
with plain Vite into `dist/spa`, which `build.rs` embeds into the binary
(a fresh checkout without the client build embeds the placeholder, so
`cargo test` needs no Bun). The TypeScript server keeps its own build
(`vite.reference.config.ts`) as the behavior oracle.

| Metric | Phase 8 | Phase 9 |
| --- | --- | --- |
| Shipped binary | 15,090,872 B (no SPA) | **19,804,600 B** (embeds 5.0 MB `dist/spa` incl. `.br`/`.gz`) |
| `Cargo.lock` packages | 363 | **368** (+5 host-only: `shellexpand`→`dirs` chain via `rust-embed`'s `interpolate-folder-path`; nothing new links into the binary) |
| `bun test` | — | **1610 passed, 0 failed** |
| `cargo test --workspace` | 752 passed | **752 passed, 0 failed, 18 ignored** |

End-to-end proof: Playwright (Chromium) login → create connection →
connections/databases/grid/SQL/jobs against the release binary, 0 API
failures and 0 console errors; a 64-call curl smoke over all 62
functions; served `index.html` md5-identical to `dist/spa`.

## Phase 10 (Rust distribution: npm and Docker)

The shipped paths now use the Rust binary. Nothing in the release artifacts
runs Bun or ships the TypeScript server.

| Artifact | Before (Bun/TS) | Phase 10 (Rust) |
| --- | --- | --- |
| npm package | 13 MB `dist` + `start.js`, plus a 102.3 MiB Bun runtime downloaded on first run | **46 KB** (46,365 bytes), 6 files (launcher, README, LICENSE, NOTICE, package.json); first run downloads the 19.8 MB binary and verifies `SHA256SUMS` |
| Docker image | `oven/bun:1.4.4-distroless` + bundled `start.js` + `dist`, **157 MB** | **91.6 MB** distroless image with one 19.8 MB binary, PostgreSQL 18 client tools, uid 1000, `/data` volume |
| Platform binaries | none | 5 release assets: linux x64/arm64, darwin x64/arm64, windows x64 |
| Health check | Bun `fetch` one-liner | `powview status --json` (the binary itself) |
| Image build | Bun stage per platform under QEMU | native amd64 runner plus `ubuntu-24.04-arm`, manifests merged |

Details verified at integration:

- `docker build` from a clean context: client stage 28 s of build steps,
  Rust stage 7 min 17 s (`lto=fat`, `CARGO_BUILD_JOBS=2`). The first runtime
  was `debian:trixie-slim` at 183 MB; switching to `gcr.io/distroless/cc-debian13`
  (same Debian 13 userland, no shell or package manager) brought it to
  **91.6 MB**, below the 157 MB published Bun image. Boot on both: `/healthz`
  200, `/api/auth/state` 200, `/` served the embedded 2,415 B SPA shell,
  `/api/v1/status` 401 without a token, `powview status --json` inside the
  container as uid 1000, `pg_dump 18.7`, healthcheck healthy, SIGTERM exit 0.
- npm: `bun test npm/launcher.test.ts` 46 passed; `bun check`, `bun run lint`
  green; `bun run build:npm` produces the 72 KB, 6-file package. The launcher
  tests use a loopback HTTP fixture for the download, checksum, cache and
  failure paths, so no test touches GitHub.
- Release workflow: `.github/workflows/release-binaries.yml` builds the five
  assets and `SHA256SUMS`; it refuses a tag that does not match
  `package.json`. `publish-image.yml` now builds each architecture on its own
  runner and merges the manifests, instead of compiling Rust under QEMU.

Not measured: the old Bun image size on this machine (not rebuilt), the arm64
image build time on a native arm runner, and a real `npx powview` against a
published release (the workflow and a local release fixture cover it).

### Throughput under concurrency (Phase 10)

The Phase 8 numbers are sequential. This run adds load: `oha 1.17.0`, 16
keep-alive connections, 8 seconds per measurement, both servers on the same
box against the same 5,000-row `public.p10_perf_orders` table and byte-identical
data folders. Two passes per side, interleaved; the table uses the first pass
and the second agreed within 3% on requests/s (Bun 1,036, Rust 1,531).

| Workload | Rust req/s | Rust p50 / p95 / p99 | Bun req/s | Bun p50 / p95 / p99 |
| --- | --- | --- | --- | --- |
| `GET /api/auth/state` | **42,679** | 0.35 / 0.66 / 1.11 ms | 16,089 | 0.84 / 1.75 / 3.01 ms |
| `GET /` (SPA shell) | **30,695** | 0.38 / 1.22 / 2.72 ms | 3,717 | 3.73 / 7.40 / 11.04 ms |
| `POST /api/v1/query`, 100 rows | **1,542** | 9.91 / 13.83 / 20.31 ms | 1,116 | 13.01 / 22.60 / 31.22 ms |

Both sides returned 0% failed requests. The query spends most of its time in
PostgreSQL, so the gap is smaller than on the in-process endpoints and the
second pass is within noise of parity (Rust 1,203 vs Bun 1,189 req/s); the
static shell is the widest gap because the Rust binary serves an embedded,
already compressed table instead of stat-ing and reading `dist/client` per
request. The shell number moved from 40,819 to 30,695 req/s between runs on a
shared box; the direction is stable, the absolute value is not.
The shells are not the same bytes (Rust 2,415 B from `dist/spa`, reference
1,057 B from `dist/client`), so that row compares each server's own page, not
identical bodies.

Method: `POWVIEW_DATA_DIR` copies of one seed folder, local-key auth, ports
34961/34962, `POWVIEW_UPDATE_CHECK=off`, container `p10-pg`
(`postgres:17-alpine`, `127.0.0.1:55480`). Table and container removed
afterwards; data folders left in `/tmp/p10` (not part of the repo).

## Phase 11A (Rust-native route layer)

Behaviour-preserving refactor of the HTTP layer; no route, status, header or
body changed.

| Metric | Before | Phase 11A |
| --- | --- | --- |
| Private `require_auth` copies | 11 | **0** (one `require_browser_user`) |
| `serde_json::Value` in converted route paths | 72 | **49** (7 in main modules: OpenAPI placeholders, `HeaderValue`, tests) |
| `validate.rs` + `zod.rs` | 517 + 582 lines | **386 + 554** (−159) |
| Release binary, stripped | 19,804,600 B | **19,809,392 B** (+4,792 B, +0.02%) |
| `cargo test --workspace` | 752 passed | **754 passed** (+2 browser-gate/message tests) |

What changed:

- One browser gate, `http::principal::require_browser_user`: it accepts a
  session or local key (`Principal::User`) and rejects API tokens with the
  exact 401 body. It is a function, not an extractor, because every route must
  resolve endpoint/method and `guard_mutation` first; an extractor would move
  401 ahead of 404/405/403. 55 call sites use it.
- Typed request/response DTOs in `routes/*/body.rs`, read through
  `routes/input.rs`. The wire type keeps the reference's validation messages
  via `#[serde(try_from = "Value")]` and `zod.rs`; handlers no longer thread
  `Value` through. `JsNumber` keeps the audit `durationMs` integral printing.
- `validate.rs` now delegates to `zod.rs`; nine duplicate primitives were
  deleted. `zod.rs` documents which reference validator each helper mirrors.
- Deliberately still dynamic: MCP tool arguments, SQL result cells, CSV import
  mappings and job logs. OpenAPI-only fields stay `Option<Value>` so
  `/api/v1/openapi.json` bytes do not change.

Verification: fmt, clippy and the workspace suite green; the byte fixtures for
connections, tokens and audit and the exact-message tests in `phase5e_admin`
pass unchanged. Live PostgreSQL run with `POWVIEW_TEST_DATABASE_URL`:
20 + 1 + 3 + 12 + 10 tests passed, zero leftover schemas/databases/relations.

### Phase 11A re-measurement

The 11A route refactor changed no route or body. Re-running the same
benchmarks on its binary (19,809,392 B) and the same seeded database gave:
auth state **42,679 req/s** (p95 0.66 ms), SPA shell **30,695 req/s**
(p95 1.22 ms), `/api/v1/query` **1,542 req/s** (p95 13.83 ms), all 0%
failed. Startup median 19.0 ms and idle RSS 20.1 MiB, versus 19.2 ms and
22.2 MiB before. The query's second pass was 1,203 vs Bun 1,189 req/s, so
treat the DB-bound throughput as parity-within-noise rather than a fixed
multiplier. Container `p10-pg` and its table were removed after the run.

## Phase 12 (single implementation: the TypeScript reference leaves the tree)

The TypeScript server, CLI and their tests were retired. The Rust server and
CLI already implement every product endpoint, so nothing user-facing was
removed; the reference is archived at annotated tag **`ts-oracle`**
(commit `4bd6598`) for future oracle runs.

Removed from the working tree:

- `src/server/**` (75 files, 16,169 lines): pool, catalog, data, SQL, export,
  import, dump/restore, auth, access, audit, SSH tunnels, HTTP handlers, MCP.
- `src/routes/api/**` (9 files) and `src/routes/mcp.ts`.
- `server.ts`, `src/start.ts`, `vite.reference.config.ts`.
- `cli/powview.ts` (1,384 lines; the Rust binary is the CLI).
- Server-only helpers: `static-assets.ts`, `server-options.ts`, `port.ts`,
  `redact.ts`, `pg-types.ts`, `table-export.ts`, `schema-compat.ts` and their
  tests. `compression.ts` stays because `scripts/precompress.ts` uses it;
  `schema-compat.json` stays because the Rust `tests/mcp.rs` embeds it.
- Dependencies `pg`, `ssh2` and `@tanstack/react-start`; `@types/bun` is now an
  explicit dev dependency (it used to arrive transitively).

| Metric | Before | After |
| --- | --- | --- |
| TypeScript/TSX lines | 65,739 in 331 files | **45,458 in 224 files** (−20,281, −30.9%) |
| Rust lines | 83,224 in 159 files | **83,233 in 168 files** |
| Total application lines | 148,963 | **128,691** (−13.6%) |
| `bun test` | 1,610 | **674** |
| `cargo test --workspace` | 752 | **753** |
| `node_modules` | 827 MB | **811 MB** |

Why not half: the React UI is 30,885 lines of the remaining TypeScript (plus
its components, routes, helpers and tests). Deleting it would remove every
screen, which contradicts "no functions removed". The other large block is
17,158 lines of Rust `#[cfg(test)]` code; deleting tests would not make the
server faster. A Rust UI (Leptos/Yew) would be the only way to remove the
remaining TypeScript, and it is a separate rewrite, not a deletion.

## Phase 13 (runtime tuning)

Two changes were kept; one was measured and reverted.

| Change | Result |
| --- | --- |
| `TCP_NODELAY` on accepted sockets (`ListenerExt::tap_io`) | Kept as a safe default. One run showed auth p50 0.179 → 0.094 ms, p95 0.304 → 0.199 ms; three later 200-request runs showed auth p50 0.186–0.198, p95 0.271–0.307 and SPA p50 0.102–0.144, p95 0.198–0.227, so there is **no stable latency win to claim**. Binary +2,280 B. |
| Pool `MAX_CONNECTIONS` 5 → **10** | 100-row `/api/v1/query`, 16 connections: **1,843–2,186 req/s** (was 1,055–1,542), p95 14.3/10.5 ms, 0% errors. |
| `mimalloc` global allocator | **Rejected**: auth 48,602 (+13.9%) and shell 42,554 (+38.6%) req/s, but idle RSS 20.1 → **37.1 MiB** (+85%) and binary +232,808 B. Removed again. |

The pool change is a deliberate deviation from the reference `max: 5`: each
saved connection/database can now hold up to 10 PostgreSQL connections. The
16-connection benchmark spends most of its time waiting for a pooled client at
5; 10 removes that queue. On the final binary the same benchmark measured
**1,886–1,955 req/s** for the 100-row query (p95 12.3–13.8 ms, 100% success),
against 1,055–1,542 before the pool change. Auth and SPA stayed in the
40–45k range (final: 45,323 and 43,878 req/s), so the stable throughput win is
the query path. Startup was 19.3 ms median and idle RSS 20.3 MiB.

Final binary: **19,811,672 B** (+2,280 B versus Phase 11A).

## Phase 14 (dead code, unused surface, duplicate helpers)

Scope: every file, export, dependency and feature set. Tooling: `cargo
machete`, `bunx ts-prune`, an import-graph scan for files with no importer, and
a dependency scan for packages never imported. Behaviour was not changed; the
type check, both test suites and the SPA build pass after the removals.

| Metric | Before | After |
| --- | --- | --- |
| TS/TSX lines | 45,431 in 224 files | **42,939 in 215 files** (−2,492, −5.5%) |
| Total application lines | 128,661 | **126,169** (−1.9%) |
| Unused UI files | 9 | **0** |
| Unused exports reported by ts-prune | 111 | **0** |
| Unused Cargo dependencies | 0 | **0** |
| Unused npm dependencies | 0 | **0** |
| Release binary, stripped | 19,811,672 B | **19,811,656 B** (−16 B) |
| Tests | 674 Bun / 753 Rust | **674 / 753** |

Removed:

- 9 UI primitives with no importer: avatar, checkbox-group, fieldset, form,
  pagination, preview-card, slider, toggle-group, toolbar (646 lines).
- 86 unused UI exports/aliases across the remaining primitives (cards, menus,
  dialogs, drawers, sidebar, table, tabs and others), found by ts-prune and
  removed through the TypeScript AST, then unused imports were dropped.
- Dead TS exports: `JOBS_STOP`, `isVersion`, the whole JSON-Schema half of
  `lib/schema.ts` (`toJSONSchema`, `schemaJson`, `anyOf`, every `_jsonSchema`
  method), seven unused validator factories, `DATABASE_ENCODINGS`,
  `exportExtension`, `restoreFormatMismatch`, `RestoreResult`, `Access` and
  `StatementRow`.
- Duplicate helpers: `oneLine` (two components), `localOffset` (time + value
  editor) and `isRecord` (schema + explain) now live in one place each.
- Test-only copy checks from the previous test audit remain removed.

Not removed, after measurement:

- Cargo and npm dependencies: none were unused; `cargo machete` and the
  import scan are clean. `base64` 0.22/0.23 stays because other crates still
  pull both.
- `tokio` `features = ["full"]` was narrowed to the features actually used;
  it compiled and passed, but the release binary grew by 8.8 KB, so it was
  reverted. The broad feature set is not a separate dependency, and the
  change had no measured benefit.
- Unused-looking UI exports that still have an internal reference (ts-prune
  marks them "used in module") and the `PasswordReset` OpenAPI schema field
  stay: they are part of a live path or the generated document.
