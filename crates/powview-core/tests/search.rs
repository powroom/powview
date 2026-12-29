//! Integration tests for finding objects by a part of their name. They need `POWVIEW_TEST_DATABASE_URL` (see `common`).

mod common;

use powview_core::admin::error::AdminError;
use powview_core::admin::search::{ObjectKind, SearchMatch, search_objects, words};
use powview_core::query::literal::quote_ident;

/// One line for each object: its kind, its table and name, and its detail.
fn short(found: &[SearchMatch]) -> Vec<String> {
    found
        .iter()
        .map(|object| {
            let table = object
                .table
                .as_deref()
                .map_or(String::new(), |table| format!("{table}."));
            let detail = object
                .detail
                .as_deref()
                .map_or(String::new(), |detail| format!(" {detail}"));
            format!("{} {table}{}{detail}", object.kind.code(), object.name)
        })
        .collect()
}

#[test]
fn a_query_is_split_at_spaces_and_dots() {
    assert_eq!(
        words("public.orders  Status"),
        ["public", "orders", "Status"]
    );
    assert!(words(" . ").is_empty());
}

#[tokio::test]
async fn finds_objects_by_their_words_in_the_full_name() {
    let Some(database) = common::database("search").await else {
        return;
    };
    let cleanup = common::drop_database(&database);
    common::with_cleanup(search_objects_in(&database), cleanup).await;
}

