//! Integration tests for EXPLAIN: plans, Explain Analyze, generic plans, locks, errors and stops.
//! They need `POWVIEW_TEST_DATABASE_URL` (see `common`).

mod common;

use powview_core::postgres::Pool;
use powview_core::query::cancel::CancelSignal;
use powview_core::query::explain::{ExplainResult, ExplainUnavailable, explain_sql};
use powview_core::query::literal::quote_ident;

async fn explain(pool: &Pool, sql: &str) -> ExplainResult {
    explain_sql(pool, sql, false, &CancelSignal::new())
        .await
        .expect("explain starts")
}

async fn explain_analyze(pool: &Pool, sql: &str) -> ExplainResult {
    explain_sql(pool, sql, true, &CancelSignal::new())
        .await
        .expect("explain starts")
}

/// The first version with `EXPLAIN (GENERIC_PLAN)`.
async fn has_generic_plans(pool: &Pool) -> bool {
    pool.get().await.expect("a connection").server_version() >= 160_000
}

#[tokio::test]
async fn a_statement_has_a_plan_and_with_analyze_its_times() {
    let Some(options) = common::options() else {
        return;
    };
    let (pool, tasks) = common::tracked_pool(options);
    let plain = explain(&pool, "SELECT 1").await;
    common::settle(&tasks).await;
    assert_eq!(plain.base.error, None);
    assert_eq!(plain.unavailable, None);
    assert!(!plain.analyzed);
    assert!(!plain.generic);
    let plan = plain.plan.expect("a plan");
    assert_eq!(plan["Plan"]["Node Type"], "Result");
    assert_eq!(plan["Plan"]["Actual Rows"], serde_json::Value::Null);
    assert_eq!(plan["Execution Time"], serde_json::Value::Null);

    let analyzed = explain_analyze(&pool, "SELECT 1").await;
    assert_eq!(analyzed.base.error, None);
    assert!(analyzed.analyzed);
    let plan = analyzed.plan.expect("a plan");
    assert_eq!(plan["Plan"]["Actual Rows"].as_f64(), Some(1.0));
    assert!(plan["Execution Time"].is_number(), "{plan}");
    // Both left the connection as good as new.
    common::settle(&tasks).await;
    assert_eq!(pool.size(), 1);
}

#[tokio::test]
async fn a_statement_with_parameters_gets_a_generic_plan() {
    let Some(pool) = common::pool() else {
        return;
    };
    let sql = "SELECT oid FROM pg_class WHERE relname = $1";
    let generic = explain(&pool, sql).await;
    assert_eq!(generic.base.error, None);
    if has_generic_plans(&pool).await {
        assert!(generic.generic);
        assert_eq!(generic.unavailable, None);
        assert!(generic.plan.is_some());
    } else {
        assert_eq!(
            generic.unavailable,
            Some(ExplainUnavailable::NeedsNewerPostgres)
        );
        assert_eq!(generic.plan, None);
    }

    let analyzed = explain_analyze(&pool, sql).await;
    assert_eq!(analyzed.base.error, None);
    assert_eq!(analyzed.plan, None);
    assert_eq!(
        analyzed.unavailable,
        Some(ExplainUnavailable::NeedsValuesAnalyze)
    );

    // A `$1` in a string, a comment or a name is no parameter.
    let none = explain(&pool, "SELECT '$1' AS a$1 /* $1 */ -- $1").await;
    assert_eq!(none.base.error, None);
    assert!(!none.generic);
    assert!(none.plan.is_some());
}

#[tokio::test]
async fn a_generic_plan_needs_values_when_a_type_is_not_known() {
    let Some(pool) = common::pool() else {
        return;
    };
    if !has_generic_plans(&pool).await {
        return;
    }
    for sql in ["SELECT -$1", "SELECT unnest($1)", "SELECT to_jsonb($1)"] {
        let refused = explain(&pool, sql).await;
        assert_eq!(
            (refused.unavailable, refused.base.error),
            (Some(ExplainUnavailable::NeedsValues), None),
            "{sql}"
        );
    }
    let refused = explain(&pool, "SELECT $1 + $2").await;
    assert_eq!(refused.base.error, None);
    assert_eq!(refused.unavailable, Some(ExplainUnavailable::NeedsValues));
    let notices: Vec<(&str, &str)> = refused
        .base
        .notices
        .iter()
        .map(|notice| (notice.severity.as_str(), notice.message.as_str()))
        .collect();
    assert_eq!(
        notices,
        [(
            "INFO",
            "Postgres could not plan the query: operator is not unique: unknown + unknown"
        )]
    );
}

#[tokio::test]
async fn a_mistake_in_a_statement_with_parameters_is_an_error() {
    let Some(pool) = common::pool() else {
        return;
    };
    if !has_generic_plans(&pool).await {
        return;
    }
    for (sql, code, position) in [
        ("SELECT * FROM powview_missing WHERE id = $1", "42P01", 14),
        ("SELEC $1", "42601", 0),
        ("SELECT nope, $1::int FROM pg_class", "42703", 7),
    ] {
        let refused = explain(&pool, sql).await;
        assert_eq!(refused.unavailable, None, "{sql}");
        let info = refused.base.error.expect(sql).info;
        assert_eq!(
            (info.code.as_deref(), info.position),
            (Some(code), Some(position)),
            "{sql}"
        );
    }
}

