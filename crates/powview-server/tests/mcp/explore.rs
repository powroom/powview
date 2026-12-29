//! `list_connections`, `list_databases`, `list_tables`, `search_objects` and `list_saved_queries`.

use super::*;
use live::{LIVE, Live};
use powview_core::config::DataSettings;
use powview_core::connections::store::ConnectionStore;
use powview_core::connections::types::AiAccess;
use powview_core::saved::queries::SavedQueryCreate;

/// The lines of a text, without the status line.
fn data_lines(text: &str) -> Vec<&str> {
    text.lines().skip(1).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn list_connections_gives_the_id_only_when_two_names_are_the_same() {
    let Some(mut live) = Live::new("explore_connections", "").await else {
        return;
    };
    let text = live.text("list_connections", json!({})).await;
    assert!(
        text.starts_with("1 connection\nLive: write, database "),
        "{text}"
    );
    assert!(
        text.contains(&format!(" database {} on ", live.database)),
        "{text}"
    );

    live.add_connection(LIVE, &live.database.clone(), AiAccess::Read)
        .await;
    let text = live.text("list_connections", json!({})).await;
    assert_eq!(text.lines().next(), Some("2 connections"), "{text}");
    let same: Vec<&str> = data_lines(&text)
        .into_iter()
        .filter(|line| line.starts_with("Live (id "))
        .collect();
    assert_eq!(same.len(), 2, "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn list_databases_marks_the_database_of_the_connection() {
    let Some(live) = Live::new("explore_databases", "").await else {
        return;
    };
    let text = live.text("list_databases", json!({})).await;
    assert!(
        text.lines()
            .next()
            .is_some_and(|status| status.ends_with(" databases")),
        "{text}"
    );
    let own = format!("{} ", live.database);
    let line = data_lines(&text)
        .into_iter()
        .find(|line| line.starts_with(&own))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(line.ends_with(" (this connection)"), "{line}");
    assert!(!text.contains("template0"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn list_tables_names_every_schema_and_leaves_out_the_estimate_of_a_table_never_analyzed() {
    let Some(live) = Live::new(
        "explore_tables",
        "CREATE SCHEMA shop;
         COMMENT ON SCHEMA shop IS 'Shop data';
         CREATE SCHEMA empty_schema;
         CREATE TABLE shop.orders (id int PRIMARY KEY, note text);
         COMMENT ON TABLE shop.orders IS E'Customer orders\\nsecond line';
         CREATE TABLE shop.\"Order Lines\" (id int);
         CREATE VIEW shop.order_totals AS SELECT id FROM shop.orders;
         CREATE TABLE shop.events (id bigint, happened_at date) PARTITION BY RANGE (happened_at);
         CREATE TABLE shop.events_2026 PARTITION OF shop.events
           FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');
         INSERT INTO shop.events_2026 VALUES (1, '2026-02-01'), (2, '2026-02-02'), (3, '2026-03-01');
         ANALYZE shop.events_2026;",
    )
    .await
    else {
        return;
    };
    let text = live.text("list_tables", json!({})).await;
    assert_eq!(
        text,
        "5 tables and views\n\
         schema public (empty) -- standard public schema\n\
         schema empty_schema (empty)\n\
         schema shop -- Shop data\n\
         \"Order Lines\"\n\
         events partitioned\n\
         events_2026 partition of events ~3 rows\n\
         order_totals view\n\
         orders -- Customer orders\\nsecond line"
    );

    let text = live
        .text("list_tables", json!({ "schema": "empty_schema" }))
        .await;
    assert_eq!(text, "0 tables and views\nschema empty_schema (empty)");

    let message = live
        .failure("list_tables", json!({ "schema": "nope" }))
        .await;
    assert_eq!(message, "There is no schema \"nope\".");
}

#[tokio::test(flavor = "multi_thread")]
async fn list_tables_gives_only_names_when_the_comments_do_not_fit() {
    let Some(live) = Live::new(
        "explore_many_tables",
        "DO $$ BEGIN
           FOR i IN 1..400 LOOP
             EXECUTE format('CREATE TABLE public.t_%s (id int)', lpad(i::text, 3, '0'));
             EXECUTE format('COMMENT ON TABLE public.t_%s IS %L',
                            lpad(i::text, 3, '0'), repeat('a comment of some length ', 3));
           END LOOP;
         END $$",
    )
    .await
    else {
        return;
    };
    let text = live.text("list_tables", json!({})).await;
    assert_eq!(
        text.lines().next(),
        Some(
            "400 tables and views, names only: name a schema, use describe_object or raise max_chars for rows and comments"
        ),
        "{text}"
    );
    assert!(text.contains("\nt_001\n"), "{text}");
    assert!(!text.contains("a comment of some length"), "{text}");

    // Not even the names fit. The schema is named already, so that is no advice.
    let text = live
        .text(
            "list_tables",
            json!({ "schema": "public", "max_chars": 500 }),
        )
        .await;
    let shown = text.lines().filter(|line| line.starts_with("t_")).count();
    assert_eq!(
        text.lines().next(),
        Some(
            format!(
                "first {shown} of 400 tables and views: use search_objects or raise max_chars; names only"
            )
            .as_str()
        ),
        "{text}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn search_objects_finds_by_words_and_escapes_names() {
    let Some(live) = Live::new(
        "explore_search",
        "CREATE TYPE public.order_status AS ENUM ('pending', 'paid', 'shipped', 'delivered',
           'cancelled', 'refunded', 'on_hold', 'returned', 'lost', 'archived', 'merged');
         CREATE TABLE public.orders (id bigint PRIMARY KEY, status order_status NOT NULL, total numeric);
         CREATE INDEX orders_status_idx ON public.orders (status);
         CREATE TABLE public.\"bad\nname\" (id int);",
    )
    .await
    else {
        return;
    };
    let enum_line = "type public.order_status enum (pending, paid, shipped, delivered, cancelled, \
                     refunded, on_hold, returned, lost, archived, …)";

    let text = live
        .text("search_objects", json!({ "query": "status" }))
        .await;
    assert_eq!(
        text,
        format!(
            "3 matches for \"status\"\n\
             column public.orders.status order_status\n\
             {enum_line}\n\
             index public.orders.orders_status_idx"
        )
    );

    let text = live
        .text("search_objects", json!({ "query": "order status" }))
        .await;
    assert_eq!(
        text,
        format!(
            "3 matches for \"order status\"\n\
             column public.orders.status order_status\n\
             {enum_line}\n\
             index public.orders.orders_status_idx"
        )
    );

    let text = live
        .text(
            "search_objects",
            json!({ "query": "orders", "kinds": ["table"] }),
        )
        .await;
    assert_eq!(text, "1 match for \"orders\"\ntable public.orders");

    let text = live.text("search_objects", json!({ "query": "bad" })).await;
    assert_eq!(text.lines().count(), 2, "{text}");
    assert_eq!(
        text.lines().nth(1),
        Some("table public.\"bad\\nname\""),
        "{text}"
    );

    let text = live.text("search_objects", json!({ "query": "zzz" })).await;
    assert_eq!(
        text,
        "no matches for \"zzz\"; try a shorter part of the name"
    );

    let message = live
        .failure("search_objects", json!({ "query": " . " }))
        .await;
    assert_eq!(message, "Give a part of a name.");

    let message = live
        .failure("search_objects", json!({ "query": "orders", "kinds": [] }))
        .await;
    assert_eq!(message, "Name at least one kind, or leave kinds out.");
}

#[tokio::test(flavor = "multi_thread")]
async fn search_objects_says_how_many_matches_are_left_out() {
    let Some(live) = Live::new(
        "explore_search_limit",
        "DO $$ BEGIN
           FOR i IN 1..250 LOOP
             EXECUTE format('CREATE TABLE public.bulk_%s (id int)', i);
           END LOOP;
         END $$",
    )
    .await
    else {
        return;
    };
    let text = live
        .text(
            "search_objects",
            json!({ "query": "bulk", "kinds": ["table"] }),
        )
        .await;
    assert_eq!(
        text.lines().next(),
        Some("first 200 of 250 matches for \"bulk\": use more words or name kinds"),
        "{text}"
    );
    assert_eq!(text.lines().count(), 201);
}

#[tokio::test(flavor = "multi_thread")]
async fn list_saved_queries_lists_names_and_shows_one_in_full() {
    let Some(live) = Live::new("explore_saved", "").await else {
        return;
    };
    let text = live.text("list_saved_queries", json!({})).await;
    assert_eq!(text, "no saved queries for this connection");

    let queries = live.state.saved_queries();
    let daily = queries
        .create(SavedQueryCreate {
            name: "Daily sales".to_owned(),
            sql: "SELECT 1".to_owned(),
            connection_id: None,
            database: Some("reports".to_owned()),
            check: true,
        })
        .await
        .expect("created");
    let other = queries
        .create(SavedQueryCreate {
            name: "Daily sales".to_owned(),
            sql: "SELECT 2".to_owned(),
            connection_id: None,
            database: None,
            check: false,
        })
        .await
        .expect("created");
    let long_sql = format!("SELECT 1;\nSELECT 2 FROM t WHERE x = '{}'", "a".repeat(150));
    queries
        .create(SavedQueryCreate {
            name: "Long".to_owned(),
            sql: long_sql,
            connection_id: None,
            database: None,
            check: false,
        })
        .await
        .expect("created");
    let connection = ConnectionStore::new(DataSettings::in_dir(live.dir.path().to_owned()))
        .list()
        .await
        .expect("connections")
        .into_iter()
        .find(|connection| connection.name == LIVE)
        .expect("the live connection");
    queries
        .create(SavedQueryCreate {
            name: "Mine".to_owned(),
            sql: "SELECT 3".to_owned(),
            connection_id: Some(connection.id.clone()),
            database: None,
            check: true,
        })
        .await
        .expect("created");

    let text = live.text("list_saved_queries", json!({})).await;
    assert!(text.starts_with("4 saved queries\n"), "{text}");
    // The queries can be saved in the same millisecond. Then their random ids decide the order.
    let listed = data_lines(&text);
    for line in [
        format!(
            "Daily sales (id {}): SELECT 1 (database reports, check)",
            daily.id
        ),
        format!("Daily sales (id {}): SELECT 2", other.id),
        "Mine: SELECT 3 (check)".to_owned(),
    ] {
        assert!(listed.contains(&line.as_str()), "{line} in {text}");
    }
    assert!(
        listed.iter().any(|line| {
            line.starts_with("Long: SELECT 1; SELECT 2 FROM t WHERE x = 'aaaa")
                && line.ends_with('…')
        }),
        "{text}"
    );

    let message = live
        .failure("list_saved_queries", json!({ "name": "Daily sales" }))
        .await;
    assert!(
        message.starts_with("2 saved queries are named \"Daily sales\". Use an id instead: "),
        "{message}"
    );

    let text = live
        .text("list_saved_queries", json!({ "name": daily.id }))
        .await;
    assert_eq!(text, "Daily sales, for database reports, a check\nSELECT 1");

    let text = live
        .text("list_saved_queries", json!({ "name": "Long" }))
        .await;
    assert_eq!(
        text,
        format!(
            "Long, for every connection\nSELECT 1;\nSELECT 2 FROM t WHERE x = '{}'",
            "a".repeat(150)
        )
    );

    let text = live
        .text("list_saved_queries", json!({ "name": "Mine" }))
        .await;
    assert_eq!(text, "Mine, for this connection, a check\nSELECT 3");
}
