//! Integration tests for grid reads: the view query, one page of rows and a
//! row count. They need `POWVIEW_TEST_DATABASE_URL` (see `common`).

mod common;

use std::time::{Duration, Instant};

use postgres_types::{ToSql, Type};
use powview_core::admin::introspect::{RowIdentity, relation_details};
use powview_core::postgres::{Cell, ConnectOptions, PgError, Pool, Query};
use powview_core::query::data::{CountRequest, CountResult, RowsRequest, count_rows, fetch_rows};
use powview_core::query::literal::quote_ident;
use powview_core::query::pg_types::ValueKind;
use powview_core::query::view::{
    Filter, FilterOperator, RowFilter, Sort, SortDirection, TableView, ViewError,
};

use common::text;

fn filter(column: &str, op: FilterOperator, value: Option<&str>) -> Filter {
    Filter {
        column: column.to_owned(),
        op,
        value: value.map(str::to_owned),
    }
}

fn qualified(schema: &str, table: &str) -> String {
    format!("{}.{}", quote_ident(schema), quote_ident(table))
}

fn rows_request(schema: &str, table: &str, page: u64, page_size: usize) -> RowsRequest {
    RowsRequest {
        schema: schema.to_owned(),
        table: table.to_owned(),
        page,
        page_size,
        view: TableView::default(),
    }
}

fn count_request(schema: &str, table: &str) -> CountRequest {
    CountRequest {
        schema: schema.to_owned(),
        table: table.to_owned(),
        rows: RowFilter::default(),
    }
}

/// A table with six rows: a primary key, text and numeric columns, a null and
/// a LIKE wildcard in the data.
async fn shop(pool: &Pool, tag: &str) -> String {
    let schema = common::schema(pool, tag).await;
    common::run(
        pool,
        &format!(
            "CREATE TABLE {s}.orders (
               id int PRIMARY KEY,
               status text,
               name text,
               total numeric,
               active boolean
             );
             INSERT INTO {s}.orders (id, status, name, total, active) VALUES
               (1, 'paid', 'Ann', 10, true),
               (2, 'paid', 'Bo', NULL, false),
               (3, 'shipped', 'Cy', 30, true),
               (4, NULL, '50%_off\\x', 40, false),
               (5, 'paid', '50ZZoff', 50, true),
               (42, 'pending', 'Ada', 42, true)",
            s = quote_ident(&schema)
        ),
    )
    .await;
    schema
}

async fn count(pool: &Pool, request: &CountRequest) -> CountResult {
    count_rows(pool, request)
        .await
        .unwrap_or_else(|error| panic!("count failed: {error}"))
}

