//! Integration tests for `test_change`: trying statements and always undoing them. They need
//! `POWVIEW_TEST_DATABASE_URL` (see `common`), and skip when it is not set.
//!
//! Each test makes its objects in a schema of its own and drops it at the end.

mod common;

use std::time::Instant;

use powview_core::postgres::Cell;
use powview_core::postgres::Pool;
use powview_core::query::literal::quote_ident;
use powview_core::query::trial::{Table, TakenLock, TrialError, TrialFailure, try_statements};

/// The one value of a query, as text.
async fn scalar(pool: &Pool, sql: &str) -> String {
    match common::rows(pool, sql).await[0][0].clone() {
        Cell::Text(text) => text,
        other => format!("{other:?}"),
    }
}

/// The table `t` of a schema, quoted for SQL.
fn table_of(schema: &str) -> String {
    format!("{}.t", quote_ident(schema))
}

/// A table of the test in its schema: `t`, with `id` and `status` and three rows.
async fn setup(pool: &Pool, schema: &str) {
    common::run(
        pool,
        &format!(
            "CREATE TABLE {} (id int PRIMARY KEY, status text NOT NULL);
             INSERT INTO {} VALUES (1, 'pending'), (2, 'paid'), (3, 'pending');",
            table_of(schema),
            table_of(schema)
        ),
    )
    .await;
}

#[tokio::test]
async fn a_trial_reports_each_statement_and_keeps_nothing() {
    let Some(pool) = common::pool() else { return };
    let schema = common::schema(&pool, "trial_report").await;
    common::with_cleanup(
        async {
            setup(&pool, &schema).await;
            let t = table_of(&schema);
            let sql = format!(
                "UPDATE {t} SET status = 'paid' WHERE id <= 2 RETURNING id, status; \
                 ALTER TABLE {t} ALTER COLUMN id TYPE bigint"
            );
            let trial = try_statements(&pool, &sql, false)
                .await
                .expect("the trial runs");
            assert!(trial.failure.is_none(), "{:?}", trial.failure);
            assert_eq!(trial.total, 2);
            let [update, alter] = trial.statements.as_slice() else {
                panic!("two statements ran: {:?}", trial.statements);
            };
            assert_eq!(update.command, "UPDATE");
            assert_eq!(update.count, Some(2));
            assert_eq!(update.columns, ["id", "status"]);
            assert_eq!(update.rows.len(), 2);
            let table = Table {
                schema: schema.clone(),
                name: "t".to_owned(),
            };
            assert_eq!(
                update.locks,
                vec![TakenLock {
                    table: table.clone(),
                    mode: "RowExclusiveLock".to_owned(),
                }]
            );
            assert_eq!(alter.command, "ALTER TABLE");
            assert_eq!(
                alter.locks,
                vec![TakenLock {
                    table: table.clone(),
                    mode: "AccessExclusiveLock".to_owned(),
                }]
            );
            assert_eq!(alter.rewritten, vec![table]);

            // Nothing is kept: the data, the type, the locks and the prepared transactions.
            assert_eq!(
                scalar(
                    &pool,
                    &format!("SELECT string_agg(status, ',' ORDER BY id) FROM {t}")
                )
                .await,
                "pending,paid,pending"
            );
            assert_eq!(
                scalar(
                    &pool,
                    &format!(
                        "SELECT data_type FROM information_schema.columns
                          WHERE table_schema = '{schema}' AND table_name = 't' AND column_name = 'id'"
                    )
                )
                .await,
                "integer"
            );
            assert_eq!(
                scalar(
                    &pool,
                    &format!(
                        "SELECT count(*)::text FROM pg_locks l
                           JOIN pg_class c ON c.oid = l.relation
                           JOIN pg_namespace n ON n.oid = c.relnamespace
                          WHERE n.nspname = '{schema}'"
                    )
                )
                .await,
                "0"
            );
            assert_eq!(
                scalar(&pool, "SELECT count(*)::text FROM pg_prepared_xacts").await,
                "0"
            );
        },
        common::drop_schema(&pool, &schema),
    )
    .await;
}

