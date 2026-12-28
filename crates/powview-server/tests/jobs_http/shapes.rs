//! The shapes of the job routes: auth, order, and the keys of a job.

use super::*;

#[tokio::test]
async fn jobs_routes_enforce_auth_and_order() {
    let dir = TestDir::new("jobs-auth");
    let (state, file, token) = state_auth(&dir, true).await;
    let token = token.expect("token");
    let key = local_key(&file);
    let unknown = "11111111-1111-4111-8111-111111111111";

    let (status, _headers, body) = send(&state, Method::GET, "/api/jobs", &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        error_message(&body),
        "Sign in, or send the local key, to see jobs."
    );
    assert_eq!(error_code(&body), "unauthenticated");

    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/jobs",
        &[("authorization", &bearer(&token))],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        error_message(&body),
        "Jobs are for signed-in users only. API tokens cannot see them."
    );

    let (status, headers, body) = send(
        &state,
        Method::GET,
        "/api/jobs",
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"{\"jobs\":[]}");
    assert_eq!(
        header(&headers, header::CACHE_CONTROL).as_deref(),
        Some("no-store")
    );
    assert_eq!(
        header(&headers, header::CONTENT_TYPE).as_deref(),
        Some("application/json")
    );

    // A malformed id is a 404 before any credential is checked.
    let (status, _, body) = send(&state, Method::GET, "/api/jobs/nope", &[], None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error_message(&body), "Job not found.");

    // A path no route matches is the JSON 404 for an unknown endpoint.
    for path in [
        format!("/api/jobs/{unknown}/bogus"),
        format!("/api/jobs/{unknown}/download/x"),
    ] {
        let (status, _, body) = send(&state, Method::GET, &path, &[], None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(error_code(&body), "not_found", "{path}");
    }

    // A percent-escape that is not valid is left as typed, so it is no job id.
    let (status, _, body) = send(&state, Method::GET, "/api/jobs/%zz", &[], None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error_message(&body), "Job not found.");

    // A valid id: auth is required before existence.
    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!("/api/jobs/{unknown}"),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        error_message(&body),
        "Sign in, or send the local key, to see jobs."
    );

    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!("/api/jobs/{unknown}"),
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error_message(&body), "Job not found.");

    // Download and manage name their own actions.
    for (method, path, message) in [
        (
            Method::GET,
            format!("/api/jobs/{unknown}/download"),
            "Sign in, or send the local key, to download a backup.",
        ),
        (
            Method::DELETE,
            format!("/api/jobs/{unknown}"),
            "Sign in, or send the local key, to manage jobs.",
        ),
        (
            Method::POST,
            format!("/api/jobs/{unknown}/cancel"),
            "Sign in, or send the local key, to manage jobs.",
        ),
    ] {
        let (status, _, body) = send(&state, method, &path, &[], None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        assert_eq!(error_message(&body), message, "{path}");
    }

    // Method refusals keep the Allow header and body text.
    for (method, path, allow) in [
        (Method::POST, "/api/jobs".to_owned(), "GET,HEAD"),
        (
            Method::POST,
            format!("/api/jobs/{unknown}"),
            "GET,HEAD,DELETE",
        ),
        (
            Method::PUT,
            format!("/api/jobs/{unknown}"),
            "GET,HEAD,DELETE",
        ),
        (Method::GET, format!("/api/jobs/{unknown}/cancel"), "POST"),
        (
            Method::POST,
            format!("/api/jobs/{unknown}/download"),
            "GET,HEAD",
        ),
    ] {
        let (status, headers, body) = send(&state, method, &path, &[], None).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{path}");
        assert_eq!(
            header(&headers, header::ALLOW).as_deref(),
            Some(allow),
            "{path}"
        );
        assert_eq!(error_code(&body), "method_not_allowed", "{path}");
        assert_eq!(
            error_message(&body),
            "Use one of the methods listed in Allow for this endpoint.",
            "{path}"
        );
    }

    // Auth first, then the mutation guard: a foreign Origin is a 403, and a
    // session-cookie mutation without JSON is a 400.
    let (status, _, body) = send(
        &state,
        Method::DELETE,
        &format!("/api/jobs/{unknown}"),
        &[
            ("x-powview-local-key", &key),
            ("origin", "https://evil.example"),
        ],
        Some(b"{}".to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(error_code(&body), "cross_origin");

    let cookie = support::login(&state, "admin", PASSWORD).await;
    let (status, _, body) = send(
        &state,
        Method::DELETE,
        &format!("/api/jobs/{unknown}"),
        &[("cookie", &cookie), ("content-type", "text/plain")],
        Some(b"{}".to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error_code(&body), "content_type");

    // Restore checks the origin on every request, before the query string is
    // parsed.
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/import/restore",
        &[
            ("cookie", &cookie),
            ("origin", "https://evil.example"),
            ("content-type", "application/sql"),
        ],
        Some(b"SELECT 1;\n".to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(error_code(&body), "cross_origin");

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/import/restore",
        &[("cookie", &cookie)],
        Some(b"SELECT 1;\n".to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(error_message(&body).contains("missing field `connection`"));
}

#[tokio::test]
async fn a_job_loaded_from_disk_has_the_same_keys() {
    let dir = TestDir::new("loaded-job");
    let id = "11111111-1111-4111-8111-111111111111";
    let job_dir = dir.path().join("jobs").join(id);
    std::fs::create_dir_all(&job_dir).expect("job dir");
    // Within the default retention window: an older finished job is removed
    // by the cleanup that runs right after loading.
    let now = chrono::Utc::now();
    let stamp = |offset: chrono::Duration| {
        (now + offset).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    };
    let meta = json!({
        "id": id,
        "kind": "export",
        "status": "done",
        "connectionId": "c1",
        "connectionName": "Demo",
        "database": "shop",
        "format": "sql",
        "content": "all",
        "createdAt": stamp(-chrono::Duration::hours(2)),
        "filename": "shop.sql",
        "startedAt": stamp(-chrono::Duration::hours(2)),
        "bytes": 10,
        "exitCode": 0,
        "finishedAt": stamp(-chrono::Duration::hours(1)),
    });
    std::fs::write(
        job_dir.join("meta.json"),
        serde_json::to_vec_pretty(&meta).expect("meta serializes"),
    )
    .expect("meta writes");
    let (state, file, _) = state_auth(&dir, false).await;
    let key = local_key(&file);

    let (status, _, answer) = send(
        &state,
        Method::GET,
        &format!("/api/jobs/{id}"),
        &[("x-powview-local-key", key.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_keys(
        &json_body(&answer)["job"],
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
            "startedAt",
            "finishedAt",
            "bytes",
            "exitCode",
            "filename",
        ],
    );

    let (status, _, answer) = send(
        &state,
        Method::GET,
        "/api/jobs",
        &[("x-powview-local-key", key.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let list = json_body(&answer);
    assert_keys(
        &list["jobs"][0],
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
            "startedAt",
            "finishedAt",
            "bytes",
            "exitCode",
            "filename",
        ],
    );
}
