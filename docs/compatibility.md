# Compatibility probes

The initial Rust workspace answered the three compatibility
questions the implementation depends on. No TypeScript file was changed; everything new
lives under [`crates/`](../crates/) or in this document.

- Reference implementation: pow/view 0.1.11, Bun 1.4.4 (as in the `Dockerfile`).
- Toolchain: rustc 1.95.0 (2026-04-14), cargo 1.95.0.
- Demo PostgreSQL: `demo/docker-compose.yml`, PostgreSQL 17.12 (Alpine).
- SSH fixture: PostgreSQL 17 Alpine behind an Alpine 3.22 OpenSSH server.

## Verdicts

| Spike                 | Verdict                        | Summary                                                                                                                                                                                              |
| --------------------- | ------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| A. argon2id hashes    | **yes**                        | Bun's argon2id PHC strings verify with `argon2` 0.6.0 without a migration.                                                                                                                           |
| B. lossless text rows | **yes, with an open decision** | `sqlx::raw_sql` returns every value as PostgreSQL's text, byte-for-byte equal to `rawTypes`. Prepared statements return binary, so parameterized queries need a decision in the core implementation. |
| C. SSH direct-tcpip   | **yes**                        | russh 0.65.4 reaches PostgreSQL through an SSH channel; `Handler::check_server_key` is the host-key callback and its SHA-256 fingerprint matches OpenSSH's.                                          |

---

## Workspace skeleton

```
crates/
├── Cargo.toml                 workspace + pinned dependency versions
├── powview-core/              library: shared domain logic (argon2 verification)
└── powview-server/            binary `powview` + testable router library
```

`powview-server` exposes `powview_server::router()` and a `powview` binary:

- `GET /healthz` → `200 {"status":"ok"}`
- `GET /api/v1/openapi.json` → utoipa document, OpenAPI 3.1.0, empty `paths`
- unknown paths → `404`
- `TraceLayer` request logging, `RUST_LOG` (default `info`)
- `--host` / `HOST` (default `127.0.0.1`) and `--port` / `PORT` (default `3333`,
  rejects 0), matching `server.ts`
- SIGINT and SIGTERM both shut down gracefully with exit code 0

The router lives in the library so tests can use `tower::ServiceExt::oneshot`
without binding a port; the binary is a thin listener + signal wrapper.

### Skeleton evidence

```
$ ./target/debug/powview --port 34567
$ curl -sS -i http://127.0.0.1:34567/healthz
HTTP/1.1 200 OK
content-type: application/json
content-length: 15

{"status":"ok"}

$ curl -sS http://127.0.0.1:34567/api/v1/openapi.json
{"openapi":"3.1.0","info":{"title":"pow/view API","description":"HTTP API for pow/view, a web manager for PostgreSQL.","license":{"name":"Apache-2.0","url":"https://www.apache.org/licenses/LICENSE-2.0"},"version":"0.1.11"},"paths":{}}

$ kill -TERM <pid>; wait <pid>
SIGTERM exit=0
INFO powview: pow/view listening address=127.0.0.1:34567
INFO powview: shutdown signal received
```

`cargo test` covers both endpoints, the empty `paths` object, the JSON content
type and the 404.

### Crate versions

Every version below was checked on crates.io and docs.rs (docs page returns
HTTP 200) before it was pinned in `crates/Cargo.toml`. The lockfile resolved the
same versions for every active crate; `rust-embed` is pinned but not yet in the
lock because nothing uses it yet.

