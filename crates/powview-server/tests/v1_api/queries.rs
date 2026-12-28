//! Queries and the audit log: the refusals of `/api/v1/query` and what is logged for them.

use super::*;

#[tokio::test]
async fn v1_query_denials_are_audited() {
    let dir = TestDir::new("query-audit");
    let rw = seed_connection(&dir, connection_input("Writable", AiAccess::Write, false)).await;
    let ro = seed_connection(&dir, connection_input("Locked", AiAccess::Write, true)).await;
    let off = seed_connection(&dir, connection_input("Off", AiAccess::Off, false)).await;

    let mut file = auth_file_with_admin().await;
    let reader = create_token(&mut file, "reader", TokenScope::Read, TokenConnections::All);
    let writer = create_token(
        &mut file,
        "writer",
        TokenScope::Write,
        TokenConnections::All,
    );
    let off_user = create_token(
        &mut file,
        "off-user",
        TokenScope::Admin,
        TokenConnections::Ids(vec![off.id.clone()]),
    );
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;

    // A read token cannot write, even with write: true.
    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/query",
        &[
            ("authorization", &format!("Bearer {}", reader.token)),
            ("content-type", "application/json"),
        ],
        Some(&text(
            &json!({"connection": rw.id, "sql": "delete from customers where false", "write": true}),
        )),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json_body(&bytes)["error"]["code"], "write_denied");
    assert_eq!(
        json_body(&bytes)["error"]["message"],
        "This token has read scope. Use a token with write scope to run writes."
    );

    // A read-only connection refuses a write from a write-scope token.
    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/query",
        &[
            ("authorization", &format!("Bearer {}", writer.token)),
            ("content-type", "application/json"),
        ],
        Some(&text(
            &json!({"connection": ro.id, "sql": "delete from customers where false", "write": true}),
        )),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json_body(&bytes)["error"]["code"], "write_denied");
    assert_eq!(
        json_body(&bytes)["error"]["message"],
        "\"Locked\" is read-only. Writes need the connection to be writable."
    );

    // An unknown connection is 404 and still audited.
    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/query",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(r#"{"connection":"no-such","sql":"select 1"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        std::str::from_utf8(&bytes).expect("utf8"),
        "{\"error\":{\"code\":\"not_found\",\"message\":\"No connection matches \\\"no-such\\\".\"}}"
    );

    // An invalid body names the first bad field.
    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/query",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some("{\"connection\":\"x\"}"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        std::str::from_utf8(&bytes).expect("utf8"),
        "{\"error\":{\"code\":\"invalid_request\",\"message\":\"Failed to deserialize the JSON body into the target type: missing field `sql` at line 1 column 18\"}}"
    );

    // An AI-off connection refuses a token before any database call.
    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/query",
        &[
            ("authorization", &format!("Bearer {}", off_user.token)),
            ("content-type", "application/json"),
        ],
        Some(&text(&json!({"connection": off.id, "sql": "select 1"}))),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json_body(&bytes)["error"]["code"], "no_access");
    assert_eq!(
        json_body(&bytes)["error"]["message"],
        "AI access is off for \"Off\". An admin can turn it on in the connection settings."
    );

    // The refused write and the unknown connection are in the log with the
    // token's name and id.
    let (status, _, bytes) = send(
        &state,
        Method::GET,
        "/api/v1/audit",
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let entries = json_body(&bytes);
    let entry = entries
        .as_array()
        .expect("entries")
        .iter()
        .find(|entry| {
            entry["sql"] == "delete from customers where false" && entry["actor"] == "reader"
        })
        .expect("the refused write is logged");
    assert_eq!(entry["source"], "api");
    assert_eq!(entry["actor"], "reader");
    assert_eq!(entry["ok"], false);
    assert_eq!(entry["access"], "write");
    assert_eq!(entry["tokenId"], reader.info.id);
    assert_eq!(entry["connectionId"], rw.id);
    assert_eq!(
        keys(entry),
        vec![
            "at",
            "source",
            "actor",
            "tokenId",
            "connectionId",
            "connectionName",
            "database",
            "access",
            "sql",
            "ok",
            "error",
            "rowCount",
            "durationMs",
        ]
    );
    assert!(
        entries
            .as_array()
            .expect("entries")
            .iter()
            .any(|entry| entry["connectionId"] == "no-such"
                && entry["source"] == "api"
                && entry["ok"] == false)
    );

    // Only the signed-in admin (or local user) reads tokens and audit.
    for (method, path) in [
        (Method::GET, "/api/v1/tokens"),
        (Method::POST, "/api/v1/tokens"),
        (Method::GET, "/api/v1/audit"),
    ] {
        let (status, _, bytes) = send(
            &state,
            method.clone(),
            path,
            &[
                ("authorization", &format!("Bearer {}", reader.token)),
                ("content-type", "application/json"),
            ],
            Some("{}"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
        assert_eq!(
            json_body(&bytes)["error"]["message"],
            "Only the signed-in admin can manage tokens and read the audit log."
        );
    }

    // The audit limit must be a whole number from 1 to 1000. A value out of
    // range is the range message; a value that is not a number is serde's.
    for (query, fragment) in [
        ("?limit=0", "`limit` must be from 1 to 1000."),
        ("?limit=1001", "`limit` must be from 1 to 1000."),
        ("?limit=abc", "Failed to deserialize query string: limit"),
        ("?limit=1.5", "Failed to deserialize query string: limit"),
    ] {
        let (status, _, bytes) = send(
            &state,
            Method::GET,
            &format!("/api/v1/audit{query}"),
            &[("x-powview-local-key", &key)],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
        assert_eq!(
            json_body(&bytes)["error"]["code"],
            "invalid_request",
            "{query}"
        );
        assert!(
            json_body(&bytes)["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains(fragment)),
            "{query}: {}",
            json_body(&bytes)
        );
    }
    let (status, _, bytes) = send(
        &state,
        Method::GET,
        "/api/v1/audit?limit=1",
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&bytes).as_array().expect("entries").len(), 1);
}
