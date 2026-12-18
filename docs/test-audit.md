# Test audit

Goal: delete tests that cannot name a specific bug they prevent. The audit
covered every test in the tree: 681 Bun tests in 26 files and 754 passing
Rust tests (plus 18 ignored) before the cleanup.

## Finding

The usual low-value targets are absent:

- no snapshot tests (`toMatchSnapshot`, inline snapshots, file snapshots);
- no "renders without crashing" tests, no DOM render tests, no class-name or
  copy selectors;
- no `toHaveBeenCalled` / mock-call assertions, no module mocks or spies;
- no over-mocked integration paths.

The suite is behaviour-driven: SQL text, plan parsing, CSV/URL/DDL edge cases,
route status/body bytes, checksum/download failure paths, and live PostgreSQL
fixtures. The only low-value tests were an exact duplicate, label/copy checks,
and one trivial wrapper.

## Removed

| Test                                                                                         | File                              | Why                                                                                                                |
| -------------------------------------------------------------------------------------------- | --------------------------------- | ------------------------------------------------------------------------------------------------------------------ |
| `dropDatabaseSql, with and without force` (second copy)                                      | `src/lib/ddl.test.ts`             | Exact duplicate of the preceding test: same function, same three assertions.                                       |
| `the job title names the kind and the database`                                              | `src/lib/jobs.test.ts`            | Copy check: only asserts the UI label text.                                                                        |
| `the format names are the same words the dialogs use`                                        | `src/lib/jobs.test.ts`            | Copy check: only asserts display words.                                                                            |
| `help lists the start options, mentions the native binary, and points to the admin commands` | `npm/launcher.test.ts`            | Copy check on help text; parsing of the flags is covered by the argv tests.                                        |
| `the PostgreSQL notice names the missing tools and the install steps`                        | `npm/launcher.test.ts`            | Copy check on a notice; `missingPgTools` behaviour is covered by the PATH tests.                                   |
| `the notice names the newer version, the current one, and the command`                       | `npm/launcher.test.ts`            | Copy check on the update text; the comparison logic stays covered by `no notice for the same or an older version`. |
| `isVersion` describe block                                                                   | `src/lib/version.test.ts`         | Trivial one-line wrapper around the regex already exercised by the parse/compare tests.                            |
| `formats_use_the_dialog_words`                                                               | `crates/powview-core/src/jobs.rs` | Copy check on UI labels.                                                                                           |

## Remaining suites and the bug they catch

Within each suite every test name is the specific failure it prevents; the
examples in the third column are actual test names.

