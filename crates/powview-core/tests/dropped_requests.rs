//! What a dropped request leaves behind.
//!
//! The HTTP server drops the future of a request whose client went away, and that can happen while
//! any statement runs. PostgreSQL must then stop the statement, and the next request must not see
//! the transaction or the settings of the dropped one.
//!
//! The tests need `POWVIEW_TEST_DATABASE_URL` (see `common`).

mod common;

use std::future::Future;

use powview_core::admin::statements::run_transaction;
use powview_core::postgres::{Pool, TransactionStatus};
use powview_core::query::agent::{AgentAccess, AgentQueryInput, run_agent_query};
use powview_core::query::cancel::CancelSignal;
use powview_core::query::data::{CountRequest, count_rows};
use powview_core::query::execute::execute_sql;
use powview_core::query::explain::explain_sql;
use powview_core::query::literal::quote_ident;
use powview_core::query::view::{RowFilter, TableView};
use powview_core::transfer::export::{TableExportFormat, TableExportRequest, export_table};

/// Runs a request until its statement sleeps, then drops it as the HTTP server does. PostgreSQL
/// must stop the statement, and the pool must not use the connection again.
async fn drop_while_running<F: Future>(pool: &Pool, request: F) {
    // The request gets the same process, because nobody else uses the pool.
    let process = common::next_process(pool).await;
    drop_while_process_sleeps(pool, process, request).await;
}

/// The same for a request that already uses a server process.
async fn drop_while_process_sleeps<F: Future>(pool: &Pool, process: i32, request: F) {
    tokio::select! {
        _ = request => panic!("the request must still be running when it is dropped"),
        () = common::wait::wait_for_sleep(process, "powview") => {}
    }
    assert_eq!(pool.size(), 0);
    common::wait::wait_for_end(process).await;
}

#[tokio::test]
async fn a_dropped_script_is_stopped_and_rolled_back() {
    let (Some(setup), Some(pool)) = (common::pool(), common::pool()) else {
        return;
    };
    let schema = common::schema(&setup, "dropped_script").await;
    let table = format!("{}.t", quote_ident(&schema));
    common::run(&setup, &format!("CREATE TABLE {table} (id int)")).await;
    let script = format!("BEGIN; INSERT INTO {table} VALUES (1); SELECT pg_sleep(30); COMMIT");
    drop_while_running(
        &pool,
        execute_sql(&pool, &script, 100, &CancelSignal::new()),
    )
    .await;
    assert_eq!(common::count(&setup, &schema, "t").await, 0);
    common::drop_schema(&setup, &schema).await;
}

#[tokio::test]
async fn a_dropped_read_only_script_is_stopped() {
    let Some(pool) = common::read_only_pool() else {
        return;
    };
    let signal = CancelSignal::new();
    drop_while_running(&pool, execute_sql(&pool, "SELECT pg_sleep(30)", 1, &signal)).await;
}

#[tokio::test]
async fn a_dropped_explain_is_stopped() {
    let Some(pool) = common::pool() else {
        return;
    };
    let signal = CancelSignal::new();
    let request = explain_sql(&pool, "SELECT pg_sleep(30)", true, &signal);
    drop_while_running(&pool, request).await;
}

#[tokio::test]
async fn a_dropped_agent_query_is_stopped_and_rolled_back() {
    let (Some(setup), Some(pool)) = (common::pool(), common::pool()) else {
        return;
    };
    let schema = common::schema(&setup, "dropped_agent").await;
    let table = format!("{}.t", quote_ident(&schema));
    common::run(&setup, &format!("CREATE TABLE {table} (id int)")).await;
    // The limit of 15 seconds would stop these statements much later.
    for (access, sql) in [
        (AgentAccess::Read, "SELECT pg_sleep(30)".to_owned()),
        (
            AgentAccess::Write,
            format!("INSERT INTO {table} VALUES (1); SELECT pg_sleep(30)"),
        ),
    ] {
        let input = AgentQueryInput {
            sql,
            access,
            max_rows: None,
            explain: None,
        };
        drop_while_running(&pool, run_agent_query(&pool, &input)).await;
    }
    assert_eq!(common::count(&setup, &schema, "t").await, 0);
    common::drop_schema(&setup, &schema).await;
}

#[tokio::test]
async fn a_dropped_read_after_is_stopped_and_leaves_no_transaction() {
    let Some(pool) = common::pool() else {
        return;
    };
    let request = async {
        let mut connection = pool.get().await.expect("a connection");
        connection
            .read_after(
                &["BEGIN READ ONLY", "SET LOCAL statement_timeout = '15s'"],
                "SELECT pg_sleep(30)",
                1,
            )
            .await
    };
    drop_while_running(&pool, request).await;
    assert_clean_connection(&pool).await;
}

