//! Integration tests for the SQL execution path: scripts, cursors, EXPLAIN and
//! cancellation. They need `POWVIEW_TEST_DATABASE_URL` (see `common`).

mod common;

use std::time::Duration;

use powview_core::execute::{
    BackendAction, CancelToken, SignalBackendError, execute_sql, signal_backend, split_statements,
};
use powview_core::explain::{
    ExplainUnavailable, UnavailableInput, explain_sql, has_parameters, is_missing_parameters,
    lock_wait_message, unavailable_reason,
};
use powview_core::literal::quote_ident;
use powview_core::rows::Cell;
use sqlx::AssertSqlSafe;

fn text(value: &str) -> Cell {
    Cell::Text(value.to_owned())
}

#[tokio::test]
async fn executes_a_select_with_fields_rows_and_types() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let schema = common::schema(&pool, "exec_select").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.items (id int PRIMARY KEY, name text, active boolean);\
             INSERT INTO {}.items VALUES (1, 'Ann', true), (2, 'Bo', false)",
            quote_ident(&schema),
            quote_ident(&schema)
        ),
    )
    .await;

    let sql = format!(
        "SELECT id, name, active FROM {}.items ORDER BY id",
        quote_ident(&schema)
    );
    let result = execute_sql(&pool, false, &sql, 100, &CancelToken::new())
        .await
        .expect("run starts");
    assert!(result.error.is_none(), "{:?}", result.error);
    assert_eq!(result.results.len(), 1);
    let statement = &result.results[0];
    assert_eq!(statement.statement, sql);
    assert_eq!(statement.command.as_deref(), Some("SELECT"));
    assert_eq!(statement.row_count, Some(2));
    assert!(!statement.truncated);
    assert_eq!(
        statement
            .fields
            .iter()
            .map(|field| (
                field.name.as_str(),
                field.type_oid,
                field.type_name.as_str()
            ))
            .collect::<Vec<_>>(),
        [
            ("id", 23, "int4"),
            ("name", 25, "text"),
            ("active", 16, "bool")
        ]
    );
    assert_eq!(
        statement.fields[0].kind,
        powview_core::pg_types::ValueKind::Number
    );
    assert_eq!(
        statement.fields[2].kind,
        powview_core::pg_types::ValueKind::Boolean
    );
    assert_eq!(
        statement.rows,
        [
            vec![text("1"), text("Ann"), Cell::Bool(true)],
            vec![text("2"), text("Bo"), Cell::Bool(false)],
        ]
    );
    assert!(!result.rolled_back);
    assert!(!result.cancelled);
    assert!(result.notices.is_empty());
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn splits_scripts_and_reports_offsets_for_every_statement() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let sql = "SELECT 1;\nSELECT 2;";
    let result = execute_sql(&pool, false, sql, 100, &CancelToken::new())
        .await
        .expect("run starts");
    assert_eq!(
        split_statements(sql)
            .into_iter()
            .map(|statement| (statement.text, statement.from, statement.to))
            .collect::<Vec<_>>(),
        [
            ("SELECT 1".to_owned(), 0, 8),
            ("SELECT 2".to_owned(), 10, 18)
        ]
    );
    assert_eq!(result.results.len(), 2);
    assert_eq!(result.results[1].from, 10);
    assert_eq!(result.results[1].to, 18);
    assert_eq!(result.results[1].rows, [vec![text("2")]]);
}

#[tokio::test]
async fn reports_columns_for_a_select_with_no_rows() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let schema = common::schema(&pool, "exec_empty").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.t (id int, label varchar(20))",
            quote_ident(&schema)
        ),
    )
    .await;
    let sql = format!(
        "SELECT id, label FROM {}.t WHERE false",
        quote_ident(&schema)
    );
    let result = execute_sql(&pool, false, &sql, 100, &CancelToken::new())
        .await
        .expect("run starts");
    let statement = &result.results[0];
    assert!(statement.rows.is_empty());
    assert_eq!(statement.row_count, Some(0));
    assert!(!statement.truncated);
    assert_eq!(
        statement
            .fields
            .iter()
            .map(|field| (
                field.name.as_str(),
                field.type_oid,
                field.type_name.as_str()
            ))
            .collect::<Vec<_>>(),
        [("id", 23, "int4"), ("label", 1043, "varchar")]
    );
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn truncates_at_max_rows_and_reports_it() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let result = execute_sql(
        &pool,
        false,
        "SELECT generate_series(1, 5) AS n",
        2,
        &CancelToken::new(),
    )
    .await
    .expect("run starts");
    let statement = &result.results[0];
    assert!(statement.truncated);
    assert_eq!(statement.row_count, None);
    assert_eq!(statement.rows, [vec![text("1")], vec![text("2")]]);
}

