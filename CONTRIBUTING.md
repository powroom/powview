# Contributing to pow/view

Thanks for helping. Bug reports, ideas, and pull requests are all welcome.

## Before you start

- For a bug or an idea, open an issue first, so we can agree on the approach before you write code.
- For a security problem, do not open an issue: see [SECURITY.md](SECURITY.md).

## Set up and run

See [docs/development.md](docs/development.md): install Bun, run `bun install`, start the demo database, and run `bun run dev`.

## Before you open a pull request

Run the same checks as CI:

```bash
bun check && bun run lint && bun fmt --check && bun test
```

The Rust checks run in the `crates` folder:

```bash
cd crates
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --no-fail-fast --locked
```

Without `POWVIEW_TEST_DATABASE_URL` the PostgreSQL tests return early, so the last command needs no database. CI runs them on PostgreSQL 14 to 19.

- Keep the change focused. One pull request, one topic.
- Add or update tests for the behaviour you change. The default test run needs no database: the PostgreSQL tests return early unless their variables are set (see [Tests](docs/development.md#tests)).
- UI text is plain English, without em dashes. Use the existing coss ui components.
- Do not turn checks off with comments (`eslint-disable`, `@ts-ignore`, and similar): a test fails if you do.
- Update the docs when the change affects users.

## License

pow/view is licensed under the [Apache License 2.0](LICENSE). By sending a contribution, you agree that it is licensed under the same terms.
