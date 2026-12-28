# Build, size and performance

Measurements of the pow/view binary, its packages and its speed, taken on
2026-12-28 with version 0.1.11.

## Environment

| Item       | Value                                                    |
| ---------- | -------------------------------------------------------- |
| CPU        | Intel Core Ultra 5 125H, 9 logical CPUs visible to WSL 2 |
| RAM        | 7.8 GiB                                                  |
| OS         | Linux 5.15.167.4-microsoft-standard-WSL2 (x86-64)        |
| Rust       | 1.101.0, edition 2024, `rust-version` 1.94               |
| Bun        | 1.5.0 for the client build                               |
| Docker     | 29.8.0                                                   |
| PostgreSQL | 17.12, the `postgres:17-alpine` image                    |

The machine is shared. Sizes are stable. Times change with the load, by about a
third between two runs.

## Artifacts

| Artifact              | Value                                                                        |
| --------------------- | ---------------------------------------------------------------------------- |
| Release binary        | **23,726,576 B** (22.6 MiB), Linux x86-64, runs with glibc 2.28 or newer     |
| Docker image          | **97.0 MB** on disk, 23.1 MB to download                                     |
| npm package           | **48,024 B** in 6 files (16.0 kB packed). The first run downloads the binary |
| Memory of a container | 4.1 MiB after the start (`docker stats`)                                     |
| `Cargo.lock` packages | 378                                                                          |
| npm dependencies      | 19 at run time, 14 for development                                           |
| TypeScript in `src/`  | 44,582 lines in 253 files, tests included                                    |
| Rust in `crates/`     | 96,704 lines in 274 files, 36,003 of them in `tests/`                        |
| Tests                 | 939 Bun, 1,269 Rust                                                          |

The binary holds the server, the CLI and the client with its `.br` and `.gz`
copies. The Docker image adds the PostgreSQL 19 client programs to
`gcr.io/distroless/cc-debian13`. The npm package is only a launcher.

The release profile is `lto = "fat"`, `codegen-units = 1`, `strip = "symbols"`.
It makes the build slow and the result small and fast. With 6 jobs the two
crates of pow/view take 3.5 minutes when the dependencies are already built. The
whole Docker image takes 10 minutes without a cache and with 4 jobs.

## Start and memory

| Measurement                                    | Value      |
| ---------------------------------------------- | ---------- |
| From the start to the first answer             | **4.9 ms** |
| Memory 1.5 s after the start                   | **10 MiB** |
| Memory after all requests and exports of a run | 25 MiB     |
| `powview status` against a running server      | 4.2 ms     |

## One request at a time

The database is on the same machine. Times are in milliseconds, for the whole
answer. The last column is the processor time that the server itself uses. The
rest is PostgreSQL and the client.

| Request                          | Median | 95th percentile | Server |
| -------------------------------- | ------ | --------------- | ------ |
| `GET /api/auth/state`            | 0.11   | 0.24            | 0.05   |
| `GET /`                          | 0.12   | 0.30            | 0.06   |
| Grid page, 100 rows              | 2.49   | 5.07            | 0.71   |
| Row count of the grid            | 1.81   | 2.88            | 0.50   |
| `POST /api/v1/query`, 1 row      | 0.85   | 1.54            | 0.55   |
| `POST /api/v1/query`, 100 rows   | 1.01   | 1.49            | 0.63   |
| `POST /api/v1/query`, 1,000 rows | 3.20   | 4.48            | 2.22   |
| Table list, 62 tables            | 3.15   | 3.93            | 0.45   |

## A database that is far away

With 20 ms between pow/view and PostgreSQL, the number of times that pow/view
waits for the database decides the time.

| Request                              | Median | Messages to PostgreSQL | Before the answer |
| ------------------------------------ | ------ | ---------------------- | ----------------- |
| Table list                           | 24 ms  | 1                      | 1                 |
| `POST /api/v1/query`                 | 22 ms  | 2                      | 1                 |
| Grid page                            | 45 ms  | 2                      | 2                 |
| Grid page with a `WHERE` of your own | 44 ms  | 3                      | 2                 |
| Row count                            | 44 ms  | 3                      | 2                 |

The last message of a query and of a row count ends the transaction and resets
the connection. It goes out while the answer is already on its way.
`powview-core/tests/round_trips.rs` pins the number of answers for these
requests.

## Many requests at a time

16 connections that stay open, for 3 seconds. Every answer was a 200.

| Request                        | Requests per second |
| ------------------------------ | ------------------- |
| `GET /api/auth/state`          | 51,454              |
| `GET /`                        | 54,011              |
| `POST /api/v1/query`, 100 rows | 4,233               |

PostgreSQL limits the last row, so it depends on the database.

## Export of 300,000 rows

| Format              | Time   | Size    |
| ------------------- | ------ | ------- |
| CSV, not compressed | 337 ms | 35.5 MB |
| CSV, gzip           | 444 ms | 4.6 MB  |
| JSON, gzip          | 626 ms | 5.3 MB  |
| NDJSON, gzip        | 594 ms | 5.3 MB  |

The rows go to the client while they are read, so the memory of the server does
not grow with the table.

## How these were measured

- The binary is built like the one of a release: `cargo build --release
--locked -p powview-server` in the `quay.io/pypa/manylinux_2_28_x86_64`
  container, with the client of `bun run build:client`.
- The database is a new `postgres:17-alpine` container with
  `shared_preload_libraries=pg_stat_statements`. It has `perf_orders` (5,000
  rows, 5 columns), `events` (300,000 rows, 8 columns, one of them `jsonb`) and
  60 small tables, followed by `VACUUM ANALYZE`.
- One request at a time: 20 requests to warm up and 200 that are measured (10
  and 120 for the table list, 160 for 1,000 rows), on a connection that stays
  open. The processor time comes from `/proc/<pid>/task/*/schedstat`.
- The far database is the same one behind a proxy that holds every message back
  for 10 ms in each direction and counts the messages. 12 requests each.
- The throughput comes from `oha` 1.17.0: `oha -z 3s -c 16`.
- The exports are the median of 3, read to the end through
  `GET /api/export/table`.
- Start and memory: 5 starts with a data folder that already has an account,
  each timed until `GET /api/auth/state` answers. The memory is `VmRSS` of
  `/proc/<pid>/status`.
- The size of the image comes from `docker images`, and the download is the sum of
  its layers with the compression of a release (zstd). The image was started and
  used for a query, a backup and a restore.
