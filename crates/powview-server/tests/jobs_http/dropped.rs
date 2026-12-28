//! Requests that are dropped at any point must not leave an unfinished job.

use super::*;

/// A request whose future is dropped at any point must not leave a job without an end: afterwards
/// every job the store lists has reached a final status.
#[tokio::test]
async fn a_dropped_export_request_never_leaves_a_job_unfinished() {
    let dir = TestDir::new("export-dropped");
    let pg_dump = write_script(dir.path(), "pg_dump", "printf 'FAKE-DUMP'\nexit 0");
    write_connections(&dir, &[connection("c1", "Demo", false)]);
    let (state, file, _) = state_with_auth(&dir, false, |config| {
        config.pg_tools = powview_core::config::PgToolPaths::from_values(
            Some(pg_dump.to_str().expect("utf8")),
            None,
        );
    })
    .await;
    let key = local_key(&file);

    drop_later_each_time(Duration::from_micros(250), async || {
        send(
            &state,
            Method::POST,
            "/api/export/database",
            &[
                ("x-powview-local-key", key.as_str()),
                ("content-type", "application/json"),
            ],
            Some(
                br#"{"connection":"c1","database":"shop","content":"all","format":"sql"}"#.to_vec(),
            ),
        )
        .await
    })
    .await;

    assert!(
        !state.jobs().list().is_empty(),
        "the last request made a job"
    );
    wait_until_settled(&state, Duration::from_secs(10)).await;
}

/// The same rule for a restore. It asks the database for its version first, so it takes longer than
/// an export.
#[tokio::test]
async fn a_dropped_restore_request_never_leaves_a_job_unfinished() {
    let Some(url) = support::test_database_url() else {
        return;
    };
    let dir = TestDir::new("restore-dropped");
    let psql = write_script(dir.path(), "psql", "exit 0");
    let tools = psql.parent().expect("tools dir").to_owned();
    write_connections(&dir, &[]);
    let database = pg_target(&url).database;
    let live = save_live_connection(&dir, &url).await;
    let (state, file, _) = state_with_auth(&dir, false, |config| {
        config.pg_tools = powview_core::config::PgToolPaths::from_values(
            None,
            Some(tools.to_str().expect("utf8")),
        );
    })
    .await;
    let key = local_key(&file);

    drop_later_each_time(Duration::from_millis(1), async || {
        send(
            &state,
            Method::POST,
            &format!(
                "/api/import/restore?connection={live}&database={database}&format=sql&atomic=1&clean=0"
            ),
            &[("x-powview-local-key", key.as_str())],
            Some(b"SELECT 1;\n".to_vec()),
        )
        .await
    })
    .await;

    assert!(
        !state.jobs().list().is_empty(),
        "the last request made a job"
    );
    wait_until_settled(&state, Duration::from_secs(10)).await;
}
