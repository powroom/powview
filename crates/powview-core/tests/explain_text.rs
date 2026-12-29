//! Integration tests for `explain` with a query_id or an index that is tried out: plans, refusals
//! and the statements that must not run. They need `POWVIEW_TEST_DATABASE_URL` (see `common`). The
//! tests that need `pg_stat_statements` or HypoPG return early when the server does not have them.

mod common;

use powview_core::admin::error::AdminError;
use powview_core::postgres::{Cell, Pool};
use powview_core::query::explain_text::{
    ExplainTarget, ExplainText, ExplainTextRequest, Outcome, explain_text,
};

/// A request to explain one statement of the agent.
fn sql_request(sql: &str) -> ExplainTextRequest {
    ExplainTextRequest {
        target: ExplainTarget::Sql(sql.to_owned()),
        try_index: None,
    }
}

/// A request to explain a query_id, with an index when `index` is given.
fn query_request(id: &str, index: Option<&str>) -> ExplainTextRequest {
    ExplainTextRequest {
        target: ExplainTarget::QueryId(id.to_owned()),
        try_index: index.map(str::to_owned),
    }
}

/// The SQLSTATE of a refusal of PostgreSQL, or `None` for a refusal of the request.
fn postgres_code(error: &AdminError) -> Option<&str> {
    match error {
        AdminError::Postgres(error) => error.code(),
        _ => None,
    }
}

/// The text of the one value of a query that returns one value.
async fn text_of(pool: &Pool, sql: &str) -> String {
    match common::rows(pool, sql).await.as_slice() {
        [row] => match row.as_slice() {
            [Cell::Text(text)] => text.clone(),
            other => panic!("one text value expected: {other:?}"),
        },
        other => panic!("one row expected: {other:?}"),
    }
}

/// Whether the server has the extension, so that a test can use it.
async fn available(pool: &Pool, extension: &str) -> bool {
    let sql = format!(
        "SELECT (count(*) > 0)::text FROM pg_available_extensions WHERE name = '{extension}'"
    );
    text_of(pool, &sql).await == "true"
}

/// A pool for a new database with `pg_stat_statements` installed. `None` when the server does not
/// preload the extension, because its view cannot be read then; the database is dropped.
async fn statements_pool(tag: &str) -> Option<Pool> {
    let database = common::database(tag).await?;
    let pool = common::pool_for(&database)?;
    common::run(&pool, "CREATE EXTENSION pg_stat_statements").await;
    let preloaded = text_of(
        &pool,
        "SELECT (current_setting('shared_preload_libraries') LIKE '%pg_stat_statements%')::text",
    )
    .await;
    if preloaded == "true" {
        return Some(pool);
    }
    common::drop_database(&database).await;
    None
}

/// The query_id of a statement of this database, as `pg_stat_statements` counts it.
async fn query_id_of(pool: &Pool, statement: &str) -> String {
    let sql = format!(
        "SELECT queryid::text FROM pg_stat_statements WHERE query = '{}' AND dbid = (SELECT oid FROM pg_database WHERE datname = current_database())",
        statement.replace('\'', "''")
    );
    text_of(pool, &sql).await
}

/// The plan lines of an explain that has one, or the outcome when it has none.
fn plan_of(explained: ExplainText) -> Vec<String> {
    match explained.outcome {
        Outcome::Plan(lines) => lines,
        other => panic!("a plan expected: {other:?}"),
    }
}