#[tokio::test]
async fn fetch_rows_pages_sorts_and_reports_fields() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = shop(&pool, "grid_page").await;

    let mut request = rows_request(&schema, "orders", 1, 2);
    let first = fetch_rows(&pool, &request).await.expect("page reads");
    assert_eq!(
        first.sql,
        format!(
            "SELECT * FROM {} ORDER BY \"id\" LIMIT 3 OFFSET 0",
            qualified(&schema, "orders")
        )
    );
    assert!(first.has_more);
    assert_eq!(first.row_keys, None);
    assert_eq!(
        first.rows,
        [
            vec![
                text("1"),
                text("paid"),
                text("Ann"),
                text("10"),
                Cell::Bool(true)
            ],
            vec![
                text("2"),
                text("paid"),
                text("Bo"),
                Cell::Null,
                Cell::Bool(false)
            ],
        ]
    );
    assert_eq!(
        first
            .fields
            .iter()
            .map(|field| (
                field.name.as_str(),
                field.type_oid,
                field.type_name.as_str(),
                field.kind,
            ))
            .collect::<Vec<_>>(),
        [
            ("id", 23, "int4", ValueKind::Number),
            ("status", 25, "text", ValueKind::Text),
            ("name", 25, "text", ValueKind::Text),
            ("total", 1700, "numeric", ValueKind::Number),
            ("active", 16, "bool", ValueKind::Boolean),
        ]
    );

    request.page = 2;
    let second = fetch_rows(&pool, &request).await.expect("page reads");
    assert_eq!(second.rows[0][0], text("3"));
    assert_eq!(second.rows[1][0], text("4"));
    assert!(second.has_more);

    request.page = 3;
    let third = fetch_rows(&pool, &request).await.expect("page reads");
    assert_eq!(third.rows[0][0], text("5"));
    assert_eq!(third.rows[1][0], text("42"));
    assert!(!third.has_more);

    request.page = 1;
    request.view.sort = vec![Sort {
        column: "id".to_owned(),
        direction: SortDirection::Desc,
    }];
    let descending = fetch_rows(&pool, &request)
        .await
        .expect("sorted page reads");
    assert_eq!(
        descending.sql,
        format!(
            "SELECT * FROM {} ORDER BY \"id\" DESC NULLS LAST LIMIT 3 OFFSET 0",
            qualified(&schema, "orders")
        )
    );
    assert_eq!(descending.rows[0][0], text("42"));
    assert_eq!(descending.rows[1][0], text("5"));

    request.view.sort = vec![Sort {
        column: "total".to_owned(),
        direction: SortDirection::Asc,
    }];
    let nulls_first = fetch_rows(&pool, &request)
        .await
        .expect("sorted page reads");
    assert_eq!(nulls_first.rows[0][0], text("2"));
    assert_eq!(nulls_first.rows[1][0], text("1"));

    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn filters_search_and_raw_where_select_the_right_rows() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = shop(&pool, "grid_filter").await;

    let mut request = count_request(&schema, "orders");
    assert_eq!(count(&pool, &request).await.count, Some(6));

    request.rows.filters = vec![filter("status", FilterOperator::Eq, Some("paid"))];
    let exact = count(&pool, &request).await;
    assert_eq!((exact.count, exact.exact), (Some(3), true));

    request.rows.filters = vec![filter("status", FilterOperator::Neq, Some("paid"))];
    assert_eq!(count(&pool, &request).await.count, Some(3));

    request.rows.filters = vec![filter("status", FilterOperator::IsNull, None)];
    assert_eq!(count(&pool, &request).await.count, Some(1));

    request.rows.filters = vec![filter("status", FilterOperator::NotNull, None)];
    assert_eq!(count(&pool, &request).await.count, Some(5));

    request.rows.filters = vec![filter("total", FilterOperator::Gte, Some("40"))];
    assert_eq!(count(&pool, &request).await.count, Some(3));

    request.rows.filters = vec![filter("total", FilterOperator::Lt, Some("30"))];
    assert_eq!(count(&pool, &request).await.count, Some(1));

    request.rows.filters = vec![filter("name", FilterOperator::Contains, Some("50%_off"))];
    assert_eq!(count(&pool, &request).await.count, Some(1));

    request.rows.filters = vec![filter("name", FilterOperator::NotContains, Some("50%_off"))];
    assert_eq!(count(&pool, &request).await.count, Some(5));

    request.rows.filters = vec![filter("name", FilterOperator::StartsWith, Some("An"))];
    assert_eq!(count(&pool, &request).await.count, Some(1));

    request.rows.filters = vec![filter("name", FilterOperator::EndsWith, Some("a"))];
    assert_eq!(count(&pool, &request).await.count, Some(1));

    request.rows.filters = vec![filter(
        "status",
        FilterOperator::In,
        Some(" paid, shipped,, "),
    )];
    assert_eq!(count(&pool, &request).await.count, Some(4));

    request.rows.filters = vec![filter("status", FilterOperator::In, Some(" , "))];
    let empty = count(&pool, &request).await;
    assert_eq!((empty.count, empty.exact), (Some(0), true));

    request.rows.filters = Vec::new();
    request.rows.search = Some("ada".to_owned());
    assert_eq!(count(&pool, &request).await.count, Some(1));

    request.rows.search = None;
    request.rows.where_clause = Some("  total > 40 \u{00A0}".to_owned());
    assert_eq!(count(&pool, &request).await.count, Some(2));

    let mut page = rows_request(&schema, "orders", 1, 50);
    page.view.rows.search = Some("ada".to_owned());
    let found = fetch_rows(&pool, &page).await.expect("search reads");
    assert_eq!(found.rows.len(), 1);
    assert_eq!(found.rows[0][0], text("42"));
    assert_eq!(found.rows[0][2], text("Ada"));

    page.view.rows.search = None;
    page.view.rows.where_clause = Some("total > 40".to_owned());
    let found = fetch_rows(&pool, &page).await.expect("where reads");
    assert_eq!(found.rows.len(), 2);
    assert_eq!(found.rows[0][0], text("5"));
    assert_eq!(found.rows[1][0], text("42"));

    page.view.rows.filters = vec![
        filter("status", FilterOperator::Eq, Some("paid")),
        filter("total", FilterOperator::Gt, Some("20")),
    ];
    page.view.rows.where_clause = Some("total > 20".to_owned());
    let found = fetch_rows(&pool, &page).await.expect("combined reads");
    assert_eq!(found.rows.len(), 1);
    assert_eq!(found.rows[0][0], text("5"));

    page.view.rows.where_clause = None;
    page.view.rows.filters = vec![filter("name", FilterOperator::Contains, Some("50%_off"))];
    let found = fetch_rows(&pool, &page).await.expect("escaped LIKE reads");
    assert_eq!(found.rows.len(), 1);
    assert_eq!(found.rows[0][0], text("4"));

    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn a_table_without_a_primary_key_is_addressed_by_its_row_address() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "grid_ctid").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.heap (name text);
             INSERT INTO {}.heap VALUES ('a'), ('b'), ('c')",
            quote_ident(&schema),
            quote_ident(&schema)
        ),
    )
    .await;
    // The name is a plain identifier, so it needs no escaping inside the quotes.
    let oid = common::rows(
        &pool,
        &format!(
            "SELECT '{}'::regclass::oid::text",
            qualified(&schema, "heap")
        ),
    )
    .await;

    let mut request = rows_request(&schema, "heap", 1, 2);
    let first = fetch_rows(&pool, &request).await.expect("page reads");
    assert_eq!(
        first.sql,
        format!(
            "SELECT *, tableoid, ctid, xmin FROM {} ORDER BY tableoid, ctid LIMIT 3 OFFSET 0",
            qualified(&schema, "heap")
        )
    );
    assert_eq!(first.rows, [vec![text("a")], vec![text("b")]]);
    let keys = first.row_keys.expect("row addresses are returned");
    assert_eq!(keys.len(), 2);
    assert_ne!(keys[0].ctid, keys[1].ctid);
    for key in &keys {
        assert_eq!(text(&key.tableoid), oid[0][0], "{key:?}");
        assert!(
            key.ctid.starts_with('(') && key.ctid.ends_with(')'),
            "{key:?}"
        );
        assert!(key.xmin.parse::<u32>().is_ok(), "{key:?}");
    }
    assert_eq!(
        first
            .fields
            .iter()
            .map(|field| field.name.as_str())
            .collect::<Vec<_>>(),
        ["name"]
    );
    assert!(first.has_more);

    request.page = 2;
    let second = fetch_rows(&pool, &request).await.expect("page reads");
    assert_eq!(second.rows, [vec![text("c")]]);
    assert_eq!(
        second.row_keys.expect("row addresses are returned").len(),
        1
    );
    assert!(!second.has_more);

    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn an_empty_table_without_a_primary_key_has_fields_but_no_row_addresses() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "grid_empty_heap").await;
    common::run(
        &pool,
        &format!("CREATE TABLE {}.heap (name text)", quote_ident(&schema)),
    )
    .await;

    let result = fetch_rows(&pool, &rows_request(&schema, "heap", 1, 10))
        .await
        .expect("page reads");
    assert!(result.rows.is_empty());
    assert_eq!(result.row_keys, Some(Vec::new()));
    assert_eq!(
        result
            .fields
            .iter()
            .map(|field| field.name.as_str())
            .collect::<Vec<_>>(),
        ["name"]
    );
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn an_empty_result_still_has_fields_and_paging_offsets_are_exact() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "grid_empty").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.empty (id int PRIMARY KEY, name text)",
            quote_ident(&schema)
        ),
    )
    .await;

    let request = rows_request(&schema, "empty", 1, 5000);
    let result = fetch_rows(&pool, &request).await.expect("page reads");
    assert_eq!(
        result.sql,
        format!(
            "SELECT * FROM {} ORDER BY \"id\" LIMIT 5001 OFFSET 0",
            qualified(&schema, "empty")
        )
    );
    assert!(result.rows.is_empty());
    assert!(!result.has_more);
    assert_eq!(
        result
            .fields
            .iter()
            .map(|field| field.name.as_str())
            .collect::<Vec<_>>(),
        ["id", "name"]
    );

    let request = rows_request(&schema, "empty", 2, 2);
    let result = fetch_rows(&pool, &request).await.expect("page reads");
    assert!(result.sql.ends_with("LIMIT 3 OFFSET 2"), "{}", result.sql);

    let request = rows_request(&schema, "empty", 3, 2);
    let result = fetch_rows(&pool, &request).await.expect("page reads");
    assert!(result.sql.ends_with("LIMIT 3 OFFSET 4"), "{}", result.sql);

    let count = count(&pool, &count_request(&schema, "empty")).await;
    assert_eq!((count.count, count.exact), (Some(0), true));

    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn a_page_whose_offset_is_not_a_bigint_is_refused_before_postgresql_sees_it() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = shop(&pool, "grid_offset").await;

    // The largest page number the route lets through: its offset is not a bigint.
    let error = fetch_rows(&pool, &rows_request(&schema, "orders", u64::MAX, 5000))
        .await
        .expect_err("the offset is out of range");
    assert!(matches!(error, ViewError::PageOutOfRange), "{error:?}");

    // The last page whose offset is a bigint starts at i64::MAX rows.
    let last = u64::try_from(i64::MAX).expect("fits in a u64") + 1;
    let result = fetch_rows(&pool, &rows_request(&schema, "orders", last, 1))
        .await
        .expect("the offset is a bigint");
    assert!(result.rows.is_empty());
    assert!(
        result.sql.ends_with(&format!("OFFSET {}", i64::MAX)),
        "{}",
        result.sql
    );

    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn views_have_no_default_order_and_no_row_addresses() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = shop(&pool, "grid_view").await;
    common::run(
        &pool,
        &format!(
            "CREATE VIEW {s}.v_orders AS SELECT id, name FROM {s}.orders",
            s = quote_ident(&schema)
        ),
    )
    .await;

    let request = rows_request(&schema, "v_orders", 1, 2);
    let result = fetch_rows(&pool, &request).await.expect("view reads");
    assert_eq!(
        result.sql,
        format!(
            "SELECT * FROM {} LIMIT 3 OFFSET 0",
            qualified(&schema, "v_orders")
        )
    );
    assert_eq!(result.rows.len(), 2);
    assert!(result.has_more);
    assert_eq!(result.row_keys, None);
    assert_eq!(
        result
            .fields
            .iter()
            .map(|field| field.name.as_str())
            .collect::<Vec<_>>(),
        ["id", "name"]
    );

    let count = count(&pool, &count_request(&schema, "v_orders")).await;
    assert_eq!((count.count, count.exact), (Some(6), true));

    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn sequences_and_indexes_are_not_relations_of_the_grid() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = shop(&pool, "grid_relkind").await;
    common::run(
        &pool,
        &format!(
            "CREATE SEQUENCE {s}.counter;\
             CREATE INDEX orders_name_idx ON {s}.orders (name)",
            s = quote_ident(&schema)
        ),
    )
    .await;

    for table in ["counter", "orders_name_idx"] {
        let error = fetch_rows(&pool, &rows_request(&schema, table, 1, 10))
            .await
            .expect_err("not a table, view or materialized view");
        assert_eq!(
            error.to_string(),
            format!("Relation {schema}.{table} does not exist")
        );
        assert!(matches!(error, ViewError::NotFound { .. }));
    }
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn fetch_rows_reports_unknown_relations_columns_and_type_errors() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = shop(&pool, "grid_error").await;

    let error = fetch_rows(&pool, &rows_request(&schema, "missing", 1, 10))
        .await
        .expect_err("missing relation fails");
    assert_eq!(
        error.to_string(),
        format!("Relation {schema}.missing does not exist")
    );
    assert!(matches!(error, ViewError::NotFound { .. }));

    let mut request = rows_request(&schema, "orders", 1, 10);
    request.view.rows.filters = vec![filter("nope", FilterOperator::Eq, Some("x"))];
    let error = fetch_rows(&pool, &request)
        .await
        .expect_err("unknown column fails");
    assert_eq!(error.to_string(), "Unknown column \"nope\"");
    assert!(matches!(error, ViewError::UnknownColumn(_)));

    let mut request = count_request(&schema, "orders");
    request.rows.filters = vec![filter("nope", FilterOperator::IsNull, None)];
    let error = count_rows(&pool, &request)
        .await
        .expect_err("unknown count column fails");
    assert_eq!(error.to_string(), "Unknown column \"nope\"");

    let mut request = rows_request(&schema, "orders", 1, 10);
    request.view.rows.filters = vec![filter("id", FilterOperator::Eq, Some("abc"))];
    let error = fetch_rows(&pool, &request)
        .await
        .expect_err("a text value for an int column fails");
    let ViewError::Postgres(PgError::Server(message)) = &error else {
        panic!("a server error is expected: {error:?}");
    };
    assert!(
        message
            .message
            .contains("invalid input syntax for type integer"),
        "{}",
        message.message
    );

    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn a_nul_character_in_a_value_is_refused_before_it_is_sent() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = shop(&pool, "grid_nul").await;

    let mut request = rows_request(&schema, "orders", 1, 10);
    request.view.rows.search = Some("a\u{0}b".to_owned());
    let error = fetch_rows(&pool, &request)
        .await
        .expect_err("a NUL in text is refused");
    assert!(
        matches!(error, ViewError::Postgres(PgError::Request(_))),
        "{error:?}"
    );
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn a_second_command_in_a_condition_is_refused() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = shop(&pool, "grid_second").await;

    let mut request = rows_request(&schema, "orders", 1, 10);
    request.view.rows.where_clause = Some(format!(
        "true); DROP TABLE {}; --",
        qualified(&schema, "orders")
    ));
    let error = fetch_rows(&pool, &request)
        .await
        .expect_err("a second command is refused");
    let ViewError::Postgres(error) = error else {
        panic!("a server error is expected: {error:?}");
    };
    assert_eq!(error.code(), Some("42601"), "{error}");
    assert_eq!(common::count(&pool, &schema, "orders").await, 6);
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn a_condition_that_changes_a_setting_does_not_reach_the_next_user() {
    let (Some(setup), Some(options)) = (common::pool(), common::options()) else {
        return;
    };
    let (pool, tasks) = common::tracked_pool(ConnectOptions {
        read_only: true,
        ..options
    });
    let schema = shop(&setup, "grid_leak").await;

    let mut request = rows_request(&schema, "orders", 1, 10);
    request.view.rows.where_clause =
        Some("set_config('default_transaction_read_only', 'off', false) = 'off'".to_owned());
    let found = fetch_rows(&pool, &request)
        .await
        .expect("the condition runs");
    assert_eq!(found.rows.len(), 6);
    common::settle(&tasks).await;
    assert_eq!(pool.size(), 1, "the connection goes back to the pool");

    let mut next = pool.get().await.expect("a connection");
    let read_only: String = next
        .query_one(
            "SELECT current_setting('default_transaction_read_only') AS value",
            &[],
        )
        .await
        .expect("the setting is read")
        .get("value")
        .expect("text");
    assert_eq!(read_only, "on");
    drop(next);
    common::drop_schema(&setup, &schema).await;
}