#[tokio::test]
async fn runs_dml_and_keeps_the_reference_counts_and_commands() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let schema = common::schema(&pool, "exec_dml").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.t (id int PRIMARY KEY, name text NOT NULL)",
            quote_ident(&schema)
        ),
    )
    .await;
    let table = format!("{}.t", quote_ident(&schema));

    let returning = execute_sql(
        &pool,
        false,
        &format!("INSERT INTO {table} (id, name) VALUES (1, 'A'), (2, 'B') RETURNING id"),
        100,
        &CancelToken::new(),
    )
    .await
    .expect("run starts");
    let statement = &returning.results[0];
    assert_eq!(statement.command.as_deref(), Some("INSERT"));
    assert_eq!(statement.row_count, Some(2));
    assert_eq!(statement.rows, [vec![text("1")], vec![text("2")]]);
    assert_eq!(statement.fields[0].name, "id");

    let update = execute_sql(
        &pool,
        false,
        &format!("UPDATE {table} SET name = 'C' WHERE id <= 2"),
        100,
        &CancelToken::new(),
    )
    .await
    .expect("run starts");
    let statement = &update.results[0];
    assert_eq!(statement.command.as_deref(), Some("UPDATE"));
    assert_eq!(statement.row_count, Some(2));
    assert!(statement.fields.is_empty());
    assert!(statement.rows.is_empty());

    let ddl = execute_sql(
        &pool,
        false,
        &format!("CREATE TABLE {}.ddl (x int)", quote_ident(&schema)),
        100,
        &CancelToken::new(),
    )
    .await
    .expect("run starts");
    let statement = &ddl.results[0];
    assert_eq!(statement.command.as_deref(), Some("CREATE TABLE"));
    assert_eq!(statement.row_count, None);
    assert!(statement.fields.is_empty());
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn quotes_dollar_literals_and_reports_null_and_booleans_losslessly() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let result = execute_sql(
        &pool,
        false,
        "SELECT NULL::text AS a, true AS b, 'it''s $pv$ text'::text AS c",
        100,
        &CancelToken::new(),
    )
    .await
    .expect("run starts");
    assert_eq!(
        result.results[0].rows,
        [vec![Cell::Null, Cell::Bool(true), text("it's $pv$ text")]]
    );
}

#[tokio::test]
async fn reports_the_failing_statement_and_its_offset() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let schema = common::schema(&pool, "exec_error").await;
    // UPDATE takes the ordinary-query path, so PostgreSQL's position is
    // relative to the statement text the reference would also report.
    let sql = format!(
        "SELECT 1;\nUPDATE {}.missing SET x = 1",
        quote_ident(&schema)
    );
    let result = execute_sql(&pool, false, &sql, 100, &CancelToken::new())
        .await
        .expect("run starts");
    assert_eq!(result.results.len(), 1);
    let error = result.error.expect("error");
    assert_eq!(error.info.code.as_deref(), Some("42P01"));
    assert_eq!(error.statement_index, 1);
    assert_eq!(error.from, 10);
    assert_eq!(error.to, sql.len());
    assert!(error.info.message.contains("missing"));
    // PostgreSQL points at the start of the qualified relation reference.
    let local = sql[10..]
        .find(&quote_ident(&schema))
        .expect("relation name position");
    assert_eq!(error.position, Some(10 + local));

    // A SELECT goes through DECLARE, and the reference reports the position in
    // that DECLARE text; the port keeps that behavior.
    let select = execute_sql(
        &pool,
        false,
        &format!("SELECT * FROM {}.missing", quote_ident(&schema)),
        100,
        &CancelToken::new(),
    )
    .await
    .expect("run starts");
    assert_eq!(
        select.error.expect("error").info.code.as_deref(),
        Some("42P01")
    );
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn copy_over_the_wire_is_refused_before_connecting() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let result = execute_sql(&pool, false, "COPY t FROM stdin", 100, &CancelToken::new())
        .await
        .expect("run starts");
    let error = result.error.expect("error");
    assert_eq!(error.statement_index, 0);
    assert_eq!(
        error.info.message,
        "COPY … FROM STDIN / TO STDOUT is not supported here. Use COPY with a server-side file, or the export button on results."
    );
}

