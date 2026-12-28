# Development

For contributors: how to run pow/view from source, build and release it, check the code, and find your way around the project. For what pow/view does for users, see the [README](../README.md). The access layer's internal contract is in [access-spec.md](access-spec.md).

## Prerequisites

- [Rust](https://rustup.rs) 1.94 or newer (the workspace's `rust-version`) for the server and the CLI.
- [Bun](https://bun.sh) 1.5.0 for the web client and the JavaScript tests.
- A PostgreSQL database you can reach, or Docker for the demo database.
- For backup and restore from source, the PostgreSQL client tools (`psql`, `pg_dump`, `pg_restore`), or point `POWVIEW_PG_DUMP` and `POWVIEW_PG_BIN` to binaries you already have. `pg_dump` must be at least as new as the server it dumps: 16 refuses a PostgreSQL 17 server. The tests and the Docker image use 19. See [Backup and restore](backup-restore.md).
- Development runs on Linux or macOS. On Windows, run it inside WSL 2. See [Windows](#windows).

## Run from source

```bash
bun install
# terminal 1: the Rust server on its default port (build it first, see rust.md)
cd crates && cargo run -p powview-server -- serve
# terminal 2: the client with hot reload; /api is proxied to the server above
bun run dev          # http://localhost:5173
```

The dev proxy target defaults to `http://127.0.0.1:3333` (`POWVIEW_DEV_API` overrides it).

The first time you open it, create an admin account. See [Login and admin account](configuration.md#login-and-admin-account).

## Windows

Development does not run in a native Windows shell:

- `bun run dev` runs `bun --bun vite dev`, and the build scripts call Bun too (`bun scripts/precompress.ts`). The client needs Bun for these scripts, so Node.js alone does not run them.
- The server itself is Rust; it does not need Bun at runtime.

Run it inside a WSL 2 distribution instead:

- Install Bun in the distribution, then run `bun install` and `bun run dev` in a terminal there. See [bun.sh](https://bun.sh) for the install command.
- Make sure PostgreSQL from the Windows side accepts connections from WSL, or run the demo database inside WSL.
- Open http://localhost:5173 in your Windows browser. WSL forwards localhost to Windows, so the address works there too.

## Demo database

```bash
bun run demo:db      # PostgreSQL 19 with sample data on port 55432
bun run demo:down    # remove it, with its data
```

Paste `postgresql://demo:demo@localhost:55432/shop` on the start page. The `shop` database has the `public` and `analytics` schemas. A second database, `warehouse`, lets you try switching databases on one server.

The `showcase` schema has objects for trying each feature:

- `type_zoo`: one column per type, with extreme values, NULL, unicode and emoji, multi-line text, `infinity`, `NaN`, and BC dates.
- `Mixed Case Table` and `order`: names that must be quoted.
- `wide_table` (60 columns) and `empty_table` (CHECK, UNIQUE, FK, and a domain).
- `settings`, `employees`, `projects`, and `assignments`: text keys, jsonb values, self-references, cross-schema and composite keys.
- `events`: a table partitioned by month, with a default partition.
- `room_bookings`: an EXCLUDE constraint. Try to create a clashing booking.
- `documents`: large JSON, long Markdown, and a binary PNG.
- `cache_entries`: an UNLOGGED table with no primary key.
- `warehouse_locations`: a foreign table to the `warehouse` database.
- `active_employees`, `category_tree`, and `department_stats`: a simple, a recursive, and a materialized view.
- `reports_of`, `format_amount`, `slow_query`, and `raise_demo`: set-returning functions, overloads, a slow query (try Cancel), and NOTICE, WARNING, and ERROR messages.

In `public`, `customers.country_code` is a foreign key to `countries`. `orders.is_gift` and `countries.eu_member` are booleans that can be NULL.

To run the built app with the demo database in Docker:

```bash
docker compose up -d --build   # pow/view on http://localhost:3333, with the "Demo shop" connection
docker compose logs -f app     # show app logs (Ctrl+C to stop)
docker compose down            # add -v to also delete connections, accounts, and demo data
```

Then open http://localhost:3333, create an admin account, and click **Demo shop**. This stack and `bun run demo:db` use the same demo container, so run only one of them.

## Build and start for production

```bash
bun run build:client                              # Vite SPA -> dist/spa
cd crates
cargo build --release -p powview-server            # one binary: server + CLI + embedded SPA
POWVIEW_DATA_DIR=~/.local/share/powview ./target/release/powview serve
```

- `bun run build:client` builds the plain Vite SPA into `dist/spa`. `crates/powview-server/build.rs` embeds it at compile time.
- `cargo build --release -p powview-server` builds the shipped binary. It listens on `HOST` (default `127.0.0.1`) and `PORT` (default `3333`) when started with `serve`. All variables are in [Configuration](configuration.md#environment-variables).

## Docker image

The `Dockerfile` has six stages:

1. **Client** (`oven/bun:1.5.0-slim`, on `$BUILDPLATFORM`): installs dependencies with `bun install --frozen-lockfile` and runs `bun run build:client`. Its output is plain files, identical for every CPU.
2. **Chef** (`lukemathwalker/cargo-chef:0.1.79-rust-1.100-slim`, one run per target architecture): the Rust toolchain with cargo-chef.
3. **Planner**: `cargo chef prepare` writes the dependency recipe from `crates/`. It changes only with the manifests and `Cargo.lock`.
4. **Build**: `cargo chef cook --release --locked` compiles the dependencies in their own cached layer, then `cargo build --release --locked -p powview-server` builds the binary with the client build embedded. The `aws-lc-rs` library behind `rustls` has C code, so the stage needs a C compiler, which the image has.
5. **PostgreSQL client** (`debian:trixie-slim`): installs `postgresql-client-19` from the PostgreSQL repository, and checks the signing key by its fingerprint. Only `pg_dump`, `pg_restore`, and `psql`, with the libraries they need, are copied into the runtime image.
6. **Runtime** (`gcr.io/distroless/cc-debian13`): one binary at `/usr/local/bin/powview`, no JavaScript runtime, no shell and no package manager. The distroless Debian 13 userland matches the PostgreSQL 19 tools built in stage 5 and keeps the image small (see [metrics.md](metrics.md)). It runs as `1000:1000`, has a `/data` volume, and an exec-form healthcheck that runs `powview status --json` every 30 seconds.

Defaults set in the image: `HOST=0.0.0.0`, `PORT=3333`, `POWVIEW_DATA_DIR=/data`, `POWVIEW_INSTALL=docker`, and `POWVIEW_PG_DUMP=/usr/lib/postgresql/19/bin/pg_dump`. The entrypoint is `powview serve`; `docker exec powview powview conn list` uses the same binary as the CLI.

`docker-compose.yml` (the development stack) runs two services. `app` is built from source and creates the "Demo shop" connection with `POWVIEW_CONNECTIONS`. `postgres` comes from `demo/docker-compose.yml`. `compose.example.yml` is the user-facing file, which pulls the published image.

### Build the image yourself

```bash
docker build -t powview .
```

Run it with the `docker run` command in [Install and update](install.md#run-with-docker), using `powview` as the image name.

To build both CPU types at once, use buildx:

```bash
docker buildx build --platform linux/amd64,linux/arm64 -t ghcr.io/powroom/powview:test .
```

A multi-platform build cannot be loaded into the local image store. Add `--push` to push it to a registry, or build one platform with `--load`, for example `docker buildx build --platform linux/arm64 --load -t powview .`. Building arm64 on an x86 machine uses emulation, which is slow for Rust. Docker Desktop has it built in. On Linux, install it with `docker run --privileged --rm tonistiigi/binfmt --install arm64`.

Cargo runs one compiler per CPU. On a machine with little memory, add `--build-arg CARGO_BUILD_JOBS=2`.

### Published image

The [release workflow](#release-a-new-version) builds amd64 and arm64, each on a machine of its own kind, with [Docker's reusable workflow](https://github.com/docker/github-builder), and pushes `ghcr.io/powroom/powview`. Version `0.1.1` gets the tags `0.1.1`, `0.1` and `latest`; every build also gets a `sha-...` tag. Docker's workflow signs a statement of where the image comes from, and prints the `cosign` commands that verify it.

## npm package

The `powview` npm package is a small launcher (about 48 KB) that downloads the native Rust binary and runs it. No server code, `node_modules`, or Bun is shipped. For what users see, see [Install and update](install.md#run-with-npx).

- `scripts/pack-npm.ts` assembles `npm-package/` with only `bin/powview.mjs`, `lib/launcher.mjs`, README, LICENSE, NOTICE, and a generated `package.json` (no dependencies, no install scripts). `npm-package/` is in `.gitignore` and `.dockerignore`.
- `npm/lib/launcher.mjs` reads `POWVIEW_BINARY` first, then a cached binary at `~/.powview/bin/v<version>/<asset>`, then downloads from GitHub Releases and verifies the SHA-256 in `SHA256SUMS`. `POWVIEW_RELEASE_BASE` points at a mirror. `npm/launcher.test.ts` covers asset naming, caching, download/verify failure paths, and the `serve`/CLI argv without touching the network.
- `bun run build:npm` only packs the launcher; the version comes from `package.json`.

Build and try the package locally. Nothing is installed globally:

```bash
bun run build:npm                                          # assemble npm-package/
npm pack ./npm-package --pack-destination ~/powview-test     # a tarball with exactly what users get
cd ~/powview-test && npx ./powview-*.tgz                     # run it the way users do
```

The launcher downloads the release named by the package version, so the tag and its binaries must exist first. For a local binary, set `POWVIEW_BINARY=/path/to/crates/target/release/powview`; for a local release fixture, set `POWVIEW_RELEASE_BASE`.

Publishing:

- The [release workflow](#release-a-new-version) publishes the package as its last step. It uses npm trusted publishing: no npm token is stored in GitHub, and the package gets a provenance statement.
- Trusted publishing is set up once on npmjs.com: package `powview`, Settings, Trusted publishing, GitHub Actions, with organization `powroom`, repository `powview`, workflow `release.yml`, and `npm publish` as an allowed action. npm drops the setting when it is not used for a successful publish within 2 days, so add it on the day of a release. The setting cannot be edited: to change it, delete it and add a new one.
- The very first version has to be published by hand, because trusted publishing can only be set up for a package that exists: `npm login`, then `bun run build:npm` and `npm publish ./npm-package --access public`.
- The workflow skips a version that is already on npm, so pushing the tag for a version published by hand still makes the rest of the release.

## Release a new version

1. Set `version` to the new number, for example `0.1.1`, in `package.json` and in `crates/Cargo.toml`. Run `cargo update --workspace` in `crates/`, which writes it to `Cargo.lock`. Commit the three files.
2. Run the checks: `bun check`, `bun run lint`, `bun test`, `bun fmt --check`, and the Rust gates in [rust.md](rust.md#check-and-test).
3. Create the tag and push it: `git tag v0.1.1`, then `git push origin v0.1.1`.

`.github/workflows/release.yml` runs on the tag. A job starts only when the ones before it have passed, so nothing is published when a check or a build fails:

1. It compares the tag with `package.json`, runs all checks of `ci.yml`, and builds the programs for Linux (x64, arm64), macOS (x64, arm64) and Windows (x64). It starts each program once.
2. It builds the [image](#published-image) and pushes it with its tags.
3. It publishes the GitHub Release `pow/view 0.1.1` with the programs and their `SHA256SUMS`. The notes list the merged pull requests and commits. A release or a draft that exists for the tag keeps its notes. pow/view reads this release to show its update notice.
4. It publishes the [npm package](#npm-package), after the launcher in it has downloaded and started the program of the new release.

After a failure that has nothing to do with the code, use **Re-run failed jobs**: every step accepts what is published already.

A run by hand from a branch (**Actions > Release > Run workflow**) checks and builds everything, and publishes only the image with a `sha-...` tag. The programs are attached to the run.

Replace the generated notes with written ones, and put `Closes #123` in them for every issue the release solves:

```bash
gh release edit v0.1.11 --notes-file notes.md
```

Saving the notes triggers `.github/workflows/close-released-issues.yml`. It comments on each of those issues as `github-actions[bot]` and closes it as completed, so do not close them by hand. The hidden marker in the comment means a later edit does not post the same comment twice. The comments come from GitHub Actions; to use a named bot with its own avatar, create a GitHub App for the `powroom` organization, install it on this repository, and use an app token from `actions/create-github-app-token` in that workflow instead of `github.token`.

To test the update notice without a real release, run a small local server that answers with release JSON (`tag_name`, `html_url`, `published_at`, `body`), and start pow/view with `POWVIEW_UPDATE_URL` set to that address. This variable is for local testing only. The version of the program comes from `crates/Cargo.toml`, and the notice only appears when the test release has a higher one.

After the first release only, make the package public. On GitHub, open **Packages > powview > Package settings** and set the visibility to **Public**. New packages are private, so nobody can pull them until you do this.

## Checks and guardrails

| Command                                                 | What it does                                       |
| ------------------------------------------------------- | -------------------------------------------------- |
| `bun check`                                             | TypeScript type check (the `typecheck` script).    |
| `bun run lint`                                          | oxlint with `--deny-warnings`. Target: 0 problems. |
| `bun test`                                              | Unit tests in `src`, `scripts`, and `npm`.         |
| `bun run fmt`                                           | Formats the code with `bun fmt`.                   |
| `bun run fmt:check`                                     | Checks the formatting without changing files.      |
| `cargo fmt --all -- --check`                            | Rust formatting (run in `crates`).                 |
| `cargo clippy --workspace --all-targets -- -D warnings` | Rust lints.                                        |
| `cargo test --workspace --no-fail-fast`                 | Rust unit, router, and integration tests.          |

The format options are in `bunfig.toml`: line width 120, 2-space indent, no semicolons, single quotes, trailing commas everywhere, and parentheses around arrow function parameters.

Guardrails:

- **Lint must show 0 problems**: `bun run lint`.
- **No comments that turn off checks.** `scripts/guardrails.test.ts` scans `src` and `scripts`. It fails on a comment that disables a check: `eslint-disable`, `oxlint-disable`, `@ts-ignore`, `@ts-expect-error`, `@ts-nocheck` or `biome-ignore`. Fix the code instead.
- **No lint switches or leftovers in Rust.** The same test scans `crates/*/src` and `crates/*/tests` for `#[allow(`, `todo!` and `dbg!`. Use `#[expect(..., reason = "...")]` for a lint that must stay off.
- **No unknown commands.** The same test looks for `bun run <script>` in the docs, the workflows, the `Dockerfile` and the code. It fails when `package.json` has no such script.
- **No silent exclusions.** Formatting exclusions live only in `bunfig.toml`.
- **Tests need no database.** The JavaScript tests cover the UI, the client transport and the launcher; the Rust live suites are gated by `POWVIEW_TEST_DATABASE_URL` and use a disposable fixture. Never send truly dangerous SQL to a database: use `where false`, a temporary table, or an update that changes nothing.
- **Access layer changes**: the contract in [access-spec.md](access-spec.md) must match the code. Update it in the same change.

## Tests

The Rust tests that need PostgreSQL read the variables below. Without the database URL every such test returns early, so `cargo test` passes without a database or Docker. The commands are in [rust.md](rust.md#check-and-test).

| Variable                                                                     | Read by                                                                                         | Meaning                                                                                                                                                                                        |
| ---------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `POWVIEW_TEST_DATABASE_URL`                                                  | the PostgreSQL tests in `powview-core/tests` and `powview-server/tests`                         | URL of a throwaway PostgreSQL server with `pg_stat_statements` preloaded. The tests expect the superuser `demo` and the database `shop`, as in CI: `postgres://demo:demo@127.0.0.1:5432/shop`. |
| `POWVIEW_TEST_PG_BIN`                                                        | the tests that run `pg_dump`, `psql` and `pg_restore`, for example `powview-core/tests/jobs.rs` | Folder with `pg_dump`, `psql` and `pg_restore` 19. Without it those tests skip.                                                                                                                |
| `POWVIEW_TEST_SSH_ADDR`, `POWVIEW_TEST_SSH_HOST_KEY`, `POWVIEW_TEST_SSH_KEY` | `powview-core/tests/openssh.rs`                                                                 | The OpenSSH server of the fixture, its host key fingerprint and the client key. The fixture script prints them.                                                                                |

The SSH and TLS fixture is in `powview-core/tests/fixtures/ssh/`: a `Dockerfile` and `compose.yaml` for an OpenSSH server and a PostgreSQL server with TLS. Its `start.sh` starts both servers, copies the files the test needs into a folder, and prints the variables above. It also prints `SSL_CERT_FILE`, which makes the test trust the certificate authority of the fixture in place of the system's. Run it from `crates/`:

```bash
env $(powview-core/tests/fixtures/ssh/start.sh /tmp/powview-ssh) cargo test -p powview-core --test openssh
docker compose -p powview-ssh down --volumes
```

To debug a binary, build it with `cargo build --profile debugging`. That profile, in `crates/Cargo.toml`, keeps full debug information.

## React Compiler

- The React Compiler runs through `reactCompilerPreset` (`babel-plugin-react-compiler`) in `vite.config.ts`, with `panicThreshold: 'all_errors'`. A component the compiler rejects fails the build. It is never left out of memoization without a warning.
- `@babel/core` stays on version 7.x (currently `^7.29`). `babel-plugin-react-compiler` 1.0 is built on Babel 7 types. With Babel 8 it rejects valid code, for example default values in destructuring. Do not upgrade `@babel/core` to 8 until the plugin supports it.
- A known compiler limit: `import()` inside a component cannot be compiled. That is why `sql-formatter` is loaded through a separate function in `sql-workspace.tsx`.

## Project structure

```
src/
  api/              the browser transport (client.ts) and one thin wrapper per REST route
  components/
    ui/             coss ui components (installed with the shadcn CLI, see components.json)
    ui-extra/       extra components built on top of coss ui
    app/            app shell: sidebar, command palette, connection, backup, restore, AI access dialogs
    grid/           data grid (virtualized, editable)
    table/          Data and Structure tabs, filters, row drawer, pending changes, CSV import
    sql/            SQL editor (CodeMirror) and result panel
    diagram/        relations diagram (ER)
  hooks/            React hooks (for example use-hotkey for shortcuts)
  lib/              shared types, SQL helpers, React Query queries, small stores, export, dialog logic
  routes/           file-based routing with TanStack Router (the UI only)
  main.tsx          browser entry: creates the query client and the router
  routeTree.gen.ts  route tree generated from routes/ by the TanStack Router plugin (committed)
demo/               docker compose file and sample data (init/01-04 SQL)
npm/                npm launcher (bin and lib) and its tests
scripts/            precompress.ts, pack-npm.ts, guardrails.test.ts, precompress.test.ts
crates/
  powview-core/     domain library, one folder per area:
    auth/           accounts, sessions, API tokens, access rules, audit log
    connections/    saved connections, secrets, pools, SSH tunnels
    query/          SQL execution, grid reads and edits, EXPLAIN, literals
    admin/          introspection, databases, roles, privileges, health, activity
    transfer/       pg_dump/psql jobs, export, restore, CSV import
    saved/          saved queries and views
  powview-server/   binary `powview`: main.rs dispatches to serve.rs (HTTP server) or cli/;
                    http/ is the shared HTTP layer, routes/ one module per route group
dist/               build output (spa)
.github/workflows/  image, binaries, and npm publishing
```

`lib/create-store.ts` is a small store built on `useSyncExternalStore`; its `persist` saves the state to localStorage. The SQL tabs and display settings use it.

## Tech stack

- **App**: TanStack Router and TanStack Query, with React 19 and Vite 8.
- **UI**: coss ui (built on Base UI, `@base-ui/react`), Tailwind CSS v4, and lucide icons.
- **SQL editor**: CodeMirror 6 and `sql-formatter`.
- **Database**: a PostgreSQL layer of its own on `postgres-protocol`, `postgres-types`, `rustls` and `deadpool`, and russh for SSH tunnels, all in Rust. See [architecture.md](architecture.md#postgresql-protocol-and-driver).
- **Server and CLI**: Rust 2024 edition, Tokio, Axum, and rustls. One binary with the SPA embedded.
- **Client tooling**: Bun (runtime, tests, formatting, and `check`), oxlint for linting, and Babel with the React Compiler.

## Next steps

- Persistent SQL sessions (transactions that last across runs)
- MySQL and SQLite support