#[tokio::test]
async fn an_error_has_its_place_in_the_statement() {
    let Some(pool) = common::pool() else {
        return;
    };
    let sql = "-- 😀\nSELECT '😀', nosuch";
    let failed = explain(&pool, sql).await;
    assert_eq!(failed.plan, None);
    let error = failed.base.error.expect("an error");
    assert_eq!(error.info.code.as_deref(), Some("42703"));
    assert_eq!(error.statement_index, Some(0));
    // The client counts UTF-16 units, and an emoji has two.
    let before = &sql[..sql.find("nosuch").expect("the name")];
    assert_eq!(error.info.position, Some(before.encode_utf16().count()));
}

#[tokio::test]
async fn analyze_changes_nothing() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "explain_analyze").await;
    let table = format!("{}.t", quote_ident(&schema));
    common::run(&pool, &format!("CREATE TABLE {table} (id int)")).await;
    let insert = format!("INSERT INTO {table} SELECT generate_series(1, 3)");

    let analyzed = explain_analyze(&pool, &insert).await;
    assert_eq!(analyzed.base.error, None);
    assert!(analyzed.plan.is_some());
    assert_eq!(common::count(&pool, &schema, "t").await, 0);

    // A read-only connection refuses it, and it cannot be made writable.
    let read_only = common::read_only_pool().expect("the test database is configured");
    for (sql, code) in [
        (insert.as_str(), "25006"),
        (
            "SELECT set_config('transaction_read_only', 'off', false)",
            "25001",
        ),
    ] {
        let refused = explain_analyze(&read_only, sql).await;
        assert_eq!(refused.plan, None);
        let error = refused.base.error.expect(sql);
        assert_eq!(error.info.code.as_deref(), Some(code), "{sql}");
    }
    assert_eq!(common::count(&pool, &schema, "t").await, 0);
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn a_plan_does_not_wait_for_a_lock() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "explain_lock").await;
    let table = format!("{}.t", quote_ident(&schema));
    common::run(&pool, &format!("CREATE TABLE {table} (id int)")).await;
    let mut locker = common::transaction().await.expect("a transaction");
    let lock = format!("LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE");
    locker.execute(lock.as_str()).await.expect("a lock");

    let locked = explain(&pool, &format!("SELECT * FROM {table}")).await;
    let error = locked.base.error.expect("lock error");
    assert_eq!(error.info.code.as_deref(), Some("55P03"));
    assert_eq!(
        error.info.message,
        "A table in this query is locked by another session (for example by ALTER TABLE). Try again in a moment."
    );
    drop(locker);
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn what_cannot_be_explained_needs_no_connection() {
    let Some(pool) = common::pool() else {
        return;
    };
    let empty = explain(&pool, "  \n ").await;
    assert_eq!((empty.base.error, empty.plan), (None, None));

    let several = explain(&pool, "select 1; select 2").await;
    let error = several.base.error.expect("an error");
    assert_eq!(
        error.info.message,
        "Explain works on one statement at a time. Put the cursor in a statement or select it."
    );
    assert_eq!(error.statement_index, None);

    let twice = explain(&pool, "explain select 1").await;
    let error = twice.base.error.expect("an error");
    assert_eq!(
        error.info.message,
        "Remove EXPLAIN from the statement. The Explain button adds it."
    );
    assert_eq!(error.statement_index, Some(0));
    assert_eq!(pool.size(), 0);
}

#[tokio::test]
async fn an_explain_runs_one_statement() {
    let Some(pool) = common::pool_with_backslash_escapes("explain").await else {
        return;
    };
    let plain = explain(&pool, &format!("SELECT {}", common::SMUGGLED)).await;
    let error = plain.base.error.expect("an error");
    assert_eq!(error.info.code.as_deref(), Some("42601"));
    assert!(
        error.info.message.contains("multiple commands"),
        "{}",
        error.info.message
    );
    // A generic plan is a simple query, which would run every command in its text.
    let generic = explain(&pool, &format!("SELECT $1::int, {}", common::SMUGGLED)).await;
    if has_generic_plans(&pool).await {
        let message = generic.base.error.expect("an error").info.message;
        assert!(message.contains("multiple commands"), "{message}");
    }
    assert!(!common::table_exists(&pool, common::SMUGGLED_TABLE).await);
    common::drop_database(&pool.options().database).await;
}

#[tokio::test]
async fn a_stop_ends_a_slow_explain_analyze() {
    let Some(pool) = common::pool() else {
        return;
    };
    let process = common::next_process(&pool).await;
    let signal = CancelSignal::new();
    let stop = async {
        common::wait::wait_for_sleep(process, "powview").await;
        signal.cancel();
    };
    let run = explain_sql(&pool, "SELECT pg_sleep(30)", true, &signal);
    let (stopped, ()) = tokio::join!(run, stop);
    let stopped = stopped.expect("explain starts");
    assert!(stopped.base.cancelled);
    assert_eq!(stopped.plan, None);
    let error = stopped.base.error.expect("an error");
    assert_eq!(error.info.message, "Query cancelled");
    assert_eq!(pool.size(), 0);
}
