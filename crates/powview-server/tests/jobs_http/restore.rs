//! The restore upload job: uploads, chunked bodies, limits and disconnects.

use super::*;

#[tokio::test]
async fn restore_upload_runs_the_job_and_reports_upload_errors() {
    let Some(url) = support::test_database_url() else {
        return;
    };
    let dir = TestDir::new("restore-job");
    let psql = write_script(
        dir.path(),
        "psql",
        "echo 'psql fake restore ok' >&2\nexit 0",
    );
    let tools = psql.parent().expect("tools dir").to_owned();
    write_connections(&dir, &[connection("c2", "Read only", true)]);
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

    let upload = b"SELECT 1;\n";
    let (status, headers, answer) = send(
        &state,
        Method::POST,
        &format!(
            "/api/import/restore?connection={live}&database={database}&format=sql&atomic=1&clean=0"
        ),
        &[("x-powview-local-key", key.as_str())],
        Some(upload.to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        header(&headers, header::CACHE_CONTROL).as_deref(),
        Some("no-store")
    );
    let created = json_body(&answer);
    let id = created["job"]["id"].as_str().expect("id").to_owned();
    assert_eq!(created["job"]["kind"], "restore");
    assert_eq!(created["job"]["status"], "running");
    assert_eq!(created["job"]["atomic"], true);
    assert_eq!(created["job"]["clean"], false);
    assert_eq!(created["job"]["bytes"], upload.len());
    let job = wait_for(
        &state,
        &id,
        |job| job.status == JobStatus::Done,
        Duration::from_secs(10),
    )
    .await;
    assert_eq!(job.errors, Some(0));
    assert_eq!(job.exit_code, Some(0));
    assert_eq!(job.log.as_deref(), Some("psql fake restore ok"));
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
    assert_keys(
        &full["job"],
        &[
            "id",
            "kind",
            "status",
            "connectionId",
            "connectionName",
            "database",
            "format",
            "atomic",
            "clean",
            "createdAt",
            "bytes",
            "startedAt",
            "errors",
            "exitCode",
            "finishedAt",
            "log",
        ],
    );

    // A restore job is not downloadable.
    let (status, _, answer) = send(
        &state,
        Method::GET,
        &format!("/api/jobs/{id}/download"),
        &[("x-powview-local-key", key.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error_code(&answer), "not_ready");

    // Parameters are checked before anything is created.
    let cases: Vec<(String, StatusCode, &str, &str)> = vec![
        (
            "/api/import/restore".to_owned(),
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "missing field `connection`",
        ),
        (
            format!("/api/import/restore?connection={live}&format=sql&atomic=1&clean=0"),
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "missing field `database`",
        ),
        (
            format!(
                "/api/import/restore?connection={live}&database={database}&format=zip&atomic=1&clean=0"
            ),
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "unknown variant `zip`",
        ),
        (
            format!("/api/import/restore?connection={live}&database={database}&format=sql&clean=0"),
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "missing field `atomic`",
        ),
        (
            format!(
                "/api/import/restore?connection={live}&database={database}&format=sql&atomic=1&clean=1"
            ),
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "`clean` only applies to pg_dump custom files.",
        ),
        (
            format!(
                "/api/import/restore?connection=nope&database={database}&format=sql&atomic=1&clean=0"
            ),
            StatusCode::NOT_FOUND,
            "not_found",
            "Connection not found. It may have been deleted.",
        ),
        (
            format!(
                "/api/import/restore?connection=c2&database={database}&format=sql&atomic=1&clean=0"
            ),
            StatusCode::FORBIDDEN,
            "read_only",
            "This connection is read-only.",
        ),
    ];
    for (path, status, code, message) in cases {
        let (answer_status, _, answer) = send(
            &state,
            Method::POST,
            &path,
            &[("x-powview-local-key", key.as_str())],
            Some(upload.to_vec()),
        )
        .await;
        assert_eq!(answer_status, status, "{path}");
        assert_eq!(error_code(&answer), code, "{path}");
        assert!(
            error_message(&answer).contains(message),
            "{path}: {}",
            error_message(&answer)
        );
    }

    // No body at all, an empty chunked body, and a format mismatch.
    let (status, _, answer) = send(
        &state,
        Method::POST,
        &format!(
            "/api/import/restore?connection={live}&database={database}&format=sql&atomic=1&clean=0"
        ),
        &[("x-powview-local-key", key.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error_message(&answer), "The file is empty.");

    let (status, _, answer) = send(
        &state,
        Method::POST,
        &format!(
            "/api/import/restore?connection={live}&database={database}&format=sql&atomic=1&clean=0"
        ),
        &[
            ("x-powview-local-key", key.as_str()),
            ("transfer-encoding", "chunked"),
        ],
        Some(Vec::new()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error_message(&answer), "The file is empty.");

    let (status, _, answer) = send(
        &state,
        Method::POST,
        &format!(
            "/api/import/restore?connection={live}&database={database}&format=sql&atomic=1&clean=0"
        ),
        &[("x-powview-local-key", key.as_str())],
        Some(vec![0x1f, 0x8b, 0x08, 0x00, 0x00]),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error_message(&answer),
        "The file looks like Compressed SQL, not SQL."
    );

    // A plain file named sql-gz is the format mismatch, not a damaged gzip;
    // a gzip header with garbage after it is damaged.
    let (status, _, answer) = send(
        &state,
        Method::POST,
        &format!(
            "/api/import/restore?connection={live}&database={database}&format=sql-gz&atomic=1&clean=0"
        ),
        &[("x-powview-local-key", key.as_str())],
        Some(upload.to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error_message(&answer),
        "The file looks like SQL, not Compressed SQL."
    );
    let (status, _, answer) = send(
        &state,
        Method::POST,
        &format!(
            "/api/import/restore?connection={live}&database={database}&format=sql-gz&atomic=1&clean=0"
        ),
        &[("x-powview-local-key", key.as_str())],
        Some(vec![0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, b'g', b'a', b'r']),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error_message(&answer),
        "The compressed file is damaged or incomplete."
    );

    // A failed upload leaves its job behind with the reason.
    let failed = state.jobs().list();
    let mismatch = failed
        .iter()
        .find(|job| {
            job.database == database
                && job.message.as_deref() == Some("The file looks like Compressed SQL, not SQL.")
        })
        .expect("the mismatch job");
    assert_eq!(mismatch.status, JobStatus::Failed);
    assert_eq!(
        mismatch.kind,
        powview_core::transfer::jobs::JobKind::Restore
    );

    // The declared size is refused before the body is read: a 1 MB limit
    // refuses a declared length one byte over it.
    let mut limited = support::server_config(dir.path().to_owned());
    limited.restore_limit = powview_core::config::restore_limit(Some("1")).expect("one megabyte");
    let limited = ApiState::new(limited).await.expect("state builds");
    let oversized = vec![b'\n'; 1024 * 1024 + 1];
    let declared = oversized.len().to_string();
    let (status, _, answer) = send(
        &limited,
        Method::POST,
        &format!(
            "/api/import/restore?connection={live}&database={database}&format=sql&atomic=1&clean=0"
        ),
        &[
            ("x-powview-local-key", key.as_str()),
            ("content-length", declared.as_str()),
        ],
        Some(oversized),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(error_code(&answer), "too_large");
    assert_eq!(
        error_message(&answer),
        "The file is larger than 1 MB. Set POWVIEW_MAX_RESTORE_MB to allow more."
    );
}

/// A chunked upload that declares no length, with one byte per chunk.
#[tokio::test]
async fn a_chunked_upload_without_a_length_is_read_whatever_its_chunks() {
    let Some(url) = support::test_database_url() else {
        return;
    };
    let dir = TestDir::new("restore-chunked");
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

    let upload = b"SELECT 1;\n";
    let pieces = upload
        .iter()
        .map(|byte| Ok::<Bytes, std::io::Error>(Bytes::copy_from_slice(&[*byte])));
    let request = Request::builder()
        .method(Method::POST)
        .uri(format!(
            "/api/import/restore?connection={live}&database={database}&format=sql&atomic=1&clean=0"
        ))
        .header("host", "127.0.0.1:3333")
        .header("x-powview-local-key", key)
        .header("transfer-encoding", "chunked")
        .body(Body::from_stream(futures_util::stream::iter(pieces)))
        .expect("request builds");
    let response = build_router(state.clone())
        .oneshot(request)
        .await
        .expect("router is infallible");
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let answer = response
        .into_body()
        .collect()
        .await
        .expect("body reads")
        .to_bytes()
        .to_vec();
    let created = json_body(&answer);
    assert_eq!(created["job"]["bytes"], upload.len());
    let id = created["job"]["id"].as_str().expect("id").to_owned();
    let job = wait_for(
        &state,
        &id,
        |job| job.status == JobStatus::Done,
        Duration::from_secs(10),
    )
    .await;
    assert_eq!(job.bytes, Some(upload.len() as u64));
}

/// A chunked upload without a length that passes the limit while it is read.
#[tokio::test]
async fn a_chunked_upload_over_the_limit_is_refused_while_it_is_read() {
    let Some(url) = support::test_database_url() else {
        return;
    };
    let dir = TestDir::new("restore-chunked-large");
    let psql = write_script(dir.path(), "psql", "exit 0");
    let tools = psql.parent().expect("tools dir").to_owned();
    write_connections(&dir, &[]);
    let database = pg_target(&url).database;
    let live = save_live_connection(&dir, &url).await;
    let (file, _) = seed_auth(&dir, false).await;
    let key = local_key(&file);
    let mut config = support::server_config(dir.path().to_owned());
    config.restore_limit = powview_core::config::restore_limit(Some("1")).expect("one megabyte");
    config.pg_tools =
        powview_core::config::PgToolPaths::from_values(None, Some(tools.to_str().expect("utf8")));
    let limited = ApiState::new(config).await.expect("state builds");

    // Three pieces of 512 KB and no length: the limit is passed while the upload is read.
    let half = || Ok::<Bytes, std::io::Error>(Bytes::from(vec![b'x'; 512 * 1024]));
    let request = Request::builder()
        .method(Method::POST)
        .uri(format!(
            "/api/import/restore?connection={live}&database={database}&format=sql&atomic=1&clean=0"
        ))
        .header("host", "127.0.0.1:3333")
        .header("x-powview-local-key", key)
        .header("transfer-encoding", "chunked")
        .body(Body::from_stream(futures_util::stream::iter(vec![
            half(),
            half(),
            half(),
        ])))
        .expect("request builds");
    let response = build_router(limited.clone())
        .oneshot(request)
        .await
        .expect("router is infallible");
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let answer = response
        .into_body()
        .collect()
        .await
        .expect("body reads")
        .to_bytes()
        .to_vec();
    let message = "The file is larger than 1 MB. Set POWVIEW_MAX_RESTORE_MB to allow more.";
    assert_eq!(error_code(&answer), "too_large");
    assert_eq!(error_message(&answer), message);

    let failed = limited
        .jobs()
        .list()
        .into_iter()
        .find(|job| job.database == database)
        .expect("the refused upload");
    assert_eq!(failed.status, JobStatus::Failed);
    assert_eq!(failed.message.as_deref(), Some(message));
}

/// A body that fails on its first frame, like a client that went away.
struct FailingBody;

impl http_body::Body for FailingBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        _context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<Frame<Bytes>, std::io::Error>>> {
        std::task::Poll::Ready(Some(Err(std::io::Error::other("client went away"))))
    }
}

#[tokio::test]
async fn a_client_disconnect_marks_the_upload_cancelled() {
    let Some(url) = support::test_database_url() else {
        return;
    };
    let dir = TestDir::new("restore-disconnect");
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

    let request = Request::builder()
        .method(Method::POST)
        .uri(format!(
            "/api/import/restore?connection={live}&database={database}&format=sql&atomic=1&clean=0"
        ))
        .header("host", "127.0.0.1:3333")
        .header("x-powview-local-key", key)
        .header("transfer-encoding", "chunked")
        .body(Body::new(FailingBody))
        .expect("request builds");
    let response = build_router(state.clone())
        .oneshot(request)
        .await
        .expect("router is infallible");
    let status = response.status();
    let answer = response
        .into_body()
        .collect()
        .await
        .expect("body reads")
        .to_bytes()
        .to_vec();
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error_code(&answer), "aborted");
    assert_eq!(error_message(&answer), "The upload was cancelled.");

    let jobs = state.jobs().list();
    let failed = jobs
        .iter()
        .find(|job| job.database == database)
        .expect("the failed upload");
    assert_eq!(failed.status, JobStatus::Failed);
    assert_eq!(failed.message.as_deref(), Some("The upload was cancelled."));
}

#[tokio::test]
async fn a_removed_job_upload_answers_with_an_error_and_never_a_null_job() {
    let Some(url) = support::test_database_url() else {
        return;
    };
    use futures_util::StreamExt;

    let dir = TestDir::new("restore-removed");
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

    // The first chunk arrives at once; the rest of the upload waits for the test.
    let (end, ended) = tokio::sync::oneshot::channel::<()>();
    let chunks = futures_util::stream::once(async {
        Ok::<Bytes, std::io::Error>(Bytes::from_static(b"SELECT 1;\n"))
    })
    .chain(futures_util::stream::once(async move {
        ended.await.expect("the test ends the upload");
        Ok::<Bytes, std::io::Error>(Bytes::new())
    }));
    let request = Request::builder()
        .method(Method::POST)
        .uri(format!(
            "/api/import/restore?connection={live}&database={database}&format=sql&atomic=1&clean=0"
        ))
        .header("host", "127.0.0.1:3333")
        .header("x-powview-local-key", key)
        .header("transfer-encoding", "chunked")
        .body(Body::from_stream(chunks))
        .expect("request builds");
    let router = build_router(state.clone());
    let upload = tokio::spawn(async move { router.oneshot(request).await });

    let started = std::time::Instant::now();
    let id = loop {
        if let Some(job) = state
            .jobs()
            .list()
            .into_iter()
            .find(|job| job.database == database)
        {
            break job.id;
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the upload did not start a job"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    state
        .jobs()
        .cancel(&id)
        .await
        .expect("the cancel is saved")
        .expect("the job exists");
    assert_eq!(
        state
            .jobs()
            .dismiss(&id)
            .await
            .expect("the removal is saved"),
        powview_core::transfer::jobs::DismissOutcome::Removed,
        "a cancelled job can be removed"
    );
    assert!(state.jobs().get(&id).is_none());
    // The cancel stops the upload, so the send may find the upload already gone.
    let _ = end.send(());

    let response = upload
        .await
        .expect("the upload task ends")
        .expect("the router is infallible");
    let status = response.status();
    let answer = response
        .into_body()
        .collect()
        .await
        .expect("body reads")
        .to_bytes()
        .to_vec();
    // The cancel reaches the upload before its end, so the answer is the upload's error. A
    // removed record is never answered as a job that is null.
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error_code(&answer), "aborted");
    assert!(state.jobs().get(&id).is_none());
    wait_until_settled(&state, Duration::from_secs(10)).await;
}
