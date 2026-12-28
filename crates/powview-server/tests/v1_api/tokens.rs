//! Tokens of `/api/v1`: creating, listing and revoking them.

use super::*;

#[tokio::test]
async fn v1_token_lifecycle() {
    let dir = TestDir::new("tokens");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;
    let seeded = seed_connection(&dir, connection_input("Read only", AiAccess::Read, true)).await;

    let (status, headers, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/tokens",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(r#"{"name":"cli","scope":"read","connections":["Read only"],"expiresInDays":null}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        header(&headers, header::CONTENT_TYPE).as_deref(),
        Some("application/json")
    );
    let created = json_body(&bytes);
    assert_eq!(keys(&created), vec!["token", "info"]);
    assert_eq!(
        keys(&created["info"]),
        vec![
            "id",
            "name",
            "prefix",
            "scope",
            "connections",
            "createdAt",
            "expiresAt",
        ]
    );
    let token = created["token"].as_str().expect("token");
    assert!(token.starts_with("powview_"));
    assert_eq!(created["info"]["name"], "cli");
    assert_eq!(created["info"]["scope"], "read");
    assert_eq!(created["info"]["expiresAt"], Value::Null);
    assert_eq!(created["info"]["connections"], json!([seeded.id]));

    // The list never includes the hash; a user may mint and use the token.
    let (status, _, bytes) = send(
        &state,
        Method::GET,
        "/api/v1/tokens",
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let list = json_body(&bytes);
    let row = list
        .as_array()
        .expect("tokens")
        .iter()
        .find(|row| row["id"] == created["info"]["id"])
        .expect("created token is listed");
    assert!(!keys(row).contains(&"hash"));
    assert_eq!(
        keys(row),
        vec![
            "id",
            "name",
            "prefix",
            "scope",
            "connections",
            "createdAt",
            "expiresAt",
        ]
    );
    let (status, _, _) = send(
        &state,
        Method::GET,
        "/api/v1/connections",
        &[("authorization", format!("Bearer {}", token).as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // An agent cannot revoke a token; a user can, and the token stops working.
    let (status, _, bytes) = send(
        &state,
        Method::DELETE,
        &format!(
            "/api/v1/tokens/{}",
            created["info"]["id"].as_str().expect("id")
        ),
        &[("authorization", format!("Bearer {}", token).as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        json_body(&bytes)["error"]["message"],
        "Only the signed-in admin can manage tokens and read the audit log."
    );
    let (status, _, bytes) = send(
        &state,
        Method::DELETE,
        &format!(
            "/api/v1/tokens/{}",
            created["info"]["id"].as_str().expect("id")
        ),
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(std::str::from_utf8(&bytes).expect("utf8"), "{\"ok\":true}");
    let (status, _, _) = send(
        &state,
        Method::GET,
        "/api/v1/connections",
        &[("authorization", format!("Bearer {}", token).as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, bytes) = send(
        &state,
        Method::DELETE,
        &format!(
            "/api/v1/tokens/{}",
            created["info"]["id"].as_str().expect("id")
        ),
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        std::str::from_utf8(&bytes).expect("utf8"),
        "{\"error\":{\"code\":\"not_found\",\"message\":\"Token not found.\"}}"
    );

    // A token cannot be limited to a connection that does not exist.
    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/tokens",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(r#"{"name":"bad","connections":["nope"]}"#),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        std::str::from_utf8(&bytes).expect("utf8"),
        "{\"error\":{\"code\":\"not_found\",\"message\":\"No connection matches \\\"nope\\\".\"}}"
    );

    // (body, a fragment of the message)
    let cases = [
        ("{}", "missing field `name`"),
        (r#"{"name":"  "}"#, "`name` is required."),
        (r#"{"name":"x","scope":"root"}"#, "unknown variant `root`"),
        (
            r#"{"name":"x","connections":[]}"#,
            "`connections` must be \"all\" or a list with at least one connection.",
        ),
        (
            r#"{"name":"x","connections":"nope"}"#,
            "\"all\" or a list of connection ids or names",
        ),
        (
            r#"{"name":"x","connections":[""]}"#,
            "a reference must not be empty.",
        ),
        (
            r#"{"name":"x","expiresInDays":0}"#,
            "`expiresInDays` must be from 1 to 3650.",
        ),
        (r#"{"name":"x","expiresInDays":1.5}"#, "expected u32"),
        (
            r#"{"name":"x","expiresInDays":3651}"#,
            "`expiresInDays` must be from 1 to 3650.",
        ),
    ];
    for (body, fragment) in cases {
        let (status, _, bytes) = send(
            &state,
            Method::POST,
            "/api/v1/tokens",
            &[
                ("x-powview-local-key", &key),
                ("content-type", "application/json"),
            ],
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(json_body(&bytes)["error"]["code"], "invalid_request");
        assert!(
            json_body(&bytes)["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains(fragment)),
            "{body}: {}",
            json_body(&bytes)
        );
    }
}
