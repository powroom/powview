# Development

For contributors: how to run pow/view from source, build and release it, check the code, and find your way around the project. For what pow/view does for users, see the [README](../README.md). The access layer's internal contract is in [access-spec.md](access-spec.md).

## Prerequisites

- [Rust](https://rustup.rs) 1.94 or newer (the workspace's `rust-version`) for the server and the CLI.
- [Bun](https://bun.sh) 1.4.4 for the web client, the reference server, and the JavaScript tests.
- A PostgreSQL database you can reach, or Docker for the demo database.
- For backup and restore from source, the PostgreSQL 18 client tools (`psql`, `pg_dump`, `pg_restore`), or point `POWVIEW_PG_DUMP` and `POWVIEW_PG_BIN` to binaries you already have. See [Backup and restore](backup-restore.md).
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

`bun install` runs a `postinstall` script that deletes the native builds of `ssh2` and `cpu-features`. pow/view does not use them. It uses the pure JavaScript code path instead.

## Windows

Development does not run in a native Windows shell:

- The `postinstall` script uses `rm -rf`, which `cmd.exe` and PowerShell do not have. Without it, the native builds stay and the Vite dependency optimizer fails on `cpu-features`.
- `bun run dev` starts Vite through Bun. The reference server uses Bun APIs such as `Bun.file` and `Bun.password`; the Rust server does not. Native Node/npm cannot run the Vite dev setup.

Run it inside a WSL 2 distribution instead:

- Install Bun in the distribution, then run `bun install` and `bun run dev` in a terminal there. See [bun.sh](https://bun.sh) for the install command.
- Make sure PostgreSQL from the Windows side accepts connections from WSL, or run the demo database inside WSL.
- Open http://localhost:5173 in your Windows browser. WSL forwards localhost to Windows, so the address works there too.

## Demo database

```bash
bun run demo:db      # PostgreSQL 17 with sample data on port 55432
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

- `bun run build:client` builds the plain Vite SPA into `dist/spa` (no TanStack Start). `crates/powview-server/build.rs` embeds it at compile time.
- `cargo build --release -p powview-server` builds the shipped binary. It listens on `HOST` (default `127.0.0.1`) and `PORT` (default `3333`) when started with `serve`. All variables are in [Configuration](configuration.md#environment-variables).
- The TypeScript server remains the behaviour oracle: `bun run build` builds `server.ts` and the reference REST routes with `vite.reference.config.ts`, compresses assets, and builds the old CLI to `dist/cli/powview.js`; `bun run start` runs it. Neither is part of the shipped image or npm package.

## Docker image

The `Dockerfile` has four stages:

1. **Client** (`oven/bun:1.4.4-slim`, on `$BUILDPLATFORM`): installs dependencies with `bun install --frozen-lockfile` and runs `bun run build:client`. Its output is plain files, identical for every CPU.
2. **Rust build** (`rust:1.100-slim`, one run per target architecture): copies `crates/` and the client build, then runs `cargo build --release --locked -p powview-server`. The `ring`/`rustls` C code is the only reason the stage needs `gcc`.
3. **PostgreSQL client** (`debian:trixie-slim`): installs `postgresql-client-18` from the PostgreSQL repository, and checks the signing key by its fingerprint. Only `pg_dump`, `pg_restore`, and `psql`, with the libraries they need, are copied into the runtime image.
4. **Runtime** (`gcr.io/distroless/cc-debian13`): one binary at `/usr/local/bin/powview`, no JavaScript runtime, no shell and no package manager. The distroless Debian 13 userland matches the PostgreSQL 18 tools built in stage 3 and keeps the image at 91.6 MB (the `debian:trixie-slim` version was 183 MB). It runs as `1000:1000`, has a `/data` volume, and an exec-form healthcheck that runs `powview status --json` every 30 seconds.

Defaults set in the image: `HOST=0.0.0.0`, `PORT=3333`, `POWVIEW_DATA_DIR=/data`, `POWVIEW_INSTALL=docker`, and `POWVIEW_PG_DUMP=/usr/lib/postgresql/18/bin/pg_dump`. The entrypoint is `powview serve`; `docker exec powview powview conn list` uses the same binary as the CLI.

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

A multi-platform build cannot be loaded into the local image store. Add `--push` to push it to a registry, or build one platform with `--load`, for example `docker buildx build --platform linux/arm64 --load -t powview .`. Building arm64 on an x86 machine uses emulation. Docker Desktop has it built in. On Linux, the publish workflow installs it with `docker/setup-qemu-action`.

### Published image

`.github/workflows/publish-image.yml` runs the checks, builds amd64 and arm64, and pushes `ghcr.io/powroom/powview` when a version tag (`v*.*.*`) is pushed. A manual run from a branch (**Actions > Publish image > Run workflow**) pushes only a `sha-...` tag. The workflow does not check that the tag matches `package.json`, so keep them the same.

## npm package

The `powview` npm package is a small launcher (about 46 KB) that downloads the native Rust binary and runs it. No server code, `node_modules`, or Bun is shipped. For what users see, see [Install and update](install.md#run-with-npx).

- `scripts/pack-npm.ts` assembles `npm-package/` with only `bin/powview.mjs`, `lib/launcher.mjs`, README, LICENSE, NOTICE, and a generated `package.json` (no dependencies, no install scripts). `npm-package/` is in `.gitignore` and `.dockerignore`.
- `npm/lib/launcher.mjs` reads `POWVIEW_BINARY` first, then a cached binary at `~/.powview/bin/v<version>/<asset>`, then downloads from GitHub Releases and verifies the SHA-256 in `SHA256SUMS`. `POWVIEW_RELEASE_BASE` points at a mirror. `npm/launcher.test.ts` covers asset naming, caching, download/verify failure paths, and the `serve`/CLI argv without touching the network.
- `bun run build:npm` only packs the launcher; the version comes from `package.json`. `bun run pack:npm` does the same without any build.

Build and try the package locally. Nothing is installed globally:

```bash
bun run build:npm                                          # assemble npm-package/
npm pack ./npm-package --pack-destination ~/powview-test     # a tarball with exactly what users get
cd ~/powview-test && npx ./powview-0.1.0.tgz                   # run it the way users do
```

The launcher downloads the release named by the package version, so the tag and its binaries must exist first. For a local binary, set `POWVIEW_BINARY=/path/to/crates/target/release/powview`; for a local release fixture, set `POWVIEW_RELEASE_BASE`.

Publishing:

- Releases are published by `.github/workflows/publish-npm.yml` when a version tag is pushed. It uses npm trusted publishing: no npm token is stored in GitHub, and the package gets a provenance statement.
- Trusted publishing is set up once on npmjs.com: package `powview`, Settings, Trusted publishing, GitHub Actions, with organization `powroom`, repository `powview`, and workflow `publish-npm.yml`. npm drops the setting when it is not used for a successful publish within 2 days, so add it on the day of a release.
- The very first version has to be published by hand, because trusted publishing can only be set up for a package that exists: `npm login`, then `bun run build:npm` and `npm publish ./npm-package --access public`.
- The workflow skips a version that is already on npm, so pushing the tag for a version published by hand still builds the image and the GitHub Release.

## Release a new version

1. Set `version` in `package.json` to the new number, for example `0.1.1`, and commit the change.
2. Run the checks: `bun check`, `bun run lint`, `bun test`, `bun fmt --check`, and the Rust gates in [rust.md](rust.md#check-and-test).
3. Create the tag and push it: `git tag v0.1.1`, then `git push origin v0.1.1`.

Three workflows run on the tag: `publish-image.yml` checks the code and builds the native amd64/arm64 images, `release-binaries.yml` builds the five platform binaries plus `SHA256SUMS` (it refuses a tag that does not match `package.json`), and `publish-npm.yml` publishes the launcher. If a check fails, nothing is published. The image is tagged `0.1.1`, `0.1`, and `latest`; every build also gets a `sha-...` tag. Publish the release binaries before announcing the version: the launcher downloads them on first run.

The publish image workflow then creates the GitHub Release for the tag, titled `pow/view 0.1.1`, with notes generated from the merged pull requests and commits. If that release already exists, the job leaves it as it is. pow/view reads this release to show its update notice.

Replace the generated notes with written ones, and put `Closes #123` in them for every issue the release solves:

```bash
gh release edit v0.1.11 --notes-file notes.md
```

Saving the notes triggers `.github/workflows/close-released-issues.yml`. It comments on each of those issues as `github-actions[bot]` and closes it as completed, so do not close them by hand. The hidden marker in the comment means a later edit does not post the same comment twice. The comments come from GitHub Actions; to use a named bot with its own avatar, create a GitHub App for the `powroom` organization, install it on this repository, and use an app token from `actions/create-github-app-token` in that workflow instead of `github.token`.

To test the update notice without a real release, run a small local server that answers with release JSON (`tag_name`, `html_url`, `published_at`, `body`), and start pow/view with `POWVIEW_UPDATE_URL` set to that address. This variable is for local testing only. The build version comes from `package.json`, so the notice only appears when the test release has a higher version.

After the first release only, make the package public. On GitHub, open **Packages > powview > Package settings** and set the visibility to **Public**. New packages are private, so nobody can pull them until you do this.

## Checks and guardrails

| Command             | What it does                                       |
| ------------------- | -------------------------------------------------- |
| `bun check`         | TypeScript type check (the `typecheck` script).    |
| `bun run lint`      | oxlint with `--deny-warnings`. Target: 0 problems. |
| `bun test`          | Unit tests in `src`, `cli`, `scripts`, and `npm`.  |
| `bun run fmt`       | Formats the code with `bun fmt`.                   |
| `bun run fmt:check` | Checks the formatting without changing files.      |
| `cargo fmt --all -- --check` | Rust formatting (run in `crates`).       |
| `cargo clippy --workspace --all-targets -- -D warnings` | Rust lints. |
| `cargo test --workspace --no-fail-fast` | Rust unit, router, and integration tests. |

The format options are in `bunfig.toml`: line width 120, 2-space indent, no semicolons, single quotes, trailing commas everywhere, and parentheses around arrow function parameters.

Guardrails:

- **Lint must show 0 problems**: `bun run lint`.
- **No comments that turn off checks.** `scripts/guardrails.test.ts` scans `src`, `cli`, `scripts`, and `server.ts`. It fails on a comment that disables a check, such as ts-ignore, ts-expect-error, ts-nocheck, or a lint or Biome disable comment. Fix the code instead.
- **No silent exclusions.** Formatting exclusions live only in `bunfig.toml`.
- **Tests need no database.** They use fake clients and a fake `pg_dump` (see `src/server/cursor.test.ts` for an example). Do not add tests that connect to a real database. If a test must check that dangerous SQL is refused, never send truly dangerous SQL to a database. Use `where false`, a temporary table, or an update that changes nothing.
- **Access layer changes**: the contract in [access-spec.md](access-spec.md) must match the code. Update it in the same change.

## React Compiler

- The React Compiler runs through `reactCompilerPreset` (`babel-plugin-react-compiler`) in `vite.config.ts`, with `panicThreshold: 'all_errors'`. A component the compiler rejects fails the build. It is never left out of memoization without a warning.
- `@babel/core` stays on version 7.x (currently `^7.29`). `babel-plugin-react-compiler` 1.0 is built on Babel 7 types. With Babel 8 it rejects valid code, for example default values in destructuring. Do not upgrade `@babel/core` to 8 until the plugin supports it.
- A known compiler limit: `import()` inside a component cannot be compiled. That is why `sql-formatter` is loaded through a separate function in `sql-workspace.tsx`.

## Project structure

```
src/
  api/              the browser transport (client.ts) and one thin wrapper per REST route
  server/           server-only code: connection pool, catalog, data, SQL execution, export,
                    import, dump, restore, auth, access rules, audit log, SSH tunnels
    http/           REST handlers (/api/v1), MCP, and the auth endpoints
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
  routes/           file-based routing with TanStack Router (including /mcp and /api/*)
  start.ts          the reference server config (client rendering); the browser app has its own entry in main.tsx
cli/                reference CLI (powview.ts), built to dist/cli/powview.js for the oracle
demo/               docker compose file and sample data (init/01-03 SQL)
npm/                npm launcher (bin and lib) and its tests
scripts/            precompress.ts, pack-npm.ts, guardrails.test.ts
server.ts           reference server (Bun), kept as the behaviour oracle
crates/             the Rust workspace: powview-core and powview-server (shipped)
dist/               build output (client, reference server, old CLI)
.github/workflows/  image, binaries, and npm publishing
```

`lib/create-store.ts` is a small store built on `useSyncExternalStore`, with a `persist` middleware that saves to localStorage. The SQL tabs and display settings use it.

## Tech stack

- **App**: TanStack Start, TanStack Router, and TanStack Query, with React 19 and Vite 8.
- **UI**: coss ui (built on Base UI, `@base-ui/react`), Tailwind CSS v4, and lucide icons.
- **SQL editor**: CodeMirror 6 and `sql-formatter`.
- **Database**: node-postgres (`pg`), and `ssh2` for SSH tunnels.
- **Server and CLI**: Rust 2024 edition, Tokio, Axum, sqlx, and rustls. One binary with the SPA embedded.
- **Reference and client tooling**: Bun (runtime, tests, formatting, and `check`), oxlint for linting, and Babel with the React Compiler.

## Next steps

- Persistent SQL sessions (transactions that last across runs)
- An EXPLAIN visualizer
- MySQL and SQLite support