| Suite                                            | Bug it catches                                                                                                                                                                             |
| ------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `src/lib/ddl.test.ts`                            | Invalid or destructive DDL for databases, roles, schemas and privileges; wrong version gating (e.g. `version gating: a 14 server drops STRATEGY, ICU and OID`).                            |
| `src/lib/explain.test.ts`                        | Wrong plan tree, cost shares, slow-step warning, index suggestion, or EXPLAIN statement acceptance.                                                                                        |
| `npm/launcher.test.ts`                           | Wrong release asset/URL, checksum bypass, cache reuse, platform detection, or CLI argv mapping.                                                                                            |
| `src/components/table/pending.test.ts`           | Wrong row identity or change set, e.g. emitting an UPDATE for a row already marked deleted.                                                                                                |
| `src/lib/sql.test.ts`                            | Splitting SQL inside a string, comment or dollar quote, which would execute a fragment.                                                                                                    |
| `src/lib/connection-url.test.ts`                 | Special-character passwords, IPv6, SSL mode or percent-encoding parsed wrong.                                                                                                              |
| `src/lib/virtual-range.test.ts`                  | Missing or duplicated visible rows, wrong overscan, or scroll clamping.                                                                                                                    |
| `src/lib/csv.test.ts`                            | Quotes, CRLF, BOM or chunk boundaries parsed wrong, corrupting imports.                                                                                                                    |
| `src/lib/diagram-layout.test.ts`                 | Overlapping cards, wrong ranks, anchors, saved positions or bounds.                                                                                                                        |
| `src/lib/saved-views.test.ts`                    | Wrong equality/normalisation, dropped hidden columns or filters.                                                                                                                           |
| `src/lib/create-store.test.ts`                   | Stale state, missed listeners, broken persistence or hydration.                                                                                                                            |
| `src/components/ui-extra/split-pane.test.ts`     | Pane sizes outside their limits or keyboard resizing past the bounds.                                                                                                                      |
| `src/lib/compression.test.ts`                    | Wrong `Content-Encoding`/`Vary`, q-value handling, or compression floor.                                                                                                                   |
| `src/lib/diagram-edges.test.ts`                  | Wrong FK edge endpoints, side choice, loops or markers.                                                                                                                                    |
| `src/components/grid/stable-rows.test.ts`        | Row identity churn, stale cells or lost validation after an edit.                                                                                                                          |
| `src/lib/sql-safety.test.ts`                     | A destructive statement classified as read-only, e.g. `a lone CR ends the comment, so the DELETE after it is seen`.                                                                        |
| `src/lib/ssh.test.ts`                            | Invalid tunnel config, key text or host-key fingerprint accepted.                                                                                                                          |
| `src/lib/release-notes.test.ts`                  | Unsafe links, broken formatting, or unclosed markers.                                                                                                                                      |
| `src/lib/validate.test.ts`                       | Invalid integers, ranges, dates, arrays or local-time hints accepted.                                                                                                                      |
| `src/lib/production-guard.test.ts`               | A second confirmation overwrites the pending one, bypassing a destructive-action guard.                                                                                                    |
| `src/lib/version.test.ts`                        | Wrong prerelease/build comparison, or a false update notice.                                                                                                                               |
| `src/lib/table-search.test.ts`                   | URL sort/filter/page parameters dropped or overwritten.                                                                                                                                    |
| `src/lib/jobs.test.ts`                           | Wrong job status/duration, or a job id that can escape the jobs folder.                                                                                                                    |
| `src/lib/time.test.ts`                           | Wrong timezone parsing, round-trip or fraction display.                                                                                                                                    |
| `src/lib/export.test.ts`                         | Clipboard fallback broken when `execCommand` fails or throws.                                                                                                                              |
| `scripts/guardrails.test.ts`                     | A lint/type suppression comment slipping into the tree.                                                                                                                                    |
| `powview-core` unit tests (465)                  | Store/encryption, auth/tokens/access, pool/timeouts, introspection, SQL execution/cancel, apply, dump/restore, jobs, export/import, db/role admin, saved queries/views, literals, cursors. |
| `powview-server` unit tests (90)                 | Auth store, principal/credential rules, body/query/cookie parsing, error mapping, CLI parser parity, embedded assets.                                                                      |
| `powview-core/tests/postgres_protocol` (5)       | PostgreSQL protocol and binary/text value handling.                                                                                                                                        |
| `powview-core/tests/data_grid` (15)              | Grid paging, filters, counts and cursor behaviour.                                                                                                                                         |
| `powview-core/tests/grid` (9)                    | Cursor and page-size edge cases.                                                                                                                                                           |
| `powview-core/tests/execute` (21)                | SQL execution, cancellation, transactions and read-only rules.                                                                                                                             |
| `powview-core/tests/db_admin` (8)                | Database admin DDL and version gates.                                                                                                                                                      |
| `powview-core/tests/roles` (5)                   | Role admin, privileges and SCRAM.                                                                                                                                                          |
| `powview-core/tests/agent_export` (18)           | Agent query access, table export and access rules.                                                                                                                                         |
| `powview-core/tests/dump_restore` (7)            | Dump/restore round trips, formats and gzip members.                                                                                                                                        |
| `powview-core/tests/jobs` (19)                   | Job lifecycle, persistence and kill-on-stop.                                                                                                                                               |
| `powview-server/tests/http` (21)                 | Host/origin/content-type/body limits, auth gate, static assets and error bodies.                                                                                                           |
| `powview-server/tests/routes_account` (20)       | Session/connection/token/activity/audit routes and exact reference bytes.                                                                                                                  |
| `powview-server/tests/routes_admin` (12)         | Saved/database/role/explorer route validation and method routing.                                                                                                                          |
| `powview-server/tests/routes_data` (3)           | Grid, apply, EXPLAIN, CSV import and compression routes.                                                                                                                                   |
| `powview-server/tests/routes_browser_auth` (2)   | Shared browser gate and exact validation messages.                                                                                                                                         |
| `powview-server/tests/routes_update_failure` (1) | Update check failure leaves the previous cache.                                                                                                                                            |
| `powview-server/tests/v1_api` (11)               | Token API scope, connection restrictions, query/audit and 401/403 shapes.                                                                                                                  |
| `powview-server/tests/jobs_http` (10)            | Job download/range/cancel/dismiss and upload failure paths.                                                                                                                                |
| `powview-server/tests/mcp` (6)                   | MCP tool arguments, auth, and schema fixtures.                                                                                                                                             |
| Remaining fixture-gated suites (18 ignored)      | SSH, TLS PostgreSQL, argon2 and spike fixtures; each module comment names its fixture.                                                                                                     |

## Counts and runtime

|              | Before            | After                           |
| ------------ | ----------------- | ------------------------------- |
| Bun tests    | 681               | **674**                         |
| Bun runtime  | 4.41 s            | **4.28 s** (warm repeat 2.56 s) |
| Rust tests   | 754 (+18 ignored) | **753 (+18 ignored)**           |
| Rust runtime | 214.79 s          | **141.32 s**                    |

The Rust elapsed time is dominated by integration fixtures and varies with
host cache/load; deleting one copy test cannot explain the drop. The meaningful
number is that 753 Rust and 674 Bun tests remain, all behaviour tests.

## Why not delete more

Deleting more would remove tests whose names are specific failure statements,
for example `a semicolon inside '' stays in the statement` or `a write is
refused by a partial write`. That is coverage, not duplication; removing it
would make the "no functions lost" guarantee weaker, not the code faster. The
only way to cut the remaining test volume by half is to stop testing half the
behaviour.