#[tokio::test]
async fn values_are_quoted_for_backslash_escape_databases() {
    let Some(pool) = common::pool_with_backslash_escapes("grid_scs").await else {
        return;
    };
    let database = pool.options().database.clone();
    let mut setup = common::connect_to(&database)
        .await
        .expect("the database connects");
    setup
        .batch("CREATE TABLE public.t (name text); INSERT INTO public.t VALUES ('x')")
        .await
        .expect("the table is created");
    // The text is a parameter, so the setup does not depend on how the database reads backslashes.
    setup
        .execute(Query {
            sql: "INSERT INTO public.t VALUES ($1)",
            params: &[(&common::SMUGGLED as &(dyn ToSql + Sync), Type::TEXT)],
        })
        .await
        .expect("the row is inserted");
    drop(setup);

    let mut request = rows_request("public", "t", 1, 10);
    request.view.rows.filters = vec![filter("name", FilterOperator::Eq, Some(common::SMUGGLED))];
    let found = fetch_rows(&pool, &request).await.expect("filter reads");
    assert_eq!(found.rows, [vec![text(common::SMUGGLED)]]);

    request.view.rows.filters = Vec::new();
    request.view.rows.search = Some(r"\' ".to_owned());
    let found = fetch_rows(&pool, &request).await.expect("search reads");
    assert_eq!(found.rows, [vec![text(common::SMUGGLED)]]);

    assert!(!common::table_exists(&pool, common::SMUGGLED_TABLE).await);
    pool.close().await;
    common::drop_database(&database).await;
}

