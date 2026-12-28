//! Queries, tables and describe against a live PostgreSQL, and a query whose client leaves. They need `POWVIEW_TEST_DATABASE_URL`.

use super::*;
use support::cleanup::Cleanup;

#[tokio::test(flavor = "multi_thread")]
async fn v1_query_tables_and_describe_against_live_postgres() {
    let Some(url) = support::test_database_url() else {
        return;
    };
    let parsed = powview_core::connections::url::parse_connection_url(&url).expect("postgres URL");
    let dir = TestDir::new("live-pg");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;
    let mut input = connection_input("Live", AiAccess::Write, false);
    input.host = parsed.host;
    input.port = parsed.port;
    input.database = parsed.database;
    input.user = parsed
        .user
        .unwrap_or_else(|| powview_core::connections::url::DEFAULT_USER.to_owned());
    input.password = parsed.password;
    input.ssl = parsed
        .ssl
        .unwrap_or(powview_core::connections::url::DEFAULT_SSL);
    let connection = seed_connection(&dir, input).await;
    // Self-seed the objects this test reads (and drop them at the end), so a
    // fresh database works without manual setup.
    // The table name carries the process id, so two runs of this test on one database do not
    // share it. The guard drops it again when the test ends, also when an assertion fails.
    let table_name = format!("powview_test_items_{}", std::process::id());
    let _cleanup = Cleanup::new(
        &url,
        vec![format!("DROP TABLE IF EXISTS public.{table_name}")],
    );
    let pool = support::pool(&url);
    support::run(&pool, &format!("DROP TABLE IF EXISTS public.{table_name}")).await;
    support::run(
        &pool,
        &format!("CREATE TABLE public.{table_name} (id serial PRIMARY KEY, name text NOT NULL)"),
    )
    .await;

    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/query",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(&text(&json!({
            "connection": connection.id,
            "sql": "select 1 as one, 'two' as two",
            "maxRows": 10
        }))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let result = json_body(&bytes);
    assert_eq!(
        keys(&result),
        vec![
            "columns",
            "rows",
            "rowCount",
            "truncated",
            "durationMs",
            "command"
        ]
    );
    assert_eq!(
        result["columns"],
        json!([{"name":"one","type":"int4"},{"name":"two","type":"text"}])
    );
    assert_eq!(result["rows"], json!([{"one":"1","two":"two"}]));
    assert_eq!(result["rowCount"], 1);
    assert_eq!(result["truncated"], false);
    assert_eq!(result["command"], "SELECT");

    // Repeated column names get numbers, so every value is kept. The keys of each row come in the
    // order of `columns`.
    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/query",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(&text(&json!({
            "connection": connection.id,
            "sql": "select 1 as id, 2 as id, 3 as id_2, 4 as id",
            "maxRows": 10
        }))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let result = json_body(&bytes);
    assert_eq!(
        result["columns"],
        json!([
            {"name":"id","type":"int4"},
            {"name":"id_3","type":"int4"},
            {"name":"id_2","type":"int4"},
            {"name":"id_4","type":"int4"}
        ])
    );
    assert_eq!(
        result["rows"],
        json!([{"id":"1","id_3":"2","id_2":"3","id_4":"4"}])
    );
    let raw = String::from_utf8_lossy(&bytes);
    assert!(
        raw.contains(r#""rows":[{"id":"1","id_3":"2","id_2":"3","id_4":"4"}]"#),
        "{raw}"
    );

    let (status, _, bytes) = send(
        &state,
        Method::GET,
        &format!("/api/v1/connections/{}/tables", connection.id),
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let tables = json_body(&bytes);
    assert!(tables.as_array().expect("tables").iter().any(|table| {
        table["schema"] == "public" && table["name"] == table_name.as_str() && table["kind"] == "r"
    }));

    let (status, _, bytes) = send(
        &state,
        Method::GET,
        &format!(
            "/api/v1/connections/{}/tables/public/{table_name}",
            connection.id
        ),
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let description = json_body(&bytes);
    assert_eq!(description["schema"], "public");
    assert_eq!(description["name"], table_name.as_str());
    assert_eq!(
        keys(&description),
        vec!["schema", "name", "kind", "comment", "columns", "indexes"]
    );
    assert_eq!(
        keys(&description["columns"][0]),
        vec![
            "name",
            "type",
            "nullable",
            "default",
            "primaryKey",
            "references"
        ]
    );

    let (status, _, bytes) = send(
        &state,
        Method::GET,
        "/api/v1/audit?limit=1",
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let entries = json_body(&bytes);
    assert_eq!(entries[0]["source"], "api");
    assert_eq!(entries[0]["actor"], "local CLI");
    assert_eq!(entries[0]["ok"], true);
    assert_eq!(entries[0]["rowCount"], 1);
    assert_eq!(entries[0]["connectionId"], connection.id);

    support::run(&pool, &format!("DROP TABLE IF EXISTS public.{table_name}")).await;
    pool.close().await;
}

/// A query whose client leaves is stopped in PostgreSQL, and its audit entry says so.
#[tokio::test(flavor = "multi_thread")]
async fn v1_query_whose_client_leaves_is_stopped_and_audited() {
    let Some(url) = support::test_database_url() else {
        return;
    };
    let dir = TestDir::new("v1-client-leaves");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;
    let connection = support::seed_live_connection(&dir, &url, "Leaving", AiAccess::Write).await;
    let pool = support::pool(&url);
    let (address, server) = support::serve(&state).await;

    let marker = format!("v1-client-left-{}", std::process::id());
    let sql = format!("select pg_sleep(30) /* {marker} */");
    let body = text(&json!({ "connection": connection.id, "sql": sql }));
    let socket = support::post_and_leave(
        address,
        "/api/v1/query",
        &[("x-powview-local-key", &key)],
        &body,
    )
    .await;
    support::wait_until("the statement runs in PostgreSQL", async || {
        support::running_with_marker(&pool, &marker).await == "1"
    })
    .await;
    drop(socket);
    support::wait_until("PostgreSQL stops the statement", async || {
        support::running_with_marker(&pool, &marker).await == "0"
    })
    .await;
    support::wait_until("the audit log has the entry", async || {
        state
            .audit()
            .read(10)
            .await
            .expect("the log reads")
            .iter()
            .any(|entry| entry.sql == sql)
    })
    .await;
    server.abort();

    let entries = state.audit().read(10).await.expect("the log reads");
    let entry = entries
        .iter()
        .find(|entry| entry.sql == sql)
        .expect("the entry is there");
    assert!(!entry.ok);
    assert_eq!(
        entry.error.as_deref(),
        Some("The client disconnected before the query finished.")
    );
    assert_eq!(entry.connection_id, connection.id);
    assert_eq!(entry.connection_name, "Leaving");
    assert_eq!(entry.database, connection.database);
    assert_eq!(entry.access, AuditAccess::Read);
    assert_eq!(entry.row_count, None);
}
