//! The database health route: its path, its method and its refusal of blank input.

use super::*;

#[tokio::test]
async fn database_health_matches_its_path_and_method_and_refuses_blank_input() {
    let dir = TestDir::new("database-health");
    seed_admin(&dir).await;
    let state = state(&dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;

    let (status, headers, body) = send(
        &state,
        Method::POST,
        "/api/database-health?connectionId=c&database=d",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(header(&headers, header::ALLOW).as_deref(), Some("GET,HEAD"));
    assert_eq!(json_body(&body)["error"]["code"], "method_not_allowed");

    for path in ["/api/database-health/", "/api/database-health/extra"] {
        let (status, _, body) = send(&state, Method::GET, path, &[("cookie", &cookie)], None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(json_body(&body)["error"]["code"], "not_found", "{path}");
    }

    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/database-health?connectionId=c",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(&body)["error"]["message"],
        "Failed to deserialize query string: missing field `database`"
    );

    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/database-health?connectionId=c&database=",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(&body)["error"]["message"],
        "Failed to deserialize query string: database: a name must not be empty."
    );
}
