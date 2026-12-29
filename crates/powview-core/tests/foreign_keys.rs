//! Integration tests for the foreign keys and for the object that a name means. They need
//! `POWVIEW_TEST_DATABASE_URL` (see `common`).

mod common;

use powview_core::admin::foreign_keys::{foreign_keys_of, list_foreign_keys};
use powview_core::admin::lookup::{FoundObject, find_object};
use powview_core::query::literal::quote_ident;

/// The tables of the test: customers, orders with keys of one and of several columns, a partitioned
/// table with a foreign key, and a table with a key that is not checked yet.
const TABLES: &str = "
    CREATE TABLE {s}.customers (id int PRIMARY KEY);
    CREATE TABLE {s}.orders (id int PRIMARY KEY,
                             customer_id int REFERENCES {s}.customers(id) ON DELETE CASCADE);
    CREATE TABLE {s}.lines (order_id int, line int, PRIMARY KEY (order_id, line));
    CREATE TABLE {s}.notes (order_id int REFERENCES {s}.orders(id) ON DELETE SET NULL);
    CREATE TABLE {s}.refs (a int, b int);
    ALTER TABLE {s}.refs ADD CONSTRAINT refs_lines_fkey FOREIGN KEY (a, b)
          REFERENCES {s}.lines (order_id, line) NOT VALID;
    CREATE TABLE {s}.events (id int, order_id int, at date, PRIMARY KEY (id, at))
          PARTITION BY RANGE (at);
    CREATE TABLE {s}.events_2020 PARTITION OF {s}.events
          FOR VALUES FROM ('2020-01-01') TO ('2021-01-01');
    ALTER TABLE {s}.events ADD CONSTRAINT events_order_fkey FOREIGN KEY (order_id)
          REFERENCES {s}.orders (id);
";

/// One line for a foreign key, in the form the assertions compare.
fn summary(key: &powview_core::admin::foreign_keys::ForeignKeyInfo) -> String {
    format!(
        "{}.{}({}) -> {}.{}({}) {:?} valid={}",
        key.from_schema,
        key.from_table,
        key.from_columns.join(","),
        key.to_schema,
        key.to_table,
        key.to_columns.join(","),
        key.on_delete,
        key.validated,
    )
}

#[tokio::test]
async fn lists_keys_of_a_schema_with_their_delete_rules() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "fk_list").await;
    let mut connection = common::connect().await.expect("connects");
    common::run(&pool, &TABLES.replace("{s}", &quote_ident(&schema))).await;

    let keys = list_foreign_keys(&mut connection, Some(&schema))
        .await
        .expect("lists");
    let summaries: Vec<String> = keys.iter().map(summary).collect();
    // The partition repeats the key of its parent, so only the parent's key is listed.
    assert_eq!(
        summaries,
        [
            format!("{schema}.events(order_id) -> {schema}.orders(id) NoAction valid=true"),
            format!("{schema}.notes(order_id) -> {schema}.orders(id) SetNull valid=true"),
            format!("{schema}.orders(customer_id) -> {schema}.customers(id) Cascade valid=true"),
            format!("{schema}.refs(a,b) -> {schema}.lines(order_id,line) NoAction valid=false"),
        ]
    );
    assert_eq!(keys[3].name, "refs_lines_fkey");
    assert!(
        list_foreign_keys(&mut connection, Some(&format!("{schema}_none")))
            .await
            .expect("lists")
            .is_empty()
    );
}

#[tokio::test]
async fn lists_the_keys_that_point_to_and_from_a_table() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "fk_of").await;
    let mut connection = common::connect().await.expect("connects");
    common::run(&pool, &TABLES.replace("{s}", &quote_ident(&schema))).await;

    let Some(FoundObject::Relation(orders)) =
        find_object(&mut connection, &format!("{}.orders", quote_ident(&schema)))
            .await
            .expect("finds")
    else {
        panic!("orders is a table");
    };
    let keys: Vec<String> = foreign_keys_of(&mut connection, orders.oid)
        .await
        .expect("lists")
        .iter()
        .map(summary)
        .collect();
    assert_eq!(
        keys,
        [
            format!("{schema}.events(order_id) -> {schema}.orders(id) NoAction valid=true"),
            format!("{schema}.notes(order_id) -> {schema}.orders(id) SetNull valid=true"),
            format!("{schema}.orders(customer_id) -> {schema}.customers(id) Cascade valid=true"),
        ]
    );
}

#[tokio::test]
async fn finds_what_a_name_means() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "lookup_objects").await;
    let s = quote_ident(&schema);
    let mut connection = common::connect().await.expect("connects");
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {s}.orders (id int PRIMARY KEY, customer_id int);
             CREATE INDEX orders_customer_idx ON {s}.orders (customer_id);
             CREATE SEQUENCE {s}.orders_seq;
             CREATE TYPE {s}.order_status AS ENUM ('pending');
             CREATE FUNCTION {s}.total(a integer) RETURNS integer LANGUAGE sql AS 'SELECT a';
             CREATE FUNCTION {s}.total(a text) RETURNS text LANGUAGE sql AS 'SELECT a';"
        ),
    )
    .await;

    assert!(matches!(
        find_object(&mut connection, &format!("{s}.orders")).await.expect("finds"),
        Some(FoundObject::Relation(relation)) if relation.name == "orders"
    ));
    assert!(matches!(
        find_object(&mut connection, &format!("{s}.orders_customer_idx"))
            .await
            .expect("finds"),
        Some(FoundObject::Index(_))
    ));
    assert!(matches!(
        find_object(&mut connection, &format!("{s}.orders_seq"))
            .await
            .expect("finds"),
        Some(FoundObject::Sequence(_))
    ));
    assert!(matches!(
        find_object(&mut connection, &format!("{s}.order_status"))
            .await
            .expect("finds"),
        Some(FoundObject::Type(_))
    ));
    // Without argument types every overload is found, with them only the one that matches.
    let Some(FoundObject::Functions(all)) = find_object(&mut connection, &format!("{s}.total"))
        .await
        .expect("finds")
    else {
        panic!("total is a function");
    };
    assert_eq!(all.len(), 2);
    let Some(FoundObject::Functions(one)) =
        find_object(&mut connection, &format!("{s}.total(integer)"))
            .await
            .expect("finds")
    else {
        panic!("total(integer) is a function");
    };
    assert_eq!(one.len(), 1);
    assert!(all.contains(&one[0]));
    assert!(
        find_object(&mut connection, &format!("{s}.total(bigint)"))
            .await
            .expect("finds")
            .is_none()
    );

    // A name on the search path needs no schema.
    common::execute(&mut connection, &format!("SET search_path = {s}")).await;
    let Some(FoundObject::Functions(on_path)) =
        find_object(&mut connection, "total").await.expect("finds")
    else {
        panic!("total is on the search path");
    };
    assert_eq!(on_path, all);

    // A base type is not an object here, and a name that is nothing is not found.
    assert!(
        find_object(&mut connection, "integer")
            .await
            .expect("finds")
            .is_none()
    );
    assert!(
        find_object(&mut connection, &format!("{s}.nothing"))
            .await
            .expect("finds")
            .is_none()
    );
}