#[tokio::test]
async fn a_failing_statement_ends_the_run_and_is_named() {
    let Some(pool) = common::pool() else { return };
    let schema = common::schema(&pool, "trial_failure").await;
    common::with_cleanup(
        async {
            setup(&pool, &schema).await;
            let t = table_of(&schema);
            let sql = format!(
                "ALTER TABLE {t} ADD COLUMN note text; \
                 INSERT INTO {t} (id, status) VALUES (NULL, 'x'); \
                 SELECT 1"
            );
            let trial = try_statements(&pool, &sql, false)
                .await
                .expect("the trial runs");
            assert_eq!(trial.total, 3);
            assert_eq!(trial.statements.len(), 1, "the statement after the error does not run");
            assert_eq!(trial.statements[0].command, "ALTER TABLE");
            match trial.failure {
                Some(TrialFailure::Statement { index, error }) => {
                    assert_eq!(index, 2);
                    assert_eq!(error.code, "23502");
                }
                other => panic!("expected a failed statement, got {other:?}"),
            }
            assert_eq!(
                scalar(
                    &pool,
                    &format!(
                        "SELECT count(*)::text FROM information_schema.columns
                          WHERE table_schema = '{schema}' AND table_name = 't' AND column_name = 'note'"
                    )
                )
                .await,
                "0"
            );
        },
        common::drop_schema(&pool, &schema),
    )
    .await;
}

#[tokio::test]
async fn a_commit_hidden_in_the_text_is_refused_by_the_server() {
    let Some(pool) = common::pool_with_backslash_escapes("trial_smuggled").await else {
        return;
    };
    let sql = format!("SELECT {}", common::SMUGGLED);
    let trial = try_statements(&pool, &sql, false)
        .await
        .expect("the trial runs");
    match trial.failure {
        Some(TrialFailure::Statement { index, error }) => {
            assert_eq!(index, 1);
            assert_eq!(error.code, "42601");
        }
        other => panic!("expected the server to refuse the text, got {other:?}"),
    }
    assert!(!common::table_exists(&pool, common::SMUGGLED_TABLE).await);
    common::drop_database(&pool.options().database).await;
}

#[tokio::test]
async fn a_commit_inside_a_do_block_or_a_procedure_is_an_error() {
    let Some(pool) = common::pool() else { return };
    let schema = common::schema(&pool, "trial_commit").await;
    common::with_cleanup(
        async {
            let s = quote_ident(&schema);
            let trial = try_statements(
                &pool,
                &format!("CREATE TABLE {s}.made (a int); DO $$ BEGIN COMMIT; END $$"),
                false,
            )
            .await
            .expect("the trial runs");
            match trial.failure {
                Some(TrialFailure::Statement { index, error }) => {
                    assert_eq!(index, 2);
                    assert_eq!(error.code, "2D000");
                }
                other => panic!("expected a failed DO, got {other:?}"),
            }
            let trial = try_statements(
                &pool,
                &format!(
                    "CREATE PROCEDURE {s}.p() LANGUAGE plpgsql AS $$ BEGIN COMMIT; END $$; \
                     CALL {s}.p()"
                ),
                false,
            )
            .await
            .expect("the trial runs");
            match trial.failure {
                Some(TrialFailure::Statement { index, error }) => {
                    assert_eq!(index, 2);
                    assert_eq!(error.code, "2D000");
                }
                other => panic!("expected a failed CALL, got {other:?}"),
            }
            assert_eq!(
                scalar(
                    &pool,
                    &format!(
                        "SELECT count(*)::text FROM information_schema.tables
                          WHERE table_schema = '{schema}'"
                    )
                )
                .await,
                "0",
                "the table of the first trial is gone"
            );
            assert_eq!(
                scalar(
                    &pool,
                    &format!(
                        "SELECT count(*)::text FROM pg_proc p
                           JOIN pg_namespace n ON n.oid = p.pronamespace
                          WHERE n.nspname = '{schema}'"
                    )
                )
                .await,
                "0",
                "the procedure is gone"
            );
        },
        common::drop_schema(&pool, &schema),
    )
    .await;
}

#[tokio::test]
async fn texts_that_end_or_nest_the_transaction_are_refused_before_anything_runs() {
    let Some(pool) = common::pool() else { return };
    for sql in [
        "COMMIT",
        "ROLLBACK",
        "SET TRANSACTION READ ONLY",
        "PREPARE TRANSACTION 'x'",
        "COPY t FROM STDIN",
        "-- nothing",
    ] {
        let result = try_statements(&pool, sql, false).await;
        assert!(
            matches!(result, Err(TrialError::Refused(_))),
            "{sql}: {result:?}"
        );
    }
    assert_eq!(
        scalar(&pool, "SELECT count(*)::text FROM pg_prepared_xacts").await,
        "0"
    );
}

