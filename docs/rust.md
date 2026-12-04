# pow/view in Rust

A port of the pow/view server and CLI to Rust. It speaks the same HTTP API
and CLI surface as the TypeScript implementation, against the same data
files, so the two are interchangeable behind one data directory. Scope and
parity notes live in [rust-rewrite-decisions.md](rust-rewrite-decisions.md),
sizes and timings in [rust-rewrite-metrics.md](rust-rewrite-metrics.md), and
the early compatibility probes in [rust-spikes.md](rust-spikes.md).

The frontend is a plain Vite + React single-page app, served by the Rust
binary; see [The web client](#the-web-client) for the build-then-serve steps.
The TypeScript server and the REST routes it keeps are still buildable as the
behavior oracle (`bun run build:reference`).

## Install

The published builds are this binary; they do not need Bun or Node at runtime.

- `npx powview` downloads the release for the platform (Linux/macOS x64 or
  arm64, Windows x64) into `~/.powview/bin`, verifies `SHA256SUMS`, and runs
  it. Set `POWVIEW_BINARY` to skip the download.
- The Docker image is this binary on Debian, plus the PostgreSQL 18 client
  tools. The entrypoint is `powview serve`.
- From source: build the client and then the binary, as below.

## Prerequisites

- Rust 1.94 or newer (`rust-version` in [crates/Cargo.toml](../crates/Cargo.toml)).
- For backup/restore, PostgreSQL 17+ client tools (`pg_dump`, `psql`,
  `pg_restore`), or point `POWVIEW_PG_DUMP` / `POWVIEW_PG_BIN` at them.
- Docker, for the PostgreSQL/SSH test fixtures.

## Build

```bash
cd crates
cargo build --release -p powview-server   # ./target/release/powview
```

One self-contained binary holds both the server and the CLI.

## Run the server

```bash
POWVIEW_DATA_DIR=~/.local/share/powview PORT=3333 ./target/release/powview serve
```

The server is HTTP-only, like the reference: put it behind a TLS
reverse proxy for HTTPS. To create the first admin, set
`POWVIEW_ADMIN_PASSWORD` (and optionally `POWVIEW_ADMIN_USER`, default
`admin`) at start; resetting later works via
`powview admin reset-password`. The `/` route serves the embedded web
client (see below).

## The web client

The client is a plain Vite + React SPA: `index.html` and `src/main.tsx` are
the entry, `src/router.tsx` creates the client-only TanStack Router, and
`src/api/client.ts` is the transport (same-origin `fetch` to the REST routes
under `/api`). `vite.config.ts` generates `routeTree.client.gen.ts` and
leaves out the reference server's own routes (`src/routes/api`, `mcp.ts`).

The binary embeds the built client at compile time. `crates/powview-server/build.rs`
copies `dist/spa` into rust-embed's output directory; a checkout that has
not built the client yet embeds the checked-in `crates/powview-server/assets/index.html`
placeholder instead, so plain `cargo build` and `cargo test` still work.

```bash
bun install
bun run build:client              # vite build -> dist/spa, .br/.gz copies, dist/cli
cd crates
cargo build --release -p powview-server
POWVIEW_DATA_DIR=~/.local/share/powview PORT=3333 ./target/release/powview serve
```

Open <http://127.0.0.1:3333>. After a client change, build it again and
rebuild the binary (`bun run build:client && cargo build --release -p powview-server`);
the build script tracks `dist/spa`, including the hashed asset names.

Serving rules: a built asset is served from the embedded table (with its
`.br`/`.gz` copy when the browser accepts one); a known SPA route
(`/`, `/login`, `/setup`, `/c/...`) gets `index.html` with 200; another page
path gets the same document with 404; an unknown `/api/*` or `/mcp` path gets
the JSON `not_found` body.

## Use the CLI

```bash
export POWVIEW_URL=http://127.0.0.1:3333 POWVIEW_TOKEN=<api-token>
./target/release/powview status
./target/release/powview --help
```

The npm launcher caches the same binary at `~/.powview/bin/v<version>/`, so
`npx powview status` and a locally built binary behave identically.

Behind a TLS proxy the CLI trusts the system certificate store, plus
`SSL_CERT_FILE` for a proxy CA file, exactly like the reference CLI.

## Check and test

```bash
cd crates
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
```

The full suite needs a live PostgreSQL 17 (the health test needs the
`pg_stat_statements` preload) and the pg 17 tools:

```bash
docker run -d --name p6-pg -p 127.0.0.1:55476:5432 \
  -e POSTGRES_USER=demo -e POSTGRES_PASSWORD=demo -e POSTGRES_DB=shop \
  postgres:17-alpine -c shared_preload_libraries=pg_stat_statements
POWVIEW_TEST_DATABASE_URL=postgres://demo:demo@127.0.0.1:55476/shop \
POWVIEW_TEST_PG_BIN=/path/to/pg17-client/bin \
P5D1_TEST_DATABASE_URL=postgres://demo:demo@127.0.0.1:55476/shop \
  cargo test --workspace --no-fail-fast -- --test-threads=2
```

PostgreSQL 16 is also a verified fixture (same suites pass on both
majors). Sixteen further tests are fixture-gated (`#[ignore]`): each
test file's module comment shows the exact fixture and command (SSH,
TLS PostgreSQL, spike servers); two more ignores are doc snippets by
design. CI runs this gate in the `rust` job of
[.github/workflows/ci.yml](../.github/workflows/ci.yml).

On small machines keep `CARGO_BUILD_JOBS=2` and run one cargo command
at a time; a full release build plus the suite fits in 8 GB that way.