| Crate              | Version     | Use / features                                                           |
| ------------------ | ----------- | ------------------------------------------------------------------------ |
| axum               | 0.8.9       | HTTP router, default features                                            |
| tokio              | 1.54.1      | `full` (includes `process` for pg_dump/psql jobs)                        |
| tower-http         | 0.7.1       | `trace`; gzip compression is added in the HTTP layer                     |
| sqlx               | 0.9.1       | `default-features = false`, `postgres`, `runtime-tokio`, `tls-rustls`    |
| sqlx-postgres      | 0.9.1       | resolved driver                                                          |
| serde              | 1.0.229     | `derive` (required by utoipa/serde_json)                                 |
| serde_json         | 1.0.154     | tests (dev-dependency); also used transitively by axum/utoipa            |
| argon2             | 0.6.0       | password-hash PHC verification                                           |
| password-hash      | 0.6.1       | resolved by argon2                                                       |
| phc                | 0.6.1       | PHC string parser, re-exported by password-hash                          |
| aes-gcm            | 0.11.1      | pinned for the core; already in the lock via russh's crypto stack        |
| hmac               | 0.13.0      | pinned for the core; already in the lock via russh's crypto stack        |
| sha2               | 0.11.3      | pinned for the core; already in the lock via russh/ssh-key               |
| russh              | 0.65.4      | `default-features = false`, features `ring`, `rsa`, `flate2`             |
| ssh-key            | 0.7.0-rc.12 | resolved by russh; fingerprints                                          |
| utoipa             | 6.0.0       | OpenAPI 3.1 generation                                                   |
| utoipa-gen         | 6.0.1       | resolved derive macro                                                    |
| clap               | 4.6.10      | `derive`, `env`                                                          |
| tracing            | 0.1.44      | structured logs                                                          |
| tracing-subscriber | 0.3.23      | `env-filter`; not in the original list, needed to install the subscriber |
| rust-embed         | 8.14.0      | pinned for the SPA; not activated in the probe                           |
| tower              | 0.5.3       | dev-dependency, `util` for router tests                                  |
| http-body-util     | 0.1.5       | dev-dependency, test body collection                                     |

Notes on deliberate choices:

- `sqlx` runs with `default-features = false`: `any`, `macros`, `migrate` and
  `json` are not needed in the probe, and the rewrite uses runtime-checked queries.
- `russh` requires either `ring` or `aws-lc-rs`. `ring` matches sqlx's rustls
  backend and avoids a second crypto implementation (`aws-lc-sys`); `rsa` and
  `flate2` keep RSA host/user keys and zlib working.
- `rust-embed` (and the cryptographic crates other than argon2) are declared as
  workspace dependencies now so the versions are agreed and pinned; they enter
  `Cargo.lock` and the binary when the code that uses them lands.

---

## Spike A: Bun argon2id → Rust verification

**Verdict: yes.** The stored `auth.json` hashes need no migration.

### Method

1. Generate fresh hashes with Bun 1.4.4, the version used by the reference
   image, using `Bun.password.hash(..., { algorithm: "argon2id" })`.
2. Verify those exact strings with `argon2` 0.6.0 (`PasswordHash::new` +
   `Argon2::default().verify_password`). The parameters come from the PHC
   string, so Bun's default cost parameters are used, not the Rust default.
3. Also check that a wrong password returns `false` and a malformed hash is an
   error (not silently `false`).

### Oracle output

```
$ bun --version
1.4.4

$ bun -e '... Bun.password.hash(...) ...'
$argon2id$v=19$m=65536,t=2,p=1$t3GfHUANar+gUnlFoqKedgcBrDSzUR4Rb8peKg+t2Mo$kwdjfiJflbp1SwY/B77emhXaPezryOtMOcFzc2rVdDE
$argon2id$v=19$m=65536,t=2,p=1$zAfuFG6MnSPlHlDhdPZU4hxeE0mTh3CbxdZ/R3K3NBQ$R4eSd+uTEPSt5y8+I7rbtLeM1AVsDdJlDghHCjt5Vco
$argon2id$v=19$m=19456,t=2,p=1$lMv4YSsb0B8HeqJGu672OlcEAsGMz+Z8t/0C+4WEeZE$srPjm/mzIqy9tvRwMvNeqb/bZT903i2AkxtcvlE8QYc
verify ok: true wrong: false
```

