//! Connections: the lists, the create, patch and delete shapes, validation, the names that are ambiguous, and writes at the same time.

use super::*;

#[tokio::test]
async fn v1_connection_lists_show_the_access_and_never_echo_secrets() {
    let dir = TestDir::new("list-shape");
    let mut file = auth_file_with_admin().await;
    let reader = create_token(
        &mut file,
        "reader",
        TokenScope::Read,
        TokenConnections::Ids(vec!["c0000001".to_owned()]),
    );
    let ghost = create_token(
        &mut file,
        "ghost",
        TokenScope::Read,
        TokenConnections::Ids(vec!["not-a-connection".to_owned()]),
    );
    let key = local_key(&file);
    save_auth(&dir, &file);
    seed_fixed_store(&dir);
    let state = state(&dir).await;

    let (status, headers, bytes) = send(
        &state,
        Method::GET,
        "/api/v1/connections",
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header(&headers, header::CONTENT_TYPE).as_deref(),
        Some("application/json")
    );
    let body = std::str::from_utf8(&bytes).expect("utf8");
    assert_eq!(json_body(&bytes), json_body(SEEDED_USER_LIST.as_bytes()));
    assert_eq!(
        header(&headers, header::CONTENT_LENGTH),
        Some(bytes.len().to_string())
    );
    assert!(!body.contains("password"));

    let (status, _, bytes) = send(
        &state,
        Method::GET,
        "/api/v1/connections",
        &[("authorization", format!("Bearer {}", reader.token).as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&bytes), json_body(SEEDED_READ_LIST.as_bytes()));

    for token in [&ghost.token] {
        let (status, _, bytes) = send(
            &state,
            Method::GET,
            "/api/v1/connections",
            &[("authorization", format!("Bearer {}", token).as_str())],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(std::str::from_utf8(&bytes).expect("utf8"), "[]");
    }

    // Managed entries refuse edit and delete before the body is read.
    let (status, _, bytes) = send(
        &state,
        Method::PATCH,
        "/api/v1/connections/prod",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(r#"{"name":"Renamed"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        std::str::from_utf8(&bytes).expect("utf8"),
        "{\"error\":{\"code\":\"managed\",\"message\":\"Managed by powview.yaml. Change the file and restart pow/view.\"}}"
    );
    let (status, _, bytes) = send(
        &state,
        Method::DELETE,
        "/api/v1/connections/prod",
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        json_body(&bytes)["error"]["message"],
        "Managed by powview.yaml. Change the file and restart pow/view."
    );

    let (status, _, bytes) = send(
        &state,
        Method::PATCH,
        "/api/v1/connections/nope",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some("{}"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        std::str::from_utf8(&bytes).expect("utf8"),
        "{\"error\":{\"code\":\"not_found\",\"message\":\"No connection matches \\\"nope\\\".\"}}"
    );
}

#[tokio::test]
async fn v1_connection_create_patch_delete_shapes() {
    let dir = TestDir::new("crud");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;

    let body = json!({
        "name": "Made",
        "host": "db.example",
        "port": 5433,
        "database": " app ",
        "user": " ro ",
        "password": "secret-pw-123",
        "readOnly": true,
        "aiAccess": "read"
    });
    let (status, headers, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/connections",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(&text(&body)),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        header(&headers, header::CONTENT_TYPE).as_deref(),
        Some("application/json")
    );
    let created = json_body(&bytes);
    assert_eq!(
        keys(&created),
        vec![
            "id",
            "name",
            "color",
            "host",
            "port",
            "database",
            "user",
            "ssl",
            "readOnly",
            "production",
            "aiAccess",
            "managed",
            "createdAt",
            "hasPassword",
        ]
    );
    assert_eq!(created["name"], "Made");
    assert_eq!(created["host"], "db.example");
    assert_eq!(created["port"], 5433);
    // Labels, databases and users are kept as sent, spaces included.
    assert_eq!(created["database"], " app ");
    assert_eq!(created["user"], " ro ");
    assert_eq!(created["readOnly"], true);
    assert_eq!(created["aiAccess"], "read");
    assert_eq!(created["managed"], false);
    assert_eq!(created["hasPassword"], true);
    let created_text = std::str::from_utf8(&bytes).expect("utf8");
    assert!(!created_text.contains("secret-pw-123"));
    assert!(!created_text.contains("password"));

    // The list shows the same connection with `access` last.
    let (status, _, bytes) = send(
        &state,
        Method::GET,
        "/api/v1/connections",
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rows = json_body(&bytes);
    let row = &rows[0];
    assert_eq!(
        keys(row),
        vec![
            "id",
            "name",
            "color",
            "host",
            "port",
            "database",
            "user",
            "ssl",
            "readOnly",
            "production",
            "aiAccess",
            "managed",
            "createdAt",
            "hasPassword",
            "access",
        ]
    );
    assert_eq!(row["access"], "read");

    // PATCH keeps omitted fields and trims an explicit label.
    let (status, _, bytes) = send(
        &state,
        Method::PATCH,
        &format!(
            "/api/v1/connections/{}",
            created["id"].as_str().expect("id")
        ),
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(r#"{"name":" Renamed ","readOnly":false,"production":true}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let patched = json_body(&bytes);
    assert_eq!(patched["name"], "Renamed");
    assert_eq!(patched["readOnly"], false);
    assert_eq!(patched["production"], true);
    assert_eq!(patched["host"], "db.example");
    assert_eq!(patched["hasPassword"], true);

    // A URL replaces the location; explicit fields win over it.
    let (status, _, bytes) = send(
        &state,
        Method::PATCH,
        &format!("/api/v1/connections/{}", created["id"].as_str().expect("id")),
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(r#"{"url":"postgres://other:pw@other.example:5433/other?sslmode=require","user":"explicit"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let patched = json_body(&bytes);
    assert_eq!(patched["host"], "other.example");
    assert_eq!(patched["port"], 5433);
    assert_eq!(patched["database"], "other");
    assert_eq!(patched["user"], "explicit");
    assert_eq!(patched["ssl"], "require");

    let (status, _, bytes) = send(
        &state,
        Method::DELETE,
        &format!(
            "/api/v1/connections/{}",
            created["id"].as_str().expect("id")
        ),
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(std::str::from_utf8(&bytes).expect("utf8"), "{\"ok\":true}");
    let (status, _, _) = send(
        &state,
        Method::DELETE,
        &format!(
            "/api/v1/connections/{}",
            created["id"].as_str().expect("id")
        ),
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn v1_create_with_an_empty_password_keeps_the_url_password() {
    let dir = TestDir::new("url-password");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;

    // An empty `password` is not sent, so the password in the URL is the one that applies.
    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/connections",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(r#"{"url":"postgres://ro:url-pw@db.example:5433/app","password":""}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let created = json_body(&bytes);
    assert_eq!(created["host"], "db.example");
    assert_eq!(created["hasPassword"], true);
    assert!(
        !std::str::from_utf8(&bytes)
            .expect("utf8")
            .contains("url-pw")
    );
}

#[tokio::test]
async fn v1_create_from_a_url_defaults_the_user_and_tls_mode() {
    let dir = TestDir::new("url-defaults");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;

    // The URL gives no user and no TLS mode, so the defaults apply.
    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/connections",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(r#"{"url":"postgres://db.example/app"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let created = json_body(&bytes);
    assert_eq!(created["host"], "db.example");
    assert_eq!(created["port"], 5432);
    assert_eq!(created["database"], "app");
    assert_eq!(created["user"], "postgres");
    assert_eq!(created["ssl"], "disable");
    assert_eq!(created["hasPassword"], false);
}

#[tokio::test]
async fn v1_patch_url_keeps_the_stored_user_password_and_tls_mode() {
    let dir = TestDir::new("patch-url");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;
    let mut input = connection_input("Stored", AiAccess::Read, false);
    input.host = "db.stored.example".to_owned();
    input.user = "own".to_owned();
    input.password = Some("stored-pw".to_owned());
    input.ssl = SslMode::VerifyFull;
    let connection = seed_connection(&dir, input).await;
    let store = ConnectionStore::new(DataSettings::in_dir(dir.path().to_owned()));
    let stored_password = store
        .get(&connection.id)
        .await
        .expect("the seeded connection is stored")
        .password;
    assert!(
        stored_password.is_some(),
        "the seeded connection has a password"
    );
    let path = format!("/api/v1/connections/{}", connection.id);

    // A URL that gives only the place: the user, the password and the TLS mode stay.
    let (status, _, bytes) = send(
        &state,
        Method::PATCH,
        &path,
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(r#"{"url":"postgres://new.internal:5433/shop"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let patched = json_body(&bytes);
    assert_eq!(patched["host"], "new.internal");
    assert_eq!(patched["port"], 5433);
    assert_eq!(patched["database"], "shop");
    assert_eq!(patched["user"], "own");
    assert_eq!(patched["ssl"], "verify-full");
    assert_eq!(patched["hasPassword"], true);
    let kept = store
        .get(&connection.id)
        .await
        .expect("the patched connection is stored")
        .password;
    assert_eq!(
        kept, stored_password,
        "the stored password is not rewritten"
    );

    // A URL that sets sslmode changes the TLS mode, and still keeps the user.
    let (status, _, bytes) = send(
        &state,
        Method::PATCH,
        &path,
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(r#"{"url":"postgres://new.internal:5433/shop?sslmode=disable"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let patched = json_body(&bytes);
    assert_eq!(patched["ssl"], "disable");
    assert_eq!(patched["user"], "own");

    // An @ in a parameter does not move the host: the host that is written is the one kept.
    let (status, _, bytes) = send(
        &state,
        Method::PATCH,
        &path,
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(r#"{"url":"postgres://db.internal/shop?application_name=me@work"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let patched = json_body(&bytes);
    assert_eq!(patched["host"], "db.internal");
    assert_eq!(patched["port"], 5432);
    assert_eq!(patched["database"], "shop");
}

#[tokio::test]
async fn v1_connection_validation_bodies_report_field_messages() {
    let dir = TestDir::new("validation");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;

    // (body, error code, a fragment of the message)
    let cases = [
        (
            "{}",
            "invalid_connection",
            "Give a url, or host, database and user.",
        ),
        (
            r#"{"url":"mysql://x/y"}"#,
            "invalid_url",
            "That is not a valid PostgreSQL connection URL. A valid one looks like postgres://user:password@host:5432/database?sslmode=require.",
        ),
        (
            r#"{"host":"h"}"#,
            "invalid_connection",
            "Give a url, or host, database and user.",
        ),
        (
            r#"{"host":"h","database":"d","user":"u","port":"5432"}"#,
            "invalid_request",
            "invalid type: string \"5432\"",
        ),
        (
            r#"{"host":"h","database":"d","user":"u","port":0}"#,
            "invalid_request",
            "`port` must be from 1 to 65535.",
        ),
        (
            r#"{"host":"h","database":"d","user":"u","color":"pink"}"#,
            "invalid_request",
            "unknown variant `pink`",
        ),
        (
            r#"{"host":"h","database":"d","user":"u","ssh":5}"#,
            "invalid_request",
            "invalid type: integer `5`",
        ),
        (
            r#"{"host":"h","database":"d","user":"u","ssh":{"host":"s","user":"u","auth":"key","privateKey":"nope"}}"#,
            "invalid_request",
            "`ssh.privateKey` must be a whole private key",
        ),
        (
            r#"{"host":"h","database":"d","user":"u","ssh":{"host":"s","user":"u","auth":"password"}}"#,
            "invalid_connection",
            "Enter the SSH password.",
        ),
        (
            r#"{"host":"h","database":"d","user":"u","readOnly":null}"#,
            "invalid_request",
            "invalid type: null",
        ),
        ("[1]", "invalid_request", "expected a JSON object"),
        (
            r#"["h","d","u"]"#,
            "invalid_request",
            "expected a JSON object",
        ),
        ("null", "invalid_request", "invalid type: null"),
        (
            "{oops",
            "invalid_json",
            "Failed to parse the request body as JSON",
        ),
    ];
    for (body, code, fragment) in cases {
        let (status, _, bytes) = send(
            &state,
            Method::POST,
            "/api/v1/connections",
            &[
                ("x-powview-local-key", &key),
                ("content-type", "application/json"),
            ],
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let error = json_body(&bytes)["error"].clone();
        assert_eq!(error["code"], code, "{body}");
        assert!(
            error["message"]
                .as_str()
                .is_some_and(|message| message.contains(fragment)),
            "{body}: {error}"
        );
    }
}

#[tokio::test]
async fn v1_ambiguous_connection_names_are_409() {
    let dir = TestDir::new("ambiguous");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;
    seed_connection(&dir, connection_input("Same", AiAccess::Read, false)).await;
    seed_connection(&dir, connection_input("Same", AiAccess::Read, false)).await;

    let (status, _, bytes) = send(
        &state,
        Method::PATCH,
        "/api/v1/connections/Same",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some("{}"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(json_body(&bytes)["error"]["code"], "ambiguous_connection");
    assert_eq!(
        json_body(&bytes)["error"]["message"],
        "More than one connection is named \"Same\". Use its id instead."
    );

    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/tokens",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(r#"{"name":"ambiguous","connections":["Same"]}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(json_body(&bytes)["error"]["code"], "ambiguous_connection");
}

/// Creates connections through the browser route and the API route at the same time, on four
/// worker threads. Every create is answered with its own status and kept, and a browser create
/// and an API create run at the same time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn creates_from_both_routes_at_the_same_time_all_survive() {
    let dir = TestDir::new("parallel-creates");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;
    let port = free_port();

    let mut tasks = Vec::new();
    for index in 0..20 {
        let state = state.clone();
        let key = key.clone();
        let (path, name, group) = if index < 10 {
            ("/api/connections", format!("Browser {index}"), "browser")
        } else {
            ("/api/v1/connections", format!("Agent {index}"), "agent")
        };
        let body = text(&json!({
            "name": name,
            "color": "blue",
            "host": "127.0.0.1",
            "port": port,
            "database": "shop",
            "user": "demo",
            "ssl": "disable",
            "readOnly": true,
            "aiAccess": "read"
        }));
        tasks.push(tokio::spawn(async move {
            let started = std::time::Instant::now();
            let (status, _, bytes) = send(
                &state,
                Method::POST,
                path,
                &[
                    ("x-powview-local-key", &key),
                    ("content-type", "application/json"),
                ],
                Some(&body),
            )
            .await;
            (group, started, std::time::Instant::now(), status, bytes)
        }));
    }

    // The busy intervals of each kind of create, from the start to the end of the request.
    let mut browser = Vec::new();
    let mut agent = Vec::new();
    for task in tasks {
        let (group, started, finished, status, bytes) = task.await.expect("create task finishes");
        let expected = if group == "browser" {
            StatusCode::OK
        } else {
            StatusCode::CREATED
        };
        assert_eq!(
            status,
            expected,
            "{group}: {}",
            String::from_utf8_lossy(&bytes)
        );
        if group == "browser" {
            browser.push((started, finished));
        } else {
            agent.push((started, finished));
        }
    }
    let overlapped = browser.iter().any(|(start, end)| {
        agent
            .iter()
            .any(|(other_start, other_end)| start < other_end && other_start < end)
    });
    assert!(
        overlapped,
        "the browser and the API creates never ran at the same time"
    );

    let saved = state.connections().list().await.expect("list reads");
    let mut names: Vec<String> = saved
        .iter()
        .map(|connection| connection.name.clone())
        .collect();
    names.sort();
    let mut expected: Vec<String> = (0..10)
        .map(|index| format!("Browser {index}"))
        .chain((10..20).map(|index| format!("Agent {index}")))
        .collect();
    expected.sort();
    assert_eq!(names, expected, "every create is kept, none overwritten");
}
