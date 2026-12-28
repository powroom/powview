//! The audit trail of the MCP tools.

use super::*;

#[tokio::test]
async fn every_run_query_and_explain_is_audited_with_source_mcp() {
    let dir = TestDir::new("audit");
    let (state, world) = seed_world(&dir).await;
    let rw_id = conn_id(&world.writable).to_owned();

    // Two refused writes and one refused explain.
    for sql in [
        "delete from customers where false",
        "delete from customers where false",
    ] {
        call(
            &state,
            "run_query",
            &serde_json::json!({ "connection": rw_id, "sql": sql, "write": true }),
            &world.reader,
        )
        .await;
    }
    call(
        &state,
        "explain",
        &serde_json::json!({ "connection": rw_id, "sql": "delete from customers where false" }),
        &world.reader,
    )
    .await;

    let entries = powview_core::auth::audit::AuditLog::new(dir.path().to_path_buf())
        .read(50)
        .await
        .expect("audit reads");
    let mcp: Vec<_> = entries
        .iter()
        .filter(|entry| matches!(entry.source, powview_core::auth::audit::AuditSource::Mcp))
        .collect();
    assert_eq!(mcp.len(), 3, "two refused writes and one refused explain");
    assert!(mcp.iter().all(|entry| !entry.ok));
    let refused = mcp
        .iter()
        .find(|entry| {
            entry.actor == "reader"
                && entry.sql == "delete from customers where false"
                && entry.connection_id == rw_id
                && entry
                    .error
                    .as_deref()
                    .unwrap_or_default()
                    .contains("read scope")
        })
        .expect("refused write is audited");
    assert!(refused.token_id.is_some());
    assert!(mcp.iter().any(|entry| {
        entry
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("read-only")
    }));
}
