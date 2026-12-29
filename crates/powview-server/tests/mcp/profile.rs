//! `profile_table`.

use super::live::Live;
use super::*;

/// A table of 100 orders: unique ids, a customer that is almost always the same, four statuses,
/// one currency, a coupon for 80 rows, a note that is always NULL, and a total for each row.
const ORDERS: &str = "CREATE TABLE orders (id integer PRIMARY KEY, customer_id integer, status text, currency text, coupon_id integer, note text, total numeric(12,2));
INSERT INTO orders SELECT g,
       CASE WHEN g <= 60 THEN 7 ELSE g END,
       CASE WHEN g <= 30 THEN 'paid' WHEN g <= 55 THEN 'shipped' WHEN g <= 75 THEN 'pending' ELSE 'cancelled' END,
       'IDR',
       CASE WHEN g % 5 = 0 THEN NULL ELSE 1 END,
       NULL,
       g * 1.5
  FROM generate_series(1, 100) g";

#[tokio::test(flavor = "multi_thread")]
async fn exact_counts_and_names_the_values_of_each_column() {
    let Some(live) = Live::new("profile_exact", ORDERS).await else {
        return;
    };
    let text = live
        .text("profile_table", json!({ "table": "orders", "exact": true }))
        .await;
    assert_eq!(
        text,
        "public.orders 100 rows, every row counted
id: unique; 1 to 100
customer_id: 41 distinct; 7 to 100
status: 4 values: paid 30%, cancelled 25%, shipped 25%, pending 20%
currency: always IDR
coupon_id: 20% null; always 1
note: always null
total: unique; 1.50 to 150.00"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn statistics_are_read_when_the_table_was_analyzed() {
    let Some(live) = Live::new("profile_stats", &format!("{ORDERS};\nANALYZE orders")).await else {
        return;
    };
    let text = live
        .text("profile_table", json!({ "table": "orders" }))
        .await;
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines[0],
        "public.orders ~100 rows, from the statistics of PostgreSQL (exact: true counts every row)"
    );
    for expected in [
        "id: unique; 1 to 100",
        "customer_id: ~41 distinct; 7 to 100",
        "currency: always IDR",
        "coupon_id: 20% null; always 1",
        "note: always null",
        "total: ~100 distinct; 1.50 to 150.00",
    ] {
        assert!(
            lines.contains(&expected),
            "{expected} is missing in\n{text}"
        );
    }
    // The order of equally common values is not fixed by PostgreSQL, so only the shares are checked.
    let status = lines
        .iter()
        .find(|line| line.starts_with("status: "))
        .expect("a status line");
    assert!(
        status.starts_with("status: 4 values: paid 30%, "),
        "{status}"
    );
    for share in ["shipped 25%", "cancelled 25%", "pending 20%"] {
        assert!(status.contains(share), "{status}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_table_that_was_never_analyzed_says_so_and_names_only_what_is_known() {
    let Some(live) = Live::new(
        "profile_never",
        "CREATE TABLE fresh (id int PRIMARY KEY, note text) WITH (autovacuum_enabled = false);
INSERT INTO fresh SELECT g, 'x' FROM generate_series(1, 5) g",
    )
    .await
    else {
        return;
    };
    let text = live
        .text("profile_table", json!({ "table": "fresh" }))
        .await;
    assert_eq!(
        text,
        "public.fresh has no statistics yet; ANALYZE public.fresh creates them, or exact: true counts the rows
id: unique
note: no statistics"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn values_with_line_breaks_and_tabs_stay_on_their_line() {
    let Some(live) = Live::new(
        "profile_escape",
        r"CREATE TABLE messy (label text);
INSERT INTO messy VALUES ('a' || E'\n' || 'b'), ('x' || E'\t' || 'y'), ('x' || E'\t' || 'y')",
    )
    .await
    else {
        return;
    };
    let text = live
        .text("profile_table", json!({ "table": "messy", "exact": true }))
        .await;
    assert_eq!(
        text,
        "public.messy 3 rows, every row counted
label: 2 values: x\\ty 67%, a\\nb 33%"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_empty_table_has_no_rows_to_summarize() {
    let Some(live) = Live::new("profile_empty", "CREATE TABLE empty_t (id int, note text)").await
    else {
        return;
    };
    let text = live
        .text(
            "profile_table",
            json!({ "table": "empty_t", "exact": true }),
        )
        .await;
    assert_eq!(
        text,
        "public.empty_t 0 rows, every row counted
id: no rows
note: no rows"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_view_is_counted_only_with_exact() {
    let Some(live) = Live::new(
        "profile_view",
        "CREATE TABLE base (id int);
INSERT INTO base VALUES (1), (2), (3);
CREATE VIEW shown AS SELECT id FROM base",
    )
    .await
    else {
        return;
    };
    let refusal = live
        .failure("profile_table", json!({ "table": "shown" }))
        .await;
    assert!(refusal.contains("exact"), "{refusal}");

    let text = live
        .text("profile_table", json!({ "table": "shown", "exact": true }))
        .await;
    assert_eq!(
        text,
        "public.shown view 3 rows, every row counted
id: unique; 3 values: 1 33%, 2 33%, 3 33%"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_table_is_named_in_the_failure() {
    let Some(live) = Live::new("profile_missing", "CREATE TABLE present (id int)").await else {
        return;
    };
    let failure = live
        .failure("profile_table", json!({ "table": "missing" }))
        .await;
    assert!(failure.contains("There is no table or view"), "{failure}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_table_is_cut_to_the_columns_that_fit() {
    let columns: Vec<String> = (1..=40).map(|index| format!("c{index:02} int")).collect();
    let values = vec!["1"; 40].join(", ");
    let Some(live) = Live::new(
        "profile_wide",
        &format!(
            "CREATE TABLE wide ({});\nINSERT INTO wide VALUES ({values})",
            columns.join(", ")
        ),
    )
    .await
    else {
        return;
    };
    let text = live
        .text(
            "profile_table",
            json!({ "table": "wide", "exact": true, "max_chars": 500 }),
        )
        .await;
    let status = text.lines().next().expect("a status line");
    assert_eq!(
        status,
        "public.wide 1 row, every row counted; first 30 of 40 columns: raise max_chars"
    );
    assert_eq!(text.lines().count(), 31, "{text}");
    assert_eq!(text.lines().nth(1), Some("c01: always 1"));
}

#[tokio::test(flavor = "multi_thread")]
async fn long_text_has_no_range_and_long_values_are_cut() {
    let Some(live) = Live::new(
        "profile_long_text",
        "CREATE TABLE long_text (body text, short text);
INSERT INTO long_text SELECT repeat('x', 70) || g, 'v' || g FROM generate_series(1, 12) g;
CREATE TABLE one_value (body text);
INSERT INTO one_value SELECT repeat('x', 70) FROM generate_series(1, 3) g",
    )
    .await
    else {
        return;
    };
    let text = live
        .text(
            "profile_table",
            json!({ "table": "long_text", "exact": true }),
        )
        .await;
    assert_eq!(
        text,
        "public.long_text 12 rows, every row counted
body: unique
short: unique; v1 to v9"
    );
    let text = live
        .text(
            "profile_table",
            json!({ "table": "one_value", "exact": true }),
        )
        .await;
    let cut = format!("{}…", "x".repeat(60));
    assert_eq!(
        text,
        format!("public.one_value 3 rows, every row counted\nbody: always {cut}")
    );
}
