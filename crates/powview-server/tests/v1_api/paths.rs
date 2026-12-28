//! Path parameters: escapes are decoded once, and unknown paths are JSON 404s.

use super::*;

/// A malformed escape is not an error of its own: the text is the id, and no connection has
/// that id. Without credentials the same path is the 401, before the id is read.
#[tokio::test]
async fn path_escapes_are_text_and_unknown_api_paths_are_json_404s() {
    let dir = TestDir::new("path-escapes");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;

    // `%zz` is not an escape, so the parameter is the text `%zz`: no connection has that name.
    let (status, _, bytes) = send(
        &state,
        Method::GET,
        "/api/v1/connections/%zz/schemas",
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json_body(&bytes)["error"]["code"], "not_found");
    assert_eq!(
        json_body(&bytes)["error"]["message"],
        "No connection matches \"%zz\"."
    );

    let (status, _, bytes) = send(
        &state,
        Method::GET,
        "/api/v1/connections/%zz/schemas",
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(std::str::from_utf8(&bytes).expect("utf8"), UNAUTHENTICATED);

    // An unknown path under /api is the JSON 404, whatever its escapes.
    let (status, _, bytes) = send(
        &state,
        Method::GET,
        "/api/%zz",
        &[("x-powview-local-key", &key)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json_body(&bytes)["error"]["code"], "not_found");
    assert_eq!(json_body(&bytes)["error"]["message"], "No such endpoint.");

    // An unmatched POST with a foreign origin is the same JSON 404: the path is not a route,
    // so no cross-site answer applies.
    let (status, _, bytes) = send(
        &state,
        Method::POST,
        "/api/v1/%zz",
        &[
            ("origin", "https://evil.test"),
            ("content-type", "application/json"),
        ],
        Some("{}"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json_body(&bytes)["error"]["message"], "No such endpoint.");
}
