//! Shared helpers for the shared PostgreSQL integration tests.
//!
//! The tests need a real PostgreSQL server. Set
//! `POWVIEW_TEST_DATABASE_URL` (the container from the task brief listens on
//! `127.0.0.1:55435`: `postgres://demo:demo@127.0.0.1:55435/shop`). Without the
//! variable every test returns early, so the default `cargo test` gate does not
//! require Docker.

use std::sync::atomic::{AtomicU64, Ordering};

use sqlx::postgres::PgPoolOptions;
use sqlx::{AssertSqlSafe, PgPool};

use powview_core::literal::quote_ident;

static NEXT_SCHEMA: AtomicU64 = AtomicU64::new(0);

/// A pool for the test database, or `None` when no URL is configured.
pub async fn pool() -> Option<PgPool> {
    let url = std::env::var("POWVIEW_TEST_DATABASE_URL").ok()?;
    Some(
        PgPoolOptions::new()
            .max_connections(8)
            .connect(&url)
            .await
            .expect("test database connects"),
    )
}

/// Creates a fresh schema and returns its name.
pub async fn schema(pool: &PgPool, tag: &str) -> String {
    let suffix = NEXT_SCHEMA.fetch_add(1, Ordering::SeqCst);
    let name = format!("p2c_{tag}_{}_{suffix}", std::process::id());
    let sql = format!("CREATE SCHEMA {}", quote_ident(&name));
    sqlx::query(AssertSqlSafe(sql))
        .execute(pool)
        .await
        .expect("test schema is created");
    name
}

/// Drops a test schema and everything in it.
pub async fn drop_schema(pool: &PgPool, schema: &str) {
    let sql = format!("DROP SCHEMA IF EXISTS {} CASCADE", quote_ident(schema));
    let _ = sqlx::query(AssertSqlSafe(sql)).execute(pool).await;
}

/// Runs DDL/DML built by a test. `raw_sql` keeps this a single simple-protocol
/// query, so a setup script may contain several statements.
pub async fn run(pool: &PgPool, sql: &str) {
    sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap_or_else(|error| panic!("{sql}\n{error}"));
}

/// The number of rows of a test relation.
pub async fn count(pool: &PgPool, schema: &str, table: &str) -> i64 {
    let sql = format!(
        "SELECT count(*)::int8 AS n FROM {}.{}",
        quote_ident(schema),
        quote_ident(table)
    );
    sqlx::query_scalar::<_, i64>(AssertSqlSafe(sql))
        .fetch_one(pool)
        .await
        .expect("count query works")
}