#[tokio::test]
async fn a_query_id_is_explained_with_its_statement_and_a_generic_plan() {
    let Some(pool) = statements_pool("explain_text_query").await else {
        return;
    };
    common::run(&pool, "CREATE TABLE orders (id int PRIMARY KEY, total int)").await;
    common::run(&pool, "INSERT INTO orders VALUES (1, 1)").await;
    common::run(&pool, "SELECT id FROM orders WHERE total > 10").await;
    let id = query_id_of(&pool, "SELECT id FROM orders WHERE total > $1").await;

    let explained = explain_text(&pool, &query_request(&id, None))
        .await
        .expect("the explain runs");
    assert_eq!(explained.query_id, Some(id.parse().expect("a number")));
    assert_eq!(
        explained.statement.as_deref(),
        Some("SELECT id FROM orders WHERE total > $1")
    );
    assert!(explained.generic);
    if pool.get().await.expect("a connection").server_version() >= 160_000 {
        let lines = plan_of(explained);
        assert!(
            lines.iter().any(|line| line.contains("Seq Scan on orders")),
            "{lines:?}"
        );
    } else {
        assert!(
            matches!(explained.outcome, Outcome::NoPlan(_)),
            "{explained:?}"
        );
    }
    common::drop_database(&pool.options().database).await;
}

#[tokio::test]
async fn an_update_by_query_id_is_planned_and_does_not_run() {
    let Some(pool) = statements_pool("explain_text_update").await else {
        return;
    };
    common::run(&pool, "CREATE TABLE orders (id int PRIMARY KEY, total int)").await;
    common::run(&pool, "INSERT INTO orders VALUES (1, 1)").await;
    // Both statements have the same text once their numbers are parameters.
    common::run(&pool, "UPDATE orders SET total = 5 WHERE id = 1").await;
    common::run(&pool, "UPDATE orders SET total = 1 WHERE id = 1").await;
    let id = query_id_of(&pool, "UPDATE orders SET total = $1 WHERE id = $2").await;

    let explained = explain_text(&pool, &query_request(&id, None))
        .await
        .expect("the explain runs");
    if pool.get().await.expect("a connection").server_version() >= 160_000 {
        let lines = plan_of(explained);
        assert!(
            lines.iter().any(|line| line.contains("Update on orders")),
            "{lines:?}"
        );
    }
    assert_eq!(
        text_of(&pool, "SELECT total::text FROM orders WHERE id = 1").await,
        "1"
    );
    common::drop_database(&pool.options().database).await;
}

#[tokio::test]
async fn an_unknown_or_malformed_query_id_is_refused() {
    let Some(pool) = statements_pool("explain_text_unknown").await else {
        return;
    };
    let unknown = explain_text(&pool, &query_request("123456789", None))
        .await
        .expect_err("no such statement");
    assert_eq!(
        unknown.to_string(),
        "No statement with query_id 123456789 in this database. top_queries lists them."
    );
    let malformed = explain_text(&pool, &query_request("12x", None))
        .await
        .expect_err("not a number");
    assert_eq!(
        malformed.to_string(),
        "query_id must be a number, such as 123. top_queries lists them."
    );
    common::drop_database(&pool.options().database).await;
}

#[tokio::test]
async fn a_query_id_needs_pg_stat_statements_in_this_database() {
    let Some(database) = common::database("explain_text_no_statements").await else {
        return;
    };
    let pool = common::pool_for(&database).expect("the test database has options");
    let error = explain_text(&pool, &query_request("1", None))
        .await
        .expect_err("the extension is missing");
    assert_eq!(
        error.to_string(),
        "pg_stat_statements is not installed in this database. An admin can add it to shared_preload_libraries, restart the server and run CREATE EXTENSION pg_stat_statements."
    );
    common::drop_database(&database).await;
}

#[tokio::test]
async fn try_index_needs_hypopg_in_this_database() {
    let Some(database) = common::database("explain_text_no_hypopg").await else {
        return;
    };
    let pool = common::pool_for(&database).expect("the test database has options");
    let request = ExplainTextRequest {
        target: ExplainTarget::Sql("SELECT 1".to_owned()),
        try_index: Some("CREATE INDEX ON orders (customer_id)".to_owned()),
    };
    let error = explain_text(&pool, &request)
        .await
        .expect_err("the extension is missing");
    assert_eq!(
        error.to_string(),
        "try_index needs the HypoPG extension, which is not installed in this database. An admin can install it with CREATE EXTENSION hypopg."
    );
    common::drop_database(&database).await;
}

