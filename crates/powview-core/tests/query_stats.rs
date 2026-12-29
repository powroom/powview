//! PostgreSQL integration tests for the query statistics and the table sizes.
//!
//! Set `POWVIEW_TEST_DATABASE_URL` to a superuser connection on a disposable server. Every test
//! creates a database of its own, because `pg_stat_statements` keeps its statistics per database.
//! Without the variable every test returns early.
//!
//! The statistics need `pg_stat_statements` in `shared_preload_libraries`. The tests pass either
//! way: without the preload the read is refused, and the test checks that instead.

mod common;

use common::with_cleanup;
use powview_core::admin::error::AdminError;
use powview_core::admin::query_stats::{
    Order, Statement, TableStats, statement_stats, table_stats, top_statements,
};
use powview_core::postgres::Connection;

/// Whether the server preloads `pg_stat_statements`.
async fn preloaded(connection: &mut Connection) -> bool {
    connection
        .query_one(
            "SELECT current_setting('shared_preload_libraries') LIKE '%pg_stat_statements%' AS preloaded",
            &[],
        )
        .await
        .expect("the setting is readable")
        .get("preloaded")
        .expect("a boolean")
}

/// The message of a read that is refused.
fn refusal<T: std::fmt::Debug>(result: Result<T, AdminError>) -> String {
    match result {
        Err(AdminError::Refused(message)) => message,
        other => panic!("the read is not refused: {other:?}"),
    }
}

/// The statement whose text contains `marker`.
fn find<'a>(statements: &'a [Statement], marker: &str) -> &'a Statement {
    statements
        .iter()
        .find(|statement| statement.sql.contains(marker))
        .unwrap_or_else(|| panic!("no statement contains {marker}: {statements:?}"))
}

#[tokio::test]
async fn a_database_without_the_extension_has_no_statistics() {
    let Some(name) = common::database("query_stats_missing").await else {
        return;
    };
    let mut connection = common::connect_to(&name).await.expect("the new database");
    with_cleanup(
        async {
            let stats = refusal(statement_stats(&mut connection).await);
            assert!(stats.contains("is not installed"), "{stats}");
            let top = refusal(top_statements(&mut connection, Order::TotalTime, 10).await);
            assert_eq!(top, stats);
        },
        common::drop_database(&name),
    )
    .await
}

#[tokio::test]
async fn an_installed_extension_that_is_not_preloaded_is_reported() {
    let Some(name) = common::database("query_stats_not_loaded").await else {
        return;
    };
    let mut connection = common::connect_to(&name).await.expect("the new database");
    with_cleanup(
        async {
            common::run_all(&mut connection, &["CREATE EXTENSION pg_stat_statements"]).await;
            if preloaded(&mut connection).await {
                // The server collects the statistics, so the statements are there.
                statement_stats(&mut connection)
                    .await
                    .expect("the statistics");
            } else {
                let message = refusal(statement_stats(&mut connection).await);
                assert!(
                    message.contains("is not in shared_preload_libraries"),
                    "{message}"
                );
            }
        },
        common::drop_database(&name),
    )
    .await
}

#[tokio::test]
async fn statements_are_summed_by_id_and_commands_are_left_out() {
    let Some(name) = common::database("query_stats_sums").await else {
        return;
    };
    let mut connection = common::connect_to(&name).await.expect("the new database");
    with_cleanup(
        async {
            common::run_all(
                &mut connection,
                &[
                    "CREATE EXTENSION pg_stat_statements",
                    "CREATE TABLE widgets (id integer)",
                    "INSERT INTO widgets SELECT generate_series(1, 5)",
                    "SELECT count(*) FROM widgets WHERE id = 1",
                    "SELECT count(*) FROM widgets WHERE id = 2",
                    "SELECT count(*) FROM widgets WHERE id = 3",
                    "SET application_name = 'query stats test'",
                    "EXPLAIN SELECT id FROM widgets",
                    "-- name: OneWidget :one\nSELECT id AS named FROM widgets",
                    "/* job 7 */ SET work_mem = '4MB'",
                    "BEGIN",
                    "COMMIT",
                ],
            )
            .await;
            let stats = statement_stats(&mut connection)
                .await
                .expect("the statistics");
            assert_eq!(stats.database, name);
            assert_eq!(stats.hidden, 0, "the owner of the test sees every row");
            assert!(
                stats.since.is_some(),
                "pg_stat_statements_info tells the reset time"
            );

            // The three texts differ only by a constant, so PostgreSQL gives them one query id.
            let counted = find(&stats.statements, "FROM widgets WHERE id");
            assert_eq!(counted.calls, 3, "{counted:?}");
            assert_eq!(counted.rows, 3, "{counted:?}");
            assert!(counted.is_select);
            assert!(counted.total_ms >= 0.0 && counted.max_ms >= counted.mean_ms);
            assert!((counted.mean_ms - counted.total_ms / 3.0).abs() < 1e-9);

            for statement in &stats.statements {
                let text = statement.sql.to_ascii_uppercase();
                for command in ["EXPLAIN", "SET ", "BEGIN", "COMMIT"] {
                    assert!(
                        !text.contains(command),
                        "a command is not an application query: {}",
                        statement.sql
                    );
                }
            }

            // The comment before a statement does not hide what it is. PostgreSQL keeps that comment
            // in the text up to version 17.
            let named = find(&stats.statements, "AS named");
            assert!(named.is_select, "{named:?}");

            let insert = find(&stats.statements, "INSERT INTO widgets");
            assert!(!insert.is_select);
            assert_eq!(insert.rows, 5);
        },
        common::drop_database(&name),
    )
    .await
}