#[tokio::test]
async fn a_production_connection_takes_only_changes_of_data() {
    let Some(pool) = common::pool() else { return };
    let schema = common::schema(&pool, "trial_production").await;
    common::with_cleanup(
        async {
            setup(&pool, &schema).await;
            let t = table_of(&schema);
            for sql in [
                format!("CREATE TABLE {t}2 (a int)"),
                format!("ALTER TABLE {t} ADD COLUMN note text"),
                "DO $$ BEGIN NULL; END $$".to_owned(),
            ] {
                let result = try_statements(&pool, &sql, true).await;
                assert!(
                    matches!(result, Err(TrialError::StructureOnProduction)),
                    "{sql}: {result:?}"
                );
            }
            let trial = try_statements(&pool, &format!("UPDATE {t} SET status = 'x'"), true)
                .await
                .expect("a change of data is accepted");
            assert_eq!(trial.statements[0].count, Some(3));
        },
        common::drop_schema(&pool, &schema),
    )
    .await;
}

#[tokio::test]
async fn a_deferred_constraint_is_checked_at_the_end() {
    let Some(pool) = common::pool() else { return };
    let schema = common::schema(&pool, "trial_deferred").await;
    common::with_cleanup(
        async {
            let s = quote_ident(&schema);
            common::run(
                &pool,
                &format!(
                    "CREATE TABLE {s}.parent (id int PRIMARY KEY);
                     CREATE TABLE {s}.child (pid int REFERENCES {s}.parent (id) DEFERRABLE INITIALLY DEFERRED);"
                ),
            )
            .await;
            let trial = try_statements(
                &pool,
                &format!("INSERT INTO {s}.child VALUES (99)"),
                false,
            )
            .await
            .expect("the trial runs");
            assert_eq!(trial.statements.len(), 1);
            match trial.failure {
                Some(TrialFailure::Commit(error)) => assert_eq!(error.code, "23503"),
                other => panic!("expected the check at commit, got {other:?}"),
            }
            assert_eq!(
                scalar(&pool, &format!("SELECT count(*)::text FROM {s}.child")).await,
                "0"
            );
        },
        common::drop_schema(&pool, &schema),
    )
    .await;
}

#[tokio::test]
async fn a_table_that_another_session_locks_stops_the_statement_after_the_lock_timeout() {
    let Some(pool) = common::pool() else { return };
    let schema = common::schema(&pool, "trial_lock").await;
    common::with_cleanup(
        async {
            setup(&pool, &schema).await;
            let t = table_of(&schema);
            let mut holder = pool.get().await.expect("a connection");
            holder.batch("BEGIN").await.expect("the holder opens");
            holder
                .execute(format!("LOCK TABLE {t} IN ACCESS EXCLUSIVE MODE").as_str())
                .await
                .expect("the holder locks the table");
            let began = Instant::now();
            let trial = try_statements(&pool, &format!("UPDATE {t} SET status = 'x'"), false)
                .await
                .expect("the trial answers");
            let waited = began.elapsed();
            holder.batch("ROLLBACK").await.expect("the holder ends");
            holder.release();
            match trial.failure {
                Some(TrialFailure::Statement { index, error }) => {
                    assert_eq!(index, 1);
                    assert_eq!(error.code, "55P03");
                }
                other => panic!("expected the lock timeout, got {other:?}"),
            }
            assert!(waited.as_secs_f64() >= 2.5, "waited {waited:?}");
            assert!(waited.as_secs_f64() < 10.0, "waited {waited:?}");
        },
        common::drop_schema(&pool, &schema),
    )
    .await;
}

