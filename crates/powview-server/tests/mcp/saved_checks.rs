//! `run_saved_checks`.

use powview_core::saved::queries::SavedQueryCreate;

use super::live::Live;
use super::*;

/// Orders 17 to 20 have no customer. Order 1 has one. No order has a negative total.
const SETUP: &str = "
CREATE TABLE orders (id int PRIMARY KEY, customer_id int, total numeric, order_number text);
INSERT INTO orders VALUES
  (1, 7, 10, 'ORD-2026-000001'),
  (17, NULL, 5, 'ORD-2026-000017'),
  (18, NULL, 6, 'ORD-2026-000018'),
  (19, NULL, 7, 'ORD-2026-000019'),
  (20, NULL, 8, 'ORD-2026-000020');
";

/// Saves a query and returns its id. `connection_id` is `None` for every connection.
async fn save(
    live: &Live,
    name: &str,
    sql: &str,
    check: bool,
    database: Option<&str>,
    connection_id: Option<&str>,
) -> String {
    live.state
        .saved_queries()
        .create(SavedQueryCreate {
            name: name.to_owned(),
            sql: sql.to_owned(),
            connection_id: connection_id.map(str::to_owned),
            database: database.map(str::to_owned),
            check,
        })
        .await
        .expect("the query is saved")
        .id
}

#[tokio::test(flavor = "multi_thread")]
async fn a_check_that_finds_nothing_passes_and_a_named_check_runs_by_name_or_id() {
    let Some(live) = Live::new("checks_pass", SETUP).await else {
        return;
    };
    let id = save(
        &live,
        "No negative totals",
        "select id from orders where total < 0",
        true,
        None,
        None,
    )
    .await;
    save(&live, "Plain", "select 1", false, None, None).await;

    assert_eq!(
        live.text("run_saved_checks", json!({})).await,
        "all 1 check passed: No negative totals"
    );
    assert_eq!(
        live.text("run_saved_checks", json!({ "name": "No negative totals" }))
            .await,
        "all 1 check passed: No negative totals"
    );
    assert_eq!(
        live.text("run_saved_checks", json!({ "name": id })).await,
        "all 1 check passed: No negative totals"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_check_with_rows_shows_its_count_its_columns_and_three_rows() {
    let Some(live) = Live::new("checks_found", SETUP).await else {
        return;
    };
    save(
        &live,
        "Orders without a customer",
        "select id, order_number from orders where customer_id is null order by id",
        true,
        None,
        None,
    )
    .await;

    assert_eq!(
        live.text("run_saved_checks", json!({})).await,
        "1 of 1 check found something\n\
         Orders without a customer: 4 rows\n\
         id\torder_number\n\
         17\tORD-2026-000017\n\
         18\tORD-2026-000018\n\
         19\tORD-2026-000019\n\
         …"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_check_with_more_rows_than_the_limit_says_so() {
    let Some(live) = Live::new("checks_many", SETUP).await else {
        return;
    };
    save(
        &live,
        "Many numbers",
        "select generate_series(1, 250) as number",
        true,
        None,
        None,
    )
    .await;

    assert_eq!(
        live.text("run_saved_checks", json!({})).await,
        "1 of 1 check found something\n\
         Many numbers: 200+ rows\n\
         number\n\
         1\n\
         2\n\
         3\n\
         …"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_check_is_named_with_its_message_and_the_passed_ones_follow() {
    let Some(live) = Live::new("checks_failed", SETUP).await else {
        return;
    };
    save(
        &live,
        "broken view check",
        "select * from missing_view",
        true,
        None,
        None,
    )
    .await;
    save(
        &live,
        "no negative totals",
        "select id from orders where total < 0",
        true,
        None,
        None,
    )
    .await;

    assert_eq!(
        live.text("run_saved_checks", json!({})).await,
        "0 of 2 checks found something, 1 failed\n\
         failed: broken view check: relation \"missing_view\" does not exist\n\
         passed: no negative totals"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_name_and_a_query_that_is_no_check_are_refused() {
    let Some(live) = Live::new("checks_refused", SETUP).await else {
        return;
    };
    save(&live, "Daily sales", "select 1", false, None, None).await;

    assert_eq!(
        live.failure("run_saved_checks", json!({ "name": "nope" }))
            .await,
        "There is no saved query \"nope\" for this connection. list_saved_queries shows them."
    );
    assert_eq!(
        live.failure("run_saved_checks", json!({ "name": "Daily sales" }))
            .await,
        "\"Daily sales\" is not marked as a check."
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn no_saved_check_is_said_in_one_line() {
    let Some(live) = Live::new("checks_none", SETUP).await else {
        return;
    };
    save(&live, "Daily sales", "select 1", false, None, None).await;

    assert_eq!(
        live.text("run_saved_checks", json!({})).await,
        "no checks are saved for this connection. In pow/view, save a query that should return no rows and mark it as a check."
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_check_with_a_hidden_commit_is_refused_and_changes_nothing() {
    let Some(live) = Live::new("checks_commit", SETUP).await else {
        return;
    };
    save(
        &live,
        "Hidden commit",
        "SELECT E'a'\n'\\' , '; COMMIT; DROP TABLE orders; --'",
        true,
        None,
        None,
    )
    .await;

    let text = live.text("run_saved_checks", json!({})).await;
    assert!(
        text.starts_with("0 of 1 check found something, 1 failed\nfailed: Hidden commit: "),
        "{text}"
    );
    assert_eq!(
        support::value(&live.pool, "SELECT count(*)::text FROM orders").await,
        "5"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_check_that_writes_is_refused_and_keeps_its_rows() {
    let Some(live) = Live::new("checks_write", SETUP).await else {
        return;
    };
    save(
        &live,
        "Delete as check",
        "DELETE FROM orders RETURNING id",
        true,
        None,
        None,
    )
    .await;

    let text = live.text("run_saved_checks", json!({})).await;
    assert!(
        text.starts_with("0 of 1 check found something, 1 failed\nfailed: Delete as check: "),
        "{text}"
    );
    assert_eq!(
        support::value(&live.pool, "SELECT count(*)::text FROM orders").await,
        "5"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_line_break_in_a_name_or_a_value_stays_on_one_line() {
    let Some(live) = Live::new("checks_lines", SETUP).await else {
        return;
    };
    save(
        &live,
        "two\nlines",
        "select 'x\ny' as \"col\nname\"",
        true,
        None,
        None,
    )
    .await;

    assert_eq!(
        live.text("run_saved_checks", json!({})).await,
        "1 of 1 check found something\n\
         two\\nlines: 1 row\n\
         col\\nname\n\
         x\\ny"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_check_for_another_connection_is_not_listed() {
    let Some(live) = Live::new("checks_other", SETUP).await else {
        return;
    };
    save(
        &live,
        "No negative totals",
        "select id from orders where total < 0",
        true,
        None,
        None,
    )
    .await;
    save(
        &live,
        "Elsewhere",
        "select 1",
        true,
        None,
        Some("another-connection"),
    )
    .await;

    assert_eq!(
        live.text("run_saved_checks", json!({})).await,
        "all 1 check passed: No negative totals"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_check_runs_in_the_database_it_was_saved_for() {
    let Some(live) = Live::new("checks_database", SETUP).await else {
        return;
    };
    save(
        &live,
        "In postgres",
        "select current_database() as db",
        true,
        Some("postgres"),
        None,
    )
    .await;

    assert_eq!(
        live.text("run_saved_checks", json!({})).await,
        "1 of 1 check found something\n\
         In postgres: 1 row\n\
         db\n\
         postgres"
    );
}
