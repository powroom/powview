//! Request bodies and query values: JSON bodies whatever the content type, empty bodies and empty query values.

use super::*;

#[tokio::test]
async fn v1_bodies_are_read_as_json_whatever_the_content_type() {
    let dir = TestDir::new("content-type-free");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;
    let body = r#"{"host":"db.invalid","database":"shop","user":"app"}"#;

    for content_type in [
        Some("application/x-www-form-urlencoded"),
        Some("text/plain"),
        None,
    ] {
        let mut headers = vec![("x-powview-local-key", key.as_str())];
        if let Some(content_type) = content_type {
            headers.push(("content-type", content_type));
        }
        let (status, _, bytes) = send(
            &state,
            Method::POST,
            "/api/v1/connections",
            &headers,
            Some(body),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "{content_type:?}: {}",
            String::from_utf8_lossy(&bytes)
        );
    }

    // The text is still read as JSON: a malformed body is an invalid_json whatever the type.
    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/connections",
        &[
            ("x-powview-local-key", &key),
            ("content-type", "application/x-www-form-urlencoded"),
        ],
        Some("host=db.invalid&database=shop"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&bytes)["error"]["code"], "invalid_json");
}

#[tokio::test]
async fn v1_an_empty_body_is_an_empty_object() {
    let dir = TestDir::new("empty-body");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;
    let created = seed_connection(&dir, connection_input("Shop", AiAccess::Off, false)).await;
    let path = format!("/api/v1/connections/{}", created.id);

    // Every field of a PATCH is optional, so an empty body changes nothing.
    for body in ["", " \n\t "] {
        let (status, _, bytes) = send(
            &state,
            Method::PATCH,
            &path,
            &[("x-powview-local-key", &key)],
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(json_body(&bytes)["name"], "Shop", "{body:?}");
    }

    // A route with a required field names the field that is missing.
    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/query",
        &[("x-powview-local-key", &key)],
        Some(""),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&bytes)["error"]["code"], "invalid_request");
    let message = json_body(&bytes)["error"]["message"]
        .as_str()
        .expect("message")
        .to_owned();
    assert!(message.contains("missing field `connection`"), "{message}");
}

#[tokio::test]
async fn v1_an_empty_query_value_is_absent_and_a_wrong_one_is_a_400() {
    let dir = TestDir::new("empty-query");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;
    let created = seed_connection(&dir, connection_input("Shop", AiAccess::Off, false)).await;
    let id = created.id;

    // An empty value is no value: the request reaches the database, which is not
    // running here, so the answer is the database error and not a query error.
    for path in [
        format!("/api/v1/connections/{id}/schemas?database="),
        format!("/api/v1/connections/{id}/tables?schema=&database="),
        format!("/api/v1/connections/{id}/tables/public/t?database="),
    ] {
        let (status, _, bytes) = send(
            &state,
            Method::GET,
            &path,
            &[("x-powview-local-key", &key)],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(
            json_body(&bytes)["error"]["code"],
            "database_error",
            "{path}"
        );
    }
    let (status, _, bytes) = send(
        &state,
        Method::GET,
        "/api/v1/audit?limit=",
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(std::str::from_utf8(&bytes).expect("utf8"), "[]");

    let long_name = "d".repeat(64);
    for (path, message) in [
        (
            "/api/v1/audit?limit=abc".to_owned(),
            "invalid digit found in string",
        ),
        (
            "/api/v1/audit?limit=0".to_owned(),
            "`limit` must be from 1 to 1000.",
        ),
        (
            format!("/api/v1/connections/{id}/schemas?database={long_name}"),
            "must be at most 63 bytes",
        ),
    ] {
        let (status, _, bytes) = send(
            &state,
            Method::GET,
            &path,
            &[("x-powview-local-key", &key)],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(
            json_body(&bytes)["error"]["code"],
            "invalid_request",
            "{path}"
        );
        let text = json_body(&bytes)["error"]["message"]
            .as_str()
            .expect("message")
            .to_owned();
        assert!(text.contains(message), "{path}: {text}");
    }
}
