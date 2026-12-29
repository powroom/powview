//! PostgreSQL integration tests for the database health report.
//!
//! Set `POWVIEW_TEST_DATABASE_URL` to a superuser connection on a disposable server. Every test
//! creates a database of its own, because an extension belongs to a database and the report covers
//! a whole database. Without the variable every test returns early.
//!
//! What the slow-statements section says depends on whether the server preloads
//! `pg_stat_statements`. The tests pass either way; run them once with the preload and once
//! without it to see both answers:
//!
//! ```text
//! docker run -d --name powview-test-health-pg -p 127.0.0.1:55434:5432 \
//!   -e POSTGRES_USER=demo -e POSTGRES_PASSWORD=demo -e POSTGRES_DB=shop \
//!   postgres:17-alpine -c shared_preload_libraries=pg_stat_statements
//! POWVIEW_TEST_DATABASE_URL=postgres://demo:demo@127.0.0.1:55434/shop \
//!   cargo test -p powview-core --test health
//! ```

mod common;

use common::wait::wait_until;
use powview_core::admin::health::{DatabaseHealth, StatementsStatus, database_health};
use powview_core::postgres::Connection;
use powview_core::query::literal::quote_ident;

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

/// The report once it satisfies `ready`. PostgreSQL publishes the counts of a session a moment
/// after the statement that caused them.
async fn report_when(
    connection: &mut Connection,
    ready: impl Fn(&DatabaseHealth) -> bool,
) -> DatabaseHealth {
    let mut last = None;
    wait_until("the statistics catch up", async || {
        let report = database_health(connection).await.expect("the report");
        let done = ready(&report);
        last = Some(report);
        done
    })
    .await;
    last.expect("the report was read")
}

/// Whether the text is a point in time as the client reads it, or there is none.
fn is_time_or_missing(value: Option<&str>) -> bool {
    value.is_none_or(|value| value.len() == 24 && value.ends_with('Z'))
}

#[tokio::test]
async fn the_report_lists_unused_indexes_dead_rows_and_full_reads() {
    let Some(name) = common::database("health_report").await else {
        return;
    };
    let mut connection = common::connect_to(&name).await.expect("the new database");
    common::run_all(
        &mut connection,
        &[
            "CREATE TABLE unused (id integer PRIMARY KEY, code text UNIQUE, note text)",
            "CREATE INDEX unused_note_idx ON unused (note)",
            "CREATE TABLE changed (id integer) WITH (autovacuum_enabled = false)",
            "INSERT INTO changed SELECT generate_series(1, 2000)",
            "DELETE FROM changed WHERE id <= 1500",
            "CREATE TABLE scanned (id integer, pad text)",
            "INSERT INTO scanned SELECT g, 'x' FROM generate_series(1, 10000) g",
        ],
    )
    .await;
    for _ in 0..60 {
        common::run_all(&mut connection, &["SELECT count(*) FROM scanned"]).await;
    }

    let report = report_when(&mut connection, |report| {
        !report.stats.vacuum.is_empty()
            && report
                .stats
                .full_reads
                .first()
                .is_some_and(|table| table.seq_scans >= 60)
    })
    .await;

    // The indexes of the primary key and of the unique constraint are needed, scanned or not.
    let unused: Vec<&str> = report
        .stats
        .unused_indexes
        .iter()
        .map(|index| index.index.as_str())
        .collect();
    assert_eq!(unused, ["unused_note_idx"]);
    assert_eq!(report.stats.unused_indexes[0].schema, "public");
    assert_eq!(report.stats.unused_indexes[0].table, "unused");
    assert!(report.stats.unused_indexes[0].bytes > 0);

    assert_eq!(report.stats.vacuum.len(), 1, "{:?}", report.stats.vacuum);
    let changed = &report.stats.vacuum[0];
    assert_eq!(changed.table, "changed");
    assert_eq!(changed.dead_rows, 1500);
    assert_eq!(changed.live_rows, 500);
    assert_eq!(changed.last_vacuum, None);

    assert_eq!(
        report.stats.full_reads.len(),
        1,
        "{:?}",
        report.stats.full_reads
    );
    let scanned = &report.stats.full_reads[0];
    assert_eq!(scanned.table, "scanned");
    assert_eq!(scanned.index_scans, 0);
    assert!(scanned.rows_read >= 600_000, "{scanned:?}");
    assert_eq!(scanned.live_rows, 10_000);

    assert!(
        is_time_or_missing(report.stats.stats_since.as_deref()),
        "{:?}",
        report.stats.stats_since
    );
    // A database without the extension says so; the other sections are there all the same.
    assert_eq!(report.statements.status, StatementsStatus::NotInstalled);
    assert_eq!(report.statements.message, None);
    assert!(report.statements.rows.is_empty());

    connection.close().await;
    common::drop_database(&name).await;
}