#[tokio::test]
async fn try_index_takes_one_create_index_and_sql_one_read() {
    // These are refused before any connection is made.
    let Some(pool) = common::pool() else {
        return;
    };
    for index in [
        "DROP TABLE orders",
        "CREATE TABLE t (a int)",
        "CREATE INDEX ON t (a); SELECT 1",
        "",
    ] {
        let request = ExplainTextRequest {
            target: ExplainTarget::Sql("SELECT 1".to_owned()),
            try_index: Some(index.to_owned()),
        };
        let error = explain_text(&pool, &request)
            .await
            .expect_err("not one CREATE INDEX");
        assert!(
            error
                .to_string()
                .starts_with("try_index takes one CREATE INDEX or CREATE UNIQUE INDEX"),
            "{index}: {error}"
        );
    }
    for sql in ["DELETE FROM orders", "SELECT 1; SELECT 2"] {
        let error = explain_text(&pool, &sql_request(sql))
            .await
            .expect_err("not one read");
        assert!(
            error
                .to_string()
                .starts_with("Only one read-only statement"),
            "{sql}: {error}"
        );
    }
}

#[tokio::test]
async fn a_statement_with_parameters_is_planned_generically_from_postgresql_16() {
    let Some(database) = common::database("explain_text_generic").await else {
        return;
    };
    let pool = common::pool_for(&database).expect("the test database has options");
    let version = pool.get().await.expect("a connection").server_version();
    let explained = explain_text(&pool, &sql_request("SELECT $1::int"))
        .await
        .expect("the explain runs");
    if version >= 160_000 {
        assert!(explained.generic);
        assert!(
            matches!(explained.outcome, Outcome::Plan(_)),
            "{explained:?}"
        );
    } else {
        assert_eq!(
            explained.outcome,
            Outcome::NoPlan(
                "A statement with $1 parameters needs PostgreSQL 16 or newer to get a plan without their values."
                    .to_owned()
            )
        );
    }
    common::drop_database(&database).await;
}

#[tokio::test]
async fn a_hidden_commit_in_sql_is_refused_by_the_server() {
    let Some(pool) = common::pool_with_backslash_escapes("explain_text_sql_smuggled").await else {
        return;
    };
    let plain = explain_text(&pool, &sql_request(&format!("SELECT {}", common::SMUGGLED)))
        .await
        .expect_err("the server runs one command only");
    assert_eq!(postgres_code(&plain), Some("42601"), "{plain}");

    let version = pool.get().await.expect("a connection").server_version();
    let generic = explain_text(
        &pool,
        &sql_request(&format!("SELECT $1::int, {}", common::SMUGGLED)),
    )
    .await;
    if version >= 160_000 {
        let error = generic.expect_err("the server runs one command only");
        assert_eq!(postgres_code(&error), Some("42601"), "{error}");
    } else {
        assert!(matches!(
            generic.expect("no server").outcome,
            Outcome::NoPlan(_)
        ));
    }
    assert!(!common::table_exists(&pool, common::SMUGGLED_TABLE).await);
    common::drop_database(&pool.options().database).await;
}

/// A database with 100,000 rows in `payments`, analyzed, and HypoPG installed. `None` when the server
/// does not have HypoPG; the database is dropped then.
async fn hypopg_pool(tag: &str) -> Option<Pool> {
    let database = common::database(tag).await?;
    let pool = common::pool_for(&database)?;
    if !available(&pool, "hypopg").await {
        common::drop_database(&database).await;
        return None;
    }
    common::run(&pool, "CREATE EXTENSION hypopg").await;
    common::run(
        &pool,
        "CREATE TABLE payments AS SELECT g AS id, g % 1000 AS customer_id FROM generate_series(1, 100000) g",
    )
    .await;
    common::run(&pool, "ANALYZE payments").await;
    Some(pool)
}

