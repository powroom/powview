//! `explain`: the plan of a statement, of a query_id from top_queries, and with an index that is
//! tried out. The tests with `pg_stat_statements` or HypoPG return early when the server does not
//! have the extension.

use super::live::Live;
use super::*;

/// Why an older PostgreSQL has no plan for a statement with parameters.
const NEEDS_16: &str = "A statement with $1 parameters needs PostgreSQL 16 or newer to get a plan without their values.";

/// A database with `pg_stat_statements` and `setup`, or `None` when the server does not preload the
/// extension, because its view cannot be read then.
async fn statements_live(tag: &str, setup: &str) -> Option<Live> {
    let live = Live::new(
        tag,
        &format!("CREATE EXTENSION pg_stat_statements; {setup}"),
    )
    .await?;
    let preloaded = support::value(
        &live.pool,
        "SELECT (current_setting('shared_preload_libraries') LIKE '%pg_stat_statements%')::text",
    )
    .await;
    (preloaded == "true").then_some(live)
}

/// The query_id of a statement of the database of `live`, as `pg_stat_statements` counts it.
async fn statement_id(live: &Live, statement: &str) -> String {
    let sql = format!(
        "SELECT queryid::text FROM pg_stat_statements WHERE query = '{}' AND dbid = (SELECT oid FROM pg_database WHERE datname = current_database())",
        statement.replace('\'', "''")
    );
    support::value(&live.pool, &sql).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_statement_is_explained_without_running_it() {
    let Some(live) = Live::new("explain_sql", "CREATE TABLE explain_orders (id int)").await else {
        return;
    };
    let plan = live.text("explain", json!({ "sql": "SELECT 1" })).await;
    assert_eq!(
        plan,
        "estimated plan, the statement did not run\nResult  (cost=0.00..0.01 rows=1 width=4)"
    );
    let analyzed = live
        .text("explain", json!({ "sql": "SELECT 1", "analyze": true }))
        .await;
    assert!(
        analyzed.starts_with("plan with measured times and rows\nResult"),
        "{analyzed}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn exactly_one_of_sql_and_query_id_is_given() {
    let Some(live) = Live::new("explain_one", "CREATE TABLE explain_orders (id int)").await else {
        return;
    };
    let message = "Give exactly one of sql and query_id.";
    assert_eq!(live.failure("explain", json!({})).await, message);
    assert_eq!(
        live.failure("explain", json!({ "sql": "SELECT 1", "query_id": "1" }))
            .await,
        message
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn analyze_is_refused_with_a_query_id_and_with_an_index() {
    let Some(live) = Live::new("explain_analyze", "CREATE TABLE explain_orders (id int)").await
    else {
        return;
    };
    assert_eq!(
        live.failure("explain", json!({ "query_id": "1", "analyze": true }))
            .await,
        "analyze cannot run a query_id: its parameters have no values, so the statement cannot run. Pass the statement as sql to measure it."
    );
    assert_eq!(
        live.failure(
            "explain",
            json!({
                "sql": "SELECT 1",
                "try_index": "CREATE INDEX ON explain_orders (id)",
                "analyze": true
            })
        )
        .await,
        "analyze cannot measure an index that does not exist: a real run cannot use it. Leave analyze out to see the estimated plans with and without the index."
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn try_index_is_one_create_index_statement() {
    let Some(live) = Live::new("explain_index_text", "CREATE TABLE explain_orders (id int)").await
    else {
        return;
    };
    assert_eq!(
        live.failure(
            "explain",
            json!({ "sql": "SELECT 1", "try_index": "DROP TABLE explain_orders" })
        )
        .await,
        "try_index takes one CREATE INDEX or CREATE UNIQUE INDEX statement, such as CREATE INDEX ON orders (customer_id)."
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_query_id_needs_pg_stat_statements_and_try_index_needs_hypopg() {
    let Some(live) = Live::new(
        "explain_no_extensions",
        "CREATE TABLE explain_orders (id int)",
    )
    .await
    else {
        return;
    };
    assert_eq!(
        live.failure("explain", json!({ "query_id": "1" })).await,
        "pg_stat_statements is not installed in this database. An admin can add it to shared_preload_libraries, restart the server and run CREATE EXTENSION pg_stat_statements."
    );
    assert_eq!(
        live.failure(
            "explain",
            json!({ "sql": "SELECT 1", "try_index": "CREATE INDEX ON explain_orders (id)" })
        )
        .await,
        "try_index needs the HypoPG extension, which is not installed in this database. An admin can install it with CREATE EXTENSION hypopg."
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_query_id_is_shown_with_its_statement_and_its_generic_plan() {
    let Some(live) = statements_live(
        "explain_query_id",
        "CREATE TABLE explain_orders (id int PRIMARY KEY, total int)",
    )
    .await
    else {
        return;
    };
    live.text(
        "run_query",
        json!({ "sql": "SELECT id FROM explain_orders WHERE total > 10" }),
    )
    .await;
    let id = statement_id(&live, "SELECT id FROM explain_orders WHERE total > $1").await;

    let text = live.text("explain", json!({ "query_id": id })).await;
    if live.server_version().await >= 160_000 {
        let status = format!("generic plan of query_id {id}, for any parameter values");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            &lines[..3],
            &[
                status.as_str(),
                "SELECT id FROM explain_orders WHERE total > $1",
                "plan:"
            ],
            "{text}"
        );
        assert!(text.contains("Seq Scan on explain_orders"), "{text}");
        assert!(text.contains("Filter: (total > $1)"), "{text}");
    } else {
        assert_eq!(
            text,
            format!(
                "query_id {id}; no plan: {NEEDS_16}\nSELECT id FROM explain_orders WHERE total > $1"
            )
        );
    }

    // The explain is in the audit log by its query_id, as it ran.
    let entries = powview_core::auth::audit::AuditLog::new(live.dir.path().to_path_buf())
        .read(50)
        .await
        .expect("audit reads");
    assert!(entries.iter().any(|entry| {
        entry.sql == format!("EXPLAIN query_id {id}")
            && entry.ok
            && matches!(entry.source, powview_core::auth::audit::AuditSource::Mcp)
    }));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_very_long_statement_does_not_hide_its_plan() {
    let Some(live) = statements_live("explain_long", "CREATE TABLE explain_orders (id int)").await
    else {
        return;
    };
    let columns: Vec<String> = (0..1_600).map(|index| format!("id AS c{index}")).collect();
    let sql = format!("SELECT {} FROM explain_orders", columns.join(", "));
    live.text("run_query", json!({ "sql": sql })).await;
    let id = statement_id(&live, &sql).await;
    let text = live.text("explain", json!({ "query_id": id })).await;
    assert!(text.starts_with("estimated plan of query_id "), "{text}");
    assert!(
        text.contains(" chars]\nplan:\nSeq Scan on explain_orders"),
        "{text}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_statement_without_parameters_has_an_estimated_plan() {
    let Some(live) =
        statements_live("explain_estimated", "CREATE TABLE explain_orders (id int)").await
    else {
        return;
    };
    live.text(
        "run_query",
        json!({ "sql": "SELECT count(*) FROM explain_orders" }),
    )
    .await;
    let id = statement_id(&live, "SELECT count(*) FROM explain_orders").await;
    let text = live.text("explain", json!({ "query_id": id })).await;
    assert!(
        text.starts_with(&format!("estimated plan of query_id {id}\n")),
        "{text}"
    );
    assert!(text.contains("Aggregate"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_statement_without_a_plan_is_shown_with_the_reason() {
    let Some(live) =
        statements_live("explain_no_plan", "CREATE TABLE explain_orders (id int)").await
    else {
        return;
    };
    live.run("CREATE TABLE explain_made (id int)").await;
    let id = statement_id(&live, "CREATE TABLE explain_made (id int)").await;
    let text = live.text("explain", json!({ "query_id": id })).await;
    assert_eq!(
        text,
        format!(
            "query_id {id}; no plan: syntax error at or near \"int\"\nCREATE TABLE explain_made (id int)"
        )
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_update_by_query_id_is_planned_and_does_not_run() {
    let Some(live) = statements_live(
        "explain_update",
        "CREATE TABLE explain_orders (id int PRIMARY KEY, total int); INSERT INTO explain_orders VALUES (1, 1)",
    )
    .await
    else {
        return;
    };
    live.text(
        "run_query",
        json!({ "sql": "UPDATE explain_orders SET total = 5 WHERE id = 1", "write": true }),
    )
    .await;
    // The same text once its numbers are parameters, so the same query_id.
    live.run("UPDATE explain_orders SET total = 1 WHERE id = 1")
        .await;
    let id = statement_id(&live, "UPDATE explain_orders SET total = $1 WHERE id = $2").await;

    let text = live.text("explain", json!({ "query_id": id })).await;
    let expected = if live.server_version().await >= 160_000 {
        "Update on explain_orders"
    } else {
        NEEDS_16
    };
    assert!(text.contains(expected), "{text}");
    assert_eq!(
        support::value(
            &live.pool,
            "SELECT total::text FROM explain_orders WHERE id = 1"
        )
        .await,
        "1"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_index_is_tried_out_and_its_two_plans_are_shown() {
    let Some(live) = Live::new(
        "explain_index",
        "CREATE TABLE explain_big AS SELECT g AS id, g % 1000 AS customer_id FROM generate_series(1, 100000) g; ANALYZE explain_big",
    )
    .await
    else {
        return;
    };
    let available = support::value(
        &live.pool,
        "SELECT (count(*) > 0)::text FROM pg_available_extensions WHERE name = 'hypopg'",
    )
    .await;
    if available != "true" {
        return;
    }
    live.run("CREATE EXTENSION hypopg").await;

    let text = live
        .text(
            "explain",
            json!({
                "sql": "SELECT * FROM explain_big WHERE customer_id = 7",
                "try_index": "CREATE INDEX ON explain_big (customer_id)"
            }),
        )
        .await;
    let lines: Vec<&str> = text.lines().collect();
    assert!(
        lines[0].starts_with("with the index the estimated cost is ")
            && lines[0].contains(" instead of ")
            && lines[0].ends_with("% less); an estimate, nothing was created"),
        "{text}"
    );
    assert!(lines.contains(&"without the index:"), "{text}");
    assert!(lines.contains(&"with the index:"), "{text}");
    assert!(text.contains("Seq Scan on explain_big"), "{text}");
}
