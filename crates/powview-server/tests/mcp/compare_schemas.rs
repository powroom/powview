//! `compare_schemas`.
//!
//! Each test needs `POWVIEW_TEST_DATABASE_URL`. Without it the tests return early.

use super::live::Live;
use super::*;
use powview_core::connections::types::AiAccess;
use support::cleanup::Cleanup;

/// The legend of the status line, which every answer with differences has.
const LEGEND: &str = "left to right (- only in left, + only in right, ~ changed)";

/// The arguments of a comparison of two schemas of the connection [`super::live::LIVE`].
fn schemas(left: &str, right: &str) -> Value {
    json!({
        "left": { "connection": super::live::LIVE, "schema": left },
        "right": { "connection": super::live::LIVE, "schema": right },
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn differences_between_two_schemas_are_listed_with_their_kind_and_table() {
    let Some(live) = Live::new(
        "compare_schemas_a",
        "CREATE SCHEMA sales_eu; CREATE SCHEMA sales_us;
         CREATE TABLE sales_eu.products (id integer PRIMARY KEY, price numeric(12,2));
         CREATE TABLE sales_us.products (id integer PRIMARY KEY, price numeric(14,2));
         CREATE TABLE sales_eu.import_staging (id integer);",
    )
    .await
    else {
        return;
    };
    let text = live
        .text("compare_schemas", schemas("sales_eu", "sales_us"))
        .await;
    assert_eq!(
        text,
        format!(
            "2 differences; {LEGEND}\n- table import_staging\n~ column products.price: numeric(12,2) -> numeric(14,2)"
        )
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_changed_view_is_counted_in_lines_and_names_describe_object() {
    let Some(live) = Live::new(
        "compare_schemas_view",
        "CREATE SCHEMA sales_eu; CREATE SCHEMA sales_us;
         CREATE TABLE sales_eu.products (id integer, price numeric(12,2));
         CREATE TABLE sales_us.products (id integer, price numeric(12,2));
         CREATE VIEW sales_eu.cheap AS SELECT id FROM sales_eu.products WHERE price < 10;
         CREATE VIEW sales_us.cheap AS SELECT id FROM sales_us.products WHERE price < 10 AND id > 0;",
    )
    .await
    else {
        return;
    };
    let text = live
        .text("compare_schemas", schemas("sales_eu", "sales_us"))
        .await;
    assert_eq!(
        text,
        format!(
            "1 difference; {LEGEND}\n~ view cheap: 1 line differs\ndescribe_object shows a definition in full"
        )
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn equal_schemas_say_what_was_compared() {
    let Some(live) = Live::new(
        "compare_schemas_same",
        "CREATE SCHEMA sales_eu; CREATE SCHEMA sales_us;
         CREATE TABLE sales_eu.t (id integer);
         CREATE TABLE sales_us.t (id integer);",
    )
    .await
    else {
        return;
    };
    let text = live
        .text("compare_schemas", schemas("sales_eu", "sales_us"))
        .await;
    assert_eq!(
        text,
        "no differences: 1 table, 0 views, 0 functions compared"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_list_is_cut_with_its_count_and_the_way_to_see_all() {
    let tables: String = (0..40)
        .map(|index| format!("CREATE TABLE sales_eu.t{index:02} (id integer);"))
        .collect();
    let Some(live) = Live::new(
        "compare_schemas_long",
        &format!("CREATE SCHEMA sales_eu; CREATE SCHEMA sales_us; {tables}"),
    )
    .await
    else {
        return;
    };
    let mut arguments = schemas("sales_eu", "sales_us");
    arguments["max_chars"] = json!(500);
    let text = live.text("compare_schemas", arguments).await;
    assert!(text.starts_with("first "), "{text}");
    assert!(
        text.contains(&format!(" of 40 differences: raise max_chars; {LEGEND}\n")),
        "{text}"
    );
    assert!(text.lines().count() < 41, "{text}");
    assert!(
        text.lines()
            .nth(1)
            .is_some_and(|line| line == "- table t00"),
        "{text}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn names_are_written_on_one_line_with_their_escapes() {
    let Some(live) = Live::new(
        "compare_schemas_names",
        "CREATE SCHEMA sales_eu; CREATE SCHEMA sales_us;
         CREATE TABLE sales_eu.\"two\nline\" (id integer);
         CREATE TABLE sales_eu.\"ti\"\"ck\" (id integer);",
    )
    .await
    else {
        return;
    };
    let text = live
        .text("compare_schemas", schemas("sales_eu", "sales_us"))
        .await;
    assert_eq!(
        text,
        format!("2 differences; {LEGEND}\n- table \"ti\"\"ck\"\n- table \"two\\nline\"")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_database_and_schema_on_both_sides_is_refused() {
    let Some(live) = Live::new(
        "compare_schemas_refused",
        "CREATE SCHEMA sales_eu; CREATE TABLE sales_eu.t (id integer);",
    )
    .await
    else {
        return;
    };
    let text = live
        .failure("compare_schemas", schemas("sales_eu", "sales_eu"))
        .await;
    assert!(
        text.starts_with("Both sides are the same database and schema"),
        "{text}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failure_names_its_side() {
    let Some(live) = Live::new("compare_schemas_side", "CREATE TABLE t (id integer);").await else {
        return;
    };
    let text = live
        .failure(
            "compare_schemas",
            json!({
                "left": { "connection": super::live::LIVE },
                "right": { "connection": "no_such_connection" },
            }),
        )
        .await;
    assert!(text.starts_with("right: "), "{text}");
    assert!(text.contains("no_such_connection"), "{text}");
    let text = live
        .failure(
            "compare_schemas",
            json!({
                "left": { "connection": "no_such_connection" },
                "right": { "connection": super::live::LIVE },
            }),
        )
        .await;
    assert!(text.starts_with("left: "), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn two_databases_on_one_server_are_compared_as_whole_databases() {
    let Some(mut live) = Live::new(
        "compare_schemas_dbs",
        "CREATE TABLE orders (id integer, note text); CREATE SCHEMA only_left;",
    )
    .await
    else {
        return;
    };
    let url = support::test_database_url().expect("the test runs with a database");
    let other = format!("powview_mcp_compare_other_{}", std::process::id());
    let server = support::pool(&url);
    support::run(
        &server,
        &format!("CREATE DATABASE {other} TEMPLATE template0"),
    )
    .await;
    let _cleanup = Cleanup::new(
        &url,
        vec![format!("DROP DATABASE IF EXISTS {other} WITH (FORCE)")],
    );
    let mut other_url = url::Url::parse(&url).expect("the test database URL parses");
    other_url.set_path(&other);
    support::run(
        &support::pool(other_url.as_str()),
        "CREATE TABLE orders (id integer); CREATE EXTENSION citext;",
    )
    .await;
    live.add_connection("Other", &other, AiAccess::Write).await;
    let text = live
        .text(
            "compare_schemas",
            json!({
                "left": { "connection": super::live::LIVE },
                "right": { "connection": "Other" },
            }),
        )
        .await;
    assert_eq!(
        text,
        format!(
            "3 differences; {LEGEND}\n- column public.orders.note\n- schema only_left\n+ extension citext"
        )
    );
}