#[tokio::test]
async fn an_index_is_tried_out_and_is_not_kept() {
    let Some(pool) = hypopg_pool("explain_text_index").await else {
        return;
    };
    let request = ExplainTextRequest {
        target: ExplainTarget::Sql("SELECT * FROM payments WHERE customer_id = 7".to_owned()),
        try_index: Some("CREATE INDEX ON payments (customer_id)".to_owned()),
    };
    let explained = explain_text(&pool, &request)
        .await
        .expect("the explain runs");
    let Outcome::Index(trial) = explained.outcome else {
        panic!("a trial expected: {explained:?}");
    };
    assert!(trial.used, "{:?}", trial.with);
    assert!(trial.cost_with < trial.cost_without, "{trial:?}");
    assert!(
        trial.without[0].contains("Seq Scan on payments"),
        "{:?}",
        trial.without
    );

    // PostgreSQL does not use an index on a column that the statement does not filter by.
    let unused = ExplainTextRequest {
        target: ExplainTarget::Sql("SELECT * FROM payments WHERE customer_id = 7".to_owned()),
        try_index: Some("CREATE INDEX ON payments (id)".to_owned()),
    };
    let explained = explain_text(&pool, &unused)
        .await
        .expect("the explain runs");
    let Outcome::Index(trial) = explained.outcome else {
        panic!("a trial expected: {explained:?}");
    };
    assert!(!trial.used, "{:?}", trial.with);
    assert_eq!(trial.cost_with, trial.cost_without);

    // The hypothetical indexes lived in the session that was given back.
    assert_eq!(
        text_of(&pool, "SELECT count(*)::text FROM hypopg_list_indexes").await,
        "0"
    );
    assert_eq!(
        text_of(
            &pool,
            "SELECT count(*)::text FROM pg_indexes WHERE tablename = 'payments'"
        )
        .await,
        "0"
    );
    common::drop_database(&pool.options().database).await;
}

#[tokio::test]
async fn a_query_id_is_explained_with_an_index() {
    let Some(pool) = hypopg_pool("explain_text_query_index").await else {
        return;
    };
    if !available(&pool, "pg_stat_statements").await {
        common::drop_database(&pool.options().database).await;
        return;
    }
    common::run(&pool, "CREATE EXTENSION pg_stat_statements").await;
    common::run(&pool, "SELECT * FROM payments WHERE customer_id = 7").await;
    let id = query_id_of(&pool, "SELECT * FROM payments WHERE customer_id = $1").await;
    let explained = explain_text(
        &pool,
        &query_request(&id, Some("CREATE INDEX ON payments (customer_id)")),
    )
    .await
    .expect("the explain runs");
    assert_eq!(
        explained.statement.as_deref(),
        Some("SELECT * FROM payments WHERE customer_id = $1")
    );
    assert!(
        matches!(explained.outcome, Outcome::Index(_)),
        "{explained:?}"
    );
    common::drop_database(&pool.options().database).await;
}

#[tokio::test]
async fn a_hidden_commit_in_try_index_does_not_run() {
    let Some(pool) = common::pool_with_backslash_escapes("explain_text_index_smuggled").await
    else {
        return;
    };
    if !available(&pool, "hypopg").await {
        common::drop_database(&pool.options().database).await;
        return;
    }
    common::run(&pool, "CREATE EXTENSION hypopg").await;
    common::run(&pool, "CREATE TABLE payments (id int)").await;
    let request = ExplainTextRequest {
        target: ExplainTarget::Sql("SELECT * FROM payments".to_owned()),
        try_index: Some(format!(
            "CREATE INDEX ON payments (id) WHERE {}",
            common::SMUGGLED
        )),
    };
    // Whether HypoPG refuses the text or not, the commit in it does not run.
    let _ = explain_text(&pool, &request).await;
    assert!(!common::table_exists(&pool, common::SMUGGLED_TABLE).await);
    common::drop_database(&pool.options().database).await;
}
