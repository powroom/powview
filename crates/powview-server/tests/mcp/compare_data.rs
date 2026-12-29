//! `compare_data`: the rows of a table between two databases, as the agent reads them.

use super::live::Live;
use super::*;
use powview_core::auth::audit::AuditSource;
use powview_core::connections::types::AiAccess;
use support::cleanup::Cleanup;

/// The name of the connection to the second database.
const RIGHT: &str = "Right";

/// Adds a second database of the test server, with `setup` run in it, and a connection named
/// [`RIGHT`] to it. The database is dropped when the returned guard is dropped.
async fn right_side(live: &mut Live, setup: &str) -> Cleanup {
    let url = support::test_database_url().expect("the test runs with a database");
    let database = format!(
        "powview_right_{}",
        live.database.trim_start_matches("powview_mcp_")
    );
    let server = support::pool(&url);
    support::run(
        &server,
        &format!("CREATE DATABASE {database} TEMPLATE template0"),
    )
    .await;
    let cleanup = Cleanup::new(
        &url,
        vec![format!("DROP DATABASE IF EXISTS {database} WITH (FORCE)")],
    );
    let mut own = url::Url::parse(&url).expect("the test database URL parses");
    own.set_path(&database);
    let pool = support::pool(own.as_str());
    support::run(&pool, setup).await;
    live.add_connection(RIGHT, &database, AiAccess::Write).await;
    cleanup
}

/// The arguments of a comparison of `items` between the live connection and [`RIGHT`].
fn arguments(condition: Option<&str>) -> Value {
    let mut arguments = json!({
        "table": "items",
        "left": { "connection": "Live" },
        "right": { "connection": RIGHT },
    });
    if let Some(condition) = condition {
        arguments["where"] = json!(condition);
    }
    arguments
}