#[tokio::test]
async fn count_rows_counts_exactly_and_applies_the_two_million_shortcut() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "grid_count").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.big (id int);
             INSERT INTO {}.big VALUES (1), (2)",
            quote_ident(&schema),
            quote_ident(&schema)
        ),
    )
    .await;
    assert_eq!(common::count(&pool, &schema, "big").await, 2);

    let set_estimate = |rows: i32| {
        let pool = pool.clone();
        let target = format!("{schema}.big");
        async move {
            let mut connection = pool.get().await.expect("a connection");
            connection
                .execute(Query {
                    sql: "UPDATE pg_class SET reltuples = $1 WHERE oid = to_regclass($2)",
                    params: &[
                        (&rows as &(dyn ToSql + Sync), Type::INT4),
                        (&target as &(dyn ToSql + Sync), Type::TEXT),
                    ],
                })
                .await
                .expect("the estimate is updated");
        }
    };

    // Exactly 2,000,000 is not above the threshold: the exact path runs.
    set_estimate(2_000_000).await;
    let request = count_request(&schema, "big");
    let result = count(&pool, &request).await;
    assert_eq!((result.count, result.exact), (Some(2), true));

    set_estimate(2_000_001).await;
    let result = count(&pool, &request).await;
    assert_eq!((result.count, result.exact), (Some(2_000_001), false));

    // A filter always counts exactly.
    let mut filtered = count_request(&schema, "big");
    filtered.rows.filters = vec![filter("id", FilterOperator::Eq, Some("1"))];
    let result = count(&pool, &filtered).await;
    assert_eq!((result.count, result.exact), (Some(1), true));

    // Whitespace-only text is not a filter (str::trim).
    let mut blank = count_request(&schema, "big");
    blank.rows.where_clause = Some(" \u{3000}\u{3000}".to_owned());
    blank.rows.search = Some("\u{00A0}".to_owned());
    let result = count(&pool, &blank).await;
    assert_eq!((result.count, result.exact), (Some(2_000_001), false));

    set_estimate(3_000_000).await;
    let result = count(&pool, &request).await;
    assert_eq!((result.count, result.exact), (Some(3_000_000), false));

    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn count_rows_returns_null_after_a_statement_timeout() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "grid_timeout").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.slow (id int); INSERT INTO {}.slow VALUES (1)",
            quote_ident(&schema),
            quote_ident(&schema)
        ),
    )
    .await;

    let mut request = count_request(&schema, "slow");
    request.rows.where_clause = Some("pg_sleep(5) IS NULL".to_owned());
    let started = Instant::now();
    let result = count(&pool, &request).await;
    assert_eq!((result.count, result.exact), (None, false));
    assert!(
        started.elapsed() >= Duration::from_secs(3),
        "the 4 s statement timeout should have fired"
    );

    // The rollback left the pool usable.
    let result = count(&pool, &count_request(&schema, "slow")).await;
    assert_eq!((result.count, result.exact), (Some(1), true));

    common::drop_schema(&pool, &schema).await;
}

