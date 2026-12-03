//! Integration tests for grid reads: the view query, one page of rows and a
//! row count. They need `POWVIEW_TEST_DATABASE_URL` (see `common`).

mod common;

use std::time::{Duration, Instant};

use powview_core::data::{
    CountRequest, Filter, FilterOperator, RelationShape, RowsRequest, Sort, SortDirection,
    TableView, build_view_query, count_rows, fetch_rows,
};
use powview_core::literal::quote_ident;
use powview_core::pg_types::ValueKind;
use powview_core::rows::Cell;

fn text(value: &str) -> Cell {
    Cell::Text(value.to_owned())
}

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

fn rows_request(schema: &str, table: &str, page: i64, page_size: i64) -> RowsRequest {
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
        filters: Vec::new(),
        where_clause: None,
        search: None,
    }
}

/// A table with six rows: a primary key, text and numeric columns, a null and
/// a LIKE wildcard in the data.
async fn shop(pool: &sqlx::PgPool, tag: &str) -> String {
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

async fn count(pool: &sqlx::PgPool, request: &CountRequest) -> powview_core::data::CountResult {
    count_rows(pool, request)
        .await
        .unwrap_or_else(|error| panic!("count failed: {error}"))
}

#[tokio::test]
async fn fetch_rows_pages_sorts_and_reports_fields() {
    let Some(pool) = common::pool().await else {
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
    assert_eq!(first.ctids, None);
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
async fn filters_search_and_raw_where_match_the_reference() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let schema = shop(&pool, "grid_filter").await;

    let mut request = count_request(&schema, "orders");
    assert_eq!(count(&pool, &request).await.count, Some(6));

    request.filters = vec![filter("status", FilterOperator::Eq, Some("paid"))];
    let exact = count(&pool, &request).await;
    assert_eq!((exact.count, exact.exact), (Some(3), true));

    request.filters = vec![filter("status", FilterOperator::Neq, Some("paid"))];
    assert_eq!(count(&pool, &request).await.count, Some(3));

    request.filters = vec![filter("status", FilterOperator::IsNull, None)];
    assert_eq!(count(&pool, &request).await.count, Some(1));

    request.filters = vec![filter("status", FilterOperator::NotNull, None)];
    assert_eq!(count(&pool, &request).await.count, Some(5));

    request.filters = vec![filter("total", FilterOperator::Gte, Some("40"))];
    assert_eq!(count(&pool, &request).await.count, Some(3));

    request.filters = vec![filter("total", FilterOperator::Lt, Some("30"))];
    assert_eq!(count(&pool, &request).await.count, Some(1));

    request.filters = vec![filter("name", FilterOperator::Contains, Some("50%_off"))];
    assert_eq!(count(&pool, &request).await.count, Some(1));

    request.filters = vec![filter("name", FilterOperator::NotContains, Some("50%_off"))];
    assert_eq!(count(&pool, &request).await.count, Some(5));

    request.filters = vec![filter("name", FilterOperator::StartsWith, Some("An"))];
    assert_eq!(count(&pool, &request).await.count, Some(1));

    request.filters = vec![filter("name", FilterOperator::EndsWith, Some("a"))];
    assert_eq!(count(&pool, &request).await.count, Some(1));

    request.filters = vec![filter(
        "status",
        FilterOperator::In,
        Some(" paid, shipped,, "),
    )];
    assert_eq!(count(&pool, &request).await.count, Some(4));

    request.filters = vec![filter("status", FilterOperator::In, Some(" , "))];
    let empty = count(&pool, &request).await;
    assert_eq!((empty.count, empty.exact), (Some(0), true));

    request.filters = Vec::new();
    request.search = Some("ada".to_owned());
    assert_eq!(count(&pool, &request).await.count, Some(1));

    request.search = None;
    request.where_clause = Some("  total > 40 \u{00A0}".to_owned());
    assert_eq!(count(&pool, &request).await.count, Some(2));

    let mut page = rows_request(&schema, "orders", 1, 50);
    page.view.search = Some("ada".to_owned());
    let found = fetch_rows(&pool, &page).await.expect("search reads");
    assert_eq!(found.rows.len(), 1);
    assert_eq!(found.rows[0][0], text("42"));
    assert_eq!(found.rows[0][2], text("Ada"));

    page.view.search = None;
    page.view.where_clause = Some("total > 40".to_owned());
    let found = fetch_rows(&pool, &page).await.expect("where reads");
    assert_eq!(found.rows.len(), 2);
    assert_eq!(found.rows[0][0], text("5"));
    assert_eq!(found.rows[1][0], text("42"));

    page.view.filters = vec![
        filter("status", FilterOperator::Eq, Some("paid")),
        filter("total", FilterOperator::Gt, Some("20")),
    ];
    page.view.where_clause = Some("total > 20".to_owned());
    let found = fetch_rows(&pool, &page).await.expect("combined reads");
    assert_eq!(found.rows.len(), 1);
    assert_eq!(found.rows[0][0], text("5"));

    page.view.where_clause = None;
    page.view.filters = vec![filter("name", FilterOperator::Contains, Some("50%_off"))];
    let found = fetch_rows(&pool, &page).await.expect("escaped LIKE reads");
    assert_eq!(found.rows.len(), 1);
    assert_eq!(found.rows[0][0], text("4"));

    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn a_table_without_a_primary_key_is_addressed_by_ctid() {
    let Some(pool) = common::pool().await else {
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

    let mut request = rows_request(&schema, "heap", 1, 2);
    let first = fetch_rows(&pool, &request).await.expect("page reads");
    assert_eq!(
        first.sql,
        format!(
            "SELECT *, ctid FROM {} ORDER BY ctid LIMIT 3 OFFSET 0",
            qualified(&schema, "heap")
        )
    );
    assert_eq!(first.rows, [vec![text("a")], vec![text("b")]]);
    let ctids = first.ctids.expect("ctids are returned");
    assert_eq!(ctids.len(), 2);
    assert_ne!(ctids[0], ctids[1]);
    for ctid in &ctids {
        assert!(ctid.starts_with('(') && ctid.ends_with(')'), "{ctid}");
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
    assert_eq!(second.ctids.expect("ctids are returned").len(), 1);
    assert!(!second.has_more);

    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn an_empty_result_still_has_fields_and_paging_is_clamped() {
    let Some(pool) = common::pool().await else {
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

    let request = rows_request(&schema, "empty", 0, 999_999);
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

    let request = rows_request(&schema, "empty", 2, 0);
    let result = fetch_rows(&pool, &request).await.expect("page reads");
    assert!(result.sql.ends_with("LIMIT 2 OFFSET 1"), "{}", result.sql);

    let request = rows_request(&schema, "empty", 3, 2);
    let result = fetch_rows(&pool, &request).await.expect("page reads");
    assert!(result.sql.ends_with("LIMIT 3 OFFSET 4"), "{}", result.sql);

    let count = count(&pool, &count_request(&schema, "empty")).await;
    assert_eq!((count.count, count.exact), (Some(0), true));

    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn views_have_no_default_order_and_no_ctid() {
    let Some(pool) = common::pool().await else {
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
    assert_eq!(result.ctids, None);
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
async fn fetch_rows_reports_unknown_relations_columns_and_type_errors() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let schema = shop(&pool, "grid_error").await;

    let error = fetch_rows(&pool, &rows_request(&schema, "missing", 1, 10))
        .await
        .expect_err("missing relation fails");
    assert_eq!(
        error.message(),
        format!("Relation {schema}.missing does not exist")
    );
    assert!(!error.is_pg_error());

    let mut request = rows_request(&schema, "orders", 1, 10);
    request.view.filters = vec![filter("nope", FilterOperator::Eq, Some("x"))];
    let error = fetch_rows(&pool, &request)
        .await
        .expect_err("unknown column fails");
    assert_eq!(error.message(), "Unknown column \"nope\"");
    assert!(!error.is_pg_error());

    let mut request = count_request(&schema, "orders");
    request.filters = vec![filter("nope", FilterOperator::IsNull, None)];
    let error = count_rows(&pool, &request)
        .await
        .expect_err("unknown count column fails");
    assert_eq!(error.message(), "Unknown column \"nope\"");

    let mut request = rows_request(&schema, "orders", 1, 10);
    request.view.filters = vec![filter("id", FilterOperator::Eq, Some("abc"))];
    let error = fetch_rows(&pool, &request)
        .await
        .expect_err("a text value for an int column fails");
    assert!(error.is_pg_error());
    assert!(
        error
            .message()
            .contains("invalid input syntax for type integer"),
        "{}",
        error.message()
    );

    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn count_rows_counts_exactly_and_applies_the_two_million_shortcut() {
    let Some(pool) = common::pool().await else {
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
            sqlx::query("UPDATE pg_class SET reltuples = $1 WHERE oid = to_regclass($2)")
                .bind(rows)
                .bind(target)
                .execute(&pool)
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
    filtered.filters = vec![filter("id", FilterOperator::Eq, Some("1"))];
    let result = count(&pool, &filtered).await;
    assert_eq!((result.count, result.exact), (Some(1), true));

    // Whitespace-only text is not a filter (JavaScript trim).
    let mut blank = count_request(&schema, "big");
    blank.where_clause = Some(" \u{FEFF}\u{3000}".to_owned());
    blank.search = Some("\u{00A0}".to_owned());
    let result = count(&pool, &blank).await;
    assert_eq!((result.count, result.exact), (Some(2_000_001), false));

    set_estimate(3_000_000).await;
    let result = count(&pool, &request).await;
    assert_eq!((result.count, result.exact), (Some(3_000_000), false));

    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn count_rows_returns_null_after_a_statement_timeout() {
    let Some(pool) = common::pool().await else {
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
    request.where_clause = Some("pg_sleep(5) IS NULL".to_owned());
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

#[test]
fn build_view_query_is_available_without_a_database() {
    let shape = RelationShape {
        kind: "r".to_owned(),
        columns: vec!["id".to_owned(), "name".to_owned()],
        primary_key: vec!["id".to_owned()],
        estimated_rows: Some(1.0),
    };
    let view = TableView {
        filters: vec![filter("name", FilterOperator::Contains, Some("a"))],
        ..TableView::default()
    };
    assert_eq!(
        build_view_query("public", "t", &shape, &view, false).expect("built"),
        "SELECT * FROM \"public\".\"t\" WHERE \"name\"::text ILIKE $pv$%a%$pv$ ORDER BY \"id\""
    );
}
