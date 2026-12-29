//! `top_queries`.
//!
//! The statistics come from `pg_stat_statements`, which the test server preloads. The statements of
//! the tool itself are in the statistics too, so the tests look for their own lines instead of the
//! whole answer.

use super::live::Live;
use super::*;

/// The line of the answer whose statement contains `marker`, split into its columns.
fn columns_of<'a>(text: &'a str, marker: &str) -> Vec<&'a str> {
    let line = text
        .lines()
        .find(|line| line.contains(marker))
        .unwrap_or_else(|| panic!("no line has {marker}: {text}"));
    line.split('\t').collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn top_queries_lists_statements_by_total_time_with_their_query_ids() {
    let Some(live) = Live::new(
        "top_queries_list",
        "CREATE EXTENSION pg_stat_statements; CREATE TABLE gizmos (id integer); INSERT INTO gizmos SELECT g FROM generate_series(1, 50) g",
    )
    .await
    else {
        return;
    };
    for id in 1..=3 {
        live.run(&format!("SELECT count(*) FROM gizmos WHERE id = {id}"))
            .await;
    }
    let text = live.text("top_queries", json!({})).await;
    let mut lines = text.lines();
    let status = lines.next().expect("a status line");
    assert!(status.starts_with("top "), "{text}");
    assert!(
        status.contains(" statements by total time, since "),
        "{text}"
    );
    assert!(
        status.ends_with("; explain with a query_id shows one in full"),
        "{text}"
    );
    assert_eq!(
        lines.next(),
        Some("query_id\ttotal_ms\tshare\tcalls\tmean_ms\tmax_ms\trows\tstatement"),
        "{text}"
    );
    let columns = columns_of(&text, "gizmos WHERE id = $1");
    assert_eq!(columns.len(), 8, "{text}");
    assert_eq!(columns[3], "3", "three calls: {text}");
    assert_eq!(columns[6], "3", "one row for each call: {text}");
    assert_eq!(
        columns[7], "SELECT count(*) FROM gizmos WHERE id = $1",
        "{text}"
    );
    assert!(columns[0].parse::<i64>().is_ok(), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn top_queries_names_the_statements_that_are_called_once_for_each_item() {
    let Some(live) = Live::new(
        "top_queries_many",
        "CREATE EXTENSION pg_stat_statements; CREATE TABLE gizmos (id integer); INSERT INTO gizmos SELECT g FROM generate_series(1, 50) g",
    )
    .await
    else {
        return;
    };
    // Each call is a top-level statement, which pg_stat_statements counts one by one.
    for id in 0..1_000 {
        live.run(&format!("SELECT id FROM gizmos WHERE id = {}", id % 50))
            .await;
    }
    let text = live
        .text("top_queries", json!({ "sort": "many_small_calls" }))
        .await;
    assert!(
        text.starts_with("top 1 of 1 statements that are called very often"),
        "{text}"
    );
    let columns = columns_of(&text, "FROM gizmos WHERE id = $1");
    assert_eq!(columns[3], "1,000", "{text}");
    let note = text
        .lines()
        .find(|line| line.starts_with("called very often for a row or less each time (N+1?): "))
        .unwrap_or_else(|| panic!("no note: {text}"));
    assert_eq!(note.rsplit(' ').next(), Some(columns[0]), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn top_queries_says_when_no_statement_is_sometimes_slow() {
    let Some(live) = Live::new(
        "top_queries_none",
        "CREATE EXTENSION pg_stat_statements; CREATE TABLE gizmos (id integer)",
    )
    .await
    else {
        return;
    };
    let text = live
        .text("top_queries", json!({ "sort": "sometimes_slow" }))
        .await;
    let status = text.lines().next().expect("a status line");
    assert!(
        status.starts_with("no statement is sometimes much slower than usual"),
        "{text}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn top_queries_says_what_to_do_when_the_extension_is_missing() {
    let Some(live) = Live::new("top_queries_missing", "CREATE TABLE gizmos (id integer)").await
    else {
        return;
    };
    let text = live.failure("top_queries", json!({})).await;
    assert_eq!(
        text,
        "pg_stat_statements is not installed in this database. An admin can add it to shared_preload_libraries, restart the server and run CREATE EXTENSION pg_stat_statements."
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn top_queries_refuses_a_limit_outside_one_to_one_hundred() {
    let Some(live) = Live::new("top_queries_limit", "CREATE TABLE gizmos (id integer)").await
    else {
        return;
    };
    for limit in [0, 101] {
        let (status, body) = call(
            &live.state,
            "top_queries",
            &json!({ "connection": "Live", "limit": limit }),
            &live.writer,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            body.to_string().contains("`limit` must be from 1 to 100."),
            "{body}"
        );
    }
}
