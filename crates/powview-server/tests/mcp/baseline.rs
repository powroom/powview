//! `compare_baseline`.
//!
//! The baselines are files in the data folder of the test server. The statements of the tool itself
//! are in the statistics too, so the tests look for their own lines instead of the whole answer.

use super::live::Live;
use super::*;

#[tokio::test(flavor = "multi_thread")]
async fn a_baseline_is_saved_and_later_compared_with_what_changed_since() {
    let Some(live) = Live::new(
        "compare_baseline",
        "CREATE EXTENSION pg_stat_statements; CREATE TABLE gizmos (id integer); INSERT INTO gizmos SELECT g FROM generate_series(1, 50) g",
    )
    .await
    else {
        return;
    };
    let saved = live
        .text(
            "compare_baseline",
            json!({ "action": "save", "name": "before" }),
        )
        .await;
    assert!(saved.starts_with("saved baseline \"before\": "), "{saved}");
    assert!(saved.ends_with(", 1 table"), "{saved}");

    for id in 1..=30 {
        live.run(&format!("SELECT count(*) FROM gizmos WHERE id = {id}"))
            .await;
    }
    let text = live
        .text(
            "compare_baseline",
            json!({ "action": "compare", "name": "before" }),
        )
        .await;
    let header = text.lines().next().expect("a header");
    assert!(
        header.starts_with("since baseline \"before\" from ")
            && header.contains(" UTC (less than a day ago): "),
        "{text}"
    );
    assert!(
        header.contains(" calls, ") && header.ends_with(" s"),
        "{text}"
    );
    assert!(text.lines().any(|line| line == "new:"), "{text}");
    assert!(
        text.contains(" ms, 30 calls: SELECT count(*) FROM gizmos WHERE id = $1"),
        "{text}"
    );
    assert!(
        text.lines().any(|line| line.starts_with("no change: ")),
        "{text}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_table_that_grew_is_listed_with_its_size_change() {
    let Some(live) = Live::new(
        "compare_baseline_size",
        "CREATE EXTENSION pg_stat_statements; CREATE TABLE gizmos (id integer)",
    )
    .await
    else {
        return;
    };
    live.text(
        "compare_baseline",
        json!({ "action": "save", "name": "small" }),
    )
    .await;
    live.run("INSERT INTO gizmos SELECT g FROM generate_series(1, 300000) g")
        .await;
    let text = live
        .text(
            "compare_baseline",
            json!({ "action": "compare", "name": "small" }),
        )
        .await;
    let table = text
        .lines()
        .skip_while(|line| *line != "tables:")
        .nth(1)
        .unwrap_or_else(|| panic!("no table: {text}"));
    assert!(table.starts_with("public.gizmos "), "{text}");
    assert!(table.contains(" -> "), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_comparison_names_the_baselines_that_exist_when_the_name_is_unknown() {
    let Some(live) = Live::new(
        "compare_baseline_missing",
        "CREATE EXTENSION pg_stat_statements; CREATE TABLE gizmos (id integer)",
    )
    .await
    else {
        return;
    };
    let text = live
        .failure(
            "compare_baseline",
            json!({ "action": "compare", "name": "nope" }),
        )
        .await;
    assert_eq!(
        text,
        "There is no baseline \"nope\" for this connection and database, and none is saved. Save one first with action save."
    );
    live.text(
        "compare_baseline",
        json!({ "action": "save", "name": "before" }),
    )
    .await;
    let text = live
        .failure(
            "compare_baseline",
            json!({ "action": "compare", "name": "nope" }),
        )
        .await;
    assert_eq!(
        text,
        "There is no baseline \"nope\" for this connection and database. Saved ones: \"before\". Compare with one of these names, or save under a new name first."
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn saving_a_baseline_needs_only_read_access_and_a_line_break_in_the_name_is_refused() {
    let Some(live) = Live::new(
        "compare_baseline_reader",
        "CREATE EXTENSION pg_stat_statements; CREATE TABLE gizmos (id integer)",
    )
    .await
    else {
        return;
    };
    let (failed, text) = live
        .call(
            "compare_baseline",
            json!({ "action": "save", "name": "by reader" }),
            &live.reader,
        )
        .await;
    assert!(!failed, "{text}");
    assert!(text.starts_with("saved baseline \"by reader\": "), "{text}");

    let text = live
        .failure(
            "compare_baseline",
            json!({ "action": "save", "name": "two\nlines" }),
        )
        .await;
    assert_eq!(
        text,
        "Name cannot contain a line break or a control character."
    );
}
