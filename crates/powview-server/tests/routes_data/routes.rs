//! The route order and validation, the compression rules, and the refusals of the grid and the edits.

use super::*;

#[tokio::test(flavor = "multi_thread")]
async fn a_large_answer_is_compressed_for_a_client_that_takes_gzip() {
    let Some(data) = Data::new("gzip").await else {
        return;
    };
    let run = |sql: &str, coding: Option<&'static str>| {
        let body = data.request(json!({"sql": sql, "executionId": "gzip"}));
        let state = data.state.clone();
        async move {
            let mut headers = vec![("content-type", "application/json")];
            headers.extend(coding.map(|coding| ("accept-encoding", coding)));
            send(&state, Method::POST, "/api/query", &headers, Some(body)).await
        }
    };
    let large = "SELECT repeat('x', 2000) AS s";
    let plain = run(large, None).await;
    assert_eq!(plain.status, StatusCode::OK);
    let expected = without_durations(plain.json());

    for coding in ["gzip", "x-gzip", "gzip;q=0.001", "*", "br, gzip;q=0.5"] {
        let response = run(large, Some(coding)).await;
        let headers = &response.headers;
        assert_eq!(
            header(headers, header::CONTENT_ENCODING).as_deref(),
            Some("gzip"),
            "{coding}"
        );
        assert_eq!(
            header(headers, header::VARY).as_deref(),
            Some("accept-encoding")
        );
        assert_eq!(header(headers, header::CONTENT_LENGTH), None);
        let body = serde_json::from_slice(&gunzip(&response.body)).expect("gzip body is JSON");
        assert_eq!(without_durations(body), expected, "{coding}");
    }

    // Without gzip, or when the answer is small, it goes out as it is. A compressible answer
    // still varies by Accept-Encoding. `*;q=0` refuses identity too, so it is 406 (RFC 9110
    // 12.5.3).
    let mut uncompressed = vec![
        (plain, "none", true),
        (run("SELECT 1", Some("gzip")).await, "small", false),
    ];
    for coding in ["gzip;q=0", "gzip;q=0.000", "*;q=0", "br", "identity"] {
        let response = run(large, Some(coding)).await;
        assert_eq!(without_durations(response.json()), expected, "{coding}");
        uncompressed.push((response, coding, true));
    }
    for (response, coding, compressible) in uncompressed {
        let status = if coding == "*;q=0" {
            StatusCode::NOT_ACCEPTABLE
        } else {
            StatusCode::OK
        };
        assert_eq!(response.status, status, "{coding}");
        assert_eq!(
            header(&response.headers, header::CONTENT_ENCODING),
            None,
            "{coding}"
        );
        let vary = compressible.then_some("accept-encoding");
        assert_eq!(
            header(&response.headers, header::VARY).as_deref(),
            vary,
            "{coding}"
        );
    }
}

/// Drops the wall-clock fields that differ between two otherwise identical
/// runs, so response shapes can be compared.
fn without_durations(value: Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.into_iter().map(without_durations).collect()),
        Value::Object(mut object) => {
            object.remove("durationMs");
            Value::Object(
                object
                    .into_iter()
                    .map(|(key, value)| (key, without_durations(value)))
                    .collect(),
            )
        }
        other => other,
    }
}

