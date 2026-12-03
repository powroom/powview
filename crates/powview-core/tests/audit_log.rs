//! Audit log integration tests: append, read, truncation, rotation and modes.
//!
//! `POWVIEW_DATA_DIR` is process-global, so all assertions live in one test
//! function. The directory is a fresh temporary directory.

use std::path::PathBuf;

use powview_core::audit::{
    AuditAccess, AuditEntry, AuditSource, RowCount, append_audit, read_audit,
};

fn entry(at: &str, sql: &str) -> AuditEntry {
    AuditEntry {
        at: at.to_owned(),
        source: AuditSource::Mcp,
        actor: "ci token".to_owned(),
        token_id: Some("tok12345".to_owned()),
        connection_id: "conn-1".to_owned(),
        connection_name: "shop".to_owned(),
        database: "shop".to_owned(),
        access: AuditAccess::Read,
        sql: sql.to_owned(),
        ok: true,
        error: None,
        row_count: RowCount::Value(1),
        duration_ms: 12.5,
    }
}

struct Restore(Option<String>);

impl Drop for Restore {
    fn drop(&mut self) {
        // SAFETY: this test binary touches POWVIEW_DATA_DIR only here.
        unsafe {
            match &self.0 {
                Some(value) => std::env::set_var("POWVIEW_DATA_DIR", value),
                None => std::env::remove_var("POWVIEW_DATA_DIR"),
            }
        }
    }
}

fn scratch() -> PathBuf {
    let directory = std::env::temp_dir().join(format!(
        "powview-audit-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&directory);
    directory
}

#[tokio::test]
async fn audit_append_read_rotate_and_permissions() {
    let directory = scratch();
    let restore = Restore(std::env::var("POWVIEW_DATA_DIR").ok());
    // SAFETY: this test binary has one test; see `Restore`.
    unsafe {
        std::env::set_var("POWVIEW_DATA_DIR", &directory);
    }

    // Missing files are an empty log.
    assert!(read_audit(10).await.expect("empty log").is_empty());

    append_audit(&entry("2026-12-02T00:00:00.000Z", "SELECT 1")).await;
    append_audit(&entry("2026-12-02T00:00:01.000Z", "SELECT 2")).await;
    append_audit(&entry("2026-12-02T00:00:02.000Z", "SELECT 3")).await;

    let newest = read_audit(10).await.expect("reads");
    assert_eq!(newest.len(), 3);
    assert_eq!(newest[0].at, "2026-12-02T00:00:02.000Z");
    assert_eq!(newest[1].at, "2026-12-02T00:00:01.000Z");
    assert_eq!(newest[2].at, "2026-12-02T00:00:00.000Z");
    assert_eq!(newest[0].row_count, RowCount::Value(1));
    assert_eq!(newest[0].token_id.as_deref(), Some("tok12345"));

    let limited = read_audit(2).await.expect("reads with limit");
    assert_eq!(limited.len(), 2);
    assert_eq!(limited[0].at, "2026-12-02T00:00:02.000Z");
    assert!(read_audit(0).await.expect("zero limit").is_empty());

    // SQL is truncated to 5000 JavaScript string units.
    let long_sql = "x".repeat(6000);
    append_audit(&entry("2026-12-02T00:00:03.000Z", &long_sql)).await;
    let newest = read_audit(1).await.expect("reads truncated entry");
    assert_eq!(newest[0].sql.len(), 5000);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file = directory.join("audit.jsonl");
        let mode = std::fs::metadata(&file).expect("stat").permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "audit file is owner-only");
        let mode = std::fs::metadata(&directory)
            .expect("stat dir")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700, "data dir is owner-only");
    }

    // A full current file rotates before the next append.
    let current = directory.join("audit.jsonl");
    let rotated = directory.join("audit.1.jsonl");
    let full = vec![b'x'; 5 * 1024 * 1024 + 1];
    std::fs::write(&current, &full).expect("fills the log");
    append_audit(&entry("2026-12-02T00:00:04.000Z", "SELECT 4")).await;
    assert!(rotated.exists(), "rotated file exists");
    assert_eq!(
        std::fs::metadata(&rotated).expect("stat rotated").len(),
        full.len() as u64
    );
    let lines = std::fs::read_to_string(&current).expect("current log");
    assert_eq!(lines.lines().count(), 1, "{lines}");
    // The invalid rotated line is skipped; the new entry is still listed.
    let newest = read_audit(10).await.expect("reads after rotation");
    assert_eq!(newest.len(), 1);
    assert_eq!(newest[0].at, "2026-12-02T00:00:04.000Z");

    // Concurrent appends are serialized, and a torn/hand-edited line is skipped.
    let mut tasks = Vec::new();
    for index in 0..20 {
        let entry = entry(
            &format!("2026-12-02T00:01:{index:02}.000Z"),
            &format!("SELECT {index}"),
        );
        tasks.push(tokio::spawn(async move {
            append_audit(&entry).await;
        }));
    }
    for task in tasks {
        task.await.expect("append task");
    }
    let current_text = std::fs::read_to_string(&current).expect("current log");
    assert_eq!(current_text.lines().count(), 21);
    std::fs::write(
        &current,
        format!("{current_text}not json\n{{\"broken\": true}}\n"),
    )
    .expect("appends invalid lines");
    // Invalid UTF-8 is decoded lossily and then skipped, like Bun's text().
    let mut bytes = std::fs::read(&current).expect("reads current log");
    bytes.extend_from_slice(&[0xff, 0xfe, b'\n']);
    std::fs::write(&current, bytes).expect("appends invalid UTF-8");
    let newest = read_audit(100).await.expect("reads with invalid lines");
    assert_eq!(newest.len(), 21);

    // A missing current file is empty; only a missing file is tolerated.
    std::fs::remove_file(&current).expect("removes current");
    std::fs::remove_file(&rotated).expect("removes rotated");
    assert!(read_audit(10).await.expect("missing log").is_empty());

    drop(restore);
    std::fs::remove_dir_all(&directory).expect("cleanup");
}
