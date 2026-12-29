//! Integration tests of `compare_schemas`: what a structure reads, and how two of them compare.
//!
//! They need a PostgreSQL superuser. Set `POWVIEW_TEST_DATABASE_URL` (see `docs/development.md`).
//! Without the variable every test returns early. Each test runs in a transaction that is never
//! committed, so the schemas it creates are gone when the connection closes.

mod common;

use powview_core::admin::compare_schemas::{
    Difference, Key, Kind, Structure, differences, read_structure,
};
use powview_core::admin::error::AdminError;
use powview_core::postgres::Connection;

/// The statements that create a schema with tables, a view, functions, a trigger, a policy, a
/// serial column, an enum, a domain, a composite type, a sequence and a foreign key. Nothing in
/// them names the schema, except the schema itself.
fn shop(schema: &str) -> Vec<String> {
    [
        "CREATE SCHEMA {s}",
        "CREATE TYPE {s}.order_status AS ENUM ('pending', 'paid')",
        "CREATE DOMAIN {s}.positive AS integer NOT NULL CHECK (VALUE > 0)",
        "CREATE TYPE {s}.address AS (street text, zip integer)",
        "CREATE SEQUENCE {s}.invoice_seq START 10",
        "CREATE TABLE {s}.customers (id serial PRIMARY KEY, email text UNIQUE,
            status {s}.order_status DEFAULT 'pending', credit {s}.positive, home {s}.address)",
        "CREATE TABLE {s}.orders (id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
            customer_id integer NOT NULL REFERENCES {s}.customers(id) ON DELETE CASCADE,
            total numeric(12,2) DEFAULT 0, gross numeric GENERATED ALWAYS AS (total * 2) STORED,
            placed_at timestamptz)",
        "CREATE INDEX orders_customer ON {s}.orders (customer_id)",
        "CREATE VIEW {s}.paid_orders AS SELECT o.id, o.total FROM {s}.orders o
            JOIN {s}.customers c ON c.id = o.customer_id",
        "CREATE FUNCTION {s}.order_total(bigint) RETURNS numeric LANGUAGE plpgsql AS $$
            BEGIN RETURN (SELECT total FROM orders WHERE id = $1); END $$",
        "CREATE FUNCTION {s}.touch() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN NEW.placed_at := now(); RETURN NEW; END $$",
        "CREATE TRIGGER orders_touch BEFORE INSERT ON {s}.orders
            FOR EACH ROW EXECUTE FUNCTION {s}.touch()",
        "ALTER TABLE {s}.orders ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY own_rows ON {s}.orders FOR SELECT TO PUBLIC USING (total >= 0)",
    ]
    .iter()
    .map(|statement| statement.replace("{s}", schema))
    .collect()
}

/// Runs statements on the connection, one after the other.
async fn run_statements(connection: &mut Connection, statements: &[String]) {
    for statement in statements {
        common::execute(connection, statement).await;
    }
}

