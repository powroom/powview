//! The database export job: body rules, downloads, dismissal, cancel and stop.

use std::path::Path;

use super::*;

#[tokio::test]
async fn export_body_validation_rules() {
    let dir = TestDir::new("export-body");
    write_connections(&dir, &[connection("c1", "Demo", false)]);
    let (state, file, _) = state_auth(&dir, false).await;
    let key = local_key(&file);
    let headers = [
        ("x-powview-local-key", key.as_str()),
        ("content-type", "application/json"),
    ];
    let long_database = format!(
        r#"{{"connection":"c1","database":"{}","content":"all","format":"sql"}}"#,
        "d".repeat(256)
    );
    // The wire-shape messages are serde's, so these check the fragment that
    // names the problem; the value rules check the whole message.
    let cases: Vec<(&str, &str, &str)> = vec![
        // An empty body is an empty object.
        ("", "missing field `connection`", "invalid_request"),
        ("null", "invalid type: null", "invalid_request"),
        ("[]", "expected a JSON object", "invalid_request"),
        (
            r#"{"connection":"","database":"","content":"all","format":"sql"}"#,
            "`connection` must not be empty.",
            "invalid_request",
        ),
        (
            r#"{"connection":"c1","database":"shop","content":"x","format":"sql"}"#,
            "unknown variant `x`",
            "invalid_request",
        ),
        (
            r#"{"connection":"c1","database":"shop","content":"all","format":"x"}"#,
            "unknown variant `x`",
            "invalid_request",
        ),
        (
            r#"{"connection":"c1","database":"shop","content":"all","format":"sql","schemas":"x"}"#,
            "invalid type: string",
            "invalid_request",
        ),
        (
            r#"{"connection":"c1","database":"shop","content":"all","format":"sql","schemas":[1]}"#,
            "invalid type: integer `1`",
            "invalid_request",
        ),
        (
            r#"{"connection":"c1","database":"shop","content":"all","format":"sql","tables":[{"schema":"s"}]}"#,
            "missing field `name`",
            "invalid_request",
        ),
        (
            r#"{"connection":"c1","database":"shop","content":"all","format":"sql","schemas":["s"],"tables":[{"schema":"s","name":"t"}]}"#,
            "Choose schemas or tables, not both.",
            "invalid_request",
        ),
        (
            &long_database,
            "`database` must be at most 63 bytes.",
            "invalid_request",
        ),
    ];
    for (body, message, code) in cases {
        let (status, _, answer) = send(
            &state,
            Method::POST,
            "/api/export/database",
            &headers,
            Some(body.as_bytes().to_vec()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            error_message(&answer).contains(message),
            "{body}: {}",
            error_message(&answer)
        );
        assert_eq!(error_code(&answer), code, "{body}");
    }

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/export/database",
        &headers,
        Some(b"{".to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error_code(&body), "invalid_json");

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/export/database",
        &headers,
        Some(br#"{"connection":"nope","database":"shop","content":"all","format":"sql"}"#.to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        error_message(&body),
        "Connection not found. It may have been deleted."
    );

    // Without a credential the answer names the action, and the body is not looked at.
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/export/database",
        &[("content-type", "application/json")],
        Some(b"{}".to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        error_message(&body),
        "Sign in, or send the local key, to export a database."
    );
}

#[tokio::test]
async fn export_job_download_ranges_and_dismiss() {
    let dir = TestDir::new("export-job");
    let body = b"FAKE-DUMP-BODY-0123456789-abcdefghij";
    let pg_dump = write_script(
        dir.path(),
        "pg_dump",
        "printf 'FAKE-DUMP-BODY-0123456789-abcdefghij'\necho 'fake pg_dump stderr' >&2\nexit 0",
    );
    write_connections(&dir, &[connection("c1", "Demo", false)]);
    let (state, file, _) = state_with_auth(&dir, false, |config| {
        config.pg_tools = powview_core::config::PgToolPaths::from_values(
            Some(pg_dump.to_str().expect("utf8")),
            None,
        );
    })
    .await;
    let key = local_key(&file);

    let (status, headers, answer) = send(
        &state,
        Method::POST,
        "/api/export/database",
        &[
            ("x-powview-local-key", key.as_str()),
            ("content-type", "application/json"),
        ],
        Some(br#"{"connection":"c1","database":"shop","content":"all","format":"sql"}"#.to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        header(&headers, header::CACHE_CONTROL).as_deref(),
        Some("no-store")
    );
    let created = json_body(&answer);
    let summary = job_summary(&created);
    let id = summary["id"].as_str().expect("id").to_owned();
    assert_keys(
        summary,
        &[
            "id",
            "kind",
            "status",
            "connectionId",
            "connectionName",
            "database",
            "format",
            "content",
            "createdAt",
            "filename",
            "startedAt",
        ],
    );
    assert_eq!(summary["kind"], "export");
    assert_eq!(summary["status"], "running");
    assert_eq!(summary["content"], "all");
    assert!(
        summary["filename"]
            .as_str()
            .expect("filename")
            .starts_with("shop-")
    );
    assert!(
        summary["filename"]
            .as_str()
            .expect("filename")
            .ends_with(".sql")
    );

    let job = wait_for(
        &state,
        &id,
        |job| job.status == JobStatus::Done,
        Duration::from_secs(10),
    )
    .await;
    assert_eq!(job.bytes, Some(body.len() as u64));
    assert_eq!(job.exit_code, Some(0));
    assert_eq!(job.log.as_deref(), Some("fake pg_dump stderr"));

    let (status, _, answer) = send(
        &state,
        Method::GET,
        &format!("/api/jobs/{id}"),
        &[("x-powview-local-key", key.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let full = json_body(&answer);
    let full_job = job_summary(&full);
    assert_keys(
        full_job,
        &[
            "id",
            "kind",
            "status",
            "connectionId",
            "connectionName",
            "database",
            "format",
            "content",
            "createdAt",
            "filename",
            "startedAt",
            "bytes",
            "exitCode",
            "finishedAt",
            "log",
        ],
    );

    let (status, headers, answer) = send(
        &state,
        Method::GET,
        &format!("/api/jobs/{id}/download"),
        &[("x-powview-local-key", key.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer, body, "the full download");
    assert_eq!(
        header(&headers, header::CONTENT_TYPE).as_deref(),
        Some("application/octet-stream")
    );
    assert_eq!(
        header(&headers, header::CONTENT_DISPOSITION),
        Some(format!(
            "attachment; filename=\"{name}\"; filename*=UTF-8''{name}",
            name = full_job["filename"].as_str().expect("filename")
        ))
    );
    assert_eq!(
        header(&headers, header::CACHE_CONTROL).as_deref(),
        Some("no-store")
    );
    assert_eq!(
        header(&headers, header::ACCEPT_RANGES).as_deref(),
        Some("bytes")
    );
    let expected_length = body.len().to_string();
    assert_eq!(
        header(&headers, header::CONTENT_LENGTH).as_deref(),
        Some(expected_length.as_str())
    );
    assert_eq!(
        header(
            &headers,
            axum::http::HeaderName::from_static("x-content-type-options")
        )
        .as_deref(),
        Some("nosniff")
    );

    for (range, start, end) in [
        ("bytes=0-9", 0_usize, 9_usize),
        ("bytes=10-", 10, body.len() - 1),
        ("bytes=-5", body.len() - 5, body.len() - 1),
        ("bytes=0-999", 0, body.len() - 1),
    ] {
        let (status, headers, answer) = send(
            &state,
            Method::GET,
            &format!("/api/jobs/{id}/download"),
            &[("x-powview-local-key", key.as_str()), ("range", range)],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT, "{range}");
        assert_eq!(
            answer,
            &body[start..=end],
            "{range}: {:?}",
            String::from_utf8_lossy(&answer)
        );
        assert_eq!(
            header(&headers, header::CONTENT_RANGE),
            Some(format!("bytes {start}-{end}/{}", body.len())),
            "{range}"
        );
        assert_eq!(
            header(&headers, header::CONTENT_LENGTH),
            Some((end - start + 1).to_string()),
            "{range}"
        );
    }

    for range in ["bytes=999-", "bytes=0-1,3-4", "bytes=-0", "items=0-1"] {
        let (status, headers, answer) = send(
            &state,
            Method::GET,
            &format!("/api/jobs/{id}/download"),
            &[("x-powview-local-key", key.as_str()), ("range", range)],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE, "{range}");
        assert_eq!(
            header(&headers, header::CONTENT_RANGE),
            Some(format!("bytes */{}", body.len())),
            "{range}"
        );
        if range == "bytes=0-1,3-4" {
            // A set of ranges is refused with the text that tower-http writes. The file's
            // bytes are never sent.
            assert_eq!(answer, b"Cannot serve multipart range requests", "{range}");
        } else {
            assert!(answer.is_empty(), "{range}");
        }
        // The download handler sets the type on every answer of the file route, the 416 too.
        assert_eq!(
            header(&headers, header::CONTENT_TYPE).as_deref(),
            Some("application/octet-stream"),
            "{range}"
        );
    }

    // A finished job can be removed; the second look is a 404.
    let (status, _, answer) = send(
        &state,
        Method::DELETE,
        &format!("/api/jobs/{id}"),
        &[
            ("x-powview-local-key", key.as_str()),
            ("content-type", "application/json"),
        ],
        Some(b"{}".to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(answer.is_empty());
    let (status, _, _) = send(
        &state,
        Method::GET,
        &format!("/api/jobs/{id}"),
        &[("x-powview-local-key", key.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// Waits until `pg_dump` runs. The status is `running` a moment before that. The file `part` of the
/// job is made only after the program has started.
async fn wait_for_the_dump(part: &Path) {
    support::wait_until("pg_dump runs", async || part.exists()).await;
}

#[tokio::test]
async fn a_running_job_cannot_be_dismissed_and_cancel_stops_it() {
    let dir = TestDir::new("cancel-job");
    let pg_dump = write_script(dir.path(), "pg_dump", "exec sleep 30");
    write_connections(&dir, &[connection("c1", "Demo", false)]);
    let (state, file, _) = state_auth(&dir, false).await;
    let key = local_key(&file);
    let cookie = support::login(&state, "admin", PASSWORD).await;

    let created = state
        .jobs()
        .create_export(powview_core::transfer::jobs::ExportJobInput {
            connection: connection("c1", "Demo", false),
            request: powview_core::transfer::dump::DatabaseExportRequest {
                connection: "c1".to_owned(),
                database: "shop".to_owned(),
                content: powview_core::transfer::dump::ExportContent::All,
                format: powview_core::transfer::format::BackupFormat::Sql,
                schemas: Vec::new(),
                tables: Vec::new(),
            },
            pg_dump: pg_dump.clone(),
        })
        .await
        .expect("job creates");
    let id = created.id.clone();
    wait_for_the_dump(&dir.path().join("jobs").join(&id).join("export.part")).await;

    let (status, _, answer) = send(
        &state,
        Method::DELETE,
        &format!("/api/jobs/{id}"),
        &[("x-powview-local-key", key.as_str())],
        Some(b"{}".to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error_code(&answer), "not_finished");
    assert_eq!(
        error_message(&answer),
        "Only a finished job can be removed."
    );

    let (status, headers, answer) = send(
        &state,
        Method::POST,
        &format!("/api/jobs/{id}/cancel"),
        &[("cookie", &cookie), ("content-type", "application/json")],
        Some(b"{}".to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header(&headers, header::CACHE_CONTROL).as_deref(),
        Some("no-store")
    );
    let cancelled = json_body(&answer);
    assert_eq!(cancelled["job"]["status"], "cancelled");
    assert_eq!(cancelled["job"]["message"], "The backup was cancelled.");
    assert!(cancelled["job"].get("log").is_none());

    // The log is there once the run itself has ended, which is a moment after the answer.
    let job = wait_for(
        &state,
        &id,
        |job| job.log.is_some(),
        Duration::from_secs(10),
    )
    .await;
    assert_eq!(job.status, JobStatus::Cancelled);
    assert_eq!(job.message.as_deref(), Some("The backup was cancelled."));
    assert!(job.started_at.is_some());
    assert!(job.finished_at.is_some());
    assert_eq!(job.log.as_deref(), Some(""));

    let (status, _, _) = send(
        &state,
        Method::DELETE,
        &format!("/api/jobs/{id}"),
        &[("x-powview-local-key", key.as_str())],
        Some(b"{}".to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    state.jobs().stop().await;
}

#[tokio::test]
async fn stop_marks_a_running_job_interrupted_and_removes_its_files() {
    let dir = TestDir::new("stop-job");
    let pg_dump = write_script(dir.path(), "pg_dump", "exec sleep 30");
    write_connections(&dir, &[connection("c1", "Demo", false)]);
    let (state, file, _) = state_auth(&dir, false).await;
    let key = local_key(&file);

    let created = state
        .jobs()
        .create_export(powview_core::transfer::jobs::ExportJobInput {
            connection: connection("c1", "Demo", false),
            request: powview_core::transfer::dump::DatabaseExportRequest {
                connection: "c1".to_owned(),
                database: "shop".to_owned(),
                content: powview_core::transfer::dump::ExportContent::All,
                format: powview_core::transfer::format::BackupFormat::Sql,
                schemas: Vec::new(),
                tables: Vec::new(),
            },
            pg_dump: pg_dump.clone(),
        })
        .await
        .expect("job creates");
    let id = created.id.clone();
    let part = dir.path().join("jobs").join(&id).join("export.part");
    wait_for_the_dump(&part).await;

    state.jobs().stop().await;

    let (status, _, answer) = send(
        &state,
        Method::GET,
        &format!("/api/jobs/{id}"),
        &[("x-powview-local-key", key.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let job = json_body(&answer);
    assert_eq!(job["job"]["status"], "interrupted");
    assert_eq!(
        job["job"]["message"],
        "pow/view stopped before the job finished."
    );
    assert!(job["job"]["finishedAt"].is_string());
    assert!(!part.exists());
}