The three hashes are pinned in
[`crates/powview-core/tests/bun_argon2.rs`](../crates/powview-core/tests/bun_argon2.rs)
(`BUN_DEFAULT`, `BUN_SECOND`, `BUN_EXPLICIT_PARAMS`).

### Rust evidence

```
$ cargo test -p powview-core --test bun_argon2
running 2 tests
test bun_hashes_verify_in_rust ... ok
test bun_hashes_reject_wrong_passwords ... ok
test result: ok. 2 passed; 0 failed; 0 ignored
```

`crates/powview-core/src/auth.rs` exposes:

```rust
pub fn verify_password(password: &str, hash: &str) -> Result<bool, PasswordError>
```

`Ok(false)` means wrong password (same as `Bun.password.verify`); a malformed
stored hash is `PasswordError::InvalidHash`, which the core implementation must surface as an
internal error rather than a failed sign-in.

### Limits

- Only verification is proven. How the Rust side will **create** new hashes
  (Bun's `m=65536,t=2,p=1` or argon2's defaults) is a core implementation decision. Changing
  parameters does not break existing hashes: verification reads them from the
  stored string.
- `argon2` was tested with the `default` feature set (`alloc`, `getrandom`,
  `password-hash`), which is the intended password-hashing API.

---

## Spike B: lossless text result sets with sqlx

**Verdict: yes for reading result sets** — `sqlx::raw_sql` returns every value
exactly as PostgreSQL prints it, matching `rawTypes` in
`src/server/pool.server.ts` (all text, except `bool` OID 16 → `t`/`f`).
**Prepared statements are a separate, unresolved path** (see below).

### Why `raw_sql` is the text path

SQLx chooses the result format per execution path in
`sqlx-postgres-0.9.1/src/connection/executor.rs`:

- a query built with `query(...)` always carries a `PgArguments` value (even
  with no `.bind(...)` calls), so it prepares a statement and sends
  `Bind { result_formats: &[PgValueFormat::Binary] }` (line 260);
- `raw_sql(...)` returns no arguments at all (`take_arguments() -> None`), so the
  executor sends a simple `Query`; the code comments it as "unprepared statements
  are text" (lines 291–301).

The simple query protocol has no parameters, but PostgreSQL then sends every
column's own text output, which is exactly what `pg` gives the TypeScript code.
`PgValueRef::as_str()` reads those bytes; `PgValueRef::is_null()` separates NULL.
`raw_sql` also accepts multiple statements, so DDL and scripts work.

### Parity harness

- [`crates/powview-server/tests/fixtures/pg_text_spike.sql`](../crates/powview-server/tests/fixtures/pg_text_spike.sql)
  creates a temp table with 45 columns covering: `smallint`, `integer`,
  `bigint`, `numeric(12,4)`, unbounded `numeric`, `real`, `double precision`,
  `money`, `boolean` (including NULL), `varchar`, `char(n)`, `text`, a custom
  domain, `uuid`, `date`, `time`, `timetz`, `timestamp`, `timestamptz`,
  `interval`, `json`, `jsonb`, `xml`, `tsvector`, `inet`, `cidr`, `macaddr`,
  `bytea`, `bit(8)`, `varbit(16)`, arrays of integer/text/uuid/date/integer[],
  arrays of a custom enum, the enum itself, a `smallint` with CHECK, a custom
  composite, `point`, `int4range`, `tstzrange`, plus an all-NULL row, extremes
  (`-infinity`, `infinity`, `NaN`, `1e100`, BC dates, `24:00`), unicode/emoji,
  embedded newlines/tabs/`\r\n`, and text that looks like `NULL`/`true`.
- [`pg_text_oracle.mjs`](../crates/powview-server/tests/fixtures/pg_text_oracle.mjs)
  runs it through Bun `pg` with an exact copy of `rawTypes`, `rowMode: 'array'`
  and `queryMode: 'extended'`, and writes
  [`pg_text_expected.json`](../crates/powview-server/tests/fixtures/pg_text_expected.json).
