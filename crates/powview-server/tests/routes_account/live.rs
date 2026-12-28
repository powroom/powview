//! Live PostgreSQL: a connection test, the activity routes, a cancel, a read-only refusal and
//! database health. They need `POWVIEW_TEST_DATABASE_URL` and create only a role of their own.

use powview_core::postgres::ConnectOptions;

use super::*;
use support::cleanup::Cleanup;

#[tokio::test(flavor = "multi_thread")]
async fn live_connection_test_activity_and_health() {
    let Some(database_url) = test_database_url() else {
        return;
    };
    // The live connections sign in as a role of their own, named by the process id, so the
    // sessions counted at the end are this test's only, whatever other test binaries run at the
    // same time. The guard drops the role again when the test ends, also when an assertion fails.
    let role = format!("powview_account_live_{}", std::process::id());
    let password = format!("pw-{}", std::process::id());
    let role_pool = pool(&database_url);
    run(&role_pool, &format!("DROP ROLE IF EXISTS {role}")).await;
    run(
        &role_pool,
        &format!("CREATE ROLE {role} LOGIN PASSWORD '{password}'"),
    )
    .await;
    let _role = Cleanup::new(&database_url, vec![format!("DROP ROLE IF EXISTS {role}")]);
    let target = PgTarget {
        user: role.clone(),
        password: password.clone(),
        ..pg_target(&database_url)
    };
    let dir = TestDir::new("live");
    seed_admin(&dir).await;
    let state = state(&dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;
    let auth = [
        ("cookie", cookie.as_str()),
        ("content-type", "application/json"),
    ];

    // The connection dialog's test: fresh input, no saved id.
    let body = json!({ "input": live_connection_body(&target, "Live") }).to_string();
    let (status, _, response) = send(
        &state,
        Method::POST,
        "/api/connections/test",
        &auth,
        Some(&body),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&response));
    let result = json_body(&response);
    assert_eq!(result["ok"], true, "{result}");
    assert!(result["latencyMs"].is_number());
    assert!(result["serverVersion"].is_string());
    assert!(result.get("hostKey").is_none());
    assert!(result.get("error").is_none());

    // A saved connection for the pool-based routes.
    let (status, _, response) = send(
        &state,
        Method::POST,
        "/api/connections",
        &auth,
        Some(&live_connection_body(&target, "Live saved").to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&response));
    let id = json_body(&response)["id"].as_str().expect("id").to_owned();

    // A backend that sleeps on the same database shows in the listing and can
    // be cancelled through the route.
    // The backend signs in as the same role, so the role may cancel it.
    let options = ConnectOptions {
        user: target.user.clone(),
        password: Some(target.password.clone()),
        ..connect_options(&database_url)
    };
    let mut connection = Connector::new(options)
        .expect("test database options are valid")
        .connect()
        .await
        .expect("connection");
    let pid: i32 = connection
        .query_one("SELECT pg_backend_pid() AS pid", &[])
        .await
        .expect("pid")
        .get("pid")
        .expect("a process id");
    let sleeping = tokio::spawn(async move {
        let result = connection.execute("SELECT pg_sleep(60)").await;
        drop(connection);
        result
    });
    support::wait_until("the sleeping backend runs", async || {
        value(
            &role_pool,
            &format!(
                "SELECT count(*)::text FROM pg_stat_activity WHERE pid = {pid} AND state = 'active'"
            ),
        )
        .await
            == "1"
    })
    .await;

    let path = format!(
        "/api/activity?connectionId={id}&database={}&allDatabases=false",
        target.database
    );
    let (status, _, response) =
        send(&state, Method::GET, &path, &[("cookie", &cookie)], None).await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&response));
    let rows = json_body(&response);
    let row = rows
        .as_array()
        .expect("rows")
        .iter()
        .find(|row| row["pid"] == json!(pid))
        .cloned()
        .expect("the sleeping backend is listed");
    let (status, _, connected) = send(
        &state,
        Method::GET,
        "/api/connections/connected",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        json_body(&connected)
            .as_array()
            .expect("ids")
            .iter()
            .any(|value| value == id.as_str())
    );
    assert_eq!(row["datname"], json!(target.database));
    assert!(row["query"].as_str().expect("query").contains("pg_sleep"));
    assert!(row["durationMs"].is_number());

    let signal = json!({
        "connectionId": id,
        "database": target.database,
        "pid": pid,
        "action": "cancel"
    })
    .to_string();
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/activity/signal",
        &auth,
        Some(&signal),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{}", text_body(&body));
    let result = tokio::time::timeout(Duration::from_secs(10), sleeping)
        .await
        .expect("the query ends")
        .expect("task joins");
    assert!(result.is_err(), "the sleeping query was cancelled");

    // A read-only connection refuses to signal before it reaches PostgreSQL.
    let mut readonly = live_connection_body(&target, "Live read only");
    readonly["readOnly"] = json!(true);
    let (status, _, response) = send(
        &state,
        Method::POST,
        "/api/connections",
        &auth,
        Some(&readonly.to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&response));
    let readonly_id = json_body(&response)["id"].as_str().expect("id").to_owned();
    let signal = json!({
        "connectionId": readonly_id,
        "database": target.database,
        "pid": pid,
        "action": "terminate"
    })
    .to_string();
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/activity/signal",
        &auth,
        Some(&signal),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json_body(&body)["error"]["code"], "read_only");
    assert_eq!(
        json_body(&body)["error"]["message"],
        "This connection is read-only."
    );

    // Database health. The slow-statements status follows the extension and the preload setting
    // of the test database, as `read_statements` in the core crate decides it.
    let extension = value(
        &role_pool,
        "SELECT count(*)::text FROM pg_extension WHERE extname = 'pg_stat_statements'",
    )
    .await;
    let preloaded = value(
        &role_pool,
        "SELECT (current_setting('shared_preload_libraries') LIKE '%pg_stat_statements%')::text",
    )
    .await;
    let path = format!(
        "/api/database-health?connectionId={id}&database={}",
        target.database
    );
    let (status, _, response) =
        send(&state, Method::GET, &path, &[("cookie", &cookie)], None).await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&response));
    let health = json_body(&response);
    assert!(health["statsSince"].is_string() || health["statsSince"].is_null());
    let statement_status = health["statements"]["status"]
        .as_str()
        .expect("statement status");
    let expected_status = match (extension.as_str(), preloaded.as_str()) {
        ("0", _) => "not-installed",
        (_, "true") => "ok",
        _ => "not-loaded",
    };
    assert_eq!(statement_status, expected_status, "{health}");
    if statement_status == "not-installed" {
        assert_eq!(health["statements"]["rows"], json!([]));
    } else {
        assert!(health["statements"]["rows"].is_array());
    }
    assert!(health["unusedIndexes"].is_array());
    assert!(health["vacuum"].is_array());
    assert!(health["fullReads"].is_array());

    // Prove no session or object of this test is left behind.
    state.pools().close_pools(&id).await;
    state.pools().close_pools(&readonly_id).await;
    let (status, _, connected) = send(
        &state,
        Method::GET,
        "/api/connections/connected",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(connected, b"[]");
    // The closed connections end their sessions a moment later, so wait for that, with a deadline.
    support::wait_until("no session of the test role is left", async || {
        value(
            &role_pool,
            &format!("SELECT count(*)::text FROM pg_stat_activity WHERE usename = '{role}'"),
        )
        .await
            == "0"
    })
    .await;
    run(&role_pool, &format!("DROP ROLE {role}")).await;
    let roles = value(
        &role_pool,
        &format!("SELECT count(*)::text FROM pg_roles WHERE rolname = '{role}'"),
    )
    .await;
    assert_eq!(roles, "0", "the test role is dropped");
}
