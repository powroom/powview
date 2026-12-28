//! Routing of `/api/v1`: the methods, the 404s and the connection ids that name a slash.

use super::*;

#[tokio::test]
async fn v1_routing_methods_and_paths() {
    let dir = TestDir::new("routing");
    let file = auth_file_with_admin().await;
    let key = local_key(&file);
    save_auth(&dir, &file);
    let state = state(&dir).await;

    let cases = [
        (Method::GET, "/api/v1", 404, None, "No such endpoint."),
        (Method::GET, "/api/v1/", 404, None, "No such endpoint."),
        (
            Method::GET,
            "/api/v1/nothing-here",
            404,
            None,
            "No such endpoint.",
        ),
        (
            Method::PUT,
            "/api/v1/connections",
            405,
            Some("GET,HEAD,POST"),
            METHOD_MESSAGE,
        ),
        (
            Method::GET,
            "/api/v1/connections/x",
            405,
            Some("PATCH,DELETE"),
            METHOD_MESSAGE,
        ),
        (
            Method::GET,
            "/api/v1/connections/x/test",
            405,
            Some("POST"),
            METHOD_MESSAGE,
        ),
        (
            Method::GET,
            "/api/v1/query",
            405,
            Some("POST"),
            METHOD_MESSAGE,
        ),
        (
            Method::POST,
            "/api/v1/audit",
            405,
            Some("GET,HEAD"),
            METHOD_MESSAGE,
        ),
        (
            Method::GET,
            "/api/v1/tokens/x",
            405,
            Some("DELETE"),
            METHOD_MESSAGE,
        ),
        (
            Method::GET,
            "/api/v1/tokens/a/b",
            404,
            None,
            "No such endpoint.",
        ),
        (
            Method::GET,
            "/api/v1/connections/x/schemas/y",
            404,
            None,
            "No such endpoint.",
        ),
        (
            Method::GET,
            "/api/v1/connections/x/tables/a/b/c",
            404,
            None,
            "No such endpoint.",
        ),
        (
            Method::POST,
            "/api/v1/connections/x/test/y",
            404,
            None,
            "No such endpoint.",
        ),
    ];
    const METHOD_MESSAGE: &str = "Use one of the methods listed in Allow for this endpoint.";
    for (method, path, expected, allow, message) in cases {
        let (status, headers, bytes) = send(
            &state,
            method.clone(),
            path,
            &[("x-powview-local-key", &key)],
            None,
        )
        .await;
        assert_eq!(status.as_u16(), expected, "{method} {path}");
        assert_eq!(header(&headers, header::ALLOW).as_deref(), allow, "{path}");
        let body = json_body(&bytes);
        assert_eq!(body["error"]["message"], Value::String(message.to_owned()));
    }

    // A path parameter is decoded exactly once: `%2F` is a slash inside the
    // name, and `%252F` is the text `%2F`, which no connection is named.
    let created = seed_connection(&dir, connection_input("Slash/Name", AiAccess::Off, false)).await;
    for (path, expected) in [
        ("/api/v1/connections/Slash%2FName", StatusCode::OK),
        ("/api/v1/connections/%53lash%2FName", StatusCode::OK),
        ("/api/v1/connections/Slash%252FName", StatusCode::NOT_FOUND),
    ] {
        let (status, _, bytes) = send(
            &state,
            Method::PATCH,
            path,
            &[
                ("x-powview-local-key", &key),
                ("content-type", "application/json"),
            ],
            Some("{}"),
        )
        .await;
        assert_eq!(status, expected, "{path}");
        if expected == StatusCode::NOT_FOUND {
            assert_eq!(
                json_body(&bytes)["error"]["message"],
                "No connection matches \"Slash%2FName\"."
            );
        } else {
            assert_eq!(json_body(&bytes)["id"], created.id);
        }
    }
}
