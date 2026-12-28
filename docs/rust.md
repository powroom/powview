# The pow/view binary

The pow/view server and CLI are one Rust binary built from the workspace in
`crates/`: `powview-core` holds the domain logic (auth, connections, queries,
transfers) and `powview-server` holds the HTTP server, the CLI and the embedded
web client. Design decisions live in [architecture.md](architecture.md), sizes
and timings in [metrics.md](metrics.md), and the behaviors that stored data
depends on in [compatibility.md](compatibility.md).

The frontend is a plain Vite + React single-page app, served by the binary; see
[The web client](#the-web-client) for the build-then-serve steps.

## Install

The published builds are this binary; they need no JavaScript runtime.

- `npx powview` downloads the release for the platform (Linux/macOS x64 or
  arm64, Windows x64) into `~/.powview/bin`, verifies `SHA256SUMS`, and runs
  it. Set `POWVIEW_BINARY` to skip the download.
- The Docker image is this binary on distroless Debian 13, plus the PostgreSQL 19
  client tools. The entrypoint is `powview serve`.
- From source: build the client and then the binary, as below.

## Prerequisites

- Rust 1.94 or newer (`rust-version` in [crates/Cargo.toml](../crates/Cargo.toml)).
- For backup/restore, the PostgreSQL client tools (`pg_dump`, `psql`,
  `pg_restore`), or point `POWVIEW_PG_DUMP` / `POWVIEW_PG_BIN` at them. `pg_dump`
  must be at least as new as the server. See [development.md](development.md#prerequisites).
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

The server is HTTP-only: put it behind a TLS
reverse proxy for HTTPS. To create the first admin, set
`POWVIEW_ADMIN_PASSWORD` (and optionally `POWVIEW_ADMIN_USER`, default
`admin`) at start; resetting later works via
`powview admin reset-password`. The `/` route serves the embedded web
client (see below).

## The web client

The client is a plain Vite + React SPA: `index.html` and `src/main.tsx` are
the entry (`main.tsx` creates the query client and the TanStack Router), and
`src/api/client.ts` is the transport (same-origin `fetch` to the REST routes
under `/api`, and one upload with progress). A failed call throws an `ApiError` with the HTTP
status and the server's error code. `src/api/*.ts` holds one function per route. The TanStack
Router Vite plugin generates `src/routeTree.gen.ts` from `src/routes`; the file is committed and CI fails when it is stale.

The binary embeds the built client at compile time. `crates/powview-server/build.rs`
copies `dist/spa` into rust-embed's output directory; a checkout that has
not built the client yet embeds the checked-in `crates/powview-server/assets/index.html`
placeholder instead, so plain `cargo build` and `cargo test` still work.

```bash
bun install
bun run build:client              # vite build -> dist/spa, .br/.gz copies
cd crates
cargo build --release -p powview-server
POWVIEW_DATA_DIR=~/.local/share/powview PORT=3333 ./target/release/powview serve
```

Open <http://127.0.0.1:3333>. After a client change, build it again and
rebuild the binary (`bun run build:client && cargo build --release -p powview-server`);
the build script tracks `dist/spa`, including the hashed asset names.

Serving rules: a file of the build is served as it is, or as its `.br` or `.gz`
copy when the browser accepts one; a page of the client (`/`, `/login`,
`/setup`, `/c/...`) gets `index.html` with 200; another page path gets the same
document with 404; a missing file is a plain 404; an unknown path under `/api`
or `/mcp` gets the JSON `not_found` body.

## Use the CLI

```bash
export POWVIEW_URL=http://127.0.0.1:3333 POWVIEW_TOKEN=<api-token>
./target/release/powview status
./target/release/powview --help
```

The npm launcher caches the same binary at `~/.powview/bin/v<version>/`, so
`npx powview status` and a locally built binary behave identically.

Behind a TLS proxy the CLI trusts the system certificate store. On Linux and
BSD, `SSL_CERT_FILE` names a file that it uses instead, for example one with the
CA of the proxy. An `http` address needs no certificates. The CLI follows no
redirect, because the local key would go along: `POWVIEW_URL` names the address
where pow/view runs.

## Check and test

```bash
cd crates
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
```

The full suite needs a live PostgreSQL server (the health test needs the
`pg_stat_statements` preload) and the PostgreSQL client tools of version 17 or
newer, not older than the server. CI runs it on PostgreSQL 14 to 19 with the
tools of 19, see the `postgres` job in
[.github/workflows/ci.yml](../.github/workflows/ci.yml).

```bash
docker run -d --name powview-test-pg --memory=1g -p 127.0.0.1:55476:5432 \
  -e POSTGRES_USER=demo -e POSTGRES_PASSWORD=demo -e POSTGRES_DB=shop \
  postgres:19-alpine -c shared_preload_libraries=pg_stat_statements
POWVIEW_TEST_DATABASE_URL=postgres://demo:demo@127.0.0.1:55476/shop \
POWVIEW_TEST_PG_BIN=/usr/lib/postgresql/19/bin \
  cargo test --workspace --no-fail-fast -- --test-threads=2
```

The test variables are described in [Tests](development.md#tests).

The tests of a program run in threads of one process, so no test changes the
environment of the process: the code takes the value as an argument instead. A
test that needs a fake client program writes it with `write_script`
(`powview-core/tests/common/program.rs`).

The SSH and TLS test (`powview-core/tests/openssh.rs`) needs its Docker fixture
in `powview-core/tests/fixtures/ssh/`. Without the variables it returns early.
See [Tests](development.md#tests) for the fixture and its command.

On small machines keep `CARGO_BUILD_JOBS=2` and run one cargo command
at a time.
