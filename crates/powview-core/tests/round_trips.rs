//! Counts the answers that the server sends for the requests of the grid, of the agents and of the
//! export. The counts are pinned, so a request that starts to wait for another answer fails here.
//!
//! The proxy of `common` counts `ReadyForQuery` messages (see `common::proxy`; the counter has its
//! tests at the end of this file). A sync takes one answer, and so does a simple query. The reset
//! after an open transaction sends two simple queries, `ROLLBACK` and `DISCARD ALL`, so it takes two
//! answers. No request waits for them, which the second test shows.
//!
//! They need `POWVIEW_TEST_DATABASE_URL` for a server without TLS (see `common`).

mod common;

use std::future::Future;

use tokio_util::task::TaskTracker;

use powview_core::query::agent::{AgentAccess, AgentQueryInput, agent_tables, run_agent_query};
use powview_core::query::data::{CountRequest, RowsRequest, count_rows, fetch_rows};
use powview_core::query::literal::quote_ident;
use powview_core::query::view::{RowFilter, TableView};
use powview_core::transfer::export::{TableExportFormat, TableExportRequest, export_table};

use common::proxy::{Proxy, count_answers};
use common::wait::LIMIT;

/// Runs a request and returns its value with the number of answers that the server sent for it,
/// with those of the reset.
async fn answers_of<T>(
    proxy: &Proxy,
    tasks: &TaskTracker,
    request: impl Future<Output = T>,
) -> (T, usize) {
    let before = proxy.answers();
    let value = request.await;
    common::settle(tasks).await;
    (value, proxy.answers() - before)
}

/// A schema with a table `t` of three rows.
async fn table(setup: &powview_core::postgres::Pool, tag: &str) -> String {
    let schema = common::schema(setup, tag).await;
    common::run(
        setup,
        &format!(
            "CREATE TABLE {}.t AS SELECT g AS id FROM generate_series(1, 3) g",
            quote_ident(&schema)
        ),
    )
    .await;
    schema
}

#[tokio::test]
async fn a_read_without_a_transaction_is_one_answer() {
    let Some((proxy, pool, tasks)) = common::counted_pool().await else {
        return;
    };
    common::rows(&pool, "SELECT 1").await;
    let (rows, answers) = answers_of(&proxy, &tasks, common::rows(&pool, "SELECT 2")).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(answers, 1);
}

#[tokio::test]
async fn nobody_waits_until_a_connection_is_cleared() {
    let Some((proxy, pool, tasks)) = common::counted_pool().await else {
        return;
    };
    let process = common::next_process(&pool).await;
    let input = AgentQueryInput {
        sql: "SELECT 1 AS one".to_owned(),
        access: AgentAccess::Read,
        max_rows: None,
        explain: None,
    };
    // The answer of the query reaches the pool, and those of the reset do not.
    proxy.keep_after(1);
    let result = tokio::time::timeout(LIMIT, run_agent_query(&pool, &input))
        .await
        .expect("the query does not wait for the reset")
        .expect("the request works");
    assert_eq!(result.rows.len(), 1);
    proxy.pass_on();
    common::settle(&tasks).await;
    assert_eq!(common::next_process(&pool).await, process);
    assert_eq!(pool.size(), 1);
}

#[tokio::test]
async fn an_agent_read_is_one_answer_for_its_transaction_and_statement() {
    let Some((proxy, pool, tasks)) = common::counted_pool().await else {
        return;
    };
    common::rows(&pool, "SELECT 1").await;
    let input = AgentQueryInput {
        sql: "SELECT 1 AS one".to_owned(),
        access: AgentAccess::Read,
        max_rows: None,
        explain: None,
    };
    let (result, answers) = answers_of(&proxy, &tasks, async {
        run_agent_query(&pool, &input)
            .await
            .expect("the request works")
    })
    .await;
    assert_eq!(result.rows.len(), 1);
    // One answer for `BEGIN READ ONLY`, `SET LOCAL` and the statement. The release then rolls the
    // transaction back, which takes the two answers of the reset.
    assert_eq!(answers, 3);
}

#[tokio::test]
async fn a_row_count_is_the_table_look_then_one_answer_for_the_count() {
    let (Some(setup), Some((proxy, pool, tasks))) = (common::pool(), common::counted_pool().await)
    else {
        return;
    };
    let schema = table(&setup, "round_trips_count").await;
    common::rows(&pool, "SELECT 1").await;
    let request = CountRequest {
        schema: schema.clone(),
        table: "t".to_owned(),
        rows: RowFilter::default(),
    };
    let (result, answers) = answers_of(&proxy, &tasks, async {
        count_rows(&pool, &request)
            .await
            .expect("the request works")
    })
    .await;
    assert_eq!(result.count, Some(3));
    assert!(result.exact);
    // The look at the table is one answer, the count in its read-only transaction is one, and the
    // release takes the two answers of the reset.
    assert_eq!(answers, 4);
    common::drop_schema(&setup, &schema).await;
}

