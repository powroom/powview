//! Spike B: read arbitrary PostgreSQL results as the text PostgreSQL printed,
//! exactly like the reference implementation's `rawTypes` parser.
//!
//! SQLx asks for **text** result values when it sends a statement through the
//! simple query protocol. That is the path taken by [`sqlx::raw_sql`]: it has
//! no parameters, so it is not a prepared statement
//! (`sqlx-postgres/src/connection/executor.rs`, `try_get_or_prepare`: "unprepared
//! statements are text"). `PgValueRef::as_str` then returns the server's own
//! text rendering, which is what `pg` gives the TypeScript code.
//!
//! The fixture SQL is executed by both this test and `fixtures/pg_text_oracle.mjs`
//! (Bun + `pg` + `rawTypes`). The expected JSON is the oracle's output.
//!
//! Run against the demo database from `demo/docker-compose.yml`:
//!
//! ```text
//! POWVIEW_SPIKE_DATABASE_URL=postgres://demo:demo@127.0.0.1:55432/shop \
//!   cargo test --test spike_pg_text -- --ignored --nocapture
//! ```
//!
//! `prepared_statement_values_are_binary` documents the limit: statements with
//! parameters are prepared by SQLx, and it requests binary result values for
//! them, so `as_str` must not be used there.

use serde_json::{Value, json};
use sqlx::postgres::{PgConnection, PgValueFormat};
use sqlx::{Connection, Row};

/// The first OID PostgreSQL assigns to user-created objects. OIDs at or above
/// this belong to the pg_temp types created by the fixture and differ between
/// sessions, so they are compared as `null` (the values still are compared).
const FIRST_NORMAL_OBJECT_ID: u32 = 16_384;

const SETUP_SQL: &str = include_str!("fixtures/pg_text_spike.sql");
const QUERY_SQL: &str = include_str!("fixtures/pg_text_query.sql");
/// Produced by `fixtures/pg_text_oracle.mjs` (Bun `pg` with `rawTypes`).
const EXPECTED_JSON: &str = include_str!("fixtures/pg_text_expected.json");

/// Opens the database named by `POWVIEW_SPIKE_DATABASE_URL`.
async fn connect() -> Result<PgConnection, Box<dyn std::error::Error + Send + Sync>> {
    let url = std::env::var("POWVIEW_SPIKE_DATABASE_URL")
        .map_err(|_| "POWVIEW_SPIKE_DATABASE_URL must name a PostgreSQL database")?;
    Ok(PgConnection::connect(&url).await?)
}

/// Compares the oracle and sqlx outputs cell by cell, so a mismatch names the
/// cell instead of printing two 8 KB JSON documents.
fn assert_same(expected: &Value, actual: &Value) {
    assert_eq!(
        expected["columns"], actual["columns"],
        "column metadata differs"
    );
    let expected_rows = expected["rows"]
        .as_array()
        .expect("oracle rows are an array");
    let actual_rows = actual["rows"].as_array().expect("sqlx rows are an array");
    assert_eq!(
        expected_rows.len(),
        actual_rows.len(),
        "row count differs: oracle {} rows, sqlx {} rows",
        expected_rows.len(),
        actual_rows.len()
    );
    for (row_index, (expected_row, actual_row)) in expected_rows.iter().zip(actual_rows).enumerate()
    {
        let expected_row = expected_row.as_array().expect("oracle row is an array");
        let actual_row = actual_row.as_array().expect("sqlx row is an array");
        assert_eq!(
            expected_row.len(),
            actual_row.len(),
            "row {row_index} width differs"
        );
        for (column_index, (expected_cell, actual_cell)) in
            expected_row.iter().zip(actual_row).enumerate()
        {
            assert_eq!(
                expected_cell, actual_cell,
                "row {row_index}, column {column_index} ({}) differs",
                expected["columns"][column_index]["name"]
            );
        }
    }
}

#[tokio::test]
#[ignore = "spike B: needs PostgreSQL (see the module documentation)"]
async fn sqlx_raw_sql_matches_the_bun_oracle()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut connection = connect().await?;
    sqlx::raw_sql(SETUP_SQL).execute(&mut connection).await?;
    // Pin the two session settings whose defaults are commonly changed by
    // administrators, so the oracle and this test see the same rendering.
    sqlx::raw_sql("SET TIME ZONE 'UTC'")
        .execute(&mut connection)
        .await?;
    sqlx::raw_sql("SET DateStyle = 'ISO, MDY'")
        .execute(&mut connection)
        .await?;

    let rows = sqlx::raw_sql(QUERY_SQL).fetch_all(&mut connection).await?;
    let columns: Vec<Value> = rows
        .first()
        .map(|row| {
            powview_core::rows::columns_of(row)
                .iter()
                .map(|column| {
                    json!({
                        "name": column.name,
                        "oid": column.oid.filter(|oid| *oid < FIRST_NORMAL_OBJECT_ID),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let mut output_rows = Vec::with_capacity(rows.len());
    for row in &rows {
        let cells = powview_core::rows::cells_of(row)?;
        output_rows.push(serde_json::to_value(&cells)?);
    }
    let actual = json!({ "columns": columns, "rows": output_rows });

    let expected: Value = serde_json::from_str(EXPECTED_JSON)?;
    assert_same(&expected, &actual);
    println!(
        "spike B: {} rows x {} columns match the Bun oracle exactly",
        output_rows.len(),
        expected["columns"].as_array().map_or(0, Vec::len)
    );
    Ok(())
}

#[tokio::test]
#[ignore = "spike B: needs PostgreSQL (see the module documentation)"]
async fn prepared_statement_values_are_binary()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut connection = connect().await?;
    let row = sqlx::query("SELECT 42::int4 AS n, 'abc'::text AS s")
        .fetch_one(&mut connection)
        .await?;

    // A prepared statement asks for binary results: int4 arrives as four
    // big-endian bytes, not as the text "42".
    let number = row.try_get_raw(0)?;
    assert_eq!(number.format(), PgValueFormat::Binary);
    assert_eq!(number.as_bytes()?, &[0, 0, 0, 42]);
    assert_ne!(
        number.as_str()?,
        "42",
        "binary int4 must not be read as text"
    );

    // text and bytea happen to be identical in both formats, which is why a
    // naive `as_str` on prepared rows corrupts numbers silently.
    let text = row.try_get_raw(1)?;
    assert_eq!(text.format(), PgValueFormat::Binary);
    assert_eq!(text.as_str()?, "abc");
    Ok(())
}