- [`spike_pg_text.rs`](../crates/powview-server/tests/spike_pg_text.rs) runs the
  same SQL through `sqlx::raw_sql`, maps `bool` OID 16 to a JSON boolean and
  compares cell by cell with the oracle.

Session settings that administrators commonly change are pinned identically on
both sides (`SET TIME ZONE 'UTC'`, `SET DateStyle = 'ISO, MDY'`). `money` output
also depends on the server's `lc_monetary`; the expected file was generated on
the demo container, so regenerate it with the oracle if that locale changes
(this is a property of the fixture, not a client difference). OIDs of the
`pg_temp` custom types are normalized to `null` because PostgreSQL assigns them
per session; built-in OIDs are compared. Regenerating the expected file on
PostgreSQL 17.12 (the fixture was first recorded on 17.11) produced a
byte-identical document (`sha256 ea341192…`).

### Evidence

```
$ POWVIEW_SPIKE_DATABASE_URL=postgres://demo:demo@127.0.0.1:55432/shop \
    bun crates/powview-server/tests/fixtures/pg_text_oracle.mjs \
    > crates/powview-server/tests/fixtures/pg_text_expected.json

$ POWVIEW_SPIKE_DATABASE_URL=postgres://demo:demo@127.0.0.1:55432/shop \
    cargo test -p powview-server --test spike_pg_text -- --ignored --nocapture
running 2 tests
test prepared_statement_values_are_binary ... ok
spike B: 6 rows x 45 columns match the Bun oracle exactly
test sqlx_raw_sql_matches_the_bun_oracle ... ok
test result: ok. 2 passed
```

The compared values include, for example:

- `char(3)` value `'a'` → `"a  "` (server padding preserved),
- `numeric` `1e-30` → `"0.000000000000000000000000000001"`,
- `real` `'NaN'` → `"NaN"`, `double precision` `'Infinity'` → `"Infinity"`,
- empty `bytea` → `"\\x"`, `bytea` `decode('ff…','hex')` → `"\\xff…"`,
- `text[]` with a text element `'NULL'` → `{"NULL"}` while a real NULL element
  stays `NULL`; the server's array quoting is preserved exactly,
- `timestamptz '-infinity'` → `"-infinity"`, `'epoch'` → `"1970-01-01 00:00:00+00"`,
- composite `ROW('','','')` → `("","","")`; enum labels with spaces are quoted by
  the server exactly as PostgreSQL prints them.

### The prepared-statement limit (decision for the core implementation)

The same test file proves that SQLx's prepared path is binary:

```
test prepared_statement_values_are_binary ... ok
```

`SELECT 42::int4` via `sqlx::query` arrives as `[0, 0, 0, 42]` with
`PgValueFormat::Binary`, and `as_str()` yields `"\0\0\0*"`, not `"42"`. `text`
values happen to be identical in both formats, which makes a naive `as_str` on
prepared rows corrupt numbers silently.

Consequences for the port:

- `readStatement` and `fetchRows` in the TypeScript code use pg's extended query
  mode for every result they display: grid filters/search bind parameters, the
  page limits are interpolated, and the SQL-editor path binds nothing but still
  selects extended mode. In SQLx that path is prepared and therefore binary.
  `raw_sql` cannot take their parameters; inlining values would require a correct
  literal encoder for every type and is not recommended.
- A real solution needs one of:
  1. **patch/upstream sqlx to request text result formats** for prepared
     statements (the PostgreSQL protocol already has per-column format codes in
     `Bind`; the change is in `executor.rs`), or
  2. implement binary→PostgreSQL-text rendering for every built-in type plus a
     fallback for custom types, or
  3. keep the parameterized read path on a driver that can request text results.