/// Reads every page of a view in order and returns the `id` of every row that the pages gave.
async fn every_id_of_every_page(pool: &Pool, request: &mut RowsRequest) -> Vec<i64> {
    let mut ids = Vec::new();
    let mut page = 1;
    loop {
        request.page = page;
        let result = fetch_rows(pool, request).await.expect("page reads");
        for row in &result.rows {
            let Cell::Text(id) = &row[0] else {
                panic!("an id is text: {row:?}");
            };
            ids.push(id.parse().expect("an id is a number"));
        }
        if !result.has_more {
            return ids;
        }
        page += 1;
    }
}

/// Pages through `table`, sorted by `grp` (four values, so most rows tie), in both directions with
/// pages of 50. Every id from 1 to 1,000 must come up exactly once.
async fn assert_every_row_once(pool: &Pool, schema: &str, table: &str) {
    for direction in [SortDirection::Asc, SortDirection::Desc] {
        let mut request = rows_request(schema, table, 1, 50);
        request.view.sort = vec![Sort {
            column: "grp".to_owned(),
            direction,
        }];
        let mut ids = every_id_of_every_page(pool, &mut request).await;
        ids.sort_unstable();
        assert_eq!(
            ids,
            (1..=1000).collect::<Vec<i64>>(),
            "{direction:?} sort on {table}"
        );
    }
}

