# Install and update

How to run pow/view with npx or Docker, where your data is kept, and how to update. For settings, see [Configuration](configuration.md). To build from source, see [Development](development.md).

## Run with npx

You need [Node.js](https://nodejs.org) 18 or newer (or [Bun](https://bun.sh)) to run the launcher. The app itself is a native binary.

```bash
npx powview
```

Other package managers run the same package:

| Package manager | Command            |
| --------------- | ------------------ |
| Bun             | `bunx powview`     |
| pnpm            | `pnpm dlx powview` |
| Yarn 2 or newer | `yarn dlx powview` |

- The first run downloads the binary for your platform from GitHub Releases and verifies its SHA-256 against the release's `SHA256SUMS`. It is cached in `~/.powview/bin/v<version>`, so later starts are instant. Nothing else on your computer changes; there is no install script and no Bun requirement.
- Supported platforms: Linux x64/arm64 with glibc 2.28 or newer (Debian 10, Ubuntu 20.04, RHEL 8 and later), macOS x64/arm64, and Windows x64. On another platform, such as Alpine Linux, use [Docker](#run-with-docker), build from source (see [Development](development.md)) or set `POWVIEW_BINARY` to a binary you built.
- No network? Point `POWVIEW_BINARY` at an existing `powview` binary. To use a mirror, set `POWVIEW_RELEASE_BASE` to the base URL that holds `v<version>/<asset>` and `v<version>/SHA256SUMS`.
- Behind a proxy, set `HTTPS_PROXY` and also `NODE_USE_ENV_PROXY=1`, which Node.js 22.21 or later, or 24.5 or later, reads. Without it, the launcher's download and update check ignore `HTTPS_PROXY`.
- Your connections, account, tokens, logs, and the files of running backups and restores are kept in `~/.powview`. Change the folder with `--data-dir <path>` or `POWVIEW_DATA_DIR`.
- Options: `--port <n>`, `--host <address>`, `--data-dir <path>`, `--no-open` (do not open the browser). Run `powview --help` for the list.
- Other commands, such as `powview status` or `powview dump`, use the admin CLI in the same binary. Run `powview help` to see them.

### PostgreSQL client tools

Backups and restores need `pg_dump`, `pg_restore`, and `psql`. `pg_dump` must be at least as new as the server it dumps, so use the 19 tools, as the Docker image does. The npx launcher checks that the tools are present when it starts and prints a notice with the install steps if they are not. Everything else works without them. `powview` never installs them for you.

If they are installed somewhere else, set `POWVIEW_PG_DUMP` to the `pg_dump` path, and `POWVIEW_PG_BIN` to the folder that holds `psql` and `pg_restore`. The Docker image already includes all three.

## Run with Docker

You need [Docker](https://docs.docker.com/get-docker/).

```bash
docker run -d --name powview --restart unless-stopped -p 127.0.0.1:3333:3333 -v powview-data:/data \
  --add-host host.docker.internal:host-gateway ghcr.io/powroom/powview:latest
```

- The port is bound to `127.0.0.1`, so only this computer can reach pow/view.
- `--restart unless-stopped` starts pow/view again after a reboot or a Docker restart, unless you stopped it yourself with `docker stop powview`. Already running without it? Add it with `docker update --restart unless-stopped powview`.
- Your connections, account, tokens, and logs are saved in the `powview-data` volume. They stay after a restart.
- `--add-host` lets pow/view reach databases on your computer through `host.docker.internal`.
- The image is one native binary (server and CLI) plus the PostgreSQL 19 client tools; it does not include a JavaScript runtime. It works on amd64 and arm64, including Apple Silicon Macs.
- The image layers use zstd compression for a smaller download, so pulling it needs Docker 23 or newer (or Podman 4, containerd 1.5).

## Docker Compose

Download the example file and start it:

```bash
curl -o compose.yml https://raw.githubusercontent.com/powroom/powview/main/compose.example.yml
docker compose up -d
docker compose logs -f app   # show app logs (Ctrl+C to stop)
docker compose down          # stop (the data volume stays)
```

The file has commented examples for the admin password, connections created at first start, and a `powview.yaml` file.

## Pin a version

Use a version tag, such as `ghcr.io/powroom/powview:0.1.0`, instead of `latest`.

## Update

The server checks for a new release once a day. With npx, the check also runs each time pow/view starts. When one is out, a notice appears at the bottom of the sidebar. Click it to read the release notes and see the steps for your install. Settings > General shows your version too. To turn the check off, set `POWVIEW_UPDATE_CHECK=off` (see [Configuration](configuration.md#environment-variables)).

- **Docker:** pull the new image, then recreate the container. Your data stays in the volume:

  ```bash
  docker pull ghcr.io/powroom/powview:latest
  docker rm -f powview     # then run the docker run command above again
  ```

  With Compose, run `docker compose pull && docker compose up -d` instead.

- **npx:** stop pow/view (Ctrl+C), then run `npx powview@latest` to get the newest release. `bunx powview@latest` works too. Current versions of pnpm and Yarn skip a release in its first day, so `pnpm dlx powview@latest` and `yarn dlx powview@latest` still start the release before it on that day. Your data in `~/.powview` stays.
- **Source:** in your pow/view folder, run `git pull`, `bun install`, `bun run build:client`, then `cd crates && cargo build --release -p powview-server`, and restart the binary.