#[tokio::test]
async fn read_only_connections_refuse_transaction_statements_and_writes() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let result = execute_sql(&pool, true, "BEGIN", 100, &CancelToken::new())
        .await
        .expect("run starts");
    assert_eq!(
        result.error.expect("error").info.message,
        "This connection is read-only, so transaction statements (BEGIN, COMMIT, ROLLBACK, SET TRANSACTION, ...) are not allowed."
    );

    let select = execute_sql(&pool, true, "SELECT 1 AS n", 100, &CancelToken::new())
        .await
        .expect("run starts");
    assert!(select.error.is_none());
    assert_eq!(select.results[0].rows, [vec![text("1")]]);

    let schema = common::schema(&pool, "exec_readonly").await;
    common::run(
        &pool,
        &format!("CREATE TABLE {}.t (id int)", quote_ident(&schema)),
    )
    .await;
    let insert = execute_sql(
        &pool,
        true,
        &format!("INSERT INTO {}.t VALUES (1)", quote_ident(&schema)),
        100,
        &CancelToken::new(),
    )
    .await
    .expect("run starts");
    let error = insert.error.expect("error");
    assert_eq!(error.info.code.as_deref(), Some("25006"));
    assert_eq!(common::count(&pool, &schema, "t").await, 0);
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn an_open_transaction_is_rolled_back_with_the_reference_warning() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let schema = common::schema(&pool, "exec_rollback").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.t (id int PRIMARY KEY)",
            quote_ident(&schema)
        ),
    )
    .await;
    let table = format!("{}.t", quote_ident(&schema));

    let unfinished = execute_sql(
        &pool,
        false,
        &format!("BEGIN;\nINSERT INTO {table} VALUES (1);"),
        100,
        &CancelToken::new(),
    )
    .await
    .expect("run starts");
    assert!(unfinished.error.is_none());
    assert!(unfinished.rolled_back);
    assert_eq!(unfinished.notices.len(), 1);
    assert_eq!(unfinished.notices[0].severity, "WARNING");
    assert_eq!(
        unfinished.notices[0].message,
        "The script left a transaction open, so it was rolled back. Include COMMIT in the same run to keep the changes."
    );
    assert_eq!(common::count(&pool, &schema, "t").await, 0);

    let finished = execute_sql(
        &pool,
        false,
        &format!("BEGIN;\nINSERT INTO {table} VALUES (2);\nCOMMIT;"),
        100,
        &CancelToken::new(),
    )
    .await
    .expect("run starts");
    assert!(finished.error.is_none());
    assert!(!finished.rolled_back);
    assert!(finished.notices.is_empty());
    assert_eq!(common::count(&pool, &schema, "t").await, 1);
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn a_procedure_that_commits_is_observed_by_the_transaction_probe() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let schema = common::schema(&pool, "exec_call").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.t (id int PRIMARY KEY);\
             CREATE PROCEDURE {}.p_chain() LANGUAGE plpgsql AS $$\
             BEGIN INSERT INTO {}.t VALUES (30); COMMIT AND CHAIN; END $$",
            quote_ident(&schema),
            quote_ident(&schema),
            quote_ident(&schema)
        ),
    )
    .await;

    let result = execute_sql(
        &pool,
        false,
        &format!("CALL {}.p_chain()", quote_ident(&schema)),
        100,
        &CancelToken::new(),
    )
    .await
    .expect("run starts");
    assert!(result.error.is_none(), "{:?}", result.error);
    // The procedure commits its insert. A CALL returns with no open
    // transaction, so the reference neither rolls back nor warns.
    assert!(!result.rolled_back);
    assert!(result.notices.is_empty());
    assert_eq!(common::count(&pool, &schema, "t").await, 1);
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn cancellation_sets_the_cancelled_flag_and_message() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let options: sqlx::postgres::PgConnectOptions = std::env::var("POWVIEW_TEST_DATABASE_URL")
        .expect("test url")
        .parse()
        .expect("options parse");
    let token = CancelToken::new();
    let cancel_token = token.clone();
    let canceller = tokio::spawn(async move {
        for _ in 0..1000 {
            if let Some(pid) = cancel_token.backend_pid() {
                tokio::time::sleep(Duration::from_millis(300)).await;
                cancel_token.cancel();
                signal_backend(&options, false, pid, BackendAction::Cancel)
                    .await
                    .expect("cancel is accepted");
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("execution never reported its backend pid");
    });

    let result = execute_sql(&pool, false, "SELECT pg_sleep(10)", 10, &token)
        .await
        .expect("run starts");
    canceller.await.expect("canceller");
    assert!(result.cancelled);
    let error = result.error.expect("error");
    assert_eq!(error.info.code.as_deref(), Some("57014"));
    assert_eq!(error.info.message, "Query cancelled");
}

#[tokio::test]
async fn signal_backend_refuses_read_only_connections_and_unknown_pids() {
    let Ok(url) = std::env::var("POWVIEW_TEST_DATABASE_URL") else {
        return;
    };
    let options: sqlx::postgres::PgConnectOptions = url.parse().expect("options parse");
    assert!(matches!(
        signal_backend(&options, true, 1, BackendAction::Cancel).await,
        Err(SignalBackendError::ReadOnly)
    ));
    assert!(matches!(
        signal_backend(&options, false, -1, BackendAction::Cancel).await,
        Err(SignalBackendError::NotAllowed)
    ));
}

#[tokio::test]
async fn signal_backend_cancels_a_running_query() {
    use sqlx::Connection as _;

    let Ok(url) = std::env::var("POWVIEW_TEST_DATABASE_URL") else {
        return;
    };
    let options: sqlx::postgres::PgConnectOptions = url.parse().expect("options parse");
    let mut victim = sqlx::PgConnection::connect_with(&options)
        .await
        .expect("victim connects");
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut victim)
        .await
        .expect("victim pid");
    let sleep = tokio::spawn(async move {
        sqlx::query("SELECT pg_sleep(30)")
            .execute(&mut victim)
            .await
            .expect_err("sleep is cancelled")
    });
    // Wait until the backend is really running the sleep.
    let mut watcher = sqlx::PgConnection::connect_with(&options)
        .await
        .expect("watcher connects");
    for _ in 0..100 {
        let state: Option<String> =
            sqlx::query_scalar("SELECT state FROM pg_stat_activity WHERE pid = $1")
                .bind(pid)
                .fetch_optional(&mut watcher)
                .await
                .expect("activity check");
        if state.as_deref() == Some("active") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    signal_backend(&options, false, pid, BackendAction::Cancel)
        .await
        .expect("cancel works");
    let error = sleep.await.expect("sleep task joins");
    let sqlx::Error::Database(database) = &error else {
        panic!("expected a database error, got {error:?}");
    };
    assert_eq!(database.code().as_deref(), Some("57014"));
}

#[tokio::test]
async fn explains_plain_analyze_and_generic_parameter_plans() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let plain = explain_sql(&pool, false, "SELECT 1", false, &CancelToken::new())
        .await
        .expect("explain starts");
    assert!(plain.base.error.is_none(), "{:?}", plain.base.error);
    assert!(plain.plan.is_some());
    assert!(!plain.analyzed);
    assert!(!plain.generic);
    assert!(plain.unavailable.is_none());
    assert_eq!(
        plain.plan.as_ref().expect("plan")["Plan"]["Node Type"],
        serde_json::json!("Result")
    );

    let analyzed = explain_sql(&pool, false, "SELECT 1", true, &CancelToken::new())
        .await
        .expect("explain starts");
    assert!(analyzed.base.error.is_none());
    assert!(analyzed.analyzed);
    assert!(analyzed.plan.is_some());

    // On PostgreSQL 16+ a plain EXPLAIN of a parameterized statement falls
    // back to GENERIC_PLAN.
    let generic = explain_sql(
        &pool,
        false,
        "SELECT 1 WHERE $1 = 1",
        false,
        &CancelToken::new(),
    )
    .await
    .expect("explain starts");
    assert!(generic.base.error.is_none(), "{:?}", generic.base.error);
    assert!(generic.generic);
    assert!(generic.plan.is_some());
    assert!(generic.unavailable.is_none());

    let analyze_params = explain_sql(
        &pool,
        false,
        "SELECT 1 WHERE $1 = 1",
        true,
        &CancelToken::new(),
    )
    .await
    .expect("explain starts");
    assert!(analyze_params.base.error.is_none());
    assert!(analyze_params.plan.is_none());
    assert_eq!(
        analyze_params.unavailable,
        Some(ExplainUnavailable::NeedsValuesAnalyze)
    );
}