#[tokio::test]
async fn a_grid_page_is_the_table_look_then_one_answer_for_the_rows() {
    let (Some(setup), Some((proxy, pool, tasks))) = (common::pool(), common::counted_pool().await)
    else {
        return;
    };
    let schema = table(&setup, "round_trips_page").await;
    common::rows(&pool, "SELECT 1").await;
    let request = RowsRequest {
        schema: schema.clone(),
        table: "t".to_owned(),
        page: 1,
        page_size: 2,
        view: TableView::default(),
    };
    let (page, answers) = answers_of(&proxy, &tasks, async {
        fetch_rows(&pool, &request)
            .await
            .expect("the request works")
    })
    .await;
    assert_eq!(page.rows.len(), 2);
    assert!(page.has_more);
    // A read without a transaction of its own leaves nothing to reset.
    assert_eq!(answers, 2);
    common::drop_schema(&setup, &schema).await;
}

/// Which access method stores the child tables matters only to a table without a primary key, so only
/// such a table asks for it.
#[tokio::test]
async fn a_table_with_child_tables_and_no_key_takes_one_answer_more() {
    let (Some(setup), Some((proxy, pool, tasks))) = (common::pool(), common::counted_pool().await)
    else {
        return;
    };
    let schema = common::schema(&setup, "round_trips_children").await;
    let quoted = quote_ident(&schema);
    common::run(
        &setup,
        &format!(
            "CREATE TABLE {quoted}.keyed (id int PRIMARY KEY);\
             CREATE TABLE {quoted}.keyed_child () INHERITS ({quoted}.keyed);\
             CREATE TABLE {quoted}.plain (id int);\
             CREATE TABLE {quoted}.plain_child () INHERITS ({quoted}.plain);\
             INSERT INTO {quoted}.keyed_child VALUES (1);\
             INSERT INTO {quoted}.plain_child VALUES (1)"
        ),
    )
    .await;
    common::rows(&pool, "SELECT 1").await;
    for (name, expected) in [("keyed", 2), ("plain", 3)] {
        let request = RowsRequest {
            schema: schema.clone(),
            table: name.to_owned(),
            page: 1,
            page_size: 2,
            view: TableView::default(),
        };
        let (page, answers) = answers_of(&proxy, &tasks, async {
            fetch_rows(&pool, &request)
                .await
                .expect("the request works")
        })
        .await;
        assert_eq!(page.rows.len(), 1, "{name}");
        assert_eq!(page.row_keys.is_some(), name == "plain", "{name}");
        assert_eq!(answers, expected, "{name}");
    }
    common::drop_schema(&setup, &schema).await;
}

#[tokio::test]
async fn the_table_list_is_one_answer() {
    let (Some(setup), Some((proxy, pool, tasks))) = (common::pool(), common::counted_pool().await)
    else {
        return;
    };
    let schema = table(&setup, "round_trips_list").await;
    common::rows(&pool, "SELECT 1").await;
    let (tables, answers) = answers_of(&proxy, &tasks, async {
        let mut connection = pool.get().await.expect("a connection");
        let tables = agent_tables(&mut connection, Some(&schema))
            .await
            .expect("the tables are listed");
        connection.release();
        tables
    })
    .await;
    assert_eq!(tables.len(), 1);
    assert_eq!(answers, 1);
    common::drop_schema(&setup, &schema).await;
}

#[tokio::test]
async fn an_export_of_a_small_table_takes_its_answers_in_order() {
    let (Some(setup), Some((proxy, pool, tasks))) = (common::pool(), common::counted_pool().await)
    else {
        return;
    };
    let schema = table(&setup, "round_trips_export").await;
    common::rows(&pool, "SELECT 1").await;
    let request = TableExportRequest {
        schema: schema.clone(),
        table: "t".to_owned(),
        format: TableExportFormat::Csv,
        view: TableView::default(),
    };
    let ((), answers) = answers_of(&proxy, &tasks, async {
        let mut export = export_table(&pool, &request)
            .await
            .expect("the export starts");
        while export
            .next_chunk()
            .await
            .expect("a piece is read")
            .is_some()
        {}
    })
    .await;
    // The export takes its answers in this order: one for `BEGIN READ ONLY` and `SET LOCAL`, one for
    // the look at the table, one for the statement's columns, one for its rows, and the two answers
    // of the reset that releases the connection.
    assert_eq!(answers, 6);
    common::drop_schema(&setup, &schema).await;
}

/// A server message with a type byte and a body.
fn message(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut bytes = vec![kind];
    bytes.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
    bytes.extend_from_slice(body);
    bytes
}

#[test]
fn only_ready_for_query_messages_are_answers() {
    let mut pending = Vec::new();
    let mut bytes = message(b'C', b"SELECT 1\0");
    bytes.extend(message(b'Z', b"I"));
    bytes.extend(message(b'Z', b"T"));
    assert_eq!(count_answers(&mut pending, &bytes), 2);
    assert!(pending.is_empty());
}

#[test]
fn a_message_split_between_reads_is_counted_once() {
    let mut pending = Vec::new();
    let bytes = message(b'Z', b"I");
    assert_eq!(count_answers(&mut pending, &bytes[..3]), 0);
    assert_eq!(count_answers(&mut pending, &bytes[3..]), 1);
    assert!(pending.is_empty());
}
