//! `test_change`: tries statements, reports them, and always undoes them.

use std::time::Instant;

use super::live::Live;
use super::*;
use powview_core::auth::audit::{AuditLog, AuditSource};
use powview_core::config::DataSettings;
use powview_core::connections::store::ConnectionStore;
use powview_core::connections::types::{ConnectionColor, ConnectionInput, SshInputUpdate};

/// The objects of most tests: an `orders` table with three rows and a view on it.
const ORDERS: &str = "CREATE TABLE orders (id int PRIMARY KEY, status text NOT NULL);
    INSERT INTO orders VALUES (1, 'pending'), (2, 'paid'), (3, 'cancelled');
    CREATE VIEW order_view AS SELECT id FROM orders;";

/// The text with each time of a statement written as `(N ms)`, so that it can be compared.
fn without_times(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(end) = rest.find(" ms)") {
        let start = rest[..end].rfind('(').unwrap_or(0);
        out.push_str(&rest[..start]);
        out.push_str("(N ms)");
        rest = &rest[end + " ms)".len()..];
    }
    out.push_str(rest);
    out
}

/// The value of a query of the live database, as text.
async fn value(live: &Live, sql: &str) -> String {
    support::value(&live.pool, sql).await
}

/// Adds a connection to the live database that is marked as production, named `Prod`.
async fn add_production(live: &mut Live) {
    let url = support::test_database_url().expect("the test runs with a database");
    let parsed = powview_core::connections::url::parse_connection_url(&url).expect("postgres URL");
    let input = ConnectionInput {
        name: "Prod".to_owned(),
        color: ConnectionColor::Blue,
        host: parsed.host,
        port: parsed.port,
        database: live.database.clone(),
        user: parsed
            .user
            .unwrap_or_else(|| powview_core::connections::url::DEFAULT_USER.to_owned()),
        password: parsed.password,
        clear_password: false,
        ssl: parsed
            .ssl
            .unwrap_or(powview_core::connections::url::DEFAULT_SSL),
        read_only: false,
        ai_access: Some(powview_core::connections::types::AiAccess::Write),
        production: Some(true),
        ssh: SshInputUpdate::Keep,
    };
    ConnectionStore::new(DataSettings::in_dir(live.dir.path().to_owned()))
        .create(input)
        .await
        .expect("the connection is saved");
    live.state = support::state(&live.dir).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn two_statements_show_their_rows_and_the_lock_of_the_rewrite() {
    let Some(live) = Live::new("tc_rows", ORDERS).await else {
        return;
    };
    let text = live
        .text(
            "test_change",
            json!({ "sql": "UPDATE orders SET status = 'paid' WHERE id <= 3 RETURNING id, status AS new_status; DROP VIEW order_view; ALTER TABLE orders ALTER COLUMN id TYPE bigint" }),
        )
        .await;
    assert_eq!(
        without_times(&text),
        "3 statements ran, nothing was saved (N ms)\n\
         used sequence numbers and effects outside of the database stay\n\
         1. UPDATE: 3 rows (N ms)\n\
         id\tnew_status\n\
         1\tpaid\n\
         2\tpaid\n\
         3\tpaid\n\
         2. DROP VIEW (N ms)\n\
         3. ALTER TABLE (N ms); blocks reads and writes on public.orders until the transaction ends (AccessExclusiveLock); rewrites public.orders"
    );
    assert_eq!(
        value(
            &live,
            "SELECT string_agg(status, ',' ORDER BY id) FROM orders"
        )
        .await,
        "pending,paid,cancelled"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failing_statement_is_named_and_the_rest_does_not_run() {
    let Some(live) = Live::new("tc_fail", ORDERS).await else {
        return;
    };
    let text = live
        .text(
            "test_change",
            json!({ "sql": "ALTER TABLE orders ADD COLUMN note text; DROP VIEW order_view; UPDATE orders SET id = NULL; SELECT 1" }),
        )
        .await;
    let lines: Vec<String> = text.lines().map(without_times).collect();
    assert_eq!(lines.len(), 5, "{text}");
    assert_eq!(lines[0], "2 of 4 statements ran, nothing was saved (N ms)");
    assert_eq!(
        lines[2],
        "1. ALTER TABLE (N ms); blocks reads and writes on public.orders until the transaction ends (AccessExclusiveLock)"
    );
    assert_eq!(lines[3], "2. DROP VIEW (N ms)");
    assert!(
        lines[4].starts_with("3. error 23502: null value in column \"id\" of relation \"orders\""),
        "{text}"
    );
    assert_eq!(
        value(
            &live,
            "SELECT count(*)::text FROM information_schema.columns
              WHERE table_name = 'orders' AND column_name = 'note'"
        )
        .await,
        "0"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn everything_is_back_after_a_trial() {
    let Some(live) = Live::new("tc_back", ORDERS).await else {
        return;
    };
    live.text(
        "test_change",
        json!({ "sql": "DELETE FROM orders; ALTER TABLE orders ADD COLUMN note text; DROP VIEW order_view" }),
    )
    .await;
    assert_eq!(value(&live, "SELECT count(*)::text FROM orders").await, "3");
    assert_eq!(
        value(
            &live,
            "SELECT count(*)::text FROM information_schema.views WHERE table_name = 'order_view'"
        )
        .await,
        "1"
    );
    assert_eq!(
        value(
            &live,
            "SELECT count(*)::text FROM pg_locks l
               JOIN pg_class c ON c.oid = l.relation
              WHERE l.locktype = 'relation' AND c.relnamespace = 'public'::regnamespace
                AND l.database = (SELECT d.oid FROM pg_database d WHERE d.datname = current_database())"
        )
        .await,
        "0"
    );
    assert_eq!(
        value(&live, "SELECT count(*)::text FROM pg_prepared_xacts").await,
        "0"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_commit_or_a_transaction_mode_is_refused_with_a_message() {
    let Some(live) = Live::new("tc_refused", ORDERS).await else {
        return;
    };
    for sql in [
        "SELECT 1; COMMIT",
        "PREPARE TRANSACTION 'x'",
        "SET TRANSACTION READ ONLY",
        "COPY orders FROM STDIN",
    ] {
        let text = live.failure("test_change", json!({ "sql": sql })).await;
        assert!(
            text.contains("are not allowed") || text.contains("is not supported"),
            "{sql}: {text}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_commit_inside_a_do_block_or_a_procedure_is_a_failed_statement() {
    let Some(live) = Live::new("tc_commit", ORDERS).await else {
        return;
    };
    let text = live
        .text(
            "test_change",
            json!({ "sql": "DO $$ BEGIN COMMIT; END $$" }),
        )
        .await;
    assert!(text.contains("\n1. error 2D000:"), "{text}");
    let text = live
        .text(
            "test_change",
            json!({ "sql": "CREATE PROCEDURE pr() LANGUAGE plpgsql AS $$ BEGIN COMMIT; END $$; CALL pr()" }),
        )
        .await;
    assert!(text.contains("\n2. error 2D000:"), "{text}");
    assert_eq!(
        value(
            &live,
            "SELECT count(*)::text FROM pg_proc WHERE proname = 'pr'"
        )
        .await,
        "0"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deferred_constraint_is_named_at_commit() {
    let Some(live) = Live::new(
        "tc_deferred",
        "CREATE TABLE parent (id int PRIMARY KEY);
         CREATE TABLE child (pid int REFERENCES parent (id) DEFERRABLE INITIALLY DEFERRED);",
    )
    .await
    else {
        return;
    };
    let text = live
        .text(
            "test_change",
            json!({ "sql": "INSERT INTO child VALUES (99)" }),
        )
        .await;
    let last = text.lines().last().expect("a line");
    assert!(last.starts_with("at commit: error 23503:"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_table_that_another_session_holds_gives_the_lock_error_after_the_wait() {
    let Some(live) = Live::new("tc_locked", ORDERS).await else {
        return;
    };
    let mut holder = live.pool.get().await.expect("a connection");
    holder.batch("BEGIN").await.expect("the holder opens");
    holder
        .execute("LOCK TABLE orders IN ACCESS EXCLUSIVE MODE")
        .await
        .expect("the holder locks the table");
    let began = Instant::now();
    let text = live
        .text(
            "test_change",
            json!({ "sql": "UPDATE orders SET status = 'x'" }),
        )
        .await;
    let waited = began.elapsed();
    holder.batch("ROLLBACK").await.expect("the holder ends");
    holder.release();
    assert!(text.contains("error 55P03"), "{text}");
    assert!(
        text.contains("the application would have to wait too"),
        "{text}"
    );
    assert!(waited.as_secs_f64() >= 2.5, "waited {waited:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_production_connection_takes_changes_of_data_only() {
    let Some(mut live) = Live::new("tc_prod", ORDERS).await else {
        return;
    };
    add_production(&mut live).await;
    for sql in [
        "CREATE TABLE made (a int)",
        "DO $$ BEGIN NULL; END $$",
        "ALTER TABLE orders ADD COLUMN note text",
    ] {
        let text = live
            .failure("test_change", json!({ "connection": "Prod", "sql": sql }))
            .await;
        assert!(
            text.starts_with("\"Prod\" is marked as production, so test_change accepts only changes of data there."),
            "{sql}: {text}"
        );
    }
    let text = live
        .text(
            "test_change",
            json!({ "connection": "Prod", "sql": "UPDATE orders SET status = status" }),
        )
        .await;
    assert_eq!(
        without_times(&text),
        "1 statement ran, nothing was saved (N ms)\n\
         used sequence numbers and effects outside of the database stay\n\
         1. UPDATE: 3 rows (N ms)"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_token_is_refused_and_the_attempt_is_audited() {
    let Some(live) = Live::new("tc_read", ORDERS).await else {
        return;
    };
    let sql = "UPDATE orders SET status = status";
    let (failed, text) = live
        .call(
            "test_change",
            json!({ "connection": "Live", "sql": sql }),
            &live.reader,
        )
        .await;
    assert!(failed, "{text}");
    assert!(text.contains("read scope"), "{text}");
    let entries = AuditLog::new(live.dir.path().to_path_buf())
        .read(50)
        .await
        .expect("audit reads");
    assert!(
        entries.iter().any(|entry| {
            matches!(entry.source, AuditSource::Mcp)
                && entry.sql == sql
                && !entry.ok
                && entry.actor == "reader"
        }),
        "{entries:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn returning_old_and_new_needs_postgresql_18() {
    let Some(live) = Live::new("tc_old_new", ORDERS).await else {
        return;
    };
    if live.server_version().await < 180_000 {
        return;
    }
    let text = live
        .text(
            "test_change",
            json!({ "sql": "UPDATE orders SET status = 'paid' WHERE id = 1 RETURNING old.status, new.status" }),
        )
        .await;
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[3], "status\tstatus_2", "{text}");
    assert_eq!(lines[4], "pending\tpaid", "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn line_breaks_in_values_stay_on_one_line() {
    let Some(live) = Live::new(
        "tc_breaks",
        "CREATE TABLE notes (id int, note text);
         INSERT INTO notes VALUES (1, E'line one\\nline two\\ttab');",
    )
    .await
    else {
        return;
    };
    let text = live
        .text(
            "test_change",
            json!({ "sql": "UPDATE notes SET note = note RETURNING note" }),
        )
        .await;
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[3], "note", "{text}");
    assert_eq!(lines[4], r"line one\nline two\ttab", "{text}");
    assert_eq!(lines.len(), 5, "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn truncate_locks_the_table_and_rewrites_nothing() {
    let Some(live) = Live::new(
        "tc_truncate",
        "CREATE TABLE notes (id int, note text);
         INSERT INTO notes VALUES (1, 'a');",
    )
    .await
    else {
        return;
    };
    let text = live
        .text("test_change", json!({ "sql": "TRUNCATE notes" }))
        .await;
    assert_eq!(
        without_times(&text),
        "1 statement ran, nothing was saved (N ms)\n\
         used sequence numbers and effects outside of the database stay\n\
         1. TRUNCATE TABLE (N ms); blocks reads and writes on public.notes until the transaction ends (AccessExclusiveLock)"
    );
    assert_eq!(value(&live, "SELECT count(*)::text FROM notes").await, "1");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_notice_of_a_trigger_is_shown() {
    let Some(live) = Live::new(
        "tc_notice",
        "CREATE TABLE notes (id int);
         CREATE FUNCTION seen() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE NOTICE 'seen %', NEW.id; RETURN NEW; END $$;
         CREATE TRIGGER seen AFTER INSERT ON notes FOR EACH ROW EXECUTE FUNCTION seen();",
    )
    .await
    else {
        return;
    };
    let text = live
        .text(
            "test_change",
            json!({ "sql": "INSERT INTO notes VALUES (9)" }),
        )
        .await;
    assert!(text.contains("\nnotice: seen 9"), "{text}");
}
