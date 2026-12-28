//! PostgreSQL integration tests for the running-queries panel: listing, cancelling and terminating
//! a server process.
//!
//! Set `POWVIEW_TEST_DATABASE_URL` to a superuser connection on a disposable database. Without the
//! variable every test returns early.

mod common;

use postgres_types::Type;

use powview_core::admin::activity::{Signal, list_activity, signal_backend};
use powview_core::admin::error::AdminError;
use powview_core::config::DataSettings;
use powview_core::connections::types::ConnectionConfig;
use powview_core::postgres::{APPLICATION_NAME, Connection};

use common::process_id;
use common::wait::wait_until;

/// The state of a server process, as `pg_stat_activity` reports it, or `None` when it is gone.
async fn state_of(check: &mut Connection, pid: i32) -> Option<String> {
    let rows = check
        .query(
            "SELECT state FROM pg_stat_activity WHERE pid = $1",
            &[(&pid, Type::INT4)],
        )
        .await
        .expect("pg_stat_activity is readable");
    rows.first()
        .map(|row| row.get::<Option<String>>("state").expect("text or null"))
        .map(|state| state.unwrap_or_default())
}

/// Waits until the server process runs a statement, so a signal does not arrive before it.
async fn wait_until_active(check: &mut Connection, pid: i32) {
    wait_until("the session becomes active", async || {
        state_of(check, pid).await.as_deref() == Some("active")
    })
    .await;
}

#[tokio::test]
async fn activity_lists_a_running_query_and_marks_powview() {
    let Some(options) = common::options() else {
        return;
    };
    let Some(mut check) = common::connect().await else {
        return;
    };
    let mut sleeper = common::connect().await.expect("the test URL is set");
    let pid = process_id(&mut sleeper).await;
    let sleeping = tokio::spawn(async move {
        sleeper.execute("SELECT pg_sleep(4)").await.expect("sleeps");
    });
    wait_until_active(&mut check, pid).await;

    let rows = list_activity(&mut check, &options.database, false)
        .await
        .expect("activity");
    let row = rows
        .iter()
        .find(|row| row.pid == pid)
        .expect("the sleeping backend is listed");
    assert_eq!(row.datname.as_deref(), Some(options.database.as_str()));
    assert_eq!(row.usename.as_deref(), Some(options.user.as_str()));
    assert_eq!(row.application_name.as_deref(), Some(APPLICATION_NAME));
    assert_eq!(row.state.as_deref(), Some("active"));
    assert!(row.query.contains("pg_sleep"), "{row:?}");
    assert!(
        row.duration_ms
            .is_some_and(|milliseconds| (0.0..60_000.0).contains(&milliseconds)),
        "{row:?}"
    );
    assert!(row.blocked_by.is_empty());
    assert!(row.is_powview);
    assert!(
        row.backend_start
            .as_deref()
            .is_some_and(|value| value.ends_with('Z')),
        "{row:?}"
    );

    let all = list_activity(&mut check, &options.database, true)
        .await
        .expect("all databases activity");
    assert!(all.iter().any(|entry| entry.pid == pid));

    sleeping.await.expect("sleeper finishes");
}

#[tokio::test]
async fn a_running_statement_is_cancelled_and_the_session_stays() {
    let folder = common::folder::Folder::new("activity-cancel");
    let settings: DataSettings = folder.settings();
    let Some(conn) = common::connection(&settings) else {
        return;
    };
    let registry = folder.registry();
    let Some(mut check) = common::connect().await else {
        return;
    };
    let mut sleeper = common::connect().await.expect("the test URL is set");
    let pid = process_id(&mut sleeper).await;
    // The task hands the connection back, so the session stays open after the cancel.
    let sleeping = tokio::spawn(async move {
        let result = sleeper.execute("SELECT pg_sleep(30)").await;
        (sleeper, result)
    });
    wait_until_active(&mut check, pid).await;

    let database = conn.database.clone();
    signal_backend(&registry, &conn, &database, pid, Signal::Cancel)
        .await
        .expect("the statement is cancelled");
    let (sleeper, result) = sleeping.await.expect("sleeper finishes");
    let error = result.expect_err("the statement was cancelled");
    assert_eq!(error.code(), Some("57014"), "{error}");
    // Cancelling leaves the session in place.
    assert!(state_of(&mut check, pid).await.is_some());
    sleeper.close().await;
    registry.close_database_pool(&conn.id, &database).await;
}

#[tokio::test]
async fn a_session_is_terminated() {
    let folder = common::folder::Folder::new("activity-terminate");
    let settings: DataSettings = folder.settings();
    let Some(conn) = common::connection(&settings) else {
        return;
    };
    let registry = folder.registry();
    let Some(mut check) = common::connect().await else {
        return;
    };
    let mut sleeper = common::connect().await.expect("the test URL is set");
    let pid = process_id(&mut sleeper).await;
    let sleeping = tokio::spawn(async move { sleeper.execute("SELECT pg_sleep(30)").await });
    wait_until_active(&mut check, pid).await;

    let database = conn.database.clone();
    signal_backend(&registry, &conn, &database, pid, Signal::Terminate)
        .await
        .expect("the session is terminated");
    let error = sleeping
        .await
        .expect("sleeper finishes")
        .expect_err("the session was terminated");
    assert_eq!(error.code(), Some("57P01"), "{error}");
    wait_until("the session leaves the listing", async || {
        state_of(&mut check, pid).await.is_none()
    })
    .await;
    registry.close_database_pool(&conn.id, &database).await;
}

#[tokio::test]
async fn a_process_that_nobody_has_is_refused_and_a_read_only_connection_too() {
    let folder = common::folder::Folder::new("activity-refuse");
    let settings: DataSettings = folder.settings();
    let Some(conn) = common::connection(&settings) else {
        return;
    };
    let registry = folder.registry();
    let database = conn.database.clone();

    // A process id that no server process has.
    let missing = signal_backend(&registry, &conn, &database, i32::MAX, Signal::Cancel)
        .await
        .expect_err("no such process");
    assert!(matches!(missing, AdminError::Refused(_)), "{missing:?}");
    assert_eq!(
        missing.to_string(),
        "The query had already finished, or you are not allowed to stop it."
    );

    let read_only = ConnectionConfig {
        read_only: true,
        ..conn.clone()
    };
    let refusal = signal_backend(
        &registry,
        &read_only,
        &database,
        i32::MAX,
        Signal::Terminate,
    )
    .await
    .expect_err("a read-only connection is refused");
    assert!(matches!(refusal, AdminError::ReadOnly(_)), "{refusal:?}");
    registry.close_database_pool(&conn.id, &database).await;
}