/// The statement of the first page of a relation with the given sort, with a page of 10 rows.
async fn first_page_sql(pool: &Pool, schema: &str, table: &str, sort: Vec<Sort>) -> String {
    let mut request = rows_request(schema, table, 1, 10);
    request.view.sort = sort;
    fetch_rows(pool, &request).await.expect("page reads").sql
}

fn sort_on(column: &str, direction: SortDirection) -> Sort {
    Sort {
        column: column.to_owned(),
        direction,
    }
}

/// Fills `t` with 1,000 rows: ids 1 to 1,000 and a `grp` of four values.
fn grouped_rows(schema: &str, table: &str, from: u32, to: u32) -> String {
    format!(
        "INSERT INTO {}.{} SELECT i, (i * 7919) % 4 FROM generate_series({from}, {to}) AS i",
        quote_ident(schema),
        quote_ident(table)
    )
}

#[tokio::test]
async fn a_sort_with_equal_values_pages_every_row_once_with_a_key() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "grid_once_key").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {s}.t (id int PRIMARY KEY, grp int);\
             {}",
            grouped_rows(&schema, "t", 1, 1000),
            s = quote_ident(&schema)
        ),
    )
    .await;
    assert_every_row_once(&pool, &schema, "t").await;
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn a_sort_with_equal_values_pages_every_row_once_without_a_key() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "grid_once_heap").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {s}.t (id int, grp int);\
             {}",
            grouped_rows(&schema, "t", 1, 1000),
            s = quote_ident(&schema)
        ),
    )
    .await;
    assert_every_row_once(&pool, &schema, "t").await;
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn a_sort_with_equal_values_pages_every_row_once_in_a_partitioned_table_without_a_key() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "grid_once_part").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {s}.t (id int, grp int) PARTITION BY RANGE (id);\
             CREATE TABLE {s}.t_low PARTITION OF {s}.t FOR VALUES FROM (1) TO (501);\
             CREATE TABLE {s}.t_high PARTITION OF {s}.t FOR VALUES FROM (501) TO (1001);\
             {}",
            grouped_rows(&schema, "t", 1, 1000),
            s = quote_ident(&schema)
        ),
    )
    .await;
    assert_every_row_once(&pool, &schema, "t").await;
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn a_sort_with_equal_values_pages_every_row_once_through_a_parent_and_its_child() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "grid_once_inherit").await;
    // Both tables are filled in one transaction: their first rows share a ctid and an xmin.
    common::run(
        &pool,
        &format!(
            "BEGIN;\
             CREATE TABLE {s}.t (id int, grp int);\
             CREATE TABLE {s}.child () INHERITS ({s}.t);\
             {};\
             {};\
             COMMIT",
            grouped_rows(&schema, "t", 1, 500),
            grouped_rows(&schema, "child", 501, 1000),
            s = quote_ident(&schema)
        ),
    )
    .await;
    assert_every_row_once(&pool, &schema, "t").await;
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn the_statement_of_a_page_completes_its_order_once() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "grid_order_text").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {s}.keyed (id int PRIMARY KEY, name text);\
             CREATE TABLE {s}.pairs (a int, b int, name text, PRIMARY KEY (a, b));\
             CREATE TABLE {s}.heap (id int, name text);\
             CREATE TABLE {s}.parted (id int, name text) PARTITION BY RANGE (id);\
             CREATE TABLE {s}.parted_low PARTITION OF {s}.parted FOR VALUES FROM (0) TO (10);\
             CREATE VIEW {s}.v AS SELECT id, name FROM {s}.keyed",
            s = quote_ident(&schema)
        ),
    )
    .await;
    let from = |table: &str| qualified(&schema, table);

    // A key column in the sort is not repeated.
    assert_eq!(
        first_page_sql(
            &pool,
            &schema,
            "keyed",
            vec![sort_on("id", SortDirection::Desc)]
        )
        .await,
        format!(
            "SELECT * FROM {} ORDER BY \"id\" DESC NULLS LAST LIMIT 11 OFFSET 0",
            from("keyed")
        )
    );
    // Another sort gets the key after it.
    assert_eq!(
        first_page_sql(
            &pool,
            &schema,
            "keyed",
            vec![sort_on("name", SortDirection::Asc)]
        )
        .await,
        format!(
            "SELECT * FROM {} ORDER BY \"name\" ASC NULLS FIRST, \"id\" LIMIT 11 OFFSET 0",
            from("keyed")
        )
    );
    // Without a sort the key orders the rows.
    assert_eq!(
        first_page_sql(&pool, &schema, "keyed", Vec::new()).await,
        format!(
            "SELECT * FROM {} ORDER BY \"id\" LIMIT 11 OFFSET 0",
            from("keyed")
        )
    );
    // A composite key: the sort names one column, the other key column follows in key order.
    assert_eq!(
        first_page_sql(
            &pool,
            &schema,
            "pairs",
            vec![sort_on("b", SortDirection::Desc)]
        )
        .await,
        format!(
            "SELECT * FROM {} ORDER BY \"b\" DESC NULLS LAST, \"a\" LIMIT 11 OFFSET 0",
            from("pairs")
        )
    );
    assert_eq!(
        first_page_sql(&pool, &schema, "pairs", Vec::new()).await,
        format!(
            "SELECT * FROM {} ORDER BY \"a\", \"b\" LIMIT 11 OFFSET 0",
            from("pairs")
        )
    );
    // A table without a key: the sort is completed by its addresses, and a page without a sort is
    // ordered by them.
    assert_eq!(
        first_page_sql(
            &pool,
            &schema,
            "heap",
            vec![sort_on("name", SortDirection::Asc)]
        )
        .await,
        format!(
            "SELECT *, tableoid, ctid, xmin FROM {} ORDER BY \"name\" ASC NULLS FIRST, tableoid, ctid LIMIT 11 OFFSET 0",
            from("heap")
        )
    );
    assert_eq!(
        first_page_sql(&pool, &schema, "heap", Vec::new()).await,
        format!(
            "SELECT *, tableoid, ctid, xmin FROM {} ORDER BY tableoid, ctid LIMIT 11 OFFSET 0",
            from("heap")
        )
    );
    // A partitioned table without a key has no default order, but a sort is completed.
    assert_eq!(
        first_page_sql(&pool, &schema, "parted", Vec::new()).await,
        format!("SELECT * FROM {} LIMIT 11 OFFSET 0", from("parted"))
    );
    assert_eq!(
        first_page_sql(
            &pool,
            &schema,
            "parted",
            vec![sort_on("name", SortDirection::Asc)]
        )
        .await,
        format!(
            "SELECT * FROM {} ORDER BY \"name\" ASC NULLS FIRST, tableoid, ctid LIMIT 11 OFFSET 0",
            from("parted")
        )
    );
    // A view gets only the sort it is given.
    assert_eq!(
        first_page_sql(
            &pool,
            &schema,
            "v",
            vec![sort_on("name", SortDirection::Desc)]
        )
        .await,
        format!(
            "SELECT * FROM {} ORDER BY \"name\" DESC NULLS LAST LIMIT 11 OFFSET 0",
            from("v")
        )
    );

    common::drop_schema(&pool, &schema).await;
}