#[tokio::test]
async fn explain_analyze_rolls_its_changes_back_and_plain_explain_times_out_on_a_lock() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let schema = common::schema(&pool, "explain").await;
    common::run(
        &pool,
        &format!("CREATE TABLE {}.t (id int)", quote_ident(&schema)),
    )
    .await;
    let table = format!("{}.t", quote_ident(&schema));

    let analyzed = explain_sql(
        &pool,
        false,
        &format!("INSERT INTO {table} SELECT generate_series(1, 3)"),
        true,
        &CancelToken::new(),
    )
    .await
    .expect("explain starts");
    assert!(analyzed.base.error.is_none(), "{:?}", analyzed.base.error);
    assert!(analyzed.plan.is_some());
    assert_eq!(common::count(&pool, &schema, "t").await, 0);

    let mut locker = pool.acquire().await.expect("lock connection");
    sqlx::query("BEGIN")
        .execute(&mut *locker)
        .await
        .expect("begin");
    sqlx::query(AssertSqlSafe(format!(
        "LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE"
    )))
    .execute(&mut *locker)
    .await
    .expect("lock");
    let locked = explain_sql(
        &pool,
        false,
        &format!("SELECT * FROM {table}"),
        false,
        &CancelToken::new(),
    )
    .await
    .expect("explain starts");
    let error = locked.base.error.expect("lock error");
    assert_eq!(error.info.code.as_deref(), Some("55P03"));
    assert_eq!(
        error.info.message,
        "A table in this query is locked by another session (for example by ALTER TABLE). Try again in a moment."
    );
    sqlx::query("ROLLBACK")
        .execute(&mut *locker)
        .await
        .expect("rollback");
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn explain_checks_run_before_a_connection_is_used() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let empty = explain_sql(&pool, false, "  \n ", false, &CancelToken::new())
        .await
        .expect("explain starts");
    assert!(empty.base.error.is_none());
    assert!(empty.plan.is_none());

    let multiple = explain_sql(
        &pool,
        false,
        "select 1; select 2",
        false,
        &CancelToken::new(),
    )
    .await
    .expect("explain starts");
    assert_eq!(
        multiple.base.error.expect("error").info.message,
        "Explain works on one statement at a time. Put the cursor in a statement or select it."
    );

    let existing = explain_sql(&pool, false, "explain select 1", false, &CancelToken::new())
        .await
        .expect("explain starts");
    assert_eq!(
        existing.base.error.expect("error").info.message,
        "Remove EXPLAIN from the statement. The Explain button adds it."
    );
}

