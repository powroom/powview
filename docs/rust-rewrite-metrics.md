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
