//! `database_health` and `list_activity`.

use super::live::Live;
use super::*;

/// The problems of a database, as `database_health` reports them, grouped by check.
#[tokio::test(flavor = "multi_thread")]
async fn database_health_lists_the_problems_by_check_and_the_checks_that_passed() {
    let Some(live) = Live::new(
        "health_problems",
        "CREATE TABLE variants (id integer PRIMARY KEY);
         CREATE TABLE order_items (id integer PRIMARY KEY, variant_id integer REFERENCES variants (id), order_id integer);
         CREATE INDEX order_items_order_idx ON order_items (order_id);
         CREATE INDEX order_items_order_again ON order_items (order_id);
         CREATE TABLE import_staging (line text);
         CREATE SEQUENCE orders_id_seq AS integer MAXVALUE 1000;
         SELECT setval('orders_id_seq', 880);",
    )
    .await
    else {
        return;
    };

    let text = live.text("database_health", json!({})).await;
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines[0],
        format!(
            "6 problems in {}; use counts since {}",
            live.database,
            counts_since(&live).await
        ),
        "{text}"
    );
    assert_eq!(
        &lines[1..8],
        [
            "foreign keys without an index, so deletes and joins read the whole table:",
            "public.order_items.variant_id -> public.variants",
            "duplicate indexes, the same columns and options:",
            "public.order_items: order_items_order_again, order_items_order_idx (order_id)",
            "tables without a primary key:",
            "public.import_staging",
            "sequences almost used up:",
        ],
        "{text}"
    );
    assert_eq!(lines[8], "public.orders_id_seq: 88% used", "{text}");
    assert_eq!(
        lines[9], "unused indexes, never scanned since then:",
        "{text}"
    );
    // The two indexes are the same size, so they follow their names. The size of an empty index
    // depends on PostgreSQL, so only the names are checked.
    assert!(
        lines[10].starts_with("order_items_order_again on public.order_items "),
        "{text}"
    );
    assert!(
        lines[11].starts_with("order_items_order_idx on public.order_items "),
        "{text}"
    );
    assert_eq!(lines.len(), 13, "{text}");
    assert_eq!(
        lines[12], "no problems: overdue vacuum, tables read in full",
        "{text}"
    );
}

/// A database without problems says so, and lists the checks that it passed.
#[tokio::test(flavor = "multi_thread")]
async fn database_health_of_a_database_without_problems_lists_every_check() {
    let Some(live) = Live::new(
        "health_clean",
        "CREATE TABLE orders (id integer PRIMARY KEY, status text);",
    )
    .await
    else {
        return;
    };

    let text = live.text("database_health", json!({})).await;
    assert_eq!(
        text,
        format!(
            "no problems in {}; use counts since {}\n\
             no problems: foreign keys without an index, duplicate indexes, tables without a primary key, sequences almost used up, unused indexes, overdue vacuum, tables read in full",
            live.database,
            counts_since(&live).await
        )
    );
}

/// From when PostgreSQL counts the uses in a new database. Before version 15 it stores the time of
/// the first connection as the last reset.
async fn counts_since(live: &Live) -> String {
    support::value(
        &live.pool,
        "SELECT coalesce(to_char(stats_reset AT TIME ZONE 'UTC', 'YYYY-MM-DD'), 'the database was created')
           FROM pg_stat_database WHERE datname = current_database()",
    )
    .await
}

/// A session that holds a row lock is listed before the session that waits for it, and the waiting
/// session names the process and the lock. Both sessions are set to an application name of their
/// own, because the sessions of pow/view are not listed.
#[tokio::test(flavor = "multi_thread")]
async fn list_activity_shows_who_blocks_whom() {
    let Some(live) = Live::new(
        "activity_locks",
        "CREATE TABLE orders (id integer PRIMARY KEY, status text);
         INSERT INTO orders VALUES (1, 'pending');",
    )
    .await
    else {
        return;
    };
    let mut blocker = live.pool.get().await.expect("a connection");
    let mut waiter = live.pool.get().await.expect("a connection");
    for session in [&mut blocker, &mut waiter] {
        session
            .execute("SET application_name = 'web'")
            .await
            .expect("the name is set");
    }
    let blocker_pid = process_id(&mut blocker).await;
    let waiter_pid = process_id(&mut waiter).await;

    blocker
        .execute("BEGIN")
        .await
        .expect("a transaction starts");
    blocker
        .execute("UPDATE orders SET status = 'paid' WHERE id = 1")
        .await
        .expect("the row is locked");
    let waiting = tokio::spawn(async move {
        let result = waiter
            .execute("UPDATE orders SET status = 'shipped' WHERE id = 1")
            .await;
        (waiter, result)
    });
    support::wait_until("the second session waits for the lock", async || {
        support::value(
            &live.pool,
            &format!(
                "SELECT count(*)::text FROM pg_stat_activity WHERE pid = {waiter_pid} AND wait_event_type = 'Lock'"
            ),
        )
        .await
            == "1"
    })
    .await;

    let text = live.text("list_activity", json!({})).await;
    let lines: Vec<&str> = text.lines().collect();
    let status = lines[0];
    assert!(status.contains("idle in a transaction"), "{text}");
    assert!(status.contains("waiting for a lock"), "{text}");

    let blocker_line = lines
        .iter()
        .position(|line| line.starts_with(&format!("pid {blocker_pid} idle in a transaction for ")))
        .unwrap_or_else(|| panic!("the blocker is listed: {text}"));
    assert!(
        lines[blocker_line].contains(&format!(", blocks pid {waiter_pid}: ")),
        "{text}"
    );
    assert!(
        lines[blocker_line]
            .ends_with("\"web\", last: UPDATE orders SET status = 'paid' WHERE id = 1"),
        "{text}"
    );
    let waiter_line = lines
        .iter()
        .position(|line| line.starts_with(&format!("pid {waiter_pid} running ")))
        .unwrap_or_else(|| panic!("the waiter is listed: {text}"));
    assert!(
        lines[waiter_line].contains(&format!(
            ", waits for pid {blocker_pid} (Lock: transactionid): "
        )),
        "{text}"
    );
    assert!(
        lines[waiter_line].ends_with("\"web\" UPDATE orders SET status = 'shipped' WHERE id = 1"),
        "{text}"
    );
    assert!(
        blocker_line < waiter_line,
        "the blocker comes first: {text}"
    );

    blocker
        .execute("ROLLBACK")
        .await
        .expect("the lock is released");
    let (waiter, result) = waiting.await.expect("the waiter finishes");
    result.expect("the update runs after the lock is released");
    blocker.release();
    waiter.release();
}

/// The process id of a session.
async fn process_id(session: &mut powview_core::postgres::PooledConnection) -> i32 {
    session
        .query_one("SELECT pg_backend_pid() AS pid", &[])
        .await
        .expect("the process id is read")
        .get("pid")
        .expect("an integer")
}