/// The checks of [`finds_objects_by_their_words_in_the_full_name`], in a database of their own.
async fn search_objects_in(database: &str) {
    let mut connection = common::connect_to(database).await.expect("connects");
    let schema = common::unique_name("search");
    let s = quote_ident(&schema);
    common::run_all(
        &mut connection,
        &[
            &format!("CREATE SCHEMA {s}"),
            &format!(
                "CREATE TYPE {s}.order_status AS ENUM ('pending', 'paid', 'shipped', 'delivered', \
                 'cancelled', 'refunded', 'on_hold', 'returned', 'lost', 'archived', 'merged')"
            ),
            &format!("CREATE DOMAIN {s}.positive_amount AS numeric CHECK (VALUE > 0)"),
            &format!("CREATE TYPE {s}.money_pair AS (amount numeric, currency text)"),
            &format!("CREATE TYPE {s}.span AS RANGE (subtype = int4)"),
            &format!(
                "CREATE TABLE {s}.orders (id bigint PRIMARY KEY, status {s}.order_status NOT NULL, \
                 total {s}.positive_amount)"
            ),
            &format!("CREATE INDEX orders_status_idx ON {s}.orders (status)"),
            &format!(
                "CREATE FUNCTION {s}.touch() RETURNS trigger LANGUAGE plpgsql AS \
                 $$ BEGIN RETURN NEW; END $$"
            ),
            &format!(
                "CREATE TRIGGER orders_touch BEFORE UPDATE ON {s}.orders FOR EACH ROW \
                 EXECUTE FUNCTION {s}.touch()"
            ),
            &format!("CREATE TABLE {s}.order_items (order_id bigint REFERENCES {s}.orders (id))"),
            &format!(
                "CREATE FUNCTION {s}.order_total(order_id bigint, tax numeric DEFAULT 0) \
                 RETURNS numeric LANGUAGE sql AS 'SELECT 1::numeric'"
            ),
            &format!(
                "CREATE FUNCTION {s}.order_total(order_id bigint) \
                 RETURNS numeric LANGUAGE sql AS 'SELECT 1::numeric'"
            ),
            &format!("CREATE PROCEDURE {s}.archive_orders() LANGUAGE sql AS 'SELECT 1'"),
            &format!("CREATE SEQUENCE {s}.order_number_seq"),
            &format!("CREATE VIEW {s}.order_totals AS SELECT id, total FROM {s}.orders"),
            &format!(
                "CREATE MATERIALIZED VIEW {s}.order_counts AS SELECT count(*) FROM {s}.orders"
            ),
            &format!(
                "CREATE TABLE {s}.events (id bigint, happened_at date, status text) \
                 PARTITION BY RANGE (happened_at)"
            ),
            &format!(
                "CREATE TABLE {s}.events_2026 PARTITION OF {s}.events \
                 FOR VALUES FROM ('2026-01-01') TO ('2027-01-01')"
            ),
            &format!("CREATE INDEX events_status_idx ON {s}.events (status)"),
        ],
    )
    .await;

    let all = ObjectKind::ALL;
    let amount = format!("{schema}.positive_amount");
    let order_status = format!("{schema}.order_status");

    let (found, total) = search_objects(&mut connection, &["orders"], &all, 200)
        .await
        .expect("search");
    // The procedure has `orders` in its own name, so it is found too, after the names that start
    // with the word.
    assert_eq!(total, 5);
    assert_eq!(
        short(&found),
        [
            "table orders",
            "index orders.orders_pkey",
            "index orders.orders_status_idx",
            "trigger orders.orders_touch",
            "function archive_orders ()",
        ]
    );

    // The column is found by both words, and the index too, because its own name has `orders`.
    let (found, _) = search_objects(&mut connection, &["orders", "status"], &all, 200)
        .await
        .expect("search");
    assert_eq!(
        short(&found),
        [
            format!("column orders.status {order_status}"),
            "index orders.orders_status_idx".to_owned(),
        ]
    );
    assert_eq!(found[0].schema, schema);

    // Only the table name has `orders`, so no column of the table matches it.
    let (found, total) = search_objects(&mut connection, &["ORDERS"], &[ObjectKind::Column], 200)
        .await
        .expect("search");
    assert!(found.is_empty());
    assert_eq!(total, 0);

    let (found, _) = search_objects(&mut connection, &["order_status"], &[ObjectKind::Type], 200)
        .await
        .expect("search");
    assert_eq!(
        short(&found),
        [
            "type order_status enum (pending, paid, shipped, delivered, cancelled, refunded, \
             on_hold, returned, lost, archived, …)"
        ]
    );

    let (found, _) = search_objects(&mut connection, &["positive"], &[ObjectKind::Type], 200)
        .await
        .expect("search");
    assert_eq!(short(&found), ["type positive_amount domain"]);

    let (found, _) = search_objects(&mut connection, &["money"], &[ObjectKind::Type], 200)
        .await
        .expect("search");
    assert_eq!(short(&found), ["type money_pair composite"]);

    let (found, _) = search_objects(&mut connection, &["span"], &[ObjectKind::Type], 200)
        .await
        .expect("search");
    assert_eq!(short(&found), ["type span range"]);

    let (found, _) = search_objects(
        &mut connection,
        &["order_total"],
        &[ObjectKind::Function],
        200,
    )
    .await
    .expect("search");
    assert_eq!(
        short(&found),
        [
            "function order_total (order_id bigint) returns numeric",
            "function order_total (order_id bigint, tax numeric) returns numeric",
        ],
        "functions with the same name follow their arguments"
    );

    let (found, _) = search_objects(&mut connection, &["archive"], &[ObjectKind::Function], 200)
        .await
        .expect("search");
    assert_eq!(short(&found), ["function archive_orders ()"]);

    // A view has columns too, and they are found as the table's are.
    let (found, _) = search_objects(&mut connection, &["total"], &[ObjectKind::Column], 200)
        .await
        .expect("search");
    assert_eq!(
        short(&found),
        [
            format!("column order_totals.total {amount}"),
            format!("column orders.total {amount}"),
        ]
    );

    let (found, _) = search_objects(&mut connection, &["order_number"], &all, 200)
        .await
        .expect("search");
    assert_eq!(short(&found), ["sequence order_number_seq"]);

    let (found, _) = search_objects(&mut connection, &["order_totals"], &all, 200)
        .await
        .expect("search");
    assert_eq!(short(&found), ["view order_totals"]);

    let (found, _) = search_objects(&mut connection, &["order_counts"], &all, 200)
        .await
        .expect("search");
    assert_eq!(short(&found), ["view order_counts materialized view"]);

    // A partitioned table is found, its partitions are not, and neither is the index of a partition.
    let (found, _) = search_objects(&mut connection, &["events"], &all, 200)
        .await
        .expect("search");
    assert_eq!(
        short(&found),
        [
            "table events partitioned table",
            "index events.events_status_idx"
        ]
    );
    let (found, total) = search_objects(&mut connection, &["events_2026"], &all, 200)
        .await
        .expect("search");
    assert!(found.is_empty());
    assert_eq!(total, 0);

    // The internal triggers of the foreign key are left out.
    let (found, total) = search_objects(&mut connection, &["ri_constraint"], &all, 200)
        .await
        .expect("search");
    assert!(found.is_empty());
    assert_eq!(total, 0);

    // The row type of a table and its array type are not types.
    let (found, total) = search_objects(&mut connection, &["orders"], &[ObjectKind::Type], 200)
        .await
        .expect("search");
    assert!(found.is_empty(), "{:?}", short(&found));
    assert_eq!(total, 0);

    // The limit cuts the list, and the total still counts every match.
    let (found, total) = search_objects(&mut connection, &["orders"], &all, 2)
        .await
        .expect("search");
    assert_eq!(found.len(), 2);
    assert_eq!(total, 5);

    let refused = search_objects(&mut connection, &[], &all, 200).await;
    assert!(
        matches!(refused, Err(AdminError::Refused(message)) if message == "Give a part of a name.")
    );
    let refused = search_objects(&mut connection, &["orders"], &[], 200).await;
    assert!(matches!(refused, Err(AdminError::Refused(_))));
}

#[tokio::test]
async fn the_objects_on_a_table_of_an_extension_are_left_out() {
    let Some(mut connection) = common::transaction().await else {
        return;
    };
    // PostgreSQL records only the table as a member, not its index and its trigger.
    common::run_all(
        &mut connection,
        &[
            "CREATE TABLE extension_jobs (id integer PRIMARY KEY)",
            "CREATE FUNCTION jobs_changed() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END'",
            "CREATE TRIGGER extension_jobs_trigger AFTER INSERT ON extension_jobs
               FOR EACH ROW EXECUTE FUNCTION jobs_changed()",
        ],
    )
    .await;
    let search = ["extension_jobs"];
    let (found, _) = search_objects(&mut connection, &search, &ObjectKind::ALL, 200)
        .await
        .expect("search");
    assert_eq!(
        short(&found),
        [
            "table extension_jobs",
            "index extension_jobs.extension_jobs_pkey",
            "trigger extension_jobs.extension_jobs_trigger"
        ]
    );
    common::execute(
        &mut connection,
        "ALTER EXTENSION plpgsql ADD TABLE extension_jobs",
    )
    .await;
    let (found, total) = search_objects(&mut connection, &search, &ObjectKind::ALL, 200)
        .await
        .expect("search");
    assert!(found.is_empty(), "{:?}", short(&found));
    assert_eq!(total, 0);
}