/// A key that is written as the answer writes it.
fn key(kind: Kind, table: Option<&str>, name: &str) -> Key {
    Key {
        kind,
        table: table.map(str::to_owned),
        name: name.to_owned(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_search_path_decides_what_the_definitions_leave_out() {
    let Some(mut connection) = common::transaction().await else {
        return;
    };
    run_statements(&mut connection, &shop("sales_eu")).await;
    // The header of a function, the table of an index and the table of a trigger carry the schema
    // in any case. The function of a trigger and the view follow the search path.
    let function = on_search_path(
        &mut connection,
        "SELECT pg_get_functiondef('sales_eu.order_total(bigint)'::regprocedure) AS definition",
    )
    .await;
    assert!(
        function.starts_with("CREATE OR REPLACE FUNCTION sales_eu.order_total(bigint)"),
        "{function}"
    );
    let index = on_search_path(
        &mut connection,
        "SELECT pg_get_indexdef('sales_eu.orders_customer'::regclass) AS definition",
    )
    .await;
    assert!(index.contains(" ON sales_eu.orders USING btree"), "{index}");
    let trigger = on_search_path(
        &mut connection,
        "SELECT pg_get_triggerdef(t.oid) AS definition FROM pg_trigger t
          WHERE t.tgname = 'orders_touch'",
    )
    .await;
    assert!(trigger.contains(" ON sales_eu.orders "), "{trigger}");
    assert!(trigger.ends_with("EXECUTE FUNCTION touch()"), "{trigger}");
    let view = on_search_path(
        &mut connection,
        "SELECT pg_get_viewdef('sales_eu.paid_orders'::regclass) AS definition",
    )
    .await;
    assert!(
        view.contains("(orders o") && !view.contains("sales_eu."),
        "{view}"
    );
}

/// The text of a definition, with `sales_eu` and `pg_catalog` on the search path.
async fn on_search_path(connection: &mut Connection, sql: &str) -> String {
    common::execute(
        connection,
        "SELECT set_config('search_path', '\"sales_eu\", pg_catalog', true)",
    )
    .await;
    connection
        .query_one(sql, &[])
        .await
        .expect("a definition")
        .get("definition")
        .expect("text")
}

#[tokio::test(flavor = "multi_thread")]
async fn two_schemas_with_the_same_content_under_other_names_are_equal() {
    let Some(mut connection) = common::transaction().await else {
        return;
    };
    run_statements(&mut connection, &shop("sales_eu")).await;
    run_statements(&mut connection, &shop("sales_us")).await;
    let left = read_structure(&mut connection, Some("sales_eu"))
        .await
        .expect("sales_eu reads");
    let right = read_structure(&mut connection, Some("sales_us"))
        .await
        .expect("sales_us reads");
    assert_eq!(left.objects.len(), 26, "{:#?}", left.objects);
    assert!(
        differences(&left, &right).is_empty(),
        "{:#?}",
        differences(&left, &right)
    );
    let gross = left
        .objects
        .get(&key(Kind::Column, Some("orders"), "gross"))
        .expect("the generated column");
    assert_eq!(
        gross,
        "numeric generated always as ((total * (2)::numeric)) stored"
    );
    let status = left
        .objects
        .get(&key(Kind::Column, Some("customers"), "status"))
        .expect("the enum column");
    assert_eq!(status, "order_status default 'pending'::order_status");
}

#[tokio::test(flavor = "multi_thread")]
async fn each_kind_of_change_is_listed_once_in_the_order_of_the_answer() {
    let Some(mut connection) = common::transaction().await else {
        return;
    };
    run_statements(&mut connection, &shop("sales_eu")).await;
    run_statements(&mut connection, &shop("sales_us")).await;
    run_statements(
        &mut connection,
        &[
            "CREATE MATERIALIZED VIEW sales_eu.stock AS SELECT 1 AS n".to_owned(),
            "CREATE AGGREGATE sales_eu.biggest(integer) (SFUNC = int4larger, STYPE = integer)"
                .to_owned(),
        ],
    )
    .await;
    let changes = [
        "ALTER TABLE sales_us.customers ADD COLUMN note text",
        "ALTER TABLE sales_us.customers DROP CONSTRAINT customers_email_key",
        "ALTER TABLE sales_us.orders ALTER COLUMN total SET DEFAULT 1",
        "DROP INDEX sales_us.orders_customer",
        "CREATE MATERIALIZED VIEW sales_us.stock AS SELECT 2 AS n",
        "DROP VIEW sales_us.paid_orders",
        "CREATE VIEW sales_us.paid_orders AS SELECT o.id FROM sales_us.orders o",
        "CREATE OR REPLACE FUNCTION sales_us.order_total(bigint) RETURNS numeric LANGUAGE plpgsql AS $$
            BEGIN RETURN (SELECT total + 0 FROM orders WHERE id = $1); END $$",
        "ALTER TABLE sales_us.orders DISABLE TRIGGER orders_touch",
        "DROP POLICY own_rows ON sales_us.orders",
        "CREATE POLICY own_rows ON sales_us.orders FOR SELECT TO PUBLIC USING (total > 0)",
        "ALTER TYPE sales_us.order_status ADD VALUE 'shipped'",
        "ALTER SEQUENCE sales_us.invoice_seq INCREMENT BY 2",
        "ALTER DOMAIN sales_us.positive DROP NOT NULL",
        "ALTER TYPE sales_us.address ADD ATTRIBUTE city text",
        "CREATE TABLE sales_us.import_staging (id integer)",
        "CREATE FUNCTION sales_us.only_us() RETURNS integer LANGUAGE sql AS $$ SELECT 1 $$",
        "CREATE PROCEDURE sales_us.do_it() LANGUAGE sql AS $$ SELECT 1 $$",
    ];
    run_statements(&mut connection, &changes.map(str::to_owned)).await;
    let left = read_structure(&mut connection, Some("sales_eu"))
        .await
        .expect("sales_eu reads");
    let right = read_structure(&mut connection, Some("sales_us"))
        .await
        .expect("sales_us reads");
    let found = differences(&left, &right);
    let shown: Vec<(&str, &str)> = found
        .iter()
        .map(|found| {
            let sign = match found {
                Difference::OnlyLeft(_) => "-",
                Difference::OnlyRight(_) => "+",
                Difference::Changed { .. } => "~",
            };
            (sign, found.key().name.as_str())
        })
        .collect();
    assert_eq!(
        shown,
        [
            ("+", "import_staging"),
            ("+", "note"),
            ("-", "customers_email_key"),
            ("~", "total"),
            ("-", "orders_customer"),
            ("~", "orders_touch"),
            ("~", "own_rows"),
            ("~", "paid_orders"),
            ("~", "stock"),
            ("+", "only_us()"),
            ("~", "order_total(bigint)"),
            ("+", "do_it()"),
            ("-", "biggest(integer)"),
            ("~", "invoice_seq"),
            ("~", "order_status"),
            ("~", "positive"),
            ("~", "address"),
        ],
        "{found:#?}"
    );
    let function = found
        .iter()
        .find(|found| found.key().name == "order_total(bigint)")
        .expect("the function changed");
    let Difference::Changed { left, right, .. } = function else {
        panic!("the function changed: {found:#?}");
    };
    assert!(
        left.starts_with("CREATE OR REPLACE FUNCTION order_total(bigint)"),
        "{left}"
    );
    assert!(right.contains("total + 0"), "{right}");
    let trigger = found
        .iter()
        .find(|found| found.key().name == "orders_touch")
        .expect("the trigger changed");
    let Difference::Changed { right, .. } = trigger else {
        panic!("the trigger changed: {found:#?}");
    };
    assert!(right.ends_with(" disabled"), "{right}");
}

#[tokio::test(flavor = "multi_thread")]
async fn unique_indexes_row_security_and_range_types_are_compared() {
    let Some(mut connection) = common::transaction().await else {
        return;
    };
    for schema in ["sales_eu", "sales_us"] {
        let statements = [
            "CREATE SCHEMA {s}",
            "CREATE TABLE {s}.a (id integer, code text)",
            // The foreign key of `b` names this index, which is not one of a constraint.
            "CREATE UNIQUE INDEX a_id ON {s}.a (id)",
            "CREATE TABLE {s}.b (a_id integer REFERENCES {s}.a (id))",
            "CREATE INDEX a_code ON {s}.a (code)",
            "CREATE TYPE {s}.span AS RANGE (subtype = numeric)",
        ]
        .map(|statement| statement.replace("{s}", schema));
        run_statements(&mut connection, &statements).await;
    }
    let left = read_structure(&mut connection, Some("sales_eu"))
        .await
        .expect("sales_eu reads");
    assert_eq!(
        left.objects.get(&key(Kind::Index, Some("a"), "a_id")),
        Some(&"UNIQUE USING btree (id)".to_owned())
    );
    assert_eq!(
        left.objects.get(&key(Kind::Range, None, "span")),
        Some(&"of numeric".to_owned())
    );
    assert_eq!(
        left.count(Kind::Function),
        0,
        "the functions of a range type belong to the type: {:#?}",
        left.objects
    );
    let changes = [
        "DROP INDEX sales_us.a_code",
        "CREATE UNIQUE INDEX a_code ON sales_us.a (code)",
        "ALTER TABLE sales_us.a ENABLE ROW LEVEL SECURITY",
        "DROP TYPE sales_us.span",
        "CREATE TYPE sales_us.span AS RANGE (subtype = bigint)",
    ];
    run_statements(&mut connection, &changes.map(str::to_owned)).await;
    let right = read_structure(&mut connection, Some("sales_us"))
        .await
        .expect("sales_us reads");
    let found = differences(&left, &right);
    let changed: Vec<&str> = found
        .iter()
        .map(|found| match found {
            Difference::Changed { key, .. } => key.name.as_str(),
            other => panic!("the object is on both sides: {other:?}"),
        })
        .collect();
    assert_eq!(changed, ["a", "a_code", "span"], "{found:#?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn partitions_show_their_key_and_bounds_and_leave_out_what_the_parent_gives() {
    let Some(mut connection) = common::transaction().await else {
        return;
    };
    let statements: Vec<String> = [
        "CREATE SCHEMA parted",
        "CREATE TABLE parted.events (id bigint, at date, source text DEFAULT 'web',
           PRIMARY KEY (id, at), CONSTRAINT events_source CHECK (source <> '')) PARTITION BY RANGE (at)",
        "CREATE TABLE parted.events_2026 PARTITION OF parted.events
           FOR VALUES FROM ('2026-01-01') TO ('2027-01-01')",
        "CREATE INDEX events_at ON parted.events (at)",
        "ALTER TABLE parted.events_2026 ALTER COLUMN source SET DEFAULT 'import'",
    ]
    .map(str::to_owned)
    .to_vec();
    run_statements(&mut connection, &statements).await;
    let structure = read_structure(&mut connection, Some("parted"))
        .await
        .expect("parted reads");
    assert_eq!(
        structure.objects.get(&key(Kind::Table, None, "events")),
        Some(&"partitioned table partition by RANGE (at)".to_owned())
    );
    assert_eq!(
        structure
            .objects
            .get(&key(Kind::Table, None, "events_2026")),
        Some(
            &"table partition of events FOR VALUES FROM ('2026-01-01') TO ('2027-01-01')"
                .to_owned()
        )
    );
    assert!(
        !structure
            .objects
            .keys()
            .any(|key| key.kind == Kind::Constraint && key.table.as_deref() == Some("events_2026")),
        "the primary key and the checks of a partition come from its parent"
    );
    let columns: Vec<(&str, &str)> = structure
        .objects
        .iter()
        .filter(|(key, _)| key.kind == Kind::Column && key.table.as_deref() == Some("events_2026"))
        .map(|(key, definition)| (key.name.as_str(), definition.as_str()))
        .collect();
    assert_eq!(
        columns,
        [("source", "text default 'import'::text")],
        "only a column with its own default is the partition's"
    );
    assert_eq!(structure.count(Kind::Index), 1, "{:#?}", structure.objects);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_table_of_an_extension_is_left_out_with_everything_on_it() {
    let Some(mut connection) = common::transaction().await else {
        return;
    };
    let mut statements = shop("sales_eu");
    // PostgreSQL records only the table as a member, not what is on it.
    statements.push("ALTER EXTENSION plpgsql ADD TABLE sales_eu.orders".to_owned());
    run_statements(&mut connection, &statements).await;
    let structure = read_structure(&mut connection, Some("sales_eu"))
        .await
        .expect("sales_eu reads");
    let on_orders: Vec<&Key> = structure
        .objects
        .keys()
        .filter(|key| key.name == "orders" || key.table.as_deref() == Some("orders"))
        .collect();
    assert!(on_orders.is_empty(), "{on_orders:?}");
    assert_eq!(structure.count(Kind::Table), 1, "{:#?}", structure.objects);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_schema_is_refused_and_the_whole_database_has_schema_names() {
    let Some(mut connection) = common::transaction().await else {
        return;
    };
    run_statements(&mut connection, &shop("sales_eu")).await;
    let missing = read_structure(&mut connection, Some("no_such_schema")).await;
    assert!(
        matches!(&missing, Err(AdminError::NotFound(message)) if message == "There is no user schema \"no_such_schema\"."),
        "{missing:?}"
    );
    let whole: Structure = read_structure(&mut connection, None)
        .await
        .expect("the whole database reads");
    assert!(
        whole
            .objects
            .contains_key(&key(Kind::Schema, None, "sales_eu"))
    );
    assert!(
        whole
            .objects
            .contains_key(&key(Kind::Table, None, "sales_eu.customers"))
    );
    assert!(
        whole
            .objects
            .contains_key(&key(Kind::Function, None, "sales_eu.order_total(bigint)"))
    );
}
