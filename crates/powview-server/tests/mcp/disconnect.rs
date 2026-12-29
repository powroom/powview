//! What happens to a call whose client goes away.

use powview_core::auth::audit::AuditSource;
use powview_core::connections::types::AiAccess;

use super::*;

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
        let socket = support::post_and_leave(
            address,
            "/mcp",
            &[
                (LOCAL_KEY, &key),
                ("accept", "application/json, text/event-stream"),
            ],
            &body,
        )
        .await;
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
