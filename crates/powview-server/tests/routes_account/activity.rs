//! The activity routes: their paths and methods, the refusals of their input, and the origin check of
//! the signal route.

use super::*;

#[tokio::test]
async fn activity_routes_match_only_their_paths_and_methods() {
    let dir = TestDir::new("activity-methods");
    seed_admin(&dir).await;
    let state = state(&dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;

    for (method, path, allow) in [
        (
            Method::PUT,
            "/api/activity?connectionId=c&database=d&allDatabases=false",
            "GET,HEAD",
        ),
        (Method::POST, "/api/activity", "GET,HEAD"),
        (Method::GET, "/api/activity/signal", "POST"),
        (Method::PUT, "/api/activity/signal", "POST"),
    ] {
        let (status, headers, body) =
            send(&state, method.clone(), path, &[("cookie", &cookie)], None).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{method} {path}");
        assert_eq!(
            header(&headers, header::ALLOW).as_deref(),
            Some(allow),
            "{method} {path}"
        );
        assert_eq!(
            json_body(&body)["error"]["code"],
            "method_not_allowed",
            "{method} {path}"
        );
    }

    // A trailing-slash path and an extra segment are not routes: the shared JSON 404.
    for path in ["/api/activity/", "/api/activity/signal/extra"] {
        let (status, _, body) = send(&state, Method::GET, path, &[("cookie", &cookie)], None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(json_body(&body)["error"]["code"], "not_found", "{path}");
    }
}

#[tokio::test]
async fn activity_refuses_blank_malformed_and_invalid_input() {
    let dir = TestDir::new("activity-input");
    seed_admin(&dir).await;
    let state = state(&dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;
    let json_type = ("content-type", "application/json");

    // The list needs a real boolean for allDatabases and non-blank ids.
    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/activity?connectionId=c&database=d&allDatabases=1",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&body)["error"]["code"], "invalid_request");
    assert!(
        json_body(&body)["error"]["message"]
            .as_str()
            .expect("message")
            .contains("allDatabases"),
        "{}",
        text_body(&body)
    );

    let (status, _, body) = send(
        &state,
        Method::GET,
        "/api/activity?connectionId=&database=d&allDatabases=false",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(&body)["error"]["message"],
        "Failed to deserialize query string: connectionId: a reference must not be empty."
    );

    // The signal body: malformed JSON, a bad pid, an unknown action, a missing content type.
    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/activity/signal",
        &[("cookie", &cookie), json_type],
        Some(r#"{"connectionId":"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&body)["error"]["code"], "invalid_json");

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/activity/signal",
        &[("cookie", &cookie), json_type],
        Some(r#"{"connectionId":"c","database":"d","pid":0,"action":"cancel"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(&body)["error"]["message"],
        "`pid` must be a positive whole number."
    );

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/activity/signal",
        &[("cookie", &cookie), json_type],
        Some(r#"{"connectionId":"c","database":"d","pid":1,"action":"kill"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        json_body(&body)["error"]["message"]
            .as_str()
            .expect("message")
            .contains("unknown variant `kill`"),
        "{}",
        text_body(&body)
    );

    let (status, _, body) = send(
        &state,
        Method::POST,
        "/api/activity/signal",
        &[("cookie", &cookie)],
        Some(r#"{"connectionId":"c","database":"d","pid":1,"action":"cancel"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&body)["error"]["code"], "content_type");
}

#[tokio::test]
async fn activity_signal_keeps_the_cross_site_check() {
    let dir = TestDir::new("activity-guard");
    seed_admin(&dir).await;
    let state = state(&dir).await;
    let cookie = login(&state, "admin", PASSWORD).await;
    let body = r#"{"connectionId":"c","database":"d","pid":1,"action":"cancel"}"#;

    // A foreign Origin is refused before the body is read.
    let (status, _, response) = send(
        &state,
        Method::POST,
        "/api/activity/signal",
        &[
            ("cookie", &cookie),
            ("content-type", "application/json"),
            ("origin", "https://evil.test"),
        ],
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{}", text_body(&response));
    assert_eq!(json_body(&response)["error"]["code"], "cross_origin");

    // The cross-site check comes before the method check.
    let (status, _, response) = send(
        &state,
        Method::PUT,
        "/api/activity/signal",
        &[("cookie", &cookie), ("origin", "https://evil.test")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json_body(&response)["error"]["code"], "cross_origin");

    // Without a foreign origin the wrong method is a 405.
    let (status, _, _) = send(
        &state,
        Method::PUT,
        "/api/activity/signal",
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
}
