# Build, size and performance

Current measurements for the Rust implementation. The TypeScript reference is
archived at tag `ts-oracle`; it is not part of the build. All numbers below are
from this machine unless a row says otherwise.

## Environment

| Item                | Value                                                    |
| ------------------- | -------------------------------------------------------- |
| CPU                 | Intel Core Ultra 5 125H, 9 logical CPUs visible to WSL 2 |
| RAM                 | 7.8 GiB                                                  |
| OS                  | Linux 5.15.167.4-microsoft-standard-WSL2 (x86-64)        |
| Rust                | 1.100.1, edition 2024, `rust-version` 1.94               |
| Bun                 | 1.4.4 (client build and JavaScript tests)                |
| Docker              | 29.8.0                                                   |
| PostgreSQL fixtures | 17.12 (local), 17-alpine (containers)                    |

The machine is shared. Sizes are stable; timings vary with load and page cache
and are reported as ranges where that matters.

## Artifacts

| Artifact                | Value                                                                         |
| ----------------------- | ----------------------------------------------------------------------------- |
| Release binary, shipped | **19,811,656 B** (18.9 MiB), one ELF                                          |
| Docker image            | **91.6 MB** (`gcr.io/distroless/cc-debian13` + PostgreSQL 18 client tools)    |
| npm package             | **46,365 B** in 6 files; first run downloads the binary                       |
| Minimum npm install     | **19.9 MB** (binary + launcher), versus 120.9 MB for the Bun runtime + `dist` |
| `Cargo.lock` packages   | **368**                                                                       |
| npm dependencies        | **19** runtime + **16** dev                                                   |
| TypeScript/TSX source   | **42,939 lines** in 215 files (React UI and browser client only)              |
| Rust source             | **83,230 lines** in 169 files                                                 |
| Tests                   | **674** Bun, **753** Rust (+18 ignored)                                       |

Release profile: `lto = "fat"`, `codegen-units = 1`, `strip = "symbols"`.
A cold release build takes about 5–6.5 minutes on this box; an incremental
build after a route change takes about 2–3 minutes. `cargo build --release
-p powview-server` produces the binary at `crates/target/release/powview`.

The binary contains the server, the CLI and the SPA (including the `.br`/`.gz`
copies). The Docker image adds the PostgreSQL 18 tools and runs as uid 1000
with a `/data` volume. The npm package is only a launcher.

## HTTP performance

Sequential requests on one keep-alive connection, 10 warm-ups then 200
measured; milliseconds. The reference values were measured before the
TypeScript tree was archived, on the same box, database and data folders.

| Endpoint                       | Rust p50  | Rust p95  | Reference p50 | Reference p95 |
| ------------------------------ | --------- | --------- | ------------- | ------------- |
| `GET /api/auth/state`          | 0.18–0.20 | 0.27–0.31 | 0.27          | 0.51–0.61     |
| `GET /` (SPA shell)            | 0.10–0.14 | 0.20–0.23 | 0.53–0.56     | 0.92–1.09     |
| Grid page, 100 rows            | 1.88      | 2.50      | 3.17          | 4.50          |
| `POST /api/v1/query`, 100 rows | 2.55      | 3.57      | 3.59          | 5.15          |
| List tables                    | 2.43      | 3.59      | 2.74          | 3.92          |

Throughput under load: `oha 1.17.0`, 8 seconds, 16 keep-alive connections,
same seeded `public.p10_perf_orders` table (5,000 rows) and byte-identical data
folders:

| Workload                       | Rust req/s      | Rust p95     | Reference req/s | Reference p95 |
| ------------------------------ | --------------- | ------------ | --------------- | ------------- |
| `GET /api/auth/state`          | **45,323**      | 0.59 ms      | 16,089          | 1.75 ms       |
| `GET /`                        | **43,878**      | 0.81 ms      | 3,717           | 7.40 ms       |
| `POST /api/v1/query`, 100 rows | **1,886–1,955** | 12.3–13.8 ms | 1,116–1,241     | 19.4–22.6 ms  |

All runs reported 0% failed requests. The database query is bound by
PostgreSQL; the second pass measured Rust 1,203 vs reference 1,189 req/s, so
treat that row as parity within noise rather than a fixed multiplier. The
static shell benefits from the embedded, precompressed asset table.

## Memory and startup

| Metric                                   | Rust         | Reference                      |
| ---------------------------------------- | ------------ | ------------------------------ |
| Idle RSS, 2.5 s after boot (median of 5) | **20.3 MiB** | 47.0–49.0 MiB                  |
| RSS after the 200-request runs           | 20–22 MiB    | 50–56 MiB                      |
| Spawn → first 200 (median of 5)          | **19.3 ms**  | 76–93 ms                       |
| `powview status` CLI, p50                | **6.6 ms**   | 21.9 ms (`bun cli/powview.ts`) |

Startup is spawn → first 200 on `/api/auth/state`, warm page cache. RSS is
`VmRSS` from `/proc`. The CLI comparison uses the same Rust server and local
key; the reference pays Bun's runtime boot on every invocation.

## Comparison summary

| Metric                           | Rust                            | Bun/TypeScript reference                 |
| -------------------------------- | ------------------------------- | ---------------------------------------- |
| Minimum deploy                   | **19.9 MB** (binary + launcher) | 120.9 MB (Bun 107.3 MB + `dist` 13.6 MB) |
| Docker image                     | **91.6 MB**                     | 157 MB                                   |
| Idle RSS                         | **20.3 MiB**                    | 47–49 MiB                                |
| Startup                          | **19.3 ms**                     | 76–93 ms                                 |
| Auth state p95                   | **0.27–0.31 ms**                | 0.51–0.61 ms                             |
| SPA shell p95                    | **0.20–0.23 ms**                | 0.92–1.09 ms                             |
| Query throughput, 16 connections | **1.9k req/s**                  | 1.1–1.2k req/s                           |

Not won: Rust source is larger (83,230 vs 42,939 lines of remaining TypeScript,
though the remaining TypeScript is only the UI/client); cold release builds
take minutes; macOS binaries are unsigned; the React UI is still TypeScript.

## How these were measured

- Database: a disposable `postgres:17-alpine` container with
  `shared_preload_libraries=pg_stat_statements`, seeded once with
  `public.p10_perf_orders` (5,000 deterministic rows) and `ANALYZE`d. The
  container and its table were removed afterwards; data folders were copies of
  one seed folder.
- Sequential: one keep-alive connection, 10 warm-up requests, 200 measured;
  the timer covers the request and the full body read.
- Throughput: `oha --no-tui -z 8s -c 16 --output-format json`; two passes per
  side where the table shows a range. The Rust server used `POWVIEW_DATA_DIR`
  and local-key auth; the reference used its own copy of the same folder.
- Startup/RSS: five boots, spawn → first successful `/api/auth/state`, then
  `VmRSS` at 2.5 s.
- Binary size: `stat -c %s crate/target/release/powview`; the shipped profile
  already strips symbols. Docker size: `docker images`.
- Deploy sizes: binary + launcher bytes; the reference is Bun (107,308,936 B)
  plus `dist` (13.6 MB). The 46,365 B npm package and the 91.6 MB image were
  built and smoke-tested (`/healthz`, SPA, `/api/v1` 401, CLI, SIGTERM).