#[tokio::test]
async fn structure_changes_show_their_locks_rewrites_and_notices() {
    let Some(pool) = common::pool() else { return };
    let schema = common::schema(&pool, "trial_structure").await;
    common::with_cleanup(
        async {
            setup(&pool, &schema).await;
            let s = quote_ident(&schema);
            common::run(
                &pool,
                &format!(
                    "CREATE FUNCTION {s}.seen() RETURNS trigger LANGUAGE plpgsql AS $$
                     BEGIN RAISE NOTICE 'seen %', NEW.id; RETURN NEW; END $$;
                     CREATE TRIGGER seen AFTER INSERT ON {s}.t FOR EACH ROW EXECUTE FUNCTION {s}.seen();"
                ),
            )
            .await;
            let t = table_of(&schema);
            let table = Table {
                schema: schema.clone(),
                name: "t".to_owned(),
            };

            let trial = try_statements(&pool, &format!("ALTER TABLE {t} ADD COLUMN note text"), false)
                .await
                .expect("the trial runs");
            let added = &trial.statements[0];
            assert_eq!(
                added.locks,
                vec![TakenLock {
                    table: table.clone(),
                    mode: "AccessExclusiveLock".to_owned(),
                }]
            );
            assert!(added.rewritten.is_empty(), "adding a nullable column does not rewrite");

            let trial = try_statements(&pool, &format!("TRUNCATE {t}"), false)
                .await
                .expect("the trial runs");
            assert!(trial.statements[0].rewritten.is_empty(), "TRUNCATE is not a rewrite");

            let trial = try_statements(&pool, &format!("INSERT INTO {t} VALUES (7, 'new')"), false)
                .await
                .expect("the trial runs");
            assert_eq!(trial.statements[0].notices, vec!["seen 7".to_owned()]);
            assert_eq!(trial.statements[0].notices_left_out, 0);

            let trial = try_statements(
                &pool,
                &format!("CREATE INDEX CONCURRENTLY ON {t} (status)"),
                false,
            )
            .await
            .expect("the trial runs");
            match trial.failure {
                Some(TrialFailure::Statement { index, error }) => {
                    assert_eq!(index, 1);
                    assert_eq!(error.code, "25001");
                }
                other => panic!("expected the transaction error, got {other:?}"),
            }
        },
        common::drop_schema(&pool, &schema),
    )
    .await;
}

#[tokio::test]
async fn a_statement_with_many_rows_shows_the_first_rows_only() {
    let Some(pool) = common::pool() else { return };
    let trial = try_statements(&pool, "SELECT g FROM generate_series(1, 25) AS g", false)
        .await
        .expect("the trial runs");
    let select = &trial.statements[0];
    assert_eq!(select.command, "SELECT");
    assert!(select.truncated);
    assert_eq!(select.count, None);
    assert_eq!(
        select.rows.len(),
        powview_core::query::trial::STATEMENT_ROWS
    );
}

#[tokio::test]
async fn a_change_that_returns_many_rows_has_the_count_of_all_of_them() {
    let Some(pool) = common::pool() else { return };
    let schema = common::schema(&pool, "trial_many").await;
    common::with_cleanup(
        async {
            setup(&pool, &schema).await;
            let t = table_of(&schema);
            let sql = format!(
                "INSERT INTO {t} SELECT g, 'new' FROM generate_series(10, 5009) AS g RETURNING id; \
                 DELETE FROM {t} WHERE status = 'new' RETURNING id"
            );
            let trial = try_statements(&pool, &sql, false)
                .await
                .expect("the trial runs");
            assert!(trial.failure.is_none(), "{:?}", trial.failure);
            for (statement, command) in trial.statements.iter().zip(["INSERT", "DELETE"]) {
                assert_eq!(statement.command, command);
                assert_eq!(statement.count, Some(5_000));
                assert!(statement.truncated);
                assert_eq!(
                    statement.rows.len(),
                    powview_core::query::trial::STATEMENT_ROWS
                );
            }
        },
        common::drop_schema(&pool, &schema),
    )
    .await;
}

#[tokio::test]
async fn returning_old_and_new_values_needs_postgresql_18() {
    let Some(pool) = common::pool() else { return };
    let connection = pool.get().await.expect("a connection");
    let version = connection.server_version();
    connection.release();
    if version < 180_000 {
        return;
    }
    let schema = common::schema(&pool, "trial_old_new").await;
    common::with_cleanup(
        async {
            setup(&pool, &schema).await;
            let t = table_of(&schema);
            let trial = try_statements(
                &pool,
                &format!(
                    "UPDATE {t} SET status = 'paid' WHERE id = 1 RETURNING old.status, new.status"
                ),
                false,
            )
            .await
            .expect("the trial runs");
            let update = &trial.statements[0];
            assert_eq!(update.columns, ["status", "status_2"]);
            assert_eq!(
                update.rows,
                vec![vec![common::text("pending"), common::text("paid")]]
            );
        },
        common::drop_schema(&pool, &schema),
    )
    .await;
}