#[tokio::test]
async fn slow_statements_are_read_from_the_schema_of_the_extension() {
    let Some(name) = common::database("health_statements").await else {
        return;
    };
    let mut connection = common::connect_to(&name).await.expect("the new database");
    // The schema is not on the search path.
    common::run_all(
        &mut connection,
        &[
            r#"CREATE SCHEMA "Monitoring tools""#,
            r#"CREATE EXTENSION pg_stat_statements SCHEMA "Monitoring tools""#,
            "SELECT 1 AS probe",
            "SELECT 2 AS probe",
            "EXPLAIN SELECT 1 AS planned",
        ],
    )
    .await;

    let statements = database_health(&mut connection)
        .await
        .expect("the report")
        .statements;
    assert_eq!(statements.message, None);
    if preloaded(&mut connection).await {
        assert_eq!(statements.status, StatementsStatus::Ok);
        let probe = statements
            .rows
            .iter()
            .find(|row| row.query.as_deref() == Some("SELECT $1 AS probe"))
            .expect("the statement is listed");
        assert_eq!(probe.calls, 2);
        assert_eq!(probe.rows, 2);
        assert!(probe.total_ms >= probe.mean_ms);
        assert!(
            !statements.rows.iter().any(|row| row
                .query
                .as_deref()
                .is_some_and(|query| query.starts_with("EXPLAIN"))),
            "{:?}",
            statements.rows
        );
        let shares: f64 = statements.rows.iter().map(|row| row.share).sum();
        assert!((0.0..=1.000_001).contains(&shares), "{shares}");
    } else {
        // PostgreSQL refuses to read the view then, and that is a state, not an error.
        assert_eq!(statements.status, StatementsStatus::NotLoaded);
        assert!(statements.rows.is_empty());
    }

    connection.close().await;
    common::drop_database(&name).await;
}

#[tokio::test]
async fn a_role_without_statistics_access_sees_no_statement_text() {
    let Some(name) = common::database("health_reader").await else {
        return;
    };
    let mut connection = common::connect_to(&name).await.expect("the new database");
    common::run_all(
        &mut connection,
        &["CREATE EXTENSION pg_stat_statements", "SELECT 1 AS probe"],
    )
    .await;
    // Roles belong to the whole server: this one is rolled back with the transaction.
    let role = quote_ident(&name);
    common::run_all(
        &mut connection,
        &[
            "BEGIN",
            &format!("CREATE ROLE {role} NOLOGIN"),
            &format!("SET ROLE {role}"),
        ],
    )
    .await;
    let report = database_health(&mut connection).await;
    common::run_all(&mut connection, &["ROLLBACK"]).await;
    let statements = report.expect("the report").statements;

    if preloaded(&mut connection).await {
        assert_eq!(statements.status, StatementsStatus::Ok);
        assert!(!statements.rows.is_empty());
        // Only the statements that the role ran itself have a text.
        assert!(
            statements.rows.iter().any(|row| row.query.is_none()),
            "{:?}",
            statements.rows
        );
        assert!(
            !statements
                .rows
                .iter()
                .any(|row| row.query.as_deref() == Some("SELECT $1 AS probe")),
            "{:?}",
            statements.rows
        );
    } else {
        assert_eq!(statements.status, StatementsStatus::NotLoaded);
    }

    connection.close().await;
    common::drop_database(&name).await;
}