#[tokio::test]
async fn data_route_order_and_validation() {
    let dir = TestDir::new("order");
    let mut config = support::server_config(dir.path().to_owned());
    config.auth_enabled = true;
    let state = ApiState::new(config).await.expect("state builds");

    // Unknown endpoint is a JSON 404 before any guard.
    let response = send(&state, Method::POST, "/api/nope", &[], None).await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    assert_eq!(response.json()["error"]["code"], "not_found");
    assert_eq!(response.json()["error"]["message"], "No such endpoint.");

    // A known endpoint with the wrong method is 405 before authentication.
    let response = send(&state, Method::GET, "/api/query", &[], None).await;
    assert_eq!(response.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        header(&response.headers, header::ALLOW).as_deref(),
        Some("POST")
    );
    assert_eq!(
        response.json(),
        json!({"error": {"code": "method_not_allowed",
            "message": "Use one of the methods listed in Allow for this endpoint."}})
    );

    // The mutation guard runs before authentication.
    let response = send(
        &state,
        Method::POST,
        "/api/query",
        &[
            ("origin", "https://evil.test"),
            ("content-type", "application/json"),
        ],
        Some(b"{}".to_vec()),
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    assert_eq!(response.json()["error"]["code"], "cross_origin");

    let response = send(
        &state,
        Method::POST,
        "/api/query",
        &[
            ("cookie", "powview_session=abc"),
            ("content-type", "text/plain"),
        ],
        Some(b"{}".to_vec()),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(response.json()["error"]["code"], "content_type");

    // Without credentials a private data route is 401.
    let response = send(
        &state,
        Method::POST,
        "/api/query",
        &[("content-type", "application/json")],
        Some(b"{}".to_vec()),
    )
    .await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    assert_eq!(response.json()["error"]["code"], "unauthenticated");

    // The CSV import route: a wrong method is 405, and without credentials it
    // is 401 with the sign-in text for the import.
    let response = send(&state, Method::GET, "/api/import/csv", &[], None).await;
    assert_eq!(response.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        header(&response.headers, header::ALLOW).as_deref(),
        Some("POST")
    );
    let response = send(
        &state,
        Method::POST,
        "/api/import/csv?connection=c&database=shop&schema=s&table=t&header=0&nullEmpty=0&delimiter=,&mapping=[]",
        &[("content-type", "text/csv")],
        Some(b"x\n".to_vec()),
    )
    .await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        response.json()["error"]["message"],
        "Sign in, or send the local key, to import CSV."
    );

    // With auth off, the JSON cap and schema messages apply.
    let dir = TestDir::new("validation");
    let mut config = support::server_config(dir.path().to_owned());
    config.auth_enabled = false;
    let state = ApiState::new(config).await.expect("state builds");

    let response = send(
        &state,
        Method::POST,
        "/api/query",
        &[("content-type", "application/json")],
        Some(b"{".to_vec()),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(response.json()["error"]["code"], "invalid_json");
    assert!(
        response.json()["error"]["message"]
            .as_str()
            .is_some_and(|message| message.starts_with("Failed to parse the request body as JSON")),
        "{}",
        response.text()
    );

    let response = send(
        &state,
        Method::POST,
        "/api/query",
        &[("content-type", "application/json")],
        Some(b"[]".to_vec()),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(response.json()["error"]["code"], "invalid_request");
    assert!(
        response.json()["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("expected a JSON object")),
        "{}",
        response.text()
    );

    let response = send(
        &state,
        Method::POST,
        "/api/query",
        &[("content-type", "application/json")],
        Some(b"{\"connectionId\":\"c\",\"database\":\"shop\"}".to_vec()),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(response.json()["error"]["code"], "invalid_request");
    assert!(
        response.json()["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("missing field `sql`")),
        "{}",
        response.text()
    );

    // Value rules run after the wire shape: maxRows is 1 to 50,000.
    let response = send(
        &state,
        Method::POST,
        "/api/query",
        &[("content-type", "application/json")],
        Some(
            json!({"connectionId": "c", "database": "shop", "sql": "SELECT 1",
                "executionId": "e", "maxRows": 0})
            .to_string()
            .into_bytes(),
        ),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        response.json(),
        json!({"error": {"code": "invalid_request",
            "message": "`maxRows` must be from 1 to 50000."}})
    );

    // The explain route: a missing `analyze` flag is a 400 that names it.
    let response = send(
        &state,
        Method::POST,
        "/api/explain",
        &[("content-type", "application/json")],
        Some(b"{\"connectionId\":\"c\",\"database\":\"shop\",\"sql\":\"SELECT 1\",\"executionId\":\"e\"}".to_vec()),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(response.json()["error"]["code"], "invalid_request");
    assert!(
        response.json()["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("missing field `analyze`")),
        "{}",
        response.text()
    );
    let response = send(&state, Method::GET, "/api/explain", &[], None).await;
    assert_eq!(response.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        header(&response.headers, header::ALLOW).as_deref(),
        Some("POST")
    );

    // The apply route: the wrong method, the missing fields and the insert
    // default marker, which must be `true`.
    let response = send(&state, Method::GET, "/api/apply", &[], None).await;
    assert_eq!(response.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        header(&response.headers, header::ALLOW).as_deref(),
        Some("POST")
    );
    let response = send(
        &state,
        Method::POST,
        "/api/apply",
        &[
            ("origin", "https://evil.test"),
            ("content-type", "application/json"),
        ],
        Some(b"{}".to_vec()),
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    assert_eq!(response.json()["error"]["code"], "cross_origin");
    let response = send(
        &state,
        Method::POST,
        "/api/apply",
        &[("content-type", "application/json")],
        Some(b"{\"connectionId\":\"c\",\"database\":\"shop\"}".to_vec()),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(response.json()["error"]["code"], "invalid_request");
    assert!(
        response.json()["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("missing field `schema`")),
        "{}",
        response.text()
    );
    let response = send(
        &state,
        Method::POST,
        "/api/apply",
        &[("content-type", "application/json")],
        Some(
            json!({"connectionId": "c", "database": "shop", "schema": "s", "table": "t",
                "updates": [], "inserts": [{"values": {"a": {"default": false}}}], "deletes": []})
            .to_string()
            .into_bytes(),
        ),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(response.json()["error"]["code"], "invalid_request");
    assert!(
        response.json()["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("Failed to deserialize the JSON body")),
        "{}",
        response.text()
    );

    let response = send(
        &state,
        Method::POST,
        "/api/grid",
        &[("content-type", "application/json")],
        Some(b"{}".to_vec()),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert!(
        response.json()["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("missing field `connectionId`")),
        "{}",
        response.text()
    );
    let response = send(&state, Method::GET, "/api/grid", &[], None).await;
    assert_eq!(response.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        header(&response.headers, header::ALLOW).as_deref(),
        Some("POST")
    );

    let oversized = vec![b' '; 1024 * 1024 + 1];
    let response = send(
        &state,
        Method::POST,
        "/api/query",
        &[("content-type", "application/json")],
        Some(oversized.clone()),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(response.json()["error"]["code"], "body_too_large");
    let response = send(
        &state,
        Method::POST,
        "/api/query",
        &[
            ("content-type", "application/json"),
            ("content-length", "1048577"),
        ],
        Some(oversized),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(response.json()["error"]["code"], "body_too_large");
}

/// The two answers that stay as they are for a client that takes gzip: one that is not text, and the
/// refusal of a wrong Host.
#[tokio::test]
async fn a_binary_answer_and_a_refused_host_are_not_compressed() {
    let dir = TestDir::new("compression");
    let state = support::state(&dir).await;
    let router = axum::Router::<ApiState>::new()
        .route(
            "/binary",
            axum::routing::get(|| async {
                (
                    [(header::CONTENT_TYPE, "application/octet-stream")],
                    "x".repeat(2000),
                )
            }),
        )
        .layer(powview_server::http::compression_layer())
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            powview_server::http::host_guard,
        ))
        .with_state(state);

    for (host, status) in [
        ("127.0.0.1:3333", StatusCode::OK),
        ("evil.test", StatusCode::FORBIDDEN),
    ] {
        let response = send_to_router(
            router.clone(),
            Method::GET,
            "/binary",
            &[("host", host), ("accept-encoding", "gzip")],
            None,
        )
        .await;
        assert_eq!(response.status, status, "{host}");
        assert_eq!(
            header(&response.headers, header::CONTENT_ENCODING),
            None,
            "{host}"
        );
        assert_eq!(header(&response.headers, header::VARY), None, "{host}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn grid_and_edit_refusals_have_their_status_and_code() {
    let Some(data) = Data::new("refusals").await else {
        return;
    };
    let schema = &data.schema;

    let response = data
        .post(
            "/api/grid",
            json!({"schema": schema, "table": "missing", "page": 1, "pageSize": 2,
                "sort": [], "filters": []}),
        )
        .await;
    assert_eq!(
        response.status,
        StatusCode::NOT_FOUND,
        "{}",
        response.text()
    );
    assert_eq!(response.json()["error"]["code"], "not_found");
    assert_eq!(
        response.json()["error"]["message"],
        format!("Relation {schema}.missing does not exist")
    );

    let response = data
        .post(
            "/api/grid",
            json!({"schema": schema, "table": "items", "page": 1, "pageSize": 2,
                "sort": [], "filters": [{"column": "nope", "op": "eq", "value": "x"}]}),
        )
        .await;
    assert_eq!(
        response.status,
        StatusCode::BAD_REQUEST,
        "{}",
        response.text()
    );
    assert_eq!(response.json()["error"]["code"], "invalid_request");

    // PostgreSQL refuses a condition that is not SQL.
    let response = data
        .post(
            "/api/grid",
            json!({"schema": schema, "table": "items", "page": 1, "pageSize": 2,
                "where": "this is not sql (((", "sort": [], "filters": []}),
        )
        .await;
    assert_eq!(
        response.status,
        StatusCode::BAD_REQUEST,
        "{}",
        response.text()
    );
    assert_eq!(response.json()["error"]["code"], "database_error");

    // A change on a read-only connection is refused before anything runs.
    let response = data
        .post(
            "/api/apply",
            json!({"connectionId": data.read_only, "schema": schema, "table": "items",
                "updates": [{"key": {"id": "1"}, "values": {"name": "changed"}}],
                "inserts": [], "deletes": []}),
        )
        .await;
    assert_eq!(
        response.status,
        StatusCode::FORBIDDEN,
        "{}",
        response.text()
    );
    assert_eq!(response.json()["error"]["code"], "read_only");
    let name = format!("SELECT name FROM {schema}.items WHERE id = 1");
    assert_eq!(data.value(&name).await, "alpha");
}