#[tokio::test]
async fn a_dropped_change_is_stopped_and_rolled_back() {
    let (Some(setup), Some(pool)) = (common::pool(), common::pool()) else {
        return;
    };
    let schema = common::schema(&setup, "dropped_change").await;
    let table = format!("{}.t", quote_ident(&schema));
    common::run(&setup, &format!("CREATE TABLE {table} (id int)")).await;
    let statements = vec![
        format!("INSERT INTO {table} VALUES (1)"),
        "SELECT pg_sleep(30)".to_owned(),
    ];
    let change = async {
        let mut connection = pool.get().await.expect("a connection");
        run_transaction(&mut connection, statements).await
    };
    drop_while_running(&pool, change).await;
    assert_eq!(common::count(&setup, &schema, "t").await, 0);
    common::drop_schema(&setup, &schema).await;
}

/// Fails when the next request of the pool sees a transaction or a setting of the dropped one.
async fn assert_clean_connection(pool: &Pool) {
    let mut connection = pool.get().await.expect("the next request connects");
    assert_eq!(
        connection.transaction(),
        TransactionStatus::Idle,
        "the next request runs inside the dropped request's transaction"
    );
    let row = connection
        .query_one(
            "SELECT current_setting('transaction_read_only') AS read_only,
                    current_setting('statement_timeout') AS statement_timeout",
            &[],
        )
        .await
        .expect("the settings are read");
    assert_eq!(row.get::<String>("read_only").expect("text"), "off");
    assert_eq!(row.get::<String>("statement_timeout").expect("text"), "0");
}

#[tokio::test]
async fn a_dropped_count_is_stopped_and_leaves_no_transaction() {
    let (Some(setup), Some(pool)) = (common::pool(), common::pool()) else {
        return;
    };
    let schema = common::schema(&setup, "dropped_count").await;
    common::run(
        &setup,
        &format!("CREATE TABLE {}.t AS SELECT 1 AS id", quote_ident(&schema)),
    )
    .await;
    let request = CountRequest {
        schema: schema.clone(),
        table: "t".to_owned(),
        rows: RowFilter {
            where_clause: Some("pg_sleep(30) IS NOT NULL".to_owned()),
            ..RowFilter::default()
        },
    };
    drop_while_running(&pool, count_rows(&pool, &request)).await;
    assert_clean_connection(&pool).await;
    common::drop_schema(&setup, &schema).await;
}

#[tokio::test]
async fn a_dropped_export_is_stopped_and_leaves_no_transaction() {
    let (Some(setup), Some(pool)) = (common::pool(), common::pool()) else {
        return;
    };
    let schema = common::schema(&setup, "dropped_export").await;
    common::run(
        &setup,
        &format!("CREATE TABLE {}.t AS SELECT 1 AS id", quote_ident(&schema)),
    )
    .await;
    let request = TableExportRequest {
        schema: schema.clone(),
        table: "t".to_owned(),
        format: TableExportFormat::Csv,
        view: TableView {
            rows: RowFilter {
                where_clause: Some("pg_sleep(30) IS NOT NULL".to_owned()),
                ..RowFilter::default()
            },
            ..TableView::default()
        },
    };
    let stream = async {
        let mut export = export_table(&pool, &request)
            .await
            .expect("the export starts");
        while export
            .next_chunk()
            .await
            .expect("a piece is read")
            .is_some()
        {}
    };
    drop_while_running(&pool, stream).await;
    assert_clean_connection(&pool).await;
    common::drop_schema(&setup, &schema).await;
}

#[tokio::test]
async fn a_dropped_export_after_its_first_piece_is_stopped() {
    let (Some(setup), Some(pool)) = (common::pool(), common::pool()) else {
        return;
    };
    let schema = common::schema(&setup, "dropped_export_piece").await;
    common::run(
        &setup,
        &format!(
            "CREATE VIEW {}.t AS SELECT generate_series(1, 20000) AS id",
            quote_ident(&schema)
        ),
    )
    .await;
    // The sleep is on the last row. A view has no order, so the first piece comes before it.
    let request = TableExportRequest {
        schema: schema.clone(),
        table: "t".to_owned(),
        format: TableExportFormat::Csv,
        view: TableView {
            rows: RowFilter {
                where_clause: Some("CASE WHEN id = 20000 THEN pg_sleep(30) END IS NULL".to_owned()),
                ..RowFilter::default()
            },
            ..TableView::default()
        },
    };
    let process = common::next_process(&pool).await;
    let mut export = export_table(&pool, &request)
        .await
        .expect("the export starts");
    let first = export.next_chunk().await.expect("the first piece is read");
    assert!(first.is_some(), "the first piece is not empty");
    let rest = async move {
        while export
            .next_chunk()
            .await
            .expect("a piece is read")
            .is_some()
        {}
    };
    drop_while_process_sleeps(&pool, process, rest).await;
    assert_clean_connection(&pool).await;
    common::drop_schema(&setup, &schema).await;
}
