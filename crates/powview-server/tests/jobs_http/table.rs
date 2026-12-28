//! The table export route: auth and parameters.

use super::*;

#[tokio::test]
async fn table_export_auth_and_parameters() {
    let dir = TestDir::new("table-export");
    let mut twice_a = connection_with_missing_ssh("c8");
    twice_a.name = "Twice".to_owned();
    let mut twice_b = connection_with_missing_ssh("c9");
    twice_b.name = "Twice".to_owned();
    write_connections(&dir, &[connection_with_missing_ssh("c1"), twice_a, twice_b]);
    let (state, file, token) = state_auth(&dir, true).await;
    let key = local_key(&file);
    let token = token.expect("token");
    let query = "connection=c1&schema=public&table=orders&format=csv";

    let (status, _, answer) = send(
        &state,
        Method::GET,
        &format!("/api/export/table?{query}"),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(error_message(&answer), "Sign in, or send the local key.");

    let (status, _, answer) = send(
        &state,
        Method::GET,
        &format!("/api/export/table?{query}"),
        &[("authorization", &bearer(&token))],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        error_message(&answer),
        "API tokens and AI agents cannot export whole tables. Sign in to pow/view, or use the local key."
    );

    // A read is answered for any origin. The page of another site cannot see the answer, because it
    // carries no CORS header, and a browser sends no session cookie with such a request.
    let key_header = ("x-powview-local-key", key.as_str());
    let mut answers = Vec::new();
    for headers in [
        vec![key_header],
        vec![key_header, ("origin", "https://evil.example")],
    ] {
        let (status, headers, answer) = send(
            &state,
            Method::GET,
            &format!("/api/export/table?{query}"),
            &headers,
            None,
        )
        .await;
        assert_eq!(header(&headers, header::ACCESS_CONTROL_ALLOW_ORIGIN), None);
        answers.push((status, error_message(&answer)));
    }
    assert_eq!(answers[0], answers[1]);

    for (path, message) in [
        (
            "connection=c1&schema=public&table=orders&format=xlsx",
            "unknown variant `xlsx`",
        ),
        (
            "schema=public&table=orders&format=csv",
            "missing field `connection`",
        ),
        (
            "connection=c1&table=orders&format=csv",
            "missing field `schema`",
        ),
        (
            "connection=c1&schema=public&format=csv",
            "missing field `table`",
        ),
    ] {
        let (status, _, answer) = send(
            &state,
            Method::GET,
            &format!("/api/export/table?{path}"),
            &[("x-powview-local-key", key.as_str())],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
        assert!(
            error_message(&answer).contains(message),
            "{path}: {}",
            error_message(&answer)
        );
    }

    let (status, _, answer) = send(
        &state,
        Method::GET,
        "/api/export/table?connection=nope&schema=public&table=orders&format=csv",
        &[("x-powview-local-key", key.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error_message(&answer), "No connection matches \"nope\".");

    let (status, _, answer) = send(
        &state,
        Method::GET,
        "/api/export/table?connection=Twice&schema=public&table=orders&format=csv",
        &[("x-powview-local-key", key.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error_code(&answer), "ambiguous_connection");
    assert_eq!(
        error_message(&answer),
        "More than one connection is named \"Twice\". Use its id instead."
    );

    for (extra, message) in [
        ("&filters=oops", "filters: expected value"),
        ("&filters=%7B%7D", "invalid type: map"),
        (
            "&filters=%5B%7B%22column%22%3A%22id%22%7D%5D",
            "missing field `op`",
        ),
        (
            "&sort=%5B%7B%22column%22%3A%22id%22%2C%22direction%22%3A%22sideways%22%7D%5D",
            "unknown variant `sideways`",
        ),
    ] {
        let (status, _, answer) = send(
            &state,
            Method::GET,
            &format!(
                "/api/export/table?connection=c1&schema=public&table=orders&format=csv{extra}"
            ),
            &[("x-powview-local-key", key.as_str())],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{extra}");
        assert!(
            error_message(&answer).contains(message),
            "{extra}: {}",
            error_message(&answer)
        );
    }

    // The SSH tunnel of connection c1 fails before the stream starts, as a JSON 500.
    let (status, headers, answer) = send(
        &state,
        Method::GET,
        &format!("/api/export/table?{query}"),
        &[("x-powview-local-key", key.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error_code(&answer), "internal");
    assert!(
        header(&headers, header::CONTENT_TYPE)
            .as_deref()
            .is_some_and(|value| value.contains("application/json"))
    );
}