#[tokio::test]
async fn the_top_statements_follow_the_order_and_the_limit() {
    let Some(name) = common::database("query_stats_top").await else {
        return;
    };
    let mut connection = common::connect_to(&name).await.expect("the new database");
    with_cleanup(
        async {
            common::run_all(
                &mut connection,
                &[
                    "CREATE EXTENSION pg_stat_statements",
                    "CREATE TABLE gadgets (id integer)",
                    "SELECT count(*) FROM gadgets WHERE id = 1",
                    "SELECT count(*) FROM gadgets WHERE id = 2",
                    "SELECT count(*) FROM gadgets WHERE id = 3",
                    "SELECT id FROM gadgets WHERE id = 4",
                ],
            )
            .await;
            let all = statement_stats(&mut connection)
                .await
                .expect("the statistics");
            let total: f64 = all
                .statements
                .iter()
                .map(|statement| statement.total_ms)
                .sum();

            let by_calls = top_statements(&mut connection, Order::Calls, 1)
                .await
                .expect("the statistics");
            assert_eq!(by_calls.rows.len(), 1, "the limit cuts the list");
            assert_eq!(by_calls.rows[0].calls, 3, "{:?}", by_calls.rows);
            assert!(by_calls.rows[0].sql.contains("gadgets"));
            // Reading the statistics records the statements that read them, so the second read can
            // see more statements than the first one did.
            assert!(by_calls.statements >= all.statements.len());
            assert_eq!(by_calls.matching, by_calls.statements);
            // The statistics of the statements that ran in between grow, so the total only has to be
            // the time of what ran.
            assert!(
                by_calls.total_ms >= total,
                "{} < {total}",
                by_calls.total_ms
            );

            // Nothing in a test database is called a thousand times, so the list is empty.
            let many = top_statements(&mut connection, Order::ManySmallCalls, 10)
                .await
                .expect("the statistics");
            assert!(many.rows.is_empty());
            assert_eq!(many.matching, 0);
            assert!(many.statements > 0);
        },
        common::drop_database(&name),
    )
    .await
}

#[tokio::test]
async fn table_sizes_and_scans_are_read_for_user_tables() {
    let Some(name) = common::database("query_stats_tables").await else {
        return;
    };
    let mut connection = common::connect_to(&name).await.expect("the new database");
    with_cleanup(
        async {
            common::run_all(
                &mut connection,
                &[
                    "CREATE TABLE sized (id integer, pad text)",
                    "INSERT INTO sized SELECT g, repeat('x', 100) FROM generate_series(1, 2000) g",
                    "ANALYZE sized",
                    "CREATE TABLE unanalyzed (id integer)",
                    "SELECT count(*) FROM sized WHERE pad = 'y'",
                ],
            )
            .await;
            let tables: Vec<TableStats> = table_stats(&mut connection).await.expect("the tables");
            let sized = tables
                .iter()
                .find(|table| table.name == "sized")
                .expect("the table is listed");
            assert_eq!(sized.schema, "public");
            assert!(sized.bytes > 100_000, "{sized:?}");
            assert!(
                sized.estimated_rows.is_some_and(|rows| rows > 1_000),
                "{sized:?}"
            );
            let unanalyzed = tables
                .iter()
                .find(|table| table.name == "unanalyzed")
                .expect("the table is listed");
            assert_eq!(unanalyzed.estimated_rows, None, "{unanalyzed:?}");
        },
        common::drop_database(&name),
    )
    .await
}

#[test]
fn a_statement_is_sometimes_slow_or_called_very_often_by_its_numbers() {
    let statement =
        |calls: i64, mean_ms: f64, spread_ms: f64, max_ms: f64, rows: i64, is_select: bool| {
            Statement {
                query_id: 1,
                sql: "SELECT 1".to_owned(),
                calls,
                total_ms: mean_ms * calls as f64,
                mean_ms,
                max_ms,
                spread_ms,
                rows,
                is_select,
            }
        };
    // Fast on average, with a few calls of 400 ms.
    assert!(statement(40, 2.0, 60.0, 400.0, 40, true).is_sometimes_slow());
    // Too few calls to say anything about the spread.
    assert!(!statement(19, 2.0, 60.0, 400.0, 19, true).is_sometimes_slow());
    // The spread is not large next to the mean.
    assert!(!statement(40, 2.0, 3.0, 400.0, 40, true).is_sometimes_slow());
    // The slowest call is not slow enough.
    assert!(!statement(40, 2.0, 60.0, 50.0, 40, true).is_sometimes_slow());
    // A read of a row or less each time, called very often.
    assert!(statement(1_000, 0.2, 0.1, 3.0, 1_000, true).is_many_small_calls());
    assert!(!statement(999, 0.2, 0.1, 3.0, 999, true).is_many_small_calls());
    assert!(!statement(5_000, 0.2, 0.1, 3.0, 5_001, true).is_many_small_calls());
    assert!(!statement(5_000, 0.2, 0.1, 3.0, 5_000, false).is_many_small_calls());
}
