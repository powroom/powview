//! `run_query`.

use super::*;
use live::Live;
use powview_core::saved::queries::SavedQueryCreate;

/// Orders with every shape of value: a number, a text with a tab and a line break, and NULL.
const ORDERS: &str = "
    CREATE TABLE orders (id integer PRIMARY KEY, total numeric(12,2), note text);
    INSERT INTO orders VALUES (1, 10.50, E'left\\tat door\\nring twice'), (2, NULL, 'back\\slash');
";

/// The text with the time of the statement replaced, which differs between runs.
fn without_time(text: &str) -> String {
    let (start, rest) = text.split_once(" (").expect("a time");
    let (time, rest) = rest.split_once(" ms)").expect("a time");
    assert!(
        time.chars().all(|c| c.is_ascii_digit() || c == ','),
        "{text}"
    );
    format!("{start} (N ms){rest}")
}

#[tokio::test(flavor = "multi_thread")]
async fn rows_come_in_the_text_format_of_copy() {
    let Some(live) = Live::new("run_rows", ORDERS).await else {
        return;
    };
    let text = live
        .text(
            "run_query",
            json!({ "sql": "SELECT * FROM orders ORDER BY id" }),
        )
        .await;
    assert_eq!(
        without_time(&text),
        "2 rows (N ms)\n\
         id\ttotal\tnote\n\
         1\t10.50\tleft\\tat door\\nring twice\n\
         2\t\\N\tback\\\\slash"
    );
    let empty = live
        .text(
            "run_query",
            json!({ "sql": "SELECT id FROM orders WHERE false" }),
        )
        .await;
    assert_eq!(without_time(&empty), "0 rows (N ms)\nid");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_answer_says_what_was_left_out_and_how_to_see_it() {
    let Some(live) = Live::new("run_long", "").await else {
        return;
    };
    let series = "SELECT g AS id, repeat('x', 40) AS pad FROM generate_series(1, 5000) AS g";
    let limited = live
        .text("run_query", json!({ "sql": series, "max_rows": 5 }))
        .await;
    let first = limited.lines().next().expect("a status");
    assert!(
        first.starts_with("first 5 rows, more exist: filter, aggregate or raise max_rows ("),
        "{first}"
    );
    assert_eq!(limited.lines().count(), 7, "{limited}");
    let cut = live.text("run_query", json!({ "sql": series })).await;
    let first = cut.lines().next().expect("a status");
    assert!(
        first.starts_with("first ")
            && first.contains(" rows: name fewer columns, filter, aggregate or raise max_chars"),
        "{first}"
    );
    let value = live
        .text(
            "run_query",
            json!({ "sql": "SELECT repeat('y', 100000) AS long", "max_chars": 500 }),
        )
        .await;
    assert!(value.contains("…[+"), "{value}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_write_needs_write_true_and_is_one_transaction() {
    let Some(live) = Live::new("run_write", ORDERS).await else {
        return;
    };
    let update = "UPDATE orders SET total = 1 WHERE id = 1";
    let refused = live.failure("run_query", json!({ "sql": update })).await;
    assert!(refused.contains("read-only"), "{refused}");
    let (failed, text) = live
        .call(
            "run_query",
            json!({ "sql": update, "write": true }),
            &live.reader,
        )
        .await;
    assert!(failed && text.contains("read scope"), "{text}");
    assert_eq!(
        value(&live, "SELECT total FROM orders WHERE id = 1").await,
        "10.50"
    );

    let done = live
        .text("run_query", json!({ "sql": update, "write": true }))
        .await;
    assert_eq!(without_time(&done), "UPDATE: 1 row (N ms)");
    assert_eq!(
        value(&live, "SELECT total FROM orders WHERE id = 1").await,
        "1.00"
    );

    // The second statement fails, so the first one is undone.
    let message = live
        .failure(
            "run_query",
            json!({ "sql": "DELETE FROM orders; SELECT 1 / 0", "write": true }),
        )
        .await;
    assert!(message.contains("division by zero"), "{message}");
    assert_eq!(value(&live, "SELECT count(*) FROM orders").await, "2");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_function_that_writes_is_refused_without_write() {
    let Some(live) = Live::new(
        "run_function",
        "CREATE TABLE seen (id integer);
         CREATE FUNCTION remember() RETURNS integer LANGUAGE sql
             AS 'INSERT INTO seen VALUES (1) RETURNING id';",
    )
    .await
    else {
        return;
    };
    let message = live
        .failure("run_query", json!({ "sql": "SELECT remember()" }))
        .await;
    assert!(message.contains("read-only transaction"), "{message}");
    assert_eq!(value(&live, "SELECT count(*) FROM seen").await, "0");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_saved_query_runs_by_its_name_in_its_database() {
    let Some(live) = Live::new("run_saved", ORDERS).await else {
        return;
    };
    let save = async |name: &str, sql: &str, database: Option<&str>| {
        live.state
            .saved_queries()
            .create(SavedQueryCreate {
                name: name.to_owned(),
                sql: sql.to_owned(),
                connection_id: None,
                database: database.map(str::to_owned),
                check: false,
            })
            .await
            .expect("the query is saved");
    };
    save("Order count", "SELECT count(*) AS orders FROM orders", None).await;
    save(
        "Where",
        "SELECT current_database() AS here",
        Some("postgres"),
    )
    .await;
    save("Clean up", "DELETE FROM orders", None).await;

    let text = live
        .text("run_query", json!({ "saved_query": "Order count" }))
        .await;
    assert_eq!(without_time(&text), "1 row (N ms)\norders\n2");
    let text = live
        .text("run_query", json!({ "saved_query": "Where" }))
        .await;
    assert_eq!(without_time(&text), "1 row (N ms)\nhere\npostgres");
    let text = live
        .text(
            "run_query",
            json!({ "saved_query": "Where", "database": live.database }),
        )
        .await;
    assert!(text.ends_with(&live.database), "{text}");

    // A saved query has no more rights than SQL that is typed.
    let refused = live
        .failure("run_query", json!({ "saved_query": "Clean up" }))
        .await;
    assert!(refused.contains("read-only"), "{refused}");
    let missing = live
        .failure("run_query", json!({ "saved_query": "No such query" }))
        .await;
    assert!(missing.contains("No such query"), "{missing}");
    for arguments in [
        json!({}),
        json!({ "sql": "SELECT 1", "saved_query": "Order count" }),
    ] {
        let message = live.failure("run_query", arguments).await;
        assert_eq!(message, "Give either `sql` or `saved_query`, not both.");
    }
}

/// The one value of a query, as text.
async fn value(live: &Live, sql: &str) -> String {
    support::value(&live.pool, sql).await
}
