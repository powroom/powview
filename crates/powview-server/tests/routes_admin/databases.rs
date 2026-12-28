//! Database create, alter and drop: the body checks, the live statements, the dry run, and the
//! export status that reports the pg_dump the server would run.

use super::*;

/// The create body for the connection `c`, with a complete draft named `n` and `changes` applied.
fn create(changes: Value) -> String {
    json!({"connectionId": "c", "draft": database_draft("n", changes)}).to_string()
}

/// The create body for the connection `c`, with the draft field `field` left out.
fn create_without(field: &str) -> String {
    json!({"connectionId": "c", "draft": drop_field(database_draft("n", json!({})), field)})
        .to_string()
}

/// The alter body for the connection `c`, with a complete desired state for database `n` owned by
/// `o`, and `changes` applied.
fn alter(changes: Value) -> String {
    json!({"connectionId": "c", "desired": database_desired("n", "o", changes)}).to_string()
}

#[tokio::test]
async fn database_validation() {
    let dir = TestDir::new("db-validation");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;

    // Keys and types: serde names the missing key or the mistyped value.
    refused_with(
        &state,
        &key,
        Method::POST,
        "/api/databases",
        "{}",
        "missing field `connectionId`",
    )
    .await;
    refused_with(
        &state,
        &key,
        Method::POST,
        "/api/databases",
        &json!({"connectionId": "c"}).to_string(),
        "missing field `draft`",
    )
    .await;
    refused_with(
        &state,
        &key,
        Method::POST,
        "/api/databases",
        &create_without("name"),
        "missing field `name`",
    )
    .await;
    refused_with(
        &state,
        &key,
        Method::POST,
        "/api/databases",
        &create_without("allowConnections"),
        "missing field `allowConnections`",
    )
    .await;
    refused_with(
        &state,
        &key,
        Method::POST,
        "/api/databases",
        &create(json!({"owner": 5})),
        "invalid type",
    )
    .await;
    refused_with(
        &state,
        &key,
        Method::POST,
        "/api/databases",
        &create(json!({"strategy": "zip"})),
        "unknown variant `zip`",
    )
    .await;
    refused_with(
        &state,
        &key,
        Method::POST,
        "/api/databases",
        &create(json!({"settings": [{"name": 5, "value": "b"}]})),
        "invalid type",
    )
    .await;

    // Lengths and counts.
    refused_with(
        &state,
        &key,
        Method::POST,
        "/api/databases",
        &create(json!({"name": "x".repeat(64)})),
        "draft.name: a name must be at most 63 bytes.",
    )
    .await;
    refused_as(
        &state,
        &key,
        Method::POST,
        "/api/databases",
        &create(json!({"settings": vec![json!({"name": "a", "value": "b"}); 101]})),
        "`settings` can have at most 100 items.",
    )
    .await;

    // A nullable field must be present; `null` is the server default.
    refused_with(
        &state,
        &key,
        Method::POST,
        "/api/databases",
        &create_without("localeProvider"),
        "missing field `localeProvider`",
    )
    .await;

    // Integer bounds: serde reads the i32 range for the connection limit.
    for limit in [
        json!(-2147483649i64),
        json!(2147483648i64),
        json!(1.5),
        json!("5"),
    ] {
        refused_with(
            &state,
            &key,
            Method::POST,
            "/api/databases",
            &create(json!({"connectionLimit": limit})),
            "expected i32",
        )
        .await;
    }
    refused_with(
        &state,
        &key,
        Method::POST,
        "/api/databases",
        &create(json!({"oid": 1.5})),
        "expected i64",
    )
    .await;

    // Alter.
    refused_with(
        &state,
        &key,
        Method::PUT,
        "/api/databases/n",
        &json!({"connectionId": "c"}).to_string(),
        "missing field `desired`",
    )
    .await;
    refused_with(
        &state,
        &key,
        Method::PUT,
        "/api/databases/n",
        &alter(json!({"owner": ""})),
        "desired.owner: a name must not be empty.",
    )
    .await;
    refused_with(
        &state,
        &key,
        Method::PUT,
        "/api/databases/n",
        &alter(json!({"connectionLimit": 1.5})),
        "expected i32",
    )
    .await;
    refused_with(
        &state,
        &key,
        Method::PUT,
        "/api/databases/n",
        &json!({
            "connectionId": "c",
            "desired": drop_field(database_desired("n", "o", json!({})), "comment"),
        })
        .to_string(),
        "missing field `comment`",
    )
    .await;
    refused_as(
        &state,
        &key,
        Method::PUT,
        "/api/databases/n",
        &alter(json!({"settings": vec![json!({"name": "a", "value": "b"}); 501]})),
        "`settings` can have at most 500 items.",
    )
    .await;

    // A trailing slash names no database: no route matches it.
    let (status, _, _) = send(
        &state,
        Method::DELETE,
        "/api/databases/",
        &authed(&key),
        Some(&json!({"connectionId": "c", "force": false}).to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // An empty segment (`//`) matches the name parameter, which must not be empty.
    refused_as(
        &state,
        &key,
        Method::GET,
        "/api/databases//overview?connectionId=c",
        "",
        "Invalid URL: a name must not be empty.",
    )
    .await;

    // Drop needs a boolean force.
    refused_with(
        &state,
        &key,
        Method::DELETE,
        "/api/databases/n",
        &json!({"connectionId": "c"}).to_string(),
        "missing field `force`",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn databases_crud_against_live_postgres() {
    let Some(url) = support::test_database_url() else {
        return;
    };
    let target = support::pg_target(&url);
    let dir = TestDir::new("db-crud");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;
    let auth = authed(&key);
    let created = seed_connection(&state, &key, &url, "live", false).await;
    let connection_id = created["id"].as_str().expect("id").to_owned();

    let name = unique("db");
    let renamed = format!("{name}_renamed");
    let _cleanup = Cleanup::new(
        &url,
        vec![
            format!("DROP DATABASE IF EXISTS \"{name}\""),
            format!("DROP DATABASE IF EXISTS \"{renamed}\""),
        ],
    );

    // Create with options: owner, comment, limit.
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/databases",
        &auth,
        Some(
            &json!({
                "connectionId": connection_id,
                "draft": database_draft(&name, json!({
                    "owner": target.user,
                    "connectionLimit": 7,
                    "comment": "Created by the test",
                })),
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    let created_db = json_body(&body);
    assert_eq!(created_db["ok"], true);
    assert!(created_db["ran"].as_u64().expect("ran") >= 2);

    // The new database is listed, with its options and create options intact.
    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!("/api/databases?connectionId={connection_id}"),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let found = json_body(&body)
        .as_array()
        .expect("array")
        .iter()
        .find(|database| database["name"] == name)
        .expect("created database is listed")
        .clone();
    assert_eq!(found["owner"], target.user);
    assert_eq!(found["connectionLimit"], 7);
    assert_eq!(found["comment"], "Created by the test");

    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!("/api/database-create-options?connectionId={connection_id}"),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let options = json_body(&body);
    assert!(
        !options["encodings"]
            .as_array()
            .expect("encodings")
            .is_empty()
    );

    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!(
            "/api/server-info?connectionId={connection_id}&database={}",
            target.database
        ),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let info = json_body(&body);
    assert!(!info["version"].as_str().expect("version").is_empty());
    assert_eq!(info["canCreateDatabase"], true);
    // The keys of the server info body, sorted.
    let mut keys = support::keys(&info);
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "canCreateDatabase",
            "database",
            "databaseSize",
            "encoding",
            "isSuperuser",
            "readOnly",
            "startedAt",
            "timezone",
            "user",
            "version",
            "versionShort",
        ]
    );

    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!("/api/databases/{name}/overview?connectionId={connection_id}"),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let overview = json_body(&body);
    assert!(overview.get("counts").is_some());
    assert!(overview.get("extensions").is_some());

    let (status, _, body) = send(
        &state,
        Method::PUT,
        &format!("/api/databases/{name}"),
        &auth,
        Some(
            &json!({
                "connectionId": connection_id,
                "desired": database_desired(&renamed, &target.user, json!({"comment": "Renamed"})),
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    assert_eq!(json_body(&body)["ok"], true);

    // Renaming the connection's default database is refused. The new name is refused before any
    // statement runs, so nothing is renamed.
    let default_renamed = format!("{}_moved", target.database);
    let (status, _, body) = send(
        &state,
        Method::PUT,
        &format!("/api/databases/{}", target.database),
        &auth,
        Some(
            &json!({
                "connectionId": connection_id,
                "desired": database_desired(&default_renamed, &target.user, json!({})),
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error_body(&body),
        (
            "invalid_request".to_owned(),
            "This is the connection's default database. Change the connection's database first."
                .to_owned()
        )
    );

    // A read-only connection cannot change anything.
    let read_only = seed_connection(&state, &key, &url, "live-ro", true).await;
    let read_only_id = read_only["id"].as_str().expect("id");
    let (status, _, body) = send(
        &state,
        Method::PUT,
        &format!("/api/databases/{renamed}"),
        &auth,
        Some(
            &json!({
                "connectionId": read_only_id,
                "desired": database_desired(&renamed, &target.user, json!({"comment": null})),
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(error_body(&body).0, "read_only");
    assert_eq!(error_body(&body).1, "This connection is read-only.");

    // A duplicate name is refused before anything runs.
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/databases",
        &auth,
        Some(
            &json!({
                "connectionId": connection_id,
                "draft": database_draft(&renamed, json!({})),
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error_body(&body).0, "invalid_request");
    assert_eq!(error_body(&body).1, "The name is already used.");

    // Drop the renamed database.
    let (status, _, body) = send(
        &state,
        Method::DELETE,
        &format!("/api/databases/{renamed}"),
        &auth,
        Some(&json!({"connectionId": connection_id, "force": false}).to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    assert_eq!(json_body(&body)["ok"], true);

    // Dropping a missing database reports the SQL error in the result.
    let (status, _, body) = send(
        &state,
        Method::DELETE,
        &format!("/api/databases/{}", unique("missing")),
        &auth,
        Some(&json!({"connectionId": connection_id, "force": false}).to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let missing = json_body(&body);
    assert_eq!(missing["ok"], false);
    assert_eq!(missing["error"]["code"], "3D000");
}

#[tokio::test]
async fn database_oid_range_is_refused_by_core() {
    let Some(url) = support::test_database_url() else {
        return;
    };
    let dir = TestDir::new("db-oid");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;
    let created = seed_connection(&state, &key, &url, "oid", false).await;
    let connection_id = created["id"].as_str().expect("id").to_owned();
    let name = unique("db_oid");

    // An object id of 0 or -1 is outside 1 to 4294967295, and so is one past the top. Core checks
    // the range, so the refusal comes after the connection is opened.
    for oid in [json!(0), json!(-1), json!(4294967296i64)] {
        let body = json!({
            "connectionId": connection_id,
            "draft": database_draft(&name, json!({"oid": oid})),
        })
        .to_string();
        // PostgreSQL 14 takes no object id at all, so its answer names that problem too.
        refused_with(
            &state,
            &key,
            Method::POST,
            "/api/databases",
            &body,
            "OID must be a whole number from 1 to 4294967295.",
        )
        .await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn export_status() {
    let dir = TestDir::new("export-status");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let auth = authed(&key);

    // The version is the one that the pg_dump named by the setting reports.
    let script =
        support::program::write_script(dir.path(), "pg_dump", "echo 'pg_dump (PostgreSQL) 17.4'");
    let script = script.to_str().expect("a UTF-8 path");
    let found = support::state_with(&dir, |config| {
        config.pg_tools = powview_core::config::PgToolPaths::from_values(Some(script), None);
    })
    .await;
    let (status, _, body) = send(
        &found,
        Method::GET,
        "/api/export/database/status",
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let status_body = json_body(&body);
    assert_eq!(status_body["version"], "17.4");
    assert_eq!(status_body["problem"], Value::Null);

    // A setting that names a file which does not exist says why the export cannot run.
    let missing = support::state_with(&dir, |config| {
        config.pg_tools =
            powview_core::config::PgToolPaths::from_values(Some("/nonexistent/pg_dump"), None);
    })
    .await;
    let (status, _, body) = send(
        &missing,
        Method::GET,
        "/api/export/database/status",
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let status_body = json_body(&body);
    assert_eq!(status_body["version"], Value::Null);
    assert_eq!(
        status_body["problem"],
        "POWVIEW_PG_DUMP points to /nonexistent/pg_dump, which is not an executable file."
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn alter_runs_every_statement_after_its_client_leaves() {
    let Some(url) = support::test_database_url() else {
        return;
    };
    let dir = TestDir::new("alter-client-leaves");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;
    let connection =
        support::seed_live_connection(&dir, &url, "Alter leaves", AiAccess::Write).await;
    let pool = support::pool(&url);
    let name = unique("alter_left");
    let _cleanup = Cleanup::new(&url, vec![format!("DROP DATABASE IF EXISTS \"{name}\"")]);
    support::run(
        &pool,
        &format!("CREATE DATABASE \"{name}\" TEMPLATE template0"),
    )
    .await;

    // A row lock on the database's `pg_database` row makes the alter's first statement wait. The
    // row is not changed, so the waiting statement can update it after the commit.
    let mut holder = pool.get().await.expect("a connection");
    holder.batch("BEGIN").await.expect("the transaction starts");
    let locked = format!("SELECT 1 FROM pg_database WHERE datname = '{name}' FOR UPDATE");
    holder
        .execute(locked.as_str())
        .await
        .expect("the row is locked");

    let (address, server) = support::serve(&state).await;
    let body = json!({
        "connectionId": connection.id,
        "desired": database_desired(&name, &connection.user, json!({
            "comment": "left behind",
            "connectionLimit": 7,
        })),
    })
    .to_string();
    let socket = support::send_and_leave(
        address,
        "PUT",
        &format!("/api/databases/{name}"),
        &[(LOCAL_KEY, &key)],
        &body,
    )
    .await;
    support::wait_until("the first statement waits for the lock", async || {
        support::running_with_marker(&pool, &name).await == "1"
    })
    .await;
    drop(socket);
    holder
        .batch("COMMIT")
        .await
        .expect("the transaction commits");
    holder.release();

    // The statement after the waiting one runs although the client is gone.
    support::wait_until("the later statement runs", async || {
        support::value(
            &pool,
            &format!(
                "select coalesce(shobj_description(oid, 'pg_database'), '') \
                 from pg_database where datname = '{name}'"
            ),
        )
        .await
            == "left behind"
    })
    .await;
    server.abort();
    let limit = support::value(
        &pool,
        &format!("select datconnlimit::text from pg_database where datname = '{name}'"),
    )
    .await;
    assert_eq!(limit, "7");
    support::run(&pool, &format!("DROP DATABASE \"{name}\"")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn dry_run_plans_each_admin_change_and_changes_nothing() {
    let Some(url) = support::test_database_url() else {
        return;
    };
    let target = support::pg_target(&url);
    let dir = TestDir::new("dry-run");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;
    let auth = authed(&key);
    let created = seed_connection(&state, &key, &url, "dry", false).await;
    let connection_id = created["id"].as_str().expect("id").to_owned();
    let listed = |body: &[u8]| json_body(body).as_array().expect("a list").clone();
    let list_path = format!("/api/databases?connectionId={connection_id}");

    // CREATE: the preview lists the statements and creates nothing.
    let name = unique("dry_db");
    let role = unique("dry_role");
    let _cleanup = Cleanup::new(
        &url,
        vec![
            format!("DROP DATABASE IF EXISTS \"{name}\""),
            format!("DROP ROLE IF EXISTS \"{role}\""),
        ],
    );
    let create_body = |dry_run: bool, connection: &str| {
        json!({
            "connectionId": connection,
            "dryRun": dry_run,
            "draft": database_draft(&name, json!({"comment": "Planned"})),
        })
        .to_string()
    };
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/databases",
        &auth,
        Some(&create_body(true, &connection_id)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    let preview = json_body(&body);
    assert_eq!(preview["ok"], true);
    assert_eq!(preview["ran"], 0);
    let planned = json!([
        format!("CREATE DATABASE \"{name}\""),
        format!("COMMENT ON DATABASE \"{name}\" IS 'Planned'"),
    ]);
    assert_eq!(preview["statements"], planned);
    let (_, _, body) = send(&state, Method::GET, &list_path, &auth, None).await;
    assert!(!listed(&body).iter().any(|db| db["name"] == name));

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/databases",
        &auth,
        Some(&create_body(false, &connection_id)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    assert_eq!(json_body(&body)["statements"], planned);
    let (_, _, body) = send(&state, Method::GET, &list_path, &auth, None).await;
    let db = listed(&body)
        .into_iter()
        .find(|db| db["name"] == name)
        .expect("the database is created");
    let owner = db["owner"].as_str().expect("owner").to_owned();
    assert_eq!(owner, target.user);

    // ALTER: the preview names the comment change and leaves the stored comment as it is.
    let alter_body = |dry_run: bool| {
        json!({
            "connectionId": connection_id,
            "dryRun": dry_run,
            "desired": database_desired(&name, &owner, json!({"comment": "Changed"})),
        })
        .to_string()
    };
    let (status, _, body) = send(
        &state,
        Method::PUT,
        &format!("/api/databases/{name}"),
        &auth,
        Some(&alter_body(true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    assert_eq!(
        json_body(&body)["statements"],
        json!([format!("COMMENT ON DATABASE \"{name}\" IS 'Changed'")])
    );
    let (_, _, body) = send(&state, Method::GET, &list_path, &auth, None).await;
    let db = listed(&body)
        .into_iter()
        .find(|db| db["name"] == name)
        .expect("the database is listed");
    assert_eq!(db["comment"], "Planned");

    // DROP: the preview names the statement and drops nothing.
    let drop_body = |dry_run: bool| {
        json!({"connectionId": connection_id, "force": false, "dryRun": dry_run}).to_string()
    };
    let (status, _, body) = send(
        &state,
        Method::DELETE,
        &format!("/api/databases/{name}"),
        &auth,
        Some(&drop_body(true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    assert_eq!(
        json_body(&body)["statements"],
        json!([format!("DROP DATABASE \"{name}\"")])
    );
    let (_, _, body) = send(&state, Method::GET, &list_path, &auth, None).await;
    assert!(listed(&body).iter().any(|db| db["name"] == name));
    let (status, _, body) = send(
        &state,
        Method::DELETE,
        &format!("/api/databases/{name}"),
        &auth,
        Some(&drop_body(false)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    assert_eq!(json_body(&body)["ok"], true);
    let (_, _, body) = send(&state, Method::GET, &list_path, &auth, None).await;
    assert!(!listed(&body).iter().any(|db| db["name"] == name));

    // A refused draft is refused the same way with and without dryRun.
    let refused_body = |dry_run: bool| {
        json!({
            "connectionId": connection_id,
            "dryRun": dry_run,
            "draft": database_draft(&name, json!({"connectionLimit": -1})),
        })
        .to_string()
    };
    let (preview_status, _, preview_body) = send(
        &state,
        Method::POST,
        "/api/databases",
        &auth,
        Some(&refused_body(true)),
    )
    .await;
    let (run_status, _, run_body) = send(
        &state,
        Method::POST,
        "/api/databases",
        &auth,
        Some(&refused_body(false)),
    )
    .await;
    assert_eq!(preview_status, StatusCode::BAD_REQUEST);
    assert_eq!(preview_status, run_status);
    assert_eq!(error_body(&preview_body), error_body(&run_body));

    // A role preview hides the password verifier and creates nothing.
    let role_body = |dry_run: bool| {
        json!({
            "connectionId": connection_id,
            "dryRun": dry_run,
            "draft": role_draft(&role, json!({"password": "dry-secret"})),
        })
        .to_string()
    };
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/roles",
        &auth,
        Some(&role_body(true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    let role_preview = json_body(&body);
    assert_eq!(role_preview["ran"], 0);
    let text = role_preview.to_string();
    assert!(text.contains("'********'"), "{text}");
    assert!(!text.contains("SCRAM-SHA-256$"), "{text}");
    assert!(!text.contains("dry-secret"), "{text}");
    let (_, _, body) = send(
        &state,
        Method::GET,
        &format!("/api/roles?connectionId={connection_id}"),
        &auth,
        None,
    )
    .await;
    assert!(
        !json_body(&body)
            .as_array()
            .expect("a list")
            .iter()
            .any(|item| item["name"] == role),
        "a preview creates no role"
    );

    // A read-only connection is refused with 403 even for a preview.
    let read_only = seed_connection(&state, &key, &url, "dry-ro", true).await;
    let read_only_id = read_only["id"].as_str().expect("id").to_owned();
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/databases",
        &auth,
        Some(&create_body(true, &read_only_id)),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "{}",
        support::text_body(&body)
    );
}
