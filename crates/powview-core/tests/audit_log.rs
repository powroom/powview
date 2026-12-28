//! Audit log integration tests: append, read, truncation, rotation and modes.
//!
//! The data directory is passed explicitly, so each test uses its own fresh
//! temporary directory.

mod common;

use std::path::PathBuf;

use common::folder::Folder;
use powview_core::auth::audit::{AuditAccess, AuditEntry, AuditLog, AuditSource};
use powview_core::time::Timestamp;

fn time(text: &str) -> Timestamp {
    text.parse().expect("a time in RFC 3339 form")
}

fn entry(at: &str, sql: &str) -> AuditEntry {
    AuditEntry {
        at: time(at),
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
        row_count: Some(1),
        duration_ms: 12,
    }
}

#[tokio::test]
async fn audit_append_read_rotate_and_permissions() {
    // The log creates its data folder itself, with owner-only permissions, so the folder is a
    // child of the scratch folder that does not exist yet.
    let folder = Folder::new("audit-append");
    let directory = folder.path().join("data");
    let log = AuditLog::new(directory.clone());

    // Missing files are an empty log.
    assert!(log.read(10).await.expect("empty log").is_empty());

    log.append(entry("2026-12-02T00:00:00.000Z", "SELECT 1"))
        .await;
    log.append(entry("2026-12-02T00:00:01.000Z", "SELECT 2"))
        .await;
    log.append(entry("2026-12-02T00:00:02.000Z", "SELECT 3"))
        .await;

    let newest = log.read(10).await.expect("reads");
    assert_eq!(newest.len(), 3);
    assert_eq!(newest[0].at, time("2026-12-02T00:00:02.000Z"));
    assert_eq!(newest[1].at, time("2026-12-02T00:00:01.000Z"));
    assert_eq!(newest[2].at, time("2026-12-02T00:00:00.000Z"));
    assert_eq!(newest[0].row_count, Some(1));
    assert_eq!(newest[0].token_id.as_deref(), Some("tok12345"));

    let limited = log.read(2).await.expect("reads with limit");
    assert_eq!(limited.len(), 2);
    assert_eq!(limited[0].at, time("2026-12-02T00:00:02.000Z"));
    assert!(log.read(0).await.expect("zero limit").is_empty());

    // SQL is truncated to 5000 characters.
    let long_sql = "x".repeat(6000);
    log.append(entry("2026-12-02T00:00:03.000Z", &long_sql))
        .await;
    let newest = log.read(1).await.expect("reads truncated entry");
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
    log.append(entry("2026-12-02T00:00:04.000Z", "SELECT 4"))
        .await;
    assert!(rotated.exists(), "rotated file exists");
    assert_eq!(
        std::fs::metadata(&rotated).expect("stat rotated").len(),
        full.len() as u64
    );
    let lines = std::fs::read_to_string(&current).expect("current log");
    assert_eq!(lines.lines().count(), 1, "{lines}");
    // The invalid rotated line is skipped; the new entry is still listed.
    let newest = log.read(10).await.expect("reads after rotation");
    assert_eq!(newest.len(), 1);
    assert_eq!(newest[0].at, time("2026-12-02T00:00:04.000Z"));

    // Concurrent appends are serialized, and a torn/hand-edited line is skipped.
    let mut tasks = Vec::new();
    for index in 0..20 {
        let entry = entry(
            &format!("2026-12-02T00:01:{index:02}.000Z"),
            &format!("SELECT {index}"),
        );
        let task_log = log.clone();
        tasks.push(tokio::spawn(async move {
            task_log.append(entry).await;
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
    // Invalid UTF-8 is not decoded: its line is skipped like the others.
    let mut bytes = std::fs::read(&current).expect("reads current log");
    bytes.extend_from_slice(&[0xff, 0xfe, b'\n']);
    std::fs::write(&current, bytes).expect("appends invalid UTF-8");
    let newest = log.read(100).await.expect("reads with invalid lines");
    assert_eq!(newest.len(), 21);

    // A missing current file is empty; only a missing file is tolerated.
    std::fs::remove_file(&current).expect("removes current");
    std::fs::remove_file(&rotated).expect("removes rotated");
    assert!(log.read(10).await.expect("missing log").is_empty());
}

#[tokio::test]
async fn fifty_appends_at_the_rotation_limit_lose_nothing() {
    let folder = Folder::new("audit-rotation");
    let directory: PathBuf = folder.path().to_path_buf();
    let log = AuditLog::new(directory.clone());

    // One valid entry that by itself fills the current file past the rotation limit.
    let full = entry("2026-12-02T00:00:00.000Z", &"f".repeat(5 * 1024 * 1024));
    let mut line = serde_json::to_string(&full).expect("serializes");
    line.push('\n');
    std::fs::write(directory.join("audit.jsonl"), &line).expect("fills the log");

    let mut tasks = Vec::new();
    for index in 0..50 {
        let task_log = log.clone();
        let sql = format!("SELECT {index}");
        tasks.push(tokio::spawn(async move {
            task_log
                .append(entry(&format!("2026-12-02T00:02:{index:02}.000Z"), &sql))
                .await;
        }));
    }
    for task in tasks {
        task.await.expect("append task");
    }

    assert!(
        directory.join("audit.1.jsonl").exists(),
        "the full file was rotated"
    );
    let entries = log.read(100).await.expect("reads");
    assert_eq!(entries.len(), 51, "50 new entries and the full one");
    for index in 0..50 {
        let sql = format!("SELECT {index}");
        assert!(
            entries.iter().any(|entry| entry.sql == sql),
            "{sql} is in the log"
        );
    }
    assert!(
        entries
            .iter()
            .any(|entry| entry.sql.len() == 5 * 1024 * 1024),
        "the rotated entry is still read"
    );
}

#[tokio::test]
async fn an_entry_after_a_cut_line_starts_on_its_own_line() {
    let folder = Folder::new("audit-cut-line");
    let directory: PathBuf = folder.path().to_path_buf();
    let log = AuditLog::new(directory.clone());
    log.append(entry("2026-12-02T00:00:00.000Z", "SELECT 1"))
        .await;

    // Half an entry without a line end, as a full disk or a power cut leaves it.
    let current = directory.join("audit.jsonl");
    let whole = std::fs::read_to_string(&current).expect("current log");
    std::fs::write(&current, format!("{whole}{}", &whole[..40])).expect("cuts a line");

    log.append(entry("2026-12-02T00:00:02.000Z", "SELECT 3"))
        .await;
    let entries = log.read(10).await.expect("reads");
    let statements: Vec<&str> = entries.iter().map(|entry| entry.sql.as_str()).collect();
    assert_eq!(statements, ["SELECT 3", "SELECT 1"]);
}
