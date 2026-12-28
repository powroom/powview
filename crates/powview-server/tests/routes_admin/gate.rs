//! The request gate of the admin routes: the session that every browser route needs, the origin
//! check that runs before a body is read, and the order in which malformed bodies are refused.

use super::*;

#[tokio::test]
async fn browser_routes_need_a_session() {
    let dir = TestDir::new("auth");
    let file = auth_file_with_admin().await;
    save_auth(&dir, &file);
    let state = state(&dir).await;

    // No credentials anywhere: 401.
    for (method, path, body) in [
        (Method::GET, "/api/databases?connectionId=c1", None),
        (
            Method::GET,
            "/api/databases?connectionId=c1&scope=all",
            None,
        ),
        (
            Method::GET,
            "/api/database-create-options?connectionId=c1",
            None,
        ),
        (
            Method::GET,
            "/api/server-info?connectionId=c1&database=d",
            None,
        ),
        (
            Method::GET,
            "/api/databases/d/overview?connectionId=c1",
            None,
        ),
        (
            Method::POST,
            "/api/databases",
            Some(r#"{"connectionId":"c1","draft":{}}"#),
        ),
        (
            Method::PUT,
            "/api/databases/d",
            Some(r#"{"connectionId":"c1"}"#),
        ),
        (
            Method::DELETE,
            "/api/databases/d",
            Some(r#"{"connectionId":"c1","force":false}"#),
        ),
        (Method::GET, "/api/roles?connectionId=c1", None),
        (Method::GET, "/api/role-names?connectionId=c1", None),
        (Method::POST, "/api/roles", Some(r#"{"connectionId":"c1"}"#)),
        (
            Method::PUT,
            "/api/roles/app",
            Some(r#"{"connectionId":"c1"}"#),
        ),
        (
            Method::DELETE,
            "/api/roles/app",
            Some(r#"{"connectionId":"c1"}"#),
        ),
        (
            Method::GET,
            "/api/roles/app/privileges?connectionId=c1&database=d",
            None,
        ),
        (
            Method::POST,
            "/api/roles/app/privileges",
            Some(r#"{"connectionId":"c1"}"#),
        ),
        (
            Method::GET,
            "/api/explorer/schemas?connectionId=c1&database=d",
            None,
        ),
        (
            Method::GET,
            "/api/explorer/relations?connectionId=c1&database=d",
            None,
        ),
        (
            Method::POST,
            "/api/explorer/reference-labels",
            Some(r#"{"connectionId":"c1"}"#),
        ),
        (
            Method::GET,
            "/api/explorer/diagram?connectionId=c1&database=d&schema=public",
            None,
        ),
        (Method::GET, "/api/saved/queries?connectionId=c1", None),
        (
            Method::POST,
            "/api/saved/queries",
            Some(r#"{"name":"Q","sql":"select 1"}"#),
        ),
        (Method::PUT, "/api/saved/queries/abcd1234", Some("{}")),
        (Method::DELETE, "/api/saved/queries/abcd1234", None),
        (
            Method::GET,
            "/api/saved/views?connectionId=c1&database=d&schema=s&table=t",
            None,
        ),
        (
            Method::GET,
            "/api/saved/views/for-database?connectionId=c1&database=d",
            None,
        ),
        (
            Method::POST,
            "/api/saved/views",
            Some(r#"{"connectionId":"c1"}"#),
        ),
        (Method::PUT, "/api/saved/views/abcd1234", Some("{}")),
        (Method::DELETE, "/api/saved/views/abcd1234", None),
        (Method::GET, "/api/export/database/status", None),
    ] {
        let (status, _, body) = send(&state, method.clone(), path, &[], body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
        let (code, _) = error_body(&body);
        assert_eq!(code, "unauthenticated", "{method} {path}");
    }
}

#[tokio::test]
async fn databases_and_roles_refuse_malformed_bodies() {
    let dir = TestDir::new("admin-json");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;

    // A body that is not JSON is the invalid_json error.
    for (method, path) in [
        (Method::POST, "/api/databases"),
        (Method::PUT, "/api/roles/app"),
    ] {
        let (status, _, response) = send(
            &state,
            method.clone(),
            path,
            &authed(&key),
            Some(r#"{"connectionId":"#),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {path}");
        assert_eq!(error_body(&response).0, "invalid_json", "{method} {path}");
    }

    // No principal: the 401 comes before the body is read.
    let (status, _, response) = send(
        &state,
        Method::POST,
        "/api/databases",
        &[("content-type", "application/json")],
        Some(r#"{"connectionId":"#),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(error_body(&response).0, "unauthenticated");
}

#[tokio::test]
async fn databases_and_roles_keep_the_cross_site_check() {
    let dir = TestDir::new("admin-guard");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;

    // A foreign Origin is refused before the body is read.
    let mut headers = authed(&key);
    headers.push(("origin", "https://evil.test"));
    for (method, path) in [
        (Method::POST, "/api/databases"),
        (Method::POST, "/api/roles/app/privileges"),
        (Method::DELETE, "/api/roles/app"),
    ] {
        let (status, _, response) = send(&state, method.clone(), path, &headers, Some("{}")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
        assert_eq!(error_body(&response).0, "cross_origin", "{method} {path}");
    }

    // The cross-site check comes before the method check.
    let (status, _, response) = send(&state, Method::PUT, "/api/databases", &headers, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(error_body(&response).0, "cross_origin");

    // Without a foreign origin the wrong method is a 405.
    let (status, _, _) = send(&state, Method::PUT, "/api/databases", &authed(&key), None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn saved_post_keeps_the_cross_site_check() {
    let dir = TestDir::new("saved-guard");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;
    let body = json!({
        "name": "Guarded",
        "sql": "select 1",
        "connectionId": null,
        "database": null,
    })
    .to_string();

    // A foreign Origin is refused before the body is read, and nothing is saved.
    let mut headers = authed(&key);
    headers.push(("origin", "https://evil.test"));
    let (status, _, response) = send(
        &state,
        Method::POST,
        "/api/saved/queries",
        &headers,
        Some(&body),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(error_body(&response).0, "cross_origin");
    let (_, _, listed) = send(
        &state,
        Method::GET,
        "/api/saved/queries?connectionId=c",
        &authed(&key),
        None,
    )
    .await;
    assert_eq!(json_body(&listed), json!([]));

    // The cross-site check comes before the method check.
    let (status, _, response) =
        send(&state, Method::PUT, "/api/saved/queries", &headers, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(error_body(&response).0, "cross_origin");

    // Without a foreign origin the wrong method is a 405.
    let (status, _, _) = send(
        &state,
        Method::PUT,
        "/api/saved/queries",
        &authed(&key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn explorer_post_keeps_the_cross_site_check() {
    let dir = TestDir::new("explorer-guard");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;

    // A foreign Origin is refused before the body is read.
    let mut headers = authed(&key);
    headers.push(("origin", "https://evil.test"));
    let (status, _, response) = send(
        &state,
        Method::POST,
        "/api/explorer/reference-labels",
        &headers,
        Some("{}"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(error_body(&response).0, "cross_origin");

    // The cross-site check comes before the method check.
    let (status, _, response) = send(
        &state,
        Method::PUT,
        "/api/explorer/reference-labels",
        &headers,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(error_body(&response).0, "cross_origin");

    // Without a foreign origin the wrong method is a 405.
    let (status, _, _) = send(
        &state,
        Method::PUT,
        "/api/explorer/reference-labels",
        &authed(&key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
}
