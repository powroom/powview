//! Role create, alter and drop: the body checks, the role's privileges on a database, and the
//! refusals that keep pow/view's own user and its open sessions safe.

use super::*;

/// The create body for the connection `c`, with a complete role draft named `r` and `changes`
/// applied.
fn role(changes: Value) -> String {
    json!({"connectionId": "c", "draft": role_draft("r", changes)}).to_string()
}

/// A session as `user` on the test database. It stays open until it is closed.
async fn connect_as(url: &str, user: &str, password: &str) -> Connection {
    let options = ConnectOptions {
        user: user.to_owned(),
        password: Some(password.to_owned()),
        ..support::connect_options(url)
    };
    Connector::new(options)
        .expect("test database options are valid")
        .connect()
        .await
        .expect("connects as the role")
}

#[tokio::test]
async fn role_validation() {
    let dir = TestDir::new("role-validation");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;

    refused_with(
        &state,
        &key,
        Method::POST,
        "/api/roles",
        &json!({"connectionId": "c"}).to_string(),
        "missing field `draft`",
    )
    .await;
    refused_with(
        &state,
        &key,
        Method::POST,
        "/api/roles",
        &role(json!({"canLogin": "yes"})),
        "invalid type",
    )
    .await;
    refused_with(
        &state,
        &key,
        Method::POST,
        "/api/roles",
        &json!({
            "connectionId": "c",
            "draft": drop_field(role_draft("r", json!({})), "password"),
        })
        .to_string(),
        "missing field `password`",
    )
    .await;
    refused_with(
        &state,
        &key,
        Method::POST,
        "/api/roles",
        &role(json!({"name": "x".repeat(64)})),
        "draft.name: a name must be at most 63 bytes.",
    )
    .await;

    // memberOf: each element is a name of at most 63 bytes, and there are at most 500 of them.
    refused_with(
        &state,
        &key,
        Method::POST,
        "/api/roles",
        &role(json!({"memberOf": ["g", 5]})),
        "invalid type",
    )
    .await;
    refused_with(
        &state,
        &key,
        Method::POST,
        "/api/roles",
        &role(json!({"memberOf": ["g".repeat(64)]})),
        "a name must be at most 63 bytes.",
    )
    .await;
    refused_as(
        &state,
        &key,
        Method::POST,
        "/api/roles",
        &role(json!({"memberOf": vec!["g"; 501]})),
        "`memberOf` can have at most 500 items.",
    )
    .await;

    // Connection-limit bounds are the full int32 range.
    for limit in [json!(-2147483649i64), json!(2147483648i64), json!(1.5)] {
        refused_with(
            &state,
            &key,
            Method::POST,
            "/api/roles",
            &role(json!({"connectionLimit": limit})),
            "expected i32",
        )
        .await;
    }
    refused_as(
        &state,
        &key,
        Method::POST,
        "/api/roles",
        &role(json!({"validUntil": "x".repeat(65)})),
        "`validUntil` must be 64 characters or fewer.",
    )
    .await;
    refused_as(
        &state,
        &key,
        Method::POST,
        "/api/roles",
        &role(json!({"settings": [{"name": "a", "value": "x".repeat(10_001)}]})),
        "`settings[0].value` must be 10000 characters or fewer.",
    )
    .await;

    // Drop: reassignTo is required and at most 63 bytes; dropOwned is a boolean.
    let delete_role = "/api/roles/app";
    refused_with(
        &state,
        &key,
        Method::DELETE,
        delete_role,
        r#"{"connectionId":"c","reassignTo":null}"#,
        "missing field `dropOwned`",
    )
    .await;
    refused_with(
        &state,
        &key,
        Method::DELETE,
        delete_role,
        r#"{"connectionId":"c","dropOwned":false}"#,
        "missing field `reassignTo`",
    )
    .await;
    refused_with(
        &state,
        &key,
        Method::DELETE,
        delete_role,
        &json!({"connectionId": "c", "reassignTo": "x".repeat(64), "dropOwned": false}).to_string(),
        "a name must be at most 63 bytes.",
    )
    .await;

    // Privileges: the access levels are an enum, and the lists have a cap.
    let privileges = |draft: Value| json!({"connectionId": "c", "database": "d", "draft": draft});
    refused_with(
        &state,
        &key,
        Method::POST,
        "/api/roles/app/privileges",
        &privileges(json!({"databases": [], "schemas": [{"name": "s", "level": "admin"}]}))
            .to_string(),
        "unknown variant `admin`",
    )
    .await;
    refused_as(
        &state,
        &key,
        Method::POST,
        "/api/roles/app/privileges",
        &privileges(json!({
            "databases": vec![json!({"name": "d", "connect": true, "create": false, "temporary": false}); 501],
            "schemas": [],
        }))
        .to_string(),
        "`databases` can have at most 500 items.",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn roles_crud_against_live_postgres() {
    let Some(url) = support::test_database_url() else {
        return;
    };
    let target = support::pg_target(&url);
    let dir = TestDir::new("role-crud");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;
    let auth = authed(&key);
    let created = seed_connection(&state, &key, &url, "live", false).await;
    let connection_id = created["id"].as_str().expect("id").to_owned();

    let name = unique("role");
    let group = format!("{name}_group");
    let scratch = unique("privdb");
    let _cleanup = Cleanup::new(
        &url,
        vec![
            format!("DROP DATABASE IF EXISTS \"{scratch}\""),
            format!("DROP ROLE IF EXISTS \"{name}\""),
            format!("DROP ROLE IF EXISTS \"{group}\""),
        ],
    );

    // Create a group first, then the role as its member with a password.
    for (role_name, can_login) in [(group.clone(), false), (name.clone(), true)] {
        let (status, _, body) = send(
            &state,
            Method::POST,
            "/api/roles",
            &auth,
            Some(
                &json!({
                    "connectionId": connection_id,
                    "draft": role_draft(&role_name, json!({"canLogin": can_login})),
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
        assert_eq!(json_body(&body)["ok"], true);
    }

    // Names list both, details show the role.
    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!("/api/role-names?connectionId={connection_id}"),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let names = json_body(&body);
    assert!(names.as_array().expect("array").iter().any(|n| n == &name));
    assert!(names.as_array().expect("array").iter().any(|n| n == &group));

    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!("/api/roles?connectionId={connection_id}"),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        json_body(&body)
            .as_array()
            .expect("array")
            .iter()
            .any(|role| role["name"] == name)
    );

    // Join the group and set a password.
    let (status, _, body) = send(
        &state,
        Method::PUT,
        &format!("/api/roles/{name}"),
        &auth,
        Some(
            &json!({
                "connectionId": connection_id,
                "draft": role_draft(&name, json!({
                    "canLogin": true,
                    "password": "s3cret",
                    "memberOf": [group],
                    "comment": "app role",
                })),
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    assert_eq!(json_body(&body)["ok"], true);

    // Privileges start at none; grant connect on a scratch database.
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/databases",
        &auth,
        Some(
            &json!({
                "connectionId": connection_id,
                "draft": database_draft(&scratch, json!({})),
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    let privileges_path =
        format!("/api/roles/{name}/privileges?connectionId={connection_id}&database={scratch}");
    let (status, _, body) = send(&state, Method::GET, &privileges_path, &auth, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["superuser"], false);
    let (status, _, body) = send(
        &state,
        Method::POST,
        &format!("/api/roles/{name}/privileges"),
        &auth,
        Some(
            &json!({
                "connectionId": connection_id,
                "database": scratch,
                "draft": {
                    "databases": [
                        {"name": scratch, "connect": true, "create": false, "temporary": false}
                    ],
                    "schemas": [],
                },
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    assert_eq!(json_body(&body)["ok"], true);
    let (status, _, body) = send(&state, Method::GET, &privileges_path, &auth, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        json_body(&body)["databases"]
            .as_array()
            .expect("array")
            .iter()
            .any(|database| database["name"] == scratch && database["connect"] == true)
    );

    // A role that does not exist is 404 not_found.
    let (status, _, body) = send(
        &state,
        Method::DELETE,
        &format!("/api/roles/{name}_absent"),
        &auth,
        Some(
            &json!({"connectionId": connection_id, "reassignTo": null, "dropOwned": false})
                .to_string(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error_body(&body).0, "not_found");

    // An open session blocks the drop.
    let session = connect_as(&url, &name, "s3cret").await;
    let (status, _, body) = send(
        &state,
        Method::DELETE,
        &format!("/api/roles/{name}"),
        &auth,
        Some(
            &json!({"connectionId": connection_id, "reassignTo": null, "dropOwned": false})
                .to_string(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error_body(&body).0, "invalid_request");
    assert_eq!(
        error_body(&body).1,
        "1 session is logged in as this role. End it first."
    );
    session.close().await;

    // The user pow/view connects as cannot be renamed from here. The new name is refused before
    // any statement runs.
    let own_renamed = format!("{}_moved", target.user);
    let (status, _, body) = send(
        &state,
        Method::PUT,
        &format!("/api/roles/{}", target.user),
        &auth,
        Some(
            &json!({
                "connectionId": connection_id,
                "draft": role_draft(&own_renamed, json!({
                    "canLogin": true,
                    "superuser": true,
                    "createDb": true,
                    "createRole": true,
                    "bypassRls": true,
                })),
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error_body(&body).0, "invalid_request");
    assert_eq!(
        error_body(&body).1,
        "This is the user pow/view connects as. Change it from another connection."
    );

    // Clean up: drop the scratch database first (its CONNECT grant would otherwise block the role
    // drop), then the role and its group.
    let (status, _, body) = send(
        &state,
        Method::DELETE,
        &format!("/api/databases/{scratch}"),
        &auth,
        Some(&json!({"connectionId": connection_id, "force": true}).to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    assert_eq!(json_body(&body)["ok"], true);
    for target_role in [&name, &group] {
        let (status, _, body) = send(
            &state,
            Method::DELETE,
            &format!("/api/roles/{target_role}"),
            &auth,
            Some(
                &json!({"connectionId": connection_id, "reassignTo": null, "dropOwned": false})
                    .to_string(),
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{target_role}: {}",
            support::text_body(&body)
        );
        assert_eq!(json_body(&body)["ok"], true, "{target_role}");
    }
}
