//! The explorer: the read routes against a live schema, the reference lookups and their labels,
//! and the validation of their query parameters and bodies.

use super::*;

/// The oid that a catalog query returns for `name` in `schema`. The query takes the name and the
/// schema as `$1` and `$2`, and returns the oid as `oid`.
async fn catalog_oid(pool: &Pool, sql: &str, name: &str, schema: &str) -> i32 {
    let mut connection = pool.get().await.expect("a connection");
    connection
        .query_one(sql, &[(&name, Type::TEXT), (&schema, Type::TEXT)])
        .await
        .expect("catalog oid")
        .get("oid")
        .expect("an oid")
}

#[tokio::test]
async fn explorer_reference_labels_refuses_malformed_and_invalid_bodies() {
    let dir = TestDir::new("explorer-json");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;
    let path = "/api/explorer/reference-labels";
    let body = |values: Value| {
        json!({
            "connectionId": "c", "database": "d", "schema": "s", "table": "t",
            "column": "id", "values": values,
        })
        .to_string()
    };

    let (status, _, response) = send(
        &state,
        Method::POST,
        path,
        &authed(&key),
        Some(r#"{"connectionId":"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error_body(&response).0, "invalid_json");

    let (status, _, response) = send(
        &state,
        Method::POST,
        path,
        &authed(&key),
        Some(&json!({"connectionId": "c"}).to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (code, message) = error_body(&response);
    assert_eq!(code, "invalid_request");
    assert!(message.contains("missing field `database`"), "{message}");

    let (status, _, response) = send(
        &state,
        Method::POST,
        path,
        &authed(&key),
        Some(&body(Value::Array(vec![Value::from("1"); 1001]))),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error_body(&response).1,
        "`values` can have at most 1000 items."
    );

    let (status, _, response) = send(
        &state,
        Method::POST,
        path,
        &authed(&key),
        Some(&body(json!(["1", "x".repeat(501)]))),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error_body(&response).1,
        "`values[1]` must be 500 characters or fewer."
    );

    let (status, _, response) = send(
        &state,
        Method::POST,
        path,
        &authed(&key),
        Some(&body(json!([5]))),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        error_body(&response).1.contains("invalid type"),
        "{}",
        error_body(&response).1
    );

    // No principal: the 401 comes before the body is read.
    let (status, _, response) = send(
        &state,
        Method::POST,
        path,
        &[("content-type", "application/json")],
        Some(r#"{"connectionId":"#),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(error_body(&response).0, "unauthenticated");
}

#[tokio::test]
async fn explorer_validation() {
    let dir = TestDir::new("explorer-validation");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;

    // A missing query parameter is a 400 that names it.
    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/explorer/schemas?database=d",
        &authed(&key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error_body(&body),
        (
            "invalid_request".to_owned(),
            "Failed to deserialize query string: missing field `connectionId`".to_owned()
        )
    );
    // Numbers are read as typed numbers: a word is not a number.
    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/explorer/lookup-references?connectionId=c&database=d&schema=s&table=t&column=c&search=x&limit=abc",
        &authed(&key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error_body(&body),
        (
            "invalid_request".to_owned(),
            "Failed to deserialize query string: limit: invalid digit found in string".to_owned()
        )
    );
    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/explorer/object-definition?connectionId=c&database=d&kind=nope&oid=1",
        &authed(&key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error_body(&body).1,
        "Failed to deserialize query string: kind: unknown variant `nope`, expected `function` or `type`"
    );
    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/explorer/lookup-references?connectionId=c&database=d&schema=s&table=t&column=c&search=x&limit=0",
        &authed(&key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error_body(&body),
        (
            "invalid_request".to_owned(),
            "`limit` must be from 1 to 100.".to_owned()
        )
    );
    // A missing enum names the parameter.
    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/explorer/object-definition?connectionId=c&database=d&oid=1",
        &authed(&key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error_body(&body),
        (
            "invalid_request".to_owned(),
            "Failed to deserialize query string: missing field `kind`".to_owned()
        )
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn explorer_reads_against_live_postgres() {
    let Some(url) = support::test_database_url() else {
        return;
    };
    let target = support::pg_target(&url);
    let dir = TestDir::new("explorer-reads");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;
    let auth = authed(&key);
    let pool = support::pool(&url);
    let schema = unique("ex");
    let _cleanup = Cleanup::new(
        &url,
        vec![format!("DROP SCHEMA IF EXISTS {schema} CASCADE")],
    );
    support::run(
        &pool,
        &format!(
            "CREATE SCHEMA {schema}; \
             CREATE TABLE {schema}.parent (id serial PRIMARY KEY, name text NOT NULL); \
             CREATE TABLE {schema}.child (id serial PRIMARY KEY, parent_id integer NOT NULL REFERENCES {schema}.parent(id), note text); \
             INSERT INTO {schema}.parent (name) VALUES ('one'), ('two'); \
             INSERT INTO {schema}.child (parent_id, note) VALUES (1, 'first'); \
             CREATE VIEW {schema}.parents_view AS SELECT * FROM {schema}.parent; \
             CREATE FUNCTION {schema}.shout(text) RETURNS text AS $$ SELECT upper($1) $$ LANGUAGE sql; \
             CREATE TYPE {schema}.mood AS ENUM ('ok', 'bad');"
        ),
    )
    .await;
    let created = seed_connection(&state, &key, &url, "live", false).await;
    let connection_id = created["id"].as_str().expect("id").to_owned();
    let database = &target.database;

    // Schemas list the new schema.
    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!("/api/explorer/schemas?connectionId={connection_id}&database={database}"),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    assert!(
        json_body(&body)
            .as_array()
            .expect("array")
            .iter()
            .any(|schema_json| schema_json["name"] == schema)
    );

    // Schema objects and relations.
    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!(
            "/api/explorer/schema-objects?connectionId={connection_id}&database={database}&schema={schema}"
        ),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    assert!(
        !json_body(&body)["relations"]
            .as_array()
            .expect("relations")
            .is_empty()
    );

    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!("/api/explorer/relations?connectionId={connection_id}&database={database}"),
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
            .any(|relation| relation["schema"] == schema && relation["name"] == "child")
    );

    // Relation details and the DDL of a table.
    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!(
            "/api/explorer/relation-details?connectionId={connection_id}&database={database}&schema={schema}&table=child"
        ),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    let details = json_body(&body);
    assert_eq!(details["name"], "child");
    assert_eq!(details["columns"].as_array().expect("columns").len(), 3);

    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!(
            "/api/explorer/relation-ddl?connectionId={connection_id}&database={database}&schema={schema}&table=child"
        ),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    assert_eq!(
        json_body(&body),
        json!(format!(
            "CREATE SEQUENCE \"{schema}\".\"child_id_seq\" AS integer;\n\n\
             CREATE TABLE \"{schema}\".\"child\" (\n  \"id\" integer DEFAULT nextval('{schema}.child_id_seq'::regclass) NOT NULL,\n  \"parent_id\" integer NOT NULL,\n  \"note\" text,\n  CONSTRAINT \"child_pkey\" PRIMARY KEY (id),\n  CONSTRAINT \"child_parent_id_fkey\" FOREIGN KEY (parent_id) REFERENCES {schema}.parent(id)\n);\n\n\
             ALTER SEQUENCE \"{schema}\".\"child_id_seq\" OWNED BY \"{schema}\".\"child\".\"id\";\n"
        ))
    );

    // Function and type definitions resolve by oid, and each one is its whole text.
    let oid = catalog_oid(
        &pool,
        "SELECT p.oid::int AS oid FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace WHERE p.proname = $1 AND n.nspname = $2",
        "shout",
        &schema,
    )
    .await;
    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!(
            "/api/explorer/object-definition?connectionId={connection_id}&database={database}&kind=function&oid={oid}"
        ),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    assert_eq!(
        json_body(&body),
        json!(format!(
            "CREATE OR REPLACE FUNCTION {schema}.shout(text)\n RETURNS text\n LANGUAGE sql\nAS $function$ SELECT upper($1) $function$;\n"
        ))
    );
    let type_oid = catalog_oid(
        &pool,
        "SELECT t.oid::int AS oid FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace WHERE t.typname = $1 AND n.nspname = $2",
        "mood",
        &schema,
    )
    .await;
    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!(
            "/api/explorer/object-definition?connectionId={connection_id}&database={database}&kind=type&oid={type_oid}"
        ),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    assert_eq!(
        json_body(&body),
        json!(format!(
            "CREATE TYPE \"{schema}\".\"mood\" AS ENUM (\n  'ok',\n  'bad'\n);\n"
        ))
    );

    // Completion schema and the database overview.
    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!(
            "/api/explorer/completion-schema?connectionId={connection_id}&database={database}"
        ),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(json_body(&body).get("tables").is_some());

    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!(
            "/api/databases/{database}/overview?connectionId={connection_id}&database={database}"
        ),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(json_body(&body).get("counts").is_some());

    // Missing objects are 404 `not_found`, with the text of the catalog read.
    let missing = [
        (
            format!(
                "/api/explorer/relation-details?connectionId={connection_id}&database={database}&schema={schema}&table=nope"
            ),
            format!("Relation {schema}.nope does not exist"),
        ),
        (
            format!(
                "/api/explorer/relation-ddl?connectionId={connection_id}&database={database}&schema={schema}&table=nope"
            ),
            format!("Relation {schema}.nope does not exist"),
        ),
        (
            format!(
                "/api/explorer/object-definition?connectionId={connection_id}&database={database}&kind=function&oid=1"
            ),
            "Function not found".to_owned(),
        ),
        (
            format!(
                "/api/explorer/object-definition?connectionId={connection_id}&database={database}&kind=type&oid=1"
            ),
            "Type not found".to_owned(),
        ),
        (
            format!(
                "/api/explorer/lookup-references?connectionId={connection_id}&database={database}&schema={schema}&table=parent&column=nope&search=o&limit=10"
            ),
            format!("Column \"nope\" not found in \"{schema}\".\"parent\""),
        ),
    ];
    for (path, message) in missing {
        let (status, _, body) = send(&state, Method::GET, &path, &auth, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        let error = json_body(&body);
        assert_eq!(error["error"]["code"], "not_found", "{path}");
        assert_eq!(error["error"]["message"], message, "{path}");
    }

    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!(
            "/api/explorer/diagram?connectionId={connection_id}&database={database}&schema={schema}"
        ),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    let diagram = json_body(&body);
    assert!(
        diagram["tables"]
            .as_array()
            .expect("tables")
            .iter()
            .any(|table| table["name"] == "child")
    );
    assert!(
        !diagram["foreignKeys"]
            .as_array()
            .expect("foreignKeys")
            .is_empty()
    );

    // Lookup references and labels on the foreign key.
    let (status, _, body) = send(
        &state,
        Method::GET,
        &format!(
            "/api/explorer/lookup-references?connectionId={connection_id}&database={database}&schema={schema}&table=parent&column=id&search=o&limit=10"
        ),
        &auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    assert!(
        !json_body(&body)["items"]
            .as_array()
            .expect("items")
            .is_empty()
    );

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/explorer/reference-labels",
        &auth,
        Some(
            &json!({
                "connectionId": connection_id,
                "database": database,
                "schema": schema,
                "table": "parent",
                "column": "id",
                "values": ["1", "2"],
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", support::text_body(&body));
    assert_eq!(
        json_body(&body)["items"].as_array().expect("items").len(),
        2
    );

    pool.close().await;
}
