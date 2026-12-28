//! The tools against a live PostgreSQL. They need `POWVIEW_TEST_DATABASE_URL`.

use powview_core::auth::audit::AuditSource;
use powview_core::connections::types::AiAccess;

use super::*;
use support::cleanup::Cleanup;

#[tokio::test(flavor = "multi_thread")]
async fn tools_run_against_live_postgres() {
    let Some(url) = support::test_database_url() else {
        return;
    };
    let dir = TestDir::new("live");
    let (state, key) = plain_state(&dir).await;
    let parsed =
        powview_core::connections::url::parse_connection_url(&url).expect("test URL parses");
    // A real connection that may write, saved through the API with the local key.
    let connection = json!({
        "name": "live",
        "color": "blue",
        "host": parsed.host,
        "port": parsed.port,
        "database": parsed.database,
        "user": parsed
            .user
            .unwrap_or_else(|| powview_core::connections::url::DEFAULT_USER.to_owned()),
        "password": parsed.password.unwrap_or_default(),
        "ssl": "disable",
        "readOnly": false,
        "aiAccess": "write",
    });
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/connections",
        &[(LOCAL_KEY, &key), ("content-type", "application/json")],
        Some(&connection.to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&body));
    let connection_id = json_body(&body)["id"].as_str().expect("id").to_owned();

    // Tokens join the existing file: reload, extend, save, rebuild.
    let mut file = file::load(&dir.path().join("auth.json")).expect("load");
    let writer = create_token(
        &mut file,
        "writer",
        TokenScope::Write,
        TokenConnections::All,
    )
    .token;
    save_auth(&dir, &file);
    let state = support::state(&dir).await;

    // Schemas, tables and describe work.
    let (_, body) = call(
        &state,
        "list_schemas",
        &json!({ "connection": connection_id }),
        &writer,
    )
    .await;
    assert!(text_of(ok_result(&body)).contains("\"public\""), "{body}");
    let (_, body) = call(
        &state,
        "describe_table",
        &json!({ "connection": connection_id, "table": "pg_stat_activity", "schema": "pg_catalog" }),
        &writer,
    )
    .await;
    assert!(text_of(ok_result(&body)).contains("\"pid\""), "{body}");

    // A read runs.
    let (_, body) = call(
        &state,
        "run_query",
        &json!({ "connection": connection_id, "sql": "select 1 as one" }),
        &writer,
    )
    .await;
    assert!(text_of(ok_result(&body)).contains("\"one\""), "{body}");

    // Repeated column names get numbers, so every value is kept and `columns` names the same keys.
    let (_, body) = call(
        &state,
        "run_query",
        &json!({ "connection": connection_id, "sql": "select 1 as id, 2 as id, 3 as id_2, 4 as id" }),
        &writer,
    )
    .await;
    let text = text_of(ok_result(&body));
    let answer: Value = serde_json::from_str(text).expect("the answer is JSON");
    assert_eq!(
        answer["columns"],
        json!([
            {"name":"id","type":"int4"},
            {"name":"id_3","type":"int4"},
            {"name":"id_2","type":"int4"},
            {"name":"id_4","type":"int4"}
        ])
    );
    assert_eq!(
        answer["rows"],
        json!([{"id":"1","id_3":"2","id_2":"3","id_4":"4"}])
    );
    assert!(
        text.contains(r#""rows":[{"id":"1","id_3":"2","id_2":"3","id_4":"4"}]"#),
        "{text}"
    );

    // A write runs with write: true. The table is dropped again, and the guard drops it too when
    // an assertion fails before that.
    let table = format!("mcp_{}", std::process::id());
    let _cleanup = Cleanup::new(&url, vec![format!("DROP TABLE IF EXISTS public.{table}")]);
    let (_, body) = call(
        &state,
        "run_query",
        &json!({
            "connection": connection_id,
            "sql": format!("create table public.{table} (id int primary key)"),
            "write": true,
        }),
        &writer,
    )
    .await;
    ok_result(&body);
    let (_, body) = call(
        &state,
        "run_query",
        &json!({
            "connection": connection_id,
            "sql": format!("drop table public.{table}"),
            "write": true,
        }),
        &writer,
    )
    .await;
    ok_result(&body);

    // Explain plans without running.
    let (_, body) = call(
        &state,
        "explain",
        &json!({ "connection": connection_id, "sql": "select 1" }),
        &writer,
    )
    .await;
    assert!(text_of(ok_result(&body)).contains("QUERY PLAN"), "{body}");
}

/// An MCP query whose client leaves is stopped in PostgreSQL and audited. The `explain` tool with
/// `analyze` runs its statement too, so its audit entry also has the `EXPLAIN` prefix.
#[tokio::test(flavor = "multi_thread")]
async fn mcp_queries_whose_client_leaves_are_stopped_and_audited() {
    let Some(url) = support::test_database_url() else {
        return;
    };
    let dir = TestDir::new("mcp-client-leaves");
    let (state, key) = plain_state(&dir).await;
    let connection = support::seed_live_connection(&dir, &url, "Leaving", AiAccess::Write).await;
    let pool = support::pool(&url);
    let (address, server) = support::serve(&state).await;

    // The markers carry the process id, so runs of this test on one server do not count each other.
    let pid = std::process::id();
    let run_marker = format!("mcp-run-{pid}");
    let explain_marker = format!("mcp-explain-{pid}");
    let run_sql = format!("select pg_sleep(30) /* {run_marker} */");
    let explain_sql = format!("select pg_sleep(30) /* {explain_marker} */");
    let cases = [
        (
            "run_query",
            json!({ "connection": connection.id, "sql": run_sql }),
            run_marker.as_str(),
            run_sql.clone(),
        ),
        (
            "explain",
            json!({
                "connection": connection.id,
                "sql": explain_sql,
                "analyze": true
            }),
            explain_marker.as_str(),
            format!("EXPLAIN (ANALYZE, BUFFERS) {explain_sql}"),
        ),
    ];
    for (tool, arguments, marker, audited_sql) in cases {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments },
        })
        .to_string();
        let socket = support::post_and_leave(address, "/mcp", &[(LOCAL_KEY, &key)], &body).await;
        support::wait_until("the statement runs in PostgreSQL", async || {
            support::running_with_marker(&pool, marker).await == "1"
        })
        .await;
        drop(socket);
        support::wait_until("PostgreSQL stops the statement", async || {
            support::running_with_marker(&pool, marker).await == "0"
        })
        .await;
        support::wait_until("the audit log has the entry", async || {
            state
                .audit()
                .read(50)
                .await
                .expect("the log reads")
                .iter()
                .any(|entry| entry.sql == audited_sql)
        })
        .await;

        let entries = state.audit().read(50).await.expect("the log reads");
        let entry = entries
            .iter()
            .find(|entry| entry.sql == audited_sql)
            .expect("the entry is there");
        assert!(!entry.ok, "{tool}");
        assert_eq!(
            entry.error.as_deref(),
            Some("The client disconnected before the query finished."),
            "{tool}"
        );
        assert_eq!(entry.source, AuditSource::Mcp, "{tool}");
        assert_eq!(entry.connection_name, "Leaving", "{tool}");
    }
    server.abort();
}