#[tokio::test(flavor = "multi_thread")]
async fn equal_rows_are_reported_as_the_same_with_the_read_token() {
    let setup = "CREATE TABLE items (id int PRIMARY KEY, note text);
        INSERT INTO items VALUES (1, 'a'), (2, 'b'), (3, NULL);";
    let Some(mut live) = Live::new("compare_same", setup).await else {
        return;
    };
    let _right = right_side(&mut live, setup).await;
    let (failed, text) = live
        .call("compare_data", arguments(None), &live.reader)
        .await;
    assert!(!failed, "{text}");
    assert_eq!(
        text,
        "public.items: the same 3 rows on both sides (2 columns compared)"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn differing_rows_are_listed_by_key() {
    let left = "CREATE TABLE items (id int PRIMARY KEY, note text);
        INSERT INTO items VALUES (1, 'a'), (2, 'b'), (3, NULL);";
    let right = "CREATE TABLE items (id int PRIMARY KEY, note text);
        INSERT INTO items VALUES (1, 'a'), (2, 'B'), (4, 'd');";
    let Some(mut live) = Live::new("compare_differ", left).await else {
        return;
    };
    let _right = right_side(&mut live, right).await;
    let text = live.text("compare_data", arguments(None)).await;
    assert_eq!(
        text,
        "public.items: 1 row differs, 1 only in left, 1 only in right, of 3 and 3 rows\n\
         differ: id 2\n\
         only in left: id 3\n\
         only in right: id 4"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_condition_limits_both_sides_and_is_audited_per_side() {
    let left = "CREATE TABLE items (id int PRIMARY KEY, note text);
        INSERT INTO items VALUES (1, 'a'), (2, 'b'), (3, NULL);";
    let right = "CREATE TABLE items (id int PRIMARY KEY, note text);
        INSERT INTO items VALUES (1, 'a'), (2, 'b'), (4, 'd');";
    let Some(mut live) = Live::new("compare_where", left).await else {
        return;
    };
    let _right = right_side(&mut live, right).await;
    let text = live.text("compare_data", arguments(Some("id >= 3"))).await;
    assert_eq!(
        text,
        "public.items: 1 only in left, 1 only in right, of 1 and 1 rows\n\
         only in left: id 3\n\
         only in right: id 4"
    );
    let entries = live.state.audit().read(50).await.expect("the log reads");
    let mut sides: Vec<&str> = entries
        .iter()
        .filter(|entry| entry.sql == "compare_data items WHERE id >= 3")
        .map(|entry| {
            assert_eq!(entry.source, AuditSource::Mcp);
            assert!(entry.ok, "{entry:?}");
            entry.connection_name.as_str()
        })
        .collect();
    sides.sort_unstable();
    assert_eq!(sides, ["Live", RIGHT]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_composite_key_names_every_column_and_a_value_stays_on_one_line() {
    let left = "CREATE TABLE items (order_id int, line int, qty int, PRIMARY KEY (order_id, line));
        INSERT INTO items VALUES (17, 1, 1), (17, 2, 2);";
    let right =
        "CREATE TABLE items (order_id int, line int, qty int, PRIMARY KEY (order_id, line));
        INSERT INTO items VALUES (17, 1, 1), (17, 2, 5);";
    let Some(mut live) = Live::new("compare_composite", left).await else {
        return;
    };
    let _right = right_side(&mut live, right).await;
    let text = live.text("compare_data", arguments(None)).await;
    assert_eq!(
        text,
        "public.items: 1 row differs, of 2 and 2 rows\ndiffer: (order_id, line) (17, 2)"
    );

    let setup = r"CREATE TABLE codes (code text PRIMARY KEY, qty int);
        INSERT INTO codes VALUES (E'a\nb', 1);";
    let other = r"CREATE TABLE codes (code text PRIMARY KEY, qty int);
        INSERT INTO codes VALUES (E'a\nb', 2);";
    let Some(mut live) = Live::new("compare_escape", setup).await else {
        return;
    };
    let _right = right_side(&mut live, other).await;
    let text = live
        .text(
            "compare_data",
            json!({
                "table": "codes",
                "left": { "connection": "Live" },
                "right": { "connection": RIGHT },
            }),
        )
        .await;
    assert_eq!(
        text,
        "public.codes: 1 row differs, of 1 and 1 rows\ndiffer: code a\\nb"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_column_that_one_side_has_is_named_and_not_compared() {
    let left = "CREATE TABLE items (id int PRIMARY KEY, note text);
        INSERT INTO items VALUES (1, 'a');";
    let right = "CREATE TABLE items (id int PRIMARY KEY, note text, extra text);
        INSERT INTO items VALUES (1, 'a', 'x');";
    let Some(mut live) = Live::new("compare_extra", left).await else {
        return;
    };
    let _right = right_side(&mut live, right).await;
    let text = live.text("compare_data", arguments(None)).await;
    assert_eq!(
        text,
        "public.items: the same 1 row on both sides (2 columns compared)\n\
         not compared, only in right: extra"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failure_names_its_side() {
    let setup = "CREATE TABLE items (id int PRIMARY KEY);";
    let Some(mut live) = Live::new("compare_failures", setup).await else {
        return;
    };
    let _right = right_side(&mut live, setup).await;
    live.run("CREATE TABLE only_left (id int PRIMARY KEY)")
        .await;
    let text = live
        .failure(
            "compare_data",
            json!({
                "table": "only_left",
                "left": { "connection": "Live" },
                "right": { "connection": RIGHT },
            }),
        )
        .await;
    assert!(
        text.starts_with("right: There is no table or view only_left."),
        "{text}"
    );

    let text = live
        .failure(
            "compare_data",
            json!({
                "table": "items",
                "left": { "connection": "Live" },
                "right": { "connection": "Live" },
            }),
        )
        .await;
    assert!(text.contains("compares a table with itself"), "{text}");

    let text = live.failure("compare_data", arguments(Some("   "))).await;
    assert!(text.starts_with("`where` is empty."), "{text}");
}
