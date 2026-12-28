# Compatibility

What pow/view needs from PostgreSQL and its clients, and the three behaviors
that users and stored data depend on. Each contract is pinned by a test.

## PostgreSQL versions

pow/view talks to PostgreSQL through its own client layer
([architecture.md](architecture.md#postgresql-protocol-and-driver)). The server
version is read at sign-in (`server_version_num`). Only the features below
depend on it:

| Feature                                          | Needs                                                         | On an older server                                                                     | Where                        |
| ------------------------------------------------ | ------------------------------------------------------------- | -------------------------------------------------------------------------------------- | ---------------------------- |
| `EXPLAIN (GENERIC_PLAN)`                         | PostgreSQL 16                                                 | The generic plan is reported as unavailable, and the plan of the statement is not run. | `query/explain.rs`           |
| CREATE DATABASE: locale provider and its options | 15 for the options, 17 for the `builtin` provider             | The create is refused with a message that names the version.                           | `admin/databases.rs`         |
| CREATE DATABASE: ICU rules                       | 16                                                            | The create is refused with a message that names the version.                           | `admin/databases.rs`         |
| CREATE DATABASE: `PG_UNICODE_FAST` locale        | 18                                                            | The database is not created, and the message says so.                                  | `admin/databases.rs`         |
| Collation lists in the database form             | ICU locales from 15 (`colliculocale`), from 17 (`colllocale`) | Only libc collations are listed below 15.                                              | `admin/introspect/server.rs` |
| Restore of a dump with `transaction_timeout`     | 17                                                            | The setting is removed from the dump before it is restored on an older server.         | `transfer/restore.rs`        |

The client tools must be at least as new as the server. `pg_dump` 16 aborts
against a PostgreSQL 17 server (see [architecture.md](architecture.md#dump-and-restore-pg_dump-psql-pg_restore)).

CI runs the whole test suite on PostgreSQL 14, 15, 16, 17, 18 and 19, with the
PostgreSQL 19 client tools.

---

## A. argon2id password hashes

`auth.json` stores the admin password as an argon2id PHC string, such as:

```
$argon2id$v=19$m=65536,t=2,p=1$t3GfHUANar+gUnlFoqKedgcBrDSzUR4Rb8peKg+t2Mo$kwdjfiJflbp1SwY/B77emhXaPezryOtMOcFzc2rVdDE
$argon2id$v=19$m=65536,t=2,p=1$zAfuFG6MnSPlHlDhdPZU4hxeE0mTh3CbxdZ/R3K3NBQ$R4eSd+uTEPSt5y8+I7rbtLeM1AVsDdJlDghHCjt5Vco
$argon2id$v=19$m=19456,t=2,p=1$lMv4YSsb0B8HeqJGu672OlcEAsGMz+Z8t/0C+4WEeZE$srPjm/mzIqy9tvRwMvNeqb/bZT903i2AkxtcvlE8QYc
```

These three are fixed known-answer vectors in `argon2_phc.rs`: two with the
default parameters and one with explicit, smaller ones.

- **Verification** uses the RustCrypto `argon2` crate. It reads the cost
  parameters from the stored string, so hashes with other parameters (the third
  one) still verify.
- **Results:** a wrong password is `Ok(false)`. A malformed stored hash is an
  error, which is reported as an internal error rather than a failed sign-in.
- **New hashes** use `m=65536,t=2,p=1` (`auth/password.rs`), so every
  `auth.json` has the same shape whichever release wrote it.

The workspace builds `argon2` and `blake2` optimized even in dev profiles (see
`crates/Cargo.toml`), because these deliberately expensive checks dominate test
time otherwise.

---

## B. Lossless text values

Values in the SQL editor and the grid are shown exactly as PostgreSQL prints
them: `numeric` keeps every digit, `char(3)` keeps its padding, and arrays,
ranges, composites and custom types keep the server's quoting. The only
conversion is `bool` (OID 16), which becomes a JSON boolean.

### How values travel

- **Statements of the user** are sent with the extended protocol and asked for
  **text** results (`Connection::read`). PostgreSQL renders every type, including
  extension and custom types, so the program never converts a binary value.
- **The program's own queries** (counts, health checks, catalog reads) use
  typed parameters and typed decoding (`Connection::query`).
- **Values in grid filters** are text literals written by `query/literal.rs`
  (`quote_literal`, `escape_like`) into the statement that the page shows, so
  the statement reads like the SQL a person would write. Identifiers are always
  double-quoted (`quote_ident`).
- **Values in other statements** are parameters, with the type that the
  statement expects for each one.
- **Queries whose output columns are all `::text`** may stay parameterized,
  because text is the same in every format. Foreign-key reference lookups
  (`query/lookup.rs`) are an example.

A binary-to-text renderer would need an output function for every custom and
extension type, and a fallback that corrupts values silently. The text result
format avoids both.

### The fixture test

`pg_text.rs` creates fixture types from `fixtures/pg_text_setup.sql`. It then
runs `fixtures/pg_text_query.sql`, which selects 45 columns over 6 rows:

- every common built-in type, plus arrays, ranges, an enum, a domain and a
  composite;
- an all-NULL row;
- `±infinity`, `NaN`, BC dates and `24:00`;
- unicode, embedded newlines, and text that looks like `NULL` or `true`.

It compares the result cell by cell with `fixtures/pg_text_expected.json`, the
known output. The test sets `TIME ZONE 'UTC'` and `DateStyle 'ISO, MDY'` for its
session, so the output does not depend on the server's settings. Two more
details of the comparison:

- `money` also depends on the server's `lc_monetary`, so the expected file
  depends on the locale of the database that produced it.
- OIDs of the session's `pg_temp` types are compared as `null`, because they
  differ per session.

---

## C. SSH host-key pinning

Tunnels use russh's `direct-tcpip` channels (`connections/tunnel.rs`). The host
key is checked in `russh::client::Handler::check_server_key`, during key exchange
and before authentication. The fingerprint is
`public_key().fingerprint(HashAlg::Sha256)`, whose `Display` is `SHA256:` plus
unpadded base64. That is the format that `ssh-keygen -lf` prints and that a
saved connection holds. The hash is always SHA-256, whatever host-key algorithm
is negotiated.

When a pinned key differs, the callback rejects the connection and reports "The
SSH server's host key changed" with both fingerprints. On first use without a
pin, the observed fingerprint is saved to the connection. That also holds for a
connection of `powview.yaml`, until its SSH host or port changes.

Protected by [`powview-core/tests/ssh_tunnel.rs`](../crates/powview-core/tests/ssh_tunnel.rs),
which runs an SSH server inside the test, and by
[`powview-core/tests/openssh.rs`](../crates/powview-core/tests/openssh.rs), which
uses OpenSSH. The tests cover:

- password and key authentication;
- pinning, including a key that differs from the pinned one;
- remembering the first key seen;
- tunnel reuse, idle shutdown and close.

### The OpenSSH fixture

[`tests/fixtures/ssh/`](../crates/powview-core/tests/fixtures/ssh/) runs two
containers: a PostgreSQL 19 server that is **not published on the host**, and an
OpenSSH server with a plain ED25519 host key, generated when the image is built.
Because the database has no host port, a successful query can only have travelled
through the SSH channel. Run the fixture and its test as described in
[Tests](development.md#tests).

The fixture does not exercise host certificates, or tunnels to real production
servers.
