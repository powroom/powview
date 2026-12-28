//! Connection access: what each token and the local key may do on each connection.

use super::*;

#[tokio::test]
async fn v1_connection_access_rules_are_enforced() {
    let dir = TestDir::new("access");

    // Connections first: the token allow-lists need their ids.
    let rw = seed_connection(&dir, connection_input("Writable", AiAccess::Write, false)).await;
    let ro = seed_connection(&dir, connection_input("Read only", AiAccess::Read, true)).await;
    let off = seed_connection(&dir, connection_input("Off", AiAccess::Off, false)).await;
    let tmp = seed_connection(&dir, connection_input("Temporary", AiAccess::Write, false)).await;

    let mut file = auth_file_with_admin().await;
    let admin = create_token(
        &mut file,
        "admin-bot",
        TokenScope::Admin,
        TokenConnections::All,
    );
    let reader = create_token(&mut file, "reader", TokenScope::Read, TokenConnections::All);
    let limited = create_token(
        &mut file,
        "limited-ro",
        TokenScope::Read,
        TokenConnections::Ids(vec![ro.id.clone()]),
    );
    let off_only = create_token(
        &mut file,
        "off-only",
        TokenScope::Read,
        TokenConnections::Ids(vec![off.id.clone()]),
    );
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;

    // The user sees every connection, with access ignoring aiAccess.
    let users = json_body(
        &send(
            &state,
            Method::GET,
            "/api/v1/connections",
            &[("x-powview-local-key", &key)],
            None,
        )
        .await
        .2,
    );
    let by_id = |id: &str| {
        users
            .as_array()
            .expect("rows")
            .iter()
            .find(|row| row["id"] == id)
            .expect("row")
            .clone()
    };
    assert_eq!(by_id(&rw.id)["access"], "write");
    assert_eq!(by_id(&ro.id)["access"], "read");
    assert_eq!(by_id(&off.id)["access"], "write");

    // A read token sees every connection that is not off for AI, at read.
    let rows = json_body(
        &send(
            &state,
            Method::GET,
            "/api/v1/connections",
            &[("authorization", format!("Bearer {}", reader.token).as_str())],
            None,
        )
        .await
        .2,
    );
    assert_eq!(rows.as_array().expect("rows").len(), 3);
    assert!(
        rows.as_array()
            .expect("rows")
            .iter()
            .all(|row| row["access"] == "read")
    );

    // A limited token sees only its connection; off-only sees nothing.
    let rows = json_body(
        &send(
            &state,
            Method::GET,
            "/api/v1/connections",
            &[(
                "authorization",
                format!("Bearer {}", limited.token).as_str(),
            )],
            None,
        )
        .await
        .2,
    );
    assert_eq!(rows.as_array().expect("rows").len(), 1);
    assert_eq!(rows[0]["id"], ro.id);
    let (status, _, bytes) = send(
        &state,
        Method::GET,
        &format!("/api/v1/connections/{}/tables", rw.id),
        &[(
            "authorization",
            format!("Bearer {}", limited.token).as_str(),
        )],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        std::str::from_utf8(&bytes).expect("utf8"),
        format!(
            "{{\"error\":{{\"code\":\"not_found\",\"message\":\"No connection matches \\\"{}\\\".\"}}}}",
            rw.id
        )
    );
    let rows = json_body(
        &send(
            &state,
            Method::GET,
            "/api/v1/connections",
            &[(
                "authorization",
                format!("Bearer {}", off_only.token).as_str(),
            )],
            None,
        )
        .await
        .2,
    );
    assert_eq!(rows, json!([]));

    // Agents may create only read-only or AI-off connections.
    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/connections",
        &[
            ("authorization", &format!("Bearer {}", admin.token)),
            ("content-type", "application/json"),
        ],
        Some(r#"{"host":"h","database":"d","user":"u","aiAccess":"write"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        json_body(&bytes)["error"]["message"],
        "Agents cannot give a connection AI write access. Only the admin can do that in pow/view."
    );
    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/connections",
        &[
            ("authorization", &format!("Bearer {}", admin.token)),
            ("content-type", "application/json"),
        ],
        Some(r#"{"host":"h","database":"d","user":"u","aiAccess":"off"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(json_body(&bytes)["aiAccess"], "off");
    let off_id = json_body(&bytes)["id"].as_str().expect("id").to_owned();

    // Agents cannot loosen aiAccess or readOnly on edit.
    let (status, _, bytes) = send(
        &state,
        Method::PATCH,
        &format!("/api/v1/connections/{}", ro.id),
        &[
            ("authorization", &format!("Bearer {}", admin.token)),
            ("content-type", "application/json"),
        ],
        Some(r#"{"readOnly":false}"#),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        json_body(&bytes)["error"]["message"],
        "Agents cannot make a read-only connection writable. Only the admin can do that."
    );
    let (status, _, bytes) = send(
        &state,
        Method::PATCH,
        &format!("/api/v1/connections/{}", off.id),
        &[
            ("authorization", &format!("Bearer {}", admin.token)),
            ("content-type", "application/json"),
        ],
        Some(r#"{"aiAccess":"read"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        json_body(&bytes)["error"]["message"],
        "Agents can make AI access stricter, not looser. Only the admin can raise it."
    );

    // Agents may tighten, and unchanged values are not a change.
    let (status, _, bytes) = send(
        &state,
        Method::PATCH,
        &format!("/api/v1/connections/{}", tmp.id),
        &[
            ("authorization", &format!("Bearer {}", admin.token)),
            ("content-type", "application/json"),
        ],
        Some(r#"{"aiAccess":"read","name":"Temporary renamed"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&bytes)["aiAccess"], "read");
    assert_eq!(json_body(&bytes)["name"], "Temporary renamed");
    let (status, _, _) = send(
        &state,
        Method::PATCH,
        &format!("/api/v1/connections/{}", ro.id),
        &[
            ("authorization", &format!("Bearer {}", admin.token)),
            ("content-type", "application/json"),
        ],
        Some(r#"{"aiAccess":"read","readOnly":true,"name":"Read only renamed"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // A user may loosen both.
    let (status, _, bytes) = send(
        &state,
        Method::PATCH,
        &format!("/api/v1/connections/{}", ro.id),
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/json"),
        ],
        Some(r#"{"readOnly":false,"aiAccess":"write"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&bytes)["readOnly"], false);
    assert_eq!(json_body(&bytes)["aiAccess"], "write");

    // A token cannot reach an AI-off connection with a query.
    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/query",
        &[
            ("authorization", &format!("Bearer {}", admin.token)),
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

    // Delete the extra connection the agent made.
    let (status, _, _) = send(
        &state,
        Method::DELETE,
        &format!("/api/v1/connections/{off_id}"),
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}