/// An extension can store a table in its own way, for example by column. Such a table need not have
/// a `ctid` or an `xmin`, so no statement may read them there.
#[tokio::test]
async fn the_row_addresses_of_a_table_are_read_only_when_postgresql_stores_it() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "grid_storage").await;
    // An access method belongs to the server, not to the schema, so it has a name of its own.
    let method = common::unique_name("am");
    common::with_cleanup(check_storage(&pool, &schema, &method), async {
        common::drop_schema(&pool, &schema).await;
        common::run(
            &pool,
            &format!("DROP ACCESS METHOD IF EXISTS {}", quote_ident(&method)),
        )
        .await;
    })
    .await;
}

/// The checks of [`the_row_addresses_of_a_table_are_read_only_when_postgresql_stores_it`].
async fn check_storage(pool: &Pool, schema: &str, method: &str) {
    let quoted = quote_ident(schema);
    let am = quote_ident(method);
    // The other access method works like `heap`. Only its name matters here.
    common::run(
        pool,
        &format!(
            "CREATE ACCESS METHOD {am} TYPE TABLE HANDLER heap_tableam_handler;\
             CREATE TABLE {quoted}.other (id int, name text) USING {am};\
             CREATE TABLE {quoted}.parent (id int, name text);\
             CREATE TABLE {quoted}.child () INHERITS ({quoted}.parent) USING {am};\
             CREATE TABLE {quoted}.parted (id int, name text) PARTITION BY RANGE (id);\
             CREATE TABLE {quoted}.parted_low PARTITION OF {quoted}.parted FOR VALUES FROM (0) TO (10);\
             CREATE TABLE {quoted}.parted_high PARTITION OF {quoted}.parted FOR VALUES FROM (10) TO (20)\
             USING {am}"
        ),
    )
    .await;

    for table in ["other", "parent", "parted"] {
        let from = qualified(schema, table);
        let result = fetch_rows(pool, &rows_request(schema, table, 1, 10))
            .await
            .expect("page reads");
        assert_eq!(
            result.sql,
            format!("SELECT * FROM {from} LIMIT 11 OFFSET 0")
        );
        assert_eq!(result.row_keys, None, "{table}");
        assert_eq!(
            first_page_sql(
                pool,
                schema,
                table,
                vec![sort_on("name", SortDirection::Asc)]
            )
            .await,
            format!("SELECT * FROM {from} ORDER BY \"name\" ASC NULLS FIRST LIMIT 11 OFFSET 0")
        );

        let mut connection = pool.get().await.expect("a connection");
        let details = relation_details(&mut connection, schema, table)
            .await
            .expect("the relation is read");
        assert_eq!(details.row_identity, RowIdentity::NoIdentity, "{table}");
        assert!(!details.editable, "{table}");
    }
}