- This is an architectural decision with a maintenance cost (a fork or a large
  decoder), so the probe stopped here instead of inventing a workaround. Statements
  without parameters (plain SELECTs, DDL, introspection) can already use
  `raw_sql`.

Write RPCs that do not return rows can use prepared statements and typed binds
regardless; DML with `RETURNING` in the SQL editor goes through `readStatement`,
so it is affected by the same gap as grid reads.

### Review decision (input for the core implementation)

Decided: **no sqlx fork, no binary→text renderer.**

- Dynamic result sets (SQL editor incl. `RETURNING`, grid `fetchRows` with
  filters/search, `DECLARE`/`FETCH` cursors) go through the **simple protocol**
  (`raw_sql`). Dynamic values are encoded by a small `literal` module in
  `powview-core`: identifiers with double-quote escaping (port of `quoteIdent`),
  strings with collision-proof dollar-quoting, numbers by strict parse +
  re-emit, booleans/`NULL`, `LIMIT`/`OFFSET` as validated integers. The server
  then renders every type — including custom types and extensions — exactly as
  the reference does. This is bounded and testable (including adversarial
  inputs). A binary→text renderer is rejected because exotic/custom types would
  need per-type output functions plus a fallback that silently corrupts; a sqlx
  fork is rejected as maintenance burden for a problem with a clean in-app
  solution.
- App-internal queries with known shapes (counts, health, catalog reads) use
  **extended prepared statements with typed decoding** — strictly better than
  the reference's strings.
- Narrow exception, proven by `prepared_statement_values_are_binary`: queries
  whose output columns are all `::text` (e.g. `lookupReferences`,
  `referenceLabels`) may stay parameterized; text is byte-identical in both
  result formats.
- Hash creation (Spike A follow-up): new hashes use Bun's observed parameters
  (`m=65536,t=2,p=1`) for behavior parity; verification keeps reading the
  parameters from the PHC string.

---

## Spike C: SSH tunnel with russh

**Verdict: yes.** A query reached PostgreSQL through a `direct-tcpip` channel,
and a wrong pinned host key was rejected.

### Method

[`fixtures/ssh-spike/compose.yaml`](../crates/powview-server/tests/fixtures/ssh-spike/compose.yaml)
starts:

- `postgres:17-alpine` — **not published on the host**, only reachable inside
  the compose network;
- an Alpine OpenSSH server built from
  [`fixtures/ssh-spike/Dockerfile`](../crates/powview-server/tests/fixtures/ssh-spike/Dockerfile),
  published on `127.0.0.1:2222`, with one fixed ED25519 host key.

[`spike_ssh_tunnel.rs`](../crates/powview-server/tests/spike_ssh_tunnel.rs):

1. `russh::client::connect` with keepalive 15 s (same as `tunnel.server.ts`),
2. password authentication,
3. `channel_open_direct_tcpip("postgres", 5432, "127.0.0.1", 0)`,
4. `Channel::into_stream()` bridged to a local `TcpListener` with
   `tokio::io::copy_bidirectional` (the shape of the local forwarder in
   `tunnel.server.ts`),
5. sqlx connects to that local port and runs a prepared
   `SELECT current_database(), 1::int4`,
6. a second connection pins a wrong fingerprint and must fail.

### Host-key callback

The callback is:

```rust
russh::client::Handler::check_server_key(
    &mut self,
    server_public_key: &russh::keys::PublicKeyOrCertificate,
) -> impl Future<Output = Result<bool, Self::Error>>
```

It is called during key exchange, before authentication. This is russh's
equivalent of ssh2's synchronous `hostVerifier` in `tunnel.server.ts`. The
fingerprint is computed as:

```rust
server_public_key
    .public_key()
    .fingerprint(russh::keys::HashAlg::Sha256)
    .to_string()
```

