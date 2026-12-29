//! Saved queries and saved views: the body checks, the per-table limit and duplicate names, the
//! plain JSON answers, and a saved file that is damaged on disk.

use super::*;

/// The create body of a saved view named `name` on table `table`, with a state that filters
/// nothing.
fn view_create(table: &str, name: &str) -> String {
    json!({
        "connectionId": "c",
        "database": "d",
        "schema": "s",
        "table": table,
        "name": name,
        "state": {"sort": [], "filters": [], "where": null, "q": null, "hiddenColumns": []},
    })
    .to_string()
}

#[tokio::test]
async fn saved_validation() {
    let dir = TestDir::new("saved-validation");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;

    // Missing and mistyped create fields. The messages carry the position in the body, so the
    // bodies are written out.
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::POST,
            "/api/saved/queries",
            Some(r#"{"sql":"select 1","connectionId":null,"database":null}"#),
        )
        .await,
        "Failed to deserialize the JSON body into the target type: missing field `name` at line 1 column 54"
    );
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::POST,
            "/api/saved/queries",
            Some(r#"{"name":"  ","sql":"select 1","connectionId":null,"database":null}"#),
        )
        .await,
        "`name` is required."
    );
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::POST,
            "/api/saved/queries",
            Some(
                &json!({
                    "name": "x".repeat(121),
                    "sql": "select 1",
                    "connectionId": null,
                    "database": null,
                })
                .to_string()
            ),
        )
        .await,
        "`name` must be at most 120 characters."
    );
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::POST,
            "/api/saved/queries",
            Some(r#"{"name":"Q","sql":5,"connectionId":null,"database":null}"#),
        )
        .await,
        "Failed to deserialize the JSON body into the target type: sql: invalid type: integer `5`, expected a string at line 1 column 19"
    );
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::POST,
            "/api/saved/queries",
            Some(r#"{"name":"Q","sql":"select 1","connectionId":5,"database":null}"#),
        )
        .await,
        "Failed to deserialize the JSON body into the target type: connectionId: invalid type: integer `5`, expected a string at line 1 column 45"
    );

    // Patch: absent keeps, null clears, anything else must be a string.
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::PUT,
            "/api/saved/queries/abc",
            Some(r#"{"patch":{"name":5}}"#),
        )
        .await,
        "Failed to deserialize the JSON body into the target type: patch.name: invalid type: integer `5`, expected a string at line 1 column 18"
    );
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::PUT,
            "/api/saved/queries/abc",
            Some(r#"{"id":"abc"}"#),
        )
        .await,
        "Failed to deserialize the JSON body into the target type: missing field `patch` at line 1 column 12"
    );

    // Views: state limits with their custom messages.
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::POST,
            "/api/saved/views",
            Some(r#"{"connectionId":"c","database":"d","schema":"s","table":"t","name":"V","state":{"sort":[],"filters":[],"where":5,"q":null,"hiddenColumns":[]}}"#),
        )
        .await,
        "Failed to deserialize the JSON body into the target type: state.where: invalid type: integer `5`, expected a string at line 1 column 112"
    );
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::POST,
            "/api/saved/views",
            Some(
                &json!({
                    "connectionId": "c",
                    "database": "d",
                    "schema": "s",
                    "table": "t",
                    "name": "V",
                    "state": {
                        "sort": vec![json!({"column": "c", "direction": "asc"}); 21],
                        "filters": [],
                        "where": null,
                        "q": null,
                        "hiddenColumns": [],
                    },
                })
                .to_string()
            ),
        )
        .await,
        "Too many sort columns (max 20)."
    );
    assert_eq!(
        bad_request(
            &state,
            &key,
            Method::POST,
            "/api/saved/views",
            Some(r#"{"connectionId":"c","database":"d","schema":"s","table":"t","name":"V","state":{"sort":[{"column":"c","direction":"up"}],"filters":[],"where":null,"q":null,"hiddenColumns":[]}}"#),
        )
        .await,
        "Failed to deserialize the JSON body into the target type: state.sort[0].direction: unknown variant `up`, expected `asc` or `desc` at line 1 column 118"
    );

    // Unknown view ids are 404.
    let (status, _, _) = send(
        &state,
        Method::DELETE,
        "/api/saved/views/01234567",
        &authed(&key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = send(
        &state,
        Method::DELETE,
        "/api/saved/queries/01234567",
        &authed(&key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn saved_views_report_duplicates_and_the_table_limit_as_conflicts() {
    let dir = TestDir::new("saved-conflicts");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;

    let post = |body: String| {
        let state = state.clone();
        let key = key.clone();
        async move {
            send(
                &state,
                Method::POST,
                "/api/saved/views",
                &authed(&key),
                Some(body.as_str()),
            )
            .await
        }
    };

    let (status, _, _) = post(view_create("t", "Orders")).await;
    assert_eq!(status, StatusCode::OK);

    // A name is unique per table, ignoring case: the second one is a 409.
    let (status, _, bytes) = post(view_create("t", "ORDERS")).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        error_body(&bytes),
        (
            "duplicate_name".to_owned(),
            "A view named \"ORDERS\" already exists for this table.".to_owned()
        )
    );

    // A table holds SAVED_VIEW_MAX_PER_TABLE views; the next one is a 409.
    for index in 1..SAVED_VIEW_MAX_PER_TABLE {
        let (status, _, _) = post(view_create("t", &format!("View {index}"))).await;
        assert_eq!(status, StatusCode::OK, "view {index}");
    }
    let (status, _, bytes) = post(view_create("t", "One too many")).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        error_body(&bytes),
        (
            "too_many_views".to_owned(),
            format!(
                "This table already has {SAVED_VIEW_MAX_PER_TABLE} saved views. Delete one first."
            )
        )
    );

    // The limit is per table: another table accepts a view.
    let (status, _, _) = post(view_create("u", "Orders")).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn saved_requests_refuse_malformed_and_incomplete_bodies() {
    let dir = TestDir::new("saved-json");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/saved/queries",
        &authed(&key),
        Some(r#"{"name":"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error_body(&body).0, "invalid_json");

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/saved/views",
        &authed(&key),
        Some(r#"{"connectionId":"c","database":"d","schema":"s","table":"t","name":"V"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error_body(&body),
        (
            "invalid_request".to_owned(),
            "Failed to deserialize the JSON body into the target type: missing field `state` at line 1 column 71".to_owned()
        )
    );

    // The browser session gate answers before the body is read, so a request with no principal
    // and a broken body is a 401.
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/saved/queries",
        &[("content-type", "application/json")],
        Some(r#"{"sql":5}"#),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(error_body(&body).0, "unauthenticated");
}

#[tokio::test]
async fn saved_requests_reject_blank_query_values() {
    let dir = TestDir::new("saved-query-values");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;

    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/saved/queries?connectionId=",
        &authed(&key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error_body(&body),
        (
            "invalid_request".to_owned(),
            "`connectionId` must not be empty.".to_owned()
        )
    );

    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/saved/views/for-database?connectionId=c&database=",
        &authed(&key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error_body(&body).1, "`database` must not be empty.");
}

#[tokio::test]
async fn saved_queries_and_views_crud() {
    let dir = TestDir::new("saved-crud");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;
    let auth = authed(&key);

    // Queries: create, list, update, delete.
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/saved/queries",
        &auth,
        Some(r#"{"name":"  Monthly  ","sql":"select 1","connectionId":"c1","database":"d"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    let created = json_body(&body);
    assert_eq!(created["name"], "Monthly");
    assert_eq!(created["connectionId"], "c1");
    let id = created["id"].as_str().expect("id").to_owned();

    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/saved/queries?connectionId=c1",
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body).as_array().expect("array").len(), 1);

    // Other connections do not see it.
    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/saved/queries?connectionId=c2",
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(json_body(&body).as_array().expect("array").is_empty());

    let (status, _, body) = send(
        &state,
        Method::PUT,
        &format!("/api/saved/queries/{id}"),
        &auth,
        Some(r#"{"patch":{"name":"Renamed","connectionId":null,"database":null}}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    let updated = json_body(&body);
    assert_eq!(updated["name"], "Renamed");
    assert_eq!(updated["connectionId"], Value::Null);

    let (status, _, body) = send(
        &state,
        Method::DELETE,
        &format!("/api/saved/queries/{id}"),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body), json!({ "ok": true }));

    // Views: create, list, rename, for-database, duplicate, delete.
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/saved/views",
        &auth,
        Some(
            r#"{"connectionId":"c1","database":"d","schema":"public","table":"orders","name":"Open","state":{"sort":[{"column":"id","direction":"desc"}],"filters":[],"where":"id > 1","q":null,"hiddenColumns":["secret","secret"]}}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    let created = json_body(&body);
    assert_eq!(created["name"], "Open");
    assert_eq!(created["state"]["where"], "id > 1");
    assert_eq!(created["state"]["hiddenColumns"], json!(["secret"]));
    let view_id = created["id"].as_str().expect("id").to_owned();

    let table_path = "/api/saved/views?connectionId=c1&database=d&schema=public&table=orders";
    let (status, _, body) = send(&state, Method::GET, table_path, &auth, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body).as_array().expect("array").len(), 1);

    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/saved/views/for-database?connectionId=c1&database=d",
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body).as_array().expect("array").len(), 1);

    // A duplicate name on the same table is refused.
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/saved/views",
        &auth,
        Some(
            r#"{"connectionId":"c1","database":"d","schema":"public","table":"orders","name":"open","state":{"sort":[],"filters":[],"where":null,"q":null,"hiddenColumns":[]}}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        error_body(&body).1,
        "A view named \"open\" already exists for this table."
    );

    let (status, _, body) = send(
        &state,
        Method::PUT,
        &format!("/api/saved/views/{view_id}"),
        &auth,
        Some(r#"{"patch":{"name":"Closed"}}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    assert_eq!(json_body(&body)["name"], "Closed");

    let (status, _, _) = send(
        &state,
        Method::DELETE,
        &format!("/api/saved/views/{view_id}"),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // The deleted view is gone from the list of its table and from the list of its database.
    let (_, _, body) = send(&state, Method::GET, table_path, &auth, None).await;
    assert_eq!(json_body(&body), json!([]));
    let (_, _, body) = send(
        &state,
        Method::GET,
        "/api/saved/views/for-database?connectionId=c1&database=d",
        &auth,
        None,
    )
    .await;
    assert_eq!(json_body(&body), json!([]));
}

#[tokio::test]
async fn saved_queries_keep_the_check_mark() {
    let dir = TestDir::new("saved-check-mark");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;
    let auth = authed(&key);

    // A query without the field is not a check, and the answer says so.
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/saved/queries",
        &auth,
        Some(r#"{"name":"Plain","sql":"select 1"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    assert_eq!(json_body(&body)["check"], false);

    // A check is created with the mark.
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/saved/queries",
        &auth,
        Some(r#"{"name":"Orders","sql":"select 1 where false","check":true}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    let created = json_body(&body);
    assert_eq!(created["check"], true);
    let id = created["id"].as_str().expect("id").to_owned();

    // An update without the field keeps the mark; `false` clears it.
    let (status, _, body) = send(
        &state,
        Method::PUT,
        &format!("/api/saved/queries/{id}"),
        &auth,
        Some(r#"{"patch":{"sql":"select 2"}}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    assert_eq!(json_body(&body)["check"], true);

    let (status, _, body) = send(
        &state,
        Method::PUT,
        &format!("/api/saved/queries/{id}"),
        &auth,
        Some(r#"{"patch":{"check":false}}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    assert_eq!(json_body(&body)["check"], false);

    // A value that is no boolean is refused.
    let message = bad_request(
        &state,
        &key,
        Method::PUT,
        &format!("/api/saved/queries/{id}"),
        Some(r#"{"patch":{"check":"yes"}}"#),
    )
    .await;
    assert!(message.contains("expected a boolean"), "{message}");

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/saved/queries",
        &auth,
        Some(r#"{"name":"Held","sql":"select 1 where false","check":true}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));

    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/saved/queries?connectionId=c1",
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let listed = json_body(&body);
    let mark = |name: &str| {
        listed
            .as_array()
            .expect("array")
            .iter()
            .find(|query| query["name"] == name)
            .expect("listed")["check"]
            .clone()
    };
    assert_eq!(mark("Held"), json!(true));
    assert_eq!(mark("Orders"), json!(false));
    assert_eq!(mark("Plain"), json!(false));

    // A file that was saved before the field existed reads as not a check.
    std::fs::write(
        dir.path().join("saved-queries.json"),
        r#"{"version":1,"queries":[{"id":"abc12345","name":"Old","sql":"select 1","connectionId":null,"database":null,"createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}]}"#,
    )
    .expect("write works");
    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/saved/queries?connectionId=c1",
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        json_body(&body),
        json!([{
            "id": "abc12345",
            "name": "Old",
            "sql": "select 1",
            "connectionId": null,
            "database": null,
            "check": false,
            "createdAt": "2026-01-01T00:00:00.000Z",
            "updatedAt": "2026-01-01T00:00:00.000Z",
        }])
    );
}

#[tokio::test]
async fn saved_responses_are_plain_json_and_a_damaged_file_is_refused() {
    let dir = TestDir::new("saved-damaged");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;
    let auth = authed(&key);

    let (status, headers, body) = send(
        &state,
        Method::GET,
        "/api/saved/queries?connectionId=c1",
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers["content-type"].to_str().expect("text"),
        "application/json"
    );
    assert_eq!(json_body(&body), json!([]));

    // A saved file that holds bytes which are not UTF-8 is refused, and a save leaves it as it is.
    let path = dir.path().join("saved-queries.json");
    let bytes =
        b"{\"version\":1,\"queries\":[{\"id\":\"abcd1234\",\"name\":\"caf\xe9\"}]}".to_vec();
    std::fs::write(&path, &bytes).expect("write works");
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/saved/queries",
        &auth,
        Some(r#"{"name":"New","sql":"select 1"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error_body(&body).0, "internal");
    assert_eq!(std::fs::read(&path).expect("read works"), bytes);
}
