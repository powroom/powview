//! Which method and which path shape reach each admin route. A wrong method is a 405 that lists the
//! methods the path accepts, and a path that matches no route is the shared JSON 404.

use super::*;

#[tokio::test]
async fn method_routing() {
    let dir = TestDir::new("methods");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;
    let auth = authed(&key);

    // A wrong method on a known shape: 405 with the exact Allow list.
    for (method, path, allow) in [
        (Method::PUT, "/api/databases", "GET,HEAD,POST"),
        (
            Method::POST,
            "/api/databases/all?connectionId=c",
            "PUT,DELETE",
        ),
        (
            Method::POST,
            "/api/databases/d/overview?connectionId=c",
            "GET,HEAD",
        ),
        (Method::GET, "/api/roles/app", "PUT,DELETE"),
        (Method::DELETE, "/api/roles", "GET,HEAD,POST"),
        (Method::PUT, "/api/roles/app/privileges", "GET,HEAD,POST"),
        (Method::GET, "/api/saved/queries/abcd1234", "PUT,DELETE"),
        (Method::POST, "/api/saved/views/for-database", "GET,HEAD"),
        (Method::GET, "/api/explorer/reference-labels", "POST"),
        (Method::POST, "/api/explorer/diagram", "GET,HEAD"),
    ] {
        let (status, headers, body) = send(&state, method.clone(), path, &auth, None).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{method} {path}");
        assert_eq!(error_body(&body).0, "method_not_allowed", "{method} {path}");
        assert_eq!(
            headers
                .get(header::ALLOW)
                .and_then(|value| value.to_str().ok()),
            Some(allow),
            "{method} {path}"
        );
    }

    // Unknown endpoints: the 404 shape.
    for path in [
        "/api/databases/d/owner",
        "/api/roles/app/groups",
        "/api/explorer/nope",
        "/api/saved/queries/abcd/extra",
        "/api/saved/views/for-database/extra",
    ] {
        let (status, _, body) = send(&state, Method::GET, path, &auth, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        let (code, message) = error_body(&body);
        assert_eq!(code, "not_found", "{path}");
        assert!(message.ends_with("endpoint."), "{path}: {message}");
    }

    // A name segment is any text, so an undecodable escape is a name, not a malformed path: GET on
    // the name route is a 405.
    let (status, headers, _) = send(&state, Method::GET, "/api/databases/%zz", &auth, None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        headers
            .get(header::ALLOW)
            .and_then(|value| value.to_str().ok()),
        Some("PUT,DELETE")
    );
}

#[tokio::test]
async fn item_names_are_not_fixed_paths() {
    let dir = TestDir::new("item-names");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;

    // A database or role named like a collection-level word is an item: PUT and DELETE reach its
    // handler, which answers with its own body check (a 400), not a 405.
    let database = json!({"connectionId": "c"}).to_string();
    for name in ["all", "server-info", "create-options"] {
        let path = format!("/api/databases/{name}");
        refused_with(
            &state,
            &key,
            Method::PUT,
            &path,
            &database,
            "missing field `desired`",
        )
        .await;
        refused_with(
            &state,
            &key,
            Method::DELETE,
            &path,
            &database,
            "missing field `force`",
        )
        .await;
    }
    let role = json!({"connectionId": "c", "reassignTo": null}).to_string();
    refused_with(
        &state,
        &key,
        Method::PUT,
        "/api/roles/names",
        &json!({"connectionId": "c"}).to_string(),
        "missing field `draft`",
    )
    .await;
    refused_with(
        &state,
        &key,
        Method::DELETE,
        "/api/roles/names",
        &role,
        "missing field `dropOwned`",
    )
    .await;

    // The collection-level reads are not routes under the item path: a GET there is a 405 that
    // allows only the item methods.
    for path in [
        "/api/databases/all?connectionId=c",
        "/api/databases/create-options?connectionId=c",
        "/api/databases/server-info?connectionId=c&database=d",
        "/api/roles/names?connectionId=c",
    ] {
        let (status, headers, _) = send(&state, Method::GET, path, &authed(&key), None).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{path}");
        let allow = headers
            .get(header::ALLOW)
            .and_then(|value| value.to_str().ok());
        assert!(matches!(allow, Some("PUT,DELETE")), "{path}: {allow:?}");
    }

    // The database list takes a typed scope: only `all` is a value.
    refused_with(
        &state,
        &key,
        Method::GET,
        "/api/databases?connectionId=c&scope=some",
        "",
        "unknown variant `some`",
    )
    .await;
}

#[tokio::test]
async fn saved_routes_match_only_their_paths_and_methods() {
    let dir = TestDir::new("saved-methods");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;

    // A wrong method is a 405 with the JSON error body and the Allow header that axum sets from the
    // method router (GET also lists HEAD).
    for (method, path, allow) in [
        (Method::PUT, "/api/saved/queries", "GET,HEAD,POST"),
        (Method::DELETE, "/api/saved/queries", "GET,HEAD,POST"),
        (Method::GET, "/api/saved/queries/abcd1234", "PUT,DELETE"),
        (Method::POST, "/api/saved/queries/abcd1234", "PUT,DELETE"),
        (Method::PUT, "/api/saved/views", "GET,HEAD,POST"),
        (Method::POST, "/api/saved/views/abcd1234", "PUT,DELETE"),
        (Method::DELETE, "/api/saved/views/for-database", "GET,HEAD"),
    ] {
        let (status, headers, body) = send(&state, method.clone(), path, &authed(&key), None).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{method} {path}");
        assert_eq!(
            headers
                .get(header::ALLOW)
                .and_then(|value| value.to_str().ok()),
            Some(allow),
            "{method} {path}"
        );
        assert_eq!(
            error_body(&body),
            (
                "method_not_allowed".to_owned(),
                "Use one of the methods listed in Allow for this endpoint.".to_owned()
            ),
            "{method} {path}"
        );
    }

    // A trailing-slash duplicate and extra segments are not routes: the shared JSON 404.
    for path in [
        "/api/saved/queries/",
        "/api/saved/queries/abcd1234/extra",
        "/api/saved/views/",
        "/api/saved/views/for-database/extra",
    ] {
        let (status, _, body) = send(&state, Method::GET, path, &authed(&key), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(error_body(&body).0, "not_found", "{path}");
    }
}

#[tokio::test]
async fn explorer_routes_match_only_their_paths_and_methods() {
    let dir = TestDir::new("explorer-methods");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;

    for (method, path, allow) in [
        (
            Method::POST,
            "/api/explorer/schemas?connectionId=c&database=d",
            "GET,HEAD",
        ),
        (Method::PUT, "/api/explorer/diagram", "GET,HEAD"),
        (Method::GET, "/api/explorer/reference-labels", "POST"),
    ] {
        let (status, headers, body) = send(&state, method.clone(), path, &authed(&key), None).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{method} {path}");
        assert_eq!(
            headers
                .get(header::ALLOW)
                .and_then(|value| value.to_str().ok()),
            Some(allow),
            "{method} {path}"
        );
        assert_eq!(error_body(&body).0, "method_not_allowed", "{method} {path}");
    }

    for path in ["/api/explorer/", "/api/explorer/schemas/extra"] {
        let (status, _, body) = send(&state, Method::GET, path, &authed(&key), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(error_body(&body).0, "not_found", "{path}");
    }
}
