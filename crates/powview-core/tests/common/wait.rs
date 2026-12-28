//! Waiting for a state that the server or another task reaches a moment later.

use std::time::{Duration, Instant};

use postgres_types::Type;

use super::connect;

/// How long a test waits for a state before it fails. It is the same for every wait, and it covers
/// the slowest live step of the suite, a dump and a restore of a small database.
pub const LIMIT: Duration = Duration::from_secs(60);

/// The pause between two checks of a state.
const STEP: Duration = Duration::from_millis(20);

/// Waits until `done` answers true. Panics with `what` when that does not happen within [`LIMIT`].
pub async fn wait_until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + LIMIT;
    loop {
        if done().await {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what} did not happen within {LIMIT:?}"
        );
        tokio::time::sleep(STEP).await;
    }
}

/// Waits until a server process sleeps in `pg_sleep` under this application name. A script can
/// change the name to tell how far it is.
pub async fn wait_for_sleep(process: i32, name: &str) {
    let mut connection = connect().await.expect("the test database is configured");
    wait_until("the process sleeps", async || {
        connection
            .query_one(
                "SELECT count(*) = 1 AS done FROM pg_stat_activity
                  WHERE pid = $1 AND wait_event = 'PgSleep' AND application_name = $2",
                &[(&process, Type::INT4), (&name, Type::TEXT)],
            )
            .await
            .expect("pg_stat_activity is readable")
            .get("done")
            .expect("a boolean")
    })
    .await;
}

/// Waits until a server process is gone.
pub async fn wait_for_end(process: i32) {
    let mut connection = connect().await.expect("the test database is configured");
    wait_until("the process ends", async || {
        connection
            .query_one(
                "SELECT count(*) = 0 AS done FROM pg_stat_activity WHERE pid = $1",
                &[(&process, Type::INT4)],
            )
            .await
            .expect("pg_stat_activity is readable")
            .get("done")
            .expect("a boolean")
    })
    .await;
}
