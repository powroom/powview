//! `check_data`.
//!
//! Each test has a database of its own, see [`Live`]. They need `POWVIEW_TEST_DATABASE_URL`.

use serde_json::json;

use super::live::Live;

#[tokio::test(flavor = "multi_thread")]
async fn the_answer_shows_only_the_problems() {
    let Some(live) = Live::new(
        "check_data_duplicates",
        "CREATE TABLE customers (id int PRIMARY KEY, email text UNIQUE);
         INSERT INTO customers VALUES (1, 'a@example.com'), (2, 'b@example.com'), (3, 'A@example.com ');
         ANALYZE customers;",
    )
    .await
    else {
        return;
    };
    let text = live.text("check_data", json!({})).await;
    assert_eq!(
        text,
        "1 problem in 1 table\n\
         public.customers.email: 1 value repeats when case and spaces are ignored: a@example.com (id 1, 3)\n\
         no problems: misspelled values"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn names_and_values_from_the_database_stay_on_their_line() {
    let Some(live) = Live::new(
        "check_data_escape",
        "CREATE TABLE \"odd name\" (id int PRIMARY KEY, code text UNIQUE);
         INSERT INTO \"odd name\" VALUES (1, 'x' || chr(10) || 'y'), (2, 'X' || chr(10) || 'Y ');
         ANALYZE \"odd name\";",
    )
    .await
    else {
        return;
    };
    let text = live.text("check_data", json!({})).await;
    // The line break of the value is written as `\n`, so the answer keeps its two lines.
    assert_eq!(
        text,
        "1 problem in 1 table\n\
         public.\"odd name\".code: 1 value repeats when case and spaces are ignored: x\\ny (id 1, 2)\n\
         no problems: misspelled values"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_part_that_was_not_checked_is_named_with_its_reason() {
    let Some(live) = Live::new(
        "check_data_statistics",
        "CREATE TABLE fresh (id int PRIMARY KEY, state text);
         ALTER TABLE fresh SET (autovacuum_enabled = false);
         INSERT INTO fresh SELECT g, 'open' FROM generate_series(1, 10) g;",
    )
    .await
    else {
        return;
    };
    let text = live.text("check_data", json!({})).await;
    assert_eq!(
        text,
        "no problems in 1 table\n\
         skipped: misspelled values in public.fresh (no statistics, run ANALYZE)"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn more_than_ten_unusual_days_are_named_by_their_first_three() {
    // 30 rows on each of 365 days, except on 12 days that are 29 days apart. No two of them share
    // a weekday within the weeks around each other, so each one is compared with full days.
    let Some(live) = Live::new(
        "check_data_days",
        "CREATE TABLE hits (id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, created_at timestamptz);
         INSERT INTO hits (created_at)
           SELECT (day::date + n * interval '1 minute') AT TIME ZONE 'UTC'
             FROM generate_series(date '2026-01-01', date '2026-12-31', interval '1 day') AS s(day),
                  generate_series(1, 30) n
            WHERE NOT (day::date >= date '2026-01-05' AND (day::date - date '2026-01-05') % 29 = 0
                       AND day::date - date '2026-01-05' <= 29 * 11);
         ANALYZE hits;",
    )
    .await
    else {
        return;
    };
    let text = live.text("check_data", json!({})).await;
    assert_eq!(
        text,
        "1 problem in 1 table\n\
         public.hits.created_at: 12 unusual days (UTC), first 3: \
         2026-01-05 has 0 rows, usual is 30 a day; \
         2026-02-03 has 0 rows, usual is 30 a day; \
         2026-03-04 has 0 rows, usual is 30 a day"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_table_or_schema_that_does_not_exist_is_a_failure_that_names_it() {
    let Some(live) = Live::new("check_data_missing", "CREATE TABLE t (id int PRIMARY KEY);").await
    else {
        return;
    };
    let message = live
        .failure("check_data", json!({ "table": "nothing" }))
        .await;
    assert!(
        message.contains("There is no table or view nothing"),
        "{message}"
    );
    let message = live
        .failure("check_data", json!({ "schema": "nowhere" }))
        .await;
    assert!(
        message.contains("There is no user schema \"nowhere\"."),
        "{message}"
    );
}