`Fingerprint`'s `Display` is `SHA256:` plus unpadded base64 — the same format as
`formatHostKeyFingerprint` in `src/server/ssh-settings.ts` and OpenSSH's
`ssh-keygen -lf`. The test asserts equality with the fixture's
`ssh-keygen` output, so the formats are proven identical. Note that the hash is
always SHA-256, not the negotiated host-key algorithm's hash, matching ssh2's
`hostHash: 'sha256'`.

The observed fingerprint is also the value the tunnel manager must persist on
first use (`rememberHostKey` in the TypeScript code); `check_server_key` is the
only place russh exposes it.

### Evidence

```
$ docker compose -f crates/powview-server/tests/fixtures/ssh-spike/compose.yaml \
    exec sshd ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub
256 SHA256:Rr8MswO+f6krY6Jx2pwqdPvqM2XtCSw0QxKwplchZpk root@buildkitsandbox (ED25519)

$ docker compose -f crates/powview-server/tests/fixtures/ssh-spike/compose.yaml ps
powview-ssh-spike-postgres-1  ... Up (healthy)  5432/tcp      # no host port
powview-ssh-spike-sshd-1      ... Up            127.0.0.1:2222->22/tcp

$ POWVIEW_SPIKE_SSH_ADDR=127.0.0.1:2222 POWVIEW_SPIKE_SSH_USER=tunnel \
  POWVIEW_SPIKE_SSH_PASSWORD=spike-password \
  POWVIEW_SPIKE_SSH_HOST_KEY='SHA256:Rr8MswO+f6krY6Jx2pwqdPvqM2XtCSw0QxKwplchZpk' \
  POWVIEW_SPIKE_SSH_DB=postgres:5432 \
  POWVIEW_SPIKE_PG_USER=demo POWVIEW_SPIKE_PG_PASSWORD=demo POWVIEW_SPIKE_PG_DATABASE=shop \
  cargo test -p powview-server --test spike_ssh_tunnel -- --ignored --nocapture

running 2 tests
spike C: wrong pinned host key rejected: Unknown server key
test a_changed_host_key_is_rejected ... ok
spike C: queried database "shop" through ssh 127.0.0.1:2222 (host key SHA256:Rr8MswO+f6krY6Jx2pwqdPvqM2XtCSw0QxKwplchZpk, local port 35471)
test direct_tcpip_reaches_postgres_and_matches_the_pinned_host_key ... ok
test result: ok. 2 passed
```

The fixture generates its host key at image build time, so the fingerprint above
belongs to the recorded build; read the current one with the `ssh-keygen`
command and pass it in `POWVIEW_SPIKE_SSH_HOST_KEY`. Because PostgreSQL has no
host port, a successful query can only have travelled through the SSH channel. `russh::Error::UnknownKey` is what a rejected pin looks
like; a future tunnel manager should map it to the "host key changed" message in
`tunnel.server.ts`.

### Limits

- Password authentication was tested. Key authentication (OpenSSH private key,
  encrypted or not, `authenticate_publickey` with `PrivateKeyWithHashAlg`) is a
  core port item and was not exercised.
- The fixture uses a plain ED25519 host key, not a host certificate. For
  certificates `check_server_key` receives `PublicKeyOrCertificate::Certificate`;
  the fingerprint above uses the certificate's public key.
- Compression, keepalive loss handling, idle tunnel shutdown and host-key
  persistence were not ported in the probe.

---

## Teardown

```
docker compose -f crates/powview-server/tests/fixtures/ssh-spike/compose.yaml down -v
docker stop powview-demo        # only if it was not already running
```

## What was not verified

- No Rust implementation of the 58 RPC functions, sessions/API tokens, config
  loading, compression, static assets or the SPA. The probe was skeleton + spikes.
- Parameterized queries returning PG text (the open decision in Spike B).
- SSH key authentication, host certificates and host-key persistence (Spike C).
- TLS modes (`disable`/`require`/`verify-full`) and SSH tunnels to real
  production servers; only the local fixtures above.
- Windows/macOS builds; the measured target is Linux x86-64 under WSL 2.