#[tokio::test]
async fn explain_helpers_match_the_reference_rules() {
    assert!(has_parameters("select * from t where id = $1"));
    assert!(!has_parameters("select '$1' as price"));
    assert!(!has_parameters("select $$costs $5$$"));
    assert!(is_missing_parameters(
        Some("42P02"),
        "there is no parameter $1"
    ));
    assert!(lock_wait_message(Some("55P03")).is_some());
    assert_eq!(
        unavailable_reason(UnavailableInput {
            analyze: true,
            has_params: true,
            missing_values: true,
            server_version_num: None,
            code: Some("42P02"),
            cancelled: false,
        }),
        Some(ExplainUnavailable::NeedsValuesAnalyze)
    );
}

#[tokio::test]
async fn reports_create_table_as_like_its_select_tag() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let schema = common::schema(&pool, "exec_ctas").await;
    let result = execute_sql(
        &pool,
        false,
        &format!("CREATE TABLE {}.t AS SELECT 42 AS a", quote_ident(&schema)),
        100,
        &CancelToken::new(),
    )
    .await
    .expect("run starts");
    let statement = &result.results[0];
    assert_eq!(statement.command.as_deref(), Some("SELECT"));
    assert_eq!(statement.row_count, Some(1));
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn parenthesized_with_main_returns_its_rows() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let result = execute_sql(
        &pool,
        false,
        "WITH x AS (SELECT 1 AS a) (SELECT * FROM x)",
        100,
        &CancelToken::new(),
    )
    .await
    .expect("run starts");
    let statement = &result.results[0];
    assert_eq!(statement.command.as_deref(), Some("SELECT"));
    assert_eq!(statement.rows, [vec![text("1")]]);
}

#[tokio::test]
async fn execute_reports_the_prepared_statements_tag() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let schema = common::schema(&pool, "exec_prep").await;
    // PREPARE is session-local, so both statements share one connection.
    let mut connection = pool.acquire().await.expect("acquire works");
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.t (a int); INSERT INTO {}.t VALUES (1), (2)",
            quote_ident(&schema),
            quote_ident(&schema)
        ),
    )
    .await;
    sqlx::raw_sql(AssertSqlSafe(format!(
        "PREPARE p2c_del AS DELETE FROM {}.t",
        quote_ident(&schema)
    )))
    .execute(&mut *connection)
    .await
    .expect("prepare works");
    let statement =
        powview_core::cursor::read_statement_rows(&mut connection, "EXECUTE p2c_del", 101, false)
            .await
            .expect("execute works");
    assert_eq!(statement.command.as_deref(), Some("DELETE"));
    assert_eq!(statement.row_count, Some(2));
    common::drop_schema(&pool, &schema).await;
}
