//! Grid rows are PostgreSQL's own text rendering, value for value.
//!
//! Grid reads ask the server for text values, through the connection's own
//! statements, and return the text PostgreSQL printed. `fixtures/pg_text_query.sql` selects one value of
//! almost every built-in type (plus arrays, ranges, enums and composites from
//! `fixtures/pg_text_setup.sql`); `fixtures/pg_text_expected.json` is the
//! known output for it. A dependency upgrade or a decoding
//! change that alters any cell fails here, naming the cell.
//!
//! Needs `POWVIEW_TEST_DATABASE_URL` (see `common`); skips without it.

mod common;

use serde_json::{Value, json};

/// The first OID PostgreSQL assigns to user-created objects. OIDs at or above
/// this belong to the pg_temp types created by the fixture and differ between
/// sessions, so they are compared as `null` (the values still are compared).
const FIRST_NORMAL_OBJECT_ID: u32 = 16_384;

const SETUP_SQL: &str = include_str!("fixtures/pg_text_setup.sql");
const QUERY_SQL: &str = include_str!("fixtures/pg_text_query.sql");
/// The known output for `QUERY_SQL`.
const EXPECTED_JSON: &str = include_str!("fixtures/pg_text_expected.json");

/// Compares the expected and the decoded rows cell by cell, so a mismatch names the
/// cell instead of printing two 8 KB JSON documents.
fn assert_same(expected: &Value, actual: &Value) {
    assert_eq!(
        expected["columns"], actual["columns"],
        "column metadata differs"
    );
    let expected_rows = expected["rows"]
        .as_array()
        .expect("expected rows are an array");
    let actual_rows = actual["rows"]
        .as_array()
        .expect("decoded rows are an array");
    assert_eq!(
        expected_rows.len(),
        actual_rows.len(),
        "row count differs: expected {} rows, decoded {} rows",
        expected_rows.len(),
        actual_rows.len()
    );
    for (row_index, (expected_row, actual_row)) in expected_rows.iter().zip(actual_rows).enumerate()
    {
        let expected_row = expected_row.as_array().expect("expected row is an array");
        let actual_row = actual_row.as_array().expect("decoded row is an array");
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
async fn grid_rows_match_the_known_text() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let Some(mut connection) = common::connect().await else {
        return Ok(());
    };
    // one session: the fixture's types and table live in pg_temp
    connection.batch(SETUP_SQL).await?;
    // Pin the two session settings whose defaults are commonly changed by
    // administrators, so the expected file and this test see the same rendering.
    connection.batch("SET TIME ZONE 'UTC'").await?;
    connection.batch("SET DateStyle = 'ISO, MDY'").await?;

    let answer = connection.read(QUERY_SQL, usize::MAX).await?;
    let columns: Vec<Value> = answer
        .columns
        .unwrap_or_default()
        .iter()
        .map(|column| {
            json!({
                "name": column.name,
                "oid": Some(column.type_oid).filter(|oid| *oid < FIRST_NORMAL_OBJECT_ID),
            })
        })
        .collect();
    let output_rows = serde_json::to_value(&answer.rows)?;
    let actual = json!({ "columns": columns, "rows": output_rows });

    let expected: Value = serde_json::from_str(EXPECTED_JSON)?;
    assert_same(&expected, &actual);
    Ok(())
}
