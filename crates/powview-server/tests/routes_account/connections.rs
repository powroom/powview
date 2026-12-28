//! Saved connections: the list and get bytes, create, update, delete, validation, SSH secrets,
//! managed entries, the connected list, disconnect and touch.

use super::*;

#[tokio::test]
async fn connections_list_and_get_match_the_known_bytes() {
    let dir = TestDir::new("connections-list");
    write_connections(&dir, &connections_fixture());
    seed_admin(&dir).await;
    let state = state(&dir).await;

    let (status, _, _) = send(&state, Method::GET, "/api/connections", &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let cookie = login(&state, "admin", PASSWORD).await;
    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/connections",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text_body(&body), CONNECTIONS_LIST_BEFORE);

    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/connections/saved01",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text_body(&body), CONNECTION_SAVED_BEFORE);

    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/connections/missing1",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        json_body(&body),
        json!({
            "error": {
                "code": "not_found",
                "message": "Connection not found. It may have been deleted."
            }
        })
    );
}

#[tokio::test]
async fn connections_create_update_delete_and_validation() {
    let dir = TestDir::new("connections-crud");
    seed_admin(&dir).await;
    let state = state(&dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;
    let auth = [
        ("cookie", cookie.as_str()),
        ("content-type", "application/json"),
    ];

    let create = json!({
        "name": "  Scratch  ",
        "color": "blue",
        "host": "db.internal",
        "port": 5432,
        "database": " app ",
        "user": " ann ",
        "password": "hunter2",
        "ssl": "disable",
        "readOnly": false,
        "aiAccess": "write"
    })
    .to_string();
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/connections",
        &auth,
        Some(&create),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&body));
    let created = json_body(&body);
    assert_eq!(created["name"], "Scratch");
    assert_eq!(created["host"], "db.internal");
    // Names are kept as sent; only the label is trimmed.
    assert_eq!(created["database"], " app ");
    assert_eq!(created["user"], " ann ");
    assert_eq!(created["aiAccess"], "write");
    assert_eq!(created["production"], false);
    assert_eq!(created["managed"], false);
    assert_eq!(created["hasPassword"], true);
    assert!(created.get("password").is_none());
    let id = created["id"].as_str().expect("id").to_owned();
    let path = format!("/api/connections/{id}");

    // A missing update target is a 404; an empty name keeps the stored one.
    let update = json!({
        "name": "",
        "color": "emerald",
        "host": "db2.internal",
        "port": 5433,
        "database": "app2",
        "user": "ann2",
        "clearPassword": true,
        "ssl": "require",
        "readOnly": true
    })
    .to_string();
    let (status, _, body) = send(
        &state,
        Method::PUT,
        "/api/connections/missing1",
        &auth,
        Some(&update),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        json_body(&body)["error"]["message"],
        "Connection not found. It may have been deleted."
    );

    let (status, _, body) = send(&state, Method::PUT, &path, &auth, Some(&update)).await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&body));
    let updated = json_body(&body);
    assert_eq!(updated["name"], "Scratch");
    assert_eq!(updated["color"], "emerald");
    assert_eq!(updated["host"], "db2.internal");
    assert_eq!(updated["readOnly"], true);
    assert_eq!(updated["hasPassword"], false);
    assert_eq!(updated["aiAccess"], "write");
    assert_eq!(updated["production"], false);

    // Validation messages, first issue first.
    for (body, expected) in [
        (
            json!({ "name": "X", "color": "blue", "host": "  ", "port": 1, "database": "d", "user": "u", "ssl": "disable", "readOnly": false }).to_string(),
            "`host` must not contain spaces or control characters.",
        ),
        (
            json!({ "name": "X", "color": "blue", "host": "h", "port": 0, "database": "d", "user": "u", "ssl": "disable", "readOnly": false }).to_string(),
            "`port` must be from 1 to 65535.",
        ),
        (
            json!({ "name": "X", "color": "blue", "host": "h", "port": 1, "database": "d", "user": "u", "ssl": "disable", "readOnly": false, "ssh": { "host": "b", "user": "u", "auth": "key", "privateKey": "nope" } }).to_string(),
            "`ssh.privateKey` must be a whole private key: its BEGIN and matching END lines, such as -----BEGIN OPENSSH PRIVATE KEY----- and -----END OPENSSH PRIVATE KEY-----.",
        ),
    ] {
        let (status, _, response) = send(
            &state,
            Method::POST,
            "/api/connections",
            &auth,
            Some(&body),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(json_body(&response)["error"]["message"], expected);
    }

    let (status, _, body) = send(&state, Method::DELETE, &path, &auth, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text_body(&body), r#"{"ok":true}"#);
    let (status, _, _) = send(&state, Method::GET, &path, &[("cookie", &cookie)], None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Deleting a missing connection succeeds.
    let (status, _, _) = send(&state, Method::DELETE, &path, &auth, None).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn connections_merge_ssh_secrets() {
    let dir = TestDir::new("ssh");
    seed_admin(&dir).await;
    let state = state(&dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;
    let auth = [
        ("cookie", cookie.as_str()),
        ("content-type", "application/json"),
    ];

    let mut body = json!({
        "name": "Behind bastion",
        "color": "blue",
        "host": "db.internal",
        "port": 5432,
        "database": "app",
        "user": "app",
        "ssl": "disable",
        "readOnly": false,
        "ssh": {
            "host": "bastion.example.com",
            "port": 2222,
            "user": " deploy ",
            "auth": "password",
            "password": "ssh-pw-123456"
        }
    });
    let (status, _, response) = send(
        &state,
        Method::POST,
        "/api/connections",
        &auth,
        Some(&body.to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&response));
    let created = json_body(&response);
    let id = created["id"].as_str().expect("id").to_owned();
    assert_eq!(created["ssh"]["host"], "bastion.example.com");
    assert_eq!(created["ssh"]["auth"], "password");
    assert_eq!(created["ssh"]["hasPassword"], true);
    assert_eq!(created["ssh"]["hasKey"], false);
    let path = format!("/api/connections/{id}");

    // An empty password keeps the stored secret.
    body["ssh"]["password"] = json!("");
    let (status, _, response) =
        send(&state, Method::PUT, &path, &auth, Some(&body.to_string())).await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&response));
    assert_eq!(json_body(&response)["ssh"]["hasPassword"], true);

    // Omitting ssh keeps the tunnel; null removes it.
    body.as_object_mut().expect("object").remove("ssh");
    let (status, _, response) =
        send(&state, Method::PUT, &path, &auth, Some(&body.to_string())).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&response)["ssh"]["host"], "bastion.example.com");
    body["ssh"] = Value::Null;
    let (status, _, response) =
        send(&state, Method::PUT, &path, &auth, Some(&body.to_string())).await;
    assert_eq!(status, StatusCode::OK);
    assert!(json_body(&response).get("ssh").is_none());

    // A new connection needs its SSH password.
    let mut invalid = body.clone();
    invalid["name"] = json!("Missing secret");
    invalid["ssh"] = json!({
        "host": "bastion.example.com", "port": 22, "user": "deploy", "auth": "password"
    });
    let (status, _, response) = send(
        &state,
        Method::POST,
        "/api/connections",
        &auth,
        Some(&invalid.to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(&response)["error"],
        json!({ "code": "invalid_connection", "message": "Enter the SSH password." })
    );
    let (_, _, list) = send(
        &state,
        Method::GET,
        "/api/connections",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert!(
        json_body(&list)
            .as_array()
            .expect("list")
            .iter()
            .all(|connection| connection["name"] != "Missing secret")
    );

    // So does a connection test. The request is wrong, so the answer is not `ok: false`.
    let input = json!({
        "name": "Draft", "color": "blue", "host": "db.internal", "port": 5432,
        "database": "app", "user": "app", "ssl": "disable", "readOnly": false,
        "ssh": { "host": "bastion.example.com", "port": 22, "user": "deploy", "auth": "password" }
    });
    for (body, status, code) in [
        (
            json!({ "input": input }),
            StatusCode::BAD_REQUEST,
            "invalid_connection",
        ),
        (
            json!({ "id": "missing", "input": input }),
            StatusCode::NOT_FOUND,
            "not_found",
        ),
    ] {
        let (answered, _, response) = send(
            &state,
            Method::POST,
            "/api/connections/test",
            &auth,
            Some(&body.to_string()),
        )
        .await;
        assert_eq!(answered, status);
        assert_eq!(json_body(&response)["error"]["code"], code);
    }
}

#[tokio::test]
async fn managed_connections_are_read_only() {
    let dir = TestDir::new("managed");
    std::fs::write(
        dir.path().join("powview.yaml"),
        "connections:\n  - id: prod\n    url: postgres://app@db.invalid/app\n    read_only: true\n",
    )
    .expect("yaml writes");
    seed_admin(&dir).await;
    let state = state(&dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;
    let auth = [
        ("cookie", cookie.as_str()),
        ("content-type", "application/json"),
    ];

    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/connections/prod",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["managed"], true);

    let update = json!({
        "name": "Prod",
        "color": "blue",
        "host": "db.invalid",
        "port": 5432,
        "database": "app",
        "user": "app",
        "ssl": "disable",
        "readOnly": true
    })
    .to_string();
    let (status, _, body) = send(
        &state,
        Method::PUT,
        "/api/connections/prod",
        &auth,
        Some(&update),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(json_body(&body)["error"]["code"], "managed");
    assert_eq!(
        json_body(&body)["error"]["message"],
        "Managed by powview.yaml. Change the file and restart pow/view."
    );

    let (status, _, body) =
        send(&state, Method::DELETE, "/api/connections/prod", &auth, None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(json_body(&body)["error"]["code"], "managed");
}

#[tokio::test]
async fn connected_disconnect_and_touch() {
    let dir = TestDir::new("connected");
    write_connections(&dir, &connections_fixture());
    seed_admin(&dir).await;
    let state = state(&dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;
    let auth = [
        ("cookie", cookie.as_str()),
        ("content-type", "application/json"),
    ];

    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/connections/connected",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text_body(&body), "[]");

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/connections/saved01/touch",
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text_body(&body), r#"{"ok":true}"#);
    // Touching a missing connection is still ok.
    let (status, _, _) = send(
        &state,
        Method::POST,
        "/api/connections/missing1/touch",
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/connections/missing1/disconnect",
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        json_body(&body)["error"]["message"],
        "Connection not found. It may have been deleted."
    );
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/connections/saved01/disconnect",
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", text_body(&body));
    assert_eq!(text_body(&body), r#"{"ok":true}"#);
}

#[tokio::test]
async fn connection_routes_check_the_origin_before_the_method() {
    let dir = TestDir::new("connections-guard");
    seed_admin(&dir).await;
    let state = state(&dir).await;

    let (status, _, body) = send(
        &state,
        Method::PATCH,
        "/api/connections",
        &[("origin", "https://evil.test")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json_body(&body)["error"]["code"], "cross_origin");

    let (status, headers, _) = send(&state, Method::PATCH, "/api/connections", &[], None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        header(&headers, header::ALLOW).as_deref(),
        Some("GET,HEAD,POST")
    );

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/connections",
        &[
            ("origin", "https://evil.test"),
            ("content-type", "application/json"),
        ],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json_body(&body)["error"]["code"], "cross_origin");

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/connections/test",
        &[("content-type", "application/json")],
        Some("{}"),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(json_body(&body)["error"]["code"], "unauthenticated");

    // Unknown endpoints are a JSON 404 from the shared fallback, before the
    // origin check.
    for path in ["/api/connections/a/b/c", "/api/tokens/a/b"] {
        let (status, _, body) = send(
            &state,
            Method::POST,
            path,
            &[
                ("origin", "https://evil.test"),
                ("content-type", "application/json"),
            ],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(json_body(&body)["error"]["code"], "not_found");
    }
}

#[tokio::test]
async fn connection_routes_match_only_their_paths_and_methods() {
    let dir = TestDir::new("connections-methods");
    seed_admin(&dir).await;
    let state = state(&dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;

    // A wrong method is a 405 with the JSON error body and the Allow header axum
    // sets from the method router (GET also lists HEAD); the session cookie does
    // not change that. The static `connected` and `test` paths list only their
    // own methods, so `test` is never read as a connection id.
    for (method, path, allow) in [
        (Method::PUT, "/api/connections", "GET,HEAD,POST"),
        (Method::PATCH, "/api/connections", "GET,HEAD,POST"),
        (Method::POST, "/api/connections/connected", "GET,HEAD"),
        (Method::DELETE, "/api/connections/connected", "GET,HEAD"),
        (Method::GET, "/api/connections/test", "POST"),
        (Method::PUT, "/api/connections/test", "POST"),
        (Method::POST, "/api/connections/x1", "GET,HEAD,PUT,DELETE"),
        (Method::GET, "/api/connections/x1/touch", "POST"),
        (Method::PUT, "/api/connections/x1/disconnect", "POST"),
    ] {
        let (status, headers, body) =
            send(&state, method.clone(), path, &[("cookie", &cookie)], None).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{method} {path}");
        assert_eq!(
            header(&headers, header::ALLOW).as_deref(),
            Some(allow),
            "{method} {path}"
        );
        assert_eq!(
            header(&headers, header::CONTENT_TYPE).as_deref(),
            Some("application/json"),
            "{method} {path}"
        );
        assert_eq!(
            json_body(&body),
            json!({
                "error": {
                    "code": "method_not_allowed",
                    "message": "Use one of the methods listed in Allow for this endpoint."
                }
            }),
            "{method} {path}"
        );
    }

    // HEAD is answered by the GET method of the same path.
    let (status, _, _) = send(
        &state,
        Method::HEAD,
        "/api/connections",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // The trailing-slash duplicate and extra segments are not routes: the shared
    // JSON 404.
    for path in ["/api/connections/", "/api/connections/x1/touch/extra"] {
        let (status, _, body) = send(&state, Method::GET, path, &[("cookie", &cookie)], None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(json_body(&body)["error"]["code"], "not_found", "{path}");
    }
}

#[tokio::test]
async fn connection_create_refuses_malformed_and_incomplete_json() {
    let dir = TestDir::new("connections-json");
    seed_admin(&dir).await;
    let state = state(&dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;
    let json_type = ("content-type", "application/json");

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/connections",
        &[("cookie", &cookie), json_type],
        Some(r#"{"name":"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&body)["error"]["code"], "invalid_json");

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/connections",
        &[("cookie", &cookie), json_type],
        Some("{}"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&body)["error"]["code"], "invalid_request");
    assert!(
        json_body(&body)["error"]["message"]
            .as_str()
            .expect("message")
            .contains("missing field `name`"),
        "{}",
        text_body(&body)
    );

    // The test envelope names its missing input the same way.
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/connections/test",
        &[("cookie", &cookie), json_type],
        Some("{}"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        json_body(&body)["error"]["message"]
            .as_str()
            .expect("message")
            .contains("missing field `input`"),
        "{}",
        text_body(&body)
    );

    // Bodies over the 1 MB JSON cap are refused.
    let oversized = json!({ "name": "a".repeat(1024 * 1024) }).to_string();
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/connections",
        &[("cookie", &cookie), json_type],
        Some(&oversized),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(&body),
        json!({
            "error": {
                "code": "body_too_large",
                "message": "The request body is larger than 1 MB."
            }
        })
    );
}

#[tokio::test]
async fn connection_create_reports_serde_messages_for_wrong_types() {
    let dir = TestDir::new("connections-types");
    seed_admin(&dir).await;
    let state = state(&dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;
    let base =
        r#""host":"h","port":5432,"database":"d","user":"u","ssl":"disable","readOnly":false"#;

    for (body, expected) in [
        (
            format!(r#"{{"name":5,"color":"blue",{base}}}"#),
            "invalid type: integer `5`, expected a string",
        ),
        (
            format!(r#"{{"name":"A","color":"pink",{base}}}"#),
            "unknown variant `pink`",
        ),
        (
            r#"{"name":"A","color":"blue","host":"h","port":5432.5,"database":"d","user":"u","ssl":"disable","readOnly":false}"#.to_owned(),
            "expected u32",
        ),
        (
            format!(r#"{{"name":"A","color":"blue",{base},"aiAccess":"admin"}}"#),
            "unknown variant `admin`",
        ),
        (
            format!(r#"{{"name":"A","color":"blue",{base},"ssh":5}}"#),
            "invalid type: integer `5`",
        ),
    ] {
        let (status, _, response) = send(
            &state,
            Method::POST,
            "/api/connections",
            &[("cookie", &cookie), ("content-type", "application/json")],
            Some(&body),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            json_body(&response)["error"]["code"],
            "invalid_request",
            "{body}"
        );
        let message = json_body(&response)["error"]["message"]
            .as_str()
            .expect("message")
            .to_owned();
        assert!(message.contains(expected), "{body}: {message}");
    }
}
