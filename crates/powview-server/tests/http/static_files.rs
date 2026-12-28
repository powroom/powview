//! The client files and the page shell: ETags, ranges, compression, the immutable assets and the 404 rules.

use super::*;
use support::requests::send_router;

/// The client files of these tests: a small build with known content, embedded by the same code
/// that embeds the real build.
#[derive(RustEmbed)]
#[folder = "tests/fixtures/static"]
struct FixtureAssets;

/// The page shell of the fixture build.
const SHELL: &[u8] = b"<!doctype html><title>pow/view</title>";
/// The `Cache-Control` of a file under `/assets/`.
const IMMUTABLE: &str = "public, max-age=31536000, immutable";

/// Runs one request through the router with the fixture client build.
async fn send_static(
    state: &ApiState,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    send_router(
        build_router_with_files::<FixtureAssets>(state.clone()),
        method,
        path,
        headers,
        body.map(|text| text.as_bytes().to_vec()),
    )
    .await
}

#[tokio::test]
async fn client_files_have_etags_ranges_and_encodings() {
    let dir = TestDir::new("static");
    let state = state(&dir).await;

    // The page shell: its own ETag, revalidated, and the same bytes for every client route.
    let (status, headers, body) = send_static(&state, Method::GET, "/", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header(&headers, header::CONTENT_TYPE).as_deref(),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(
        header(&headers, header::CACHE_CONTROL).as_deref(),
        Some("no-cache")
    );
    let shell_etag = header(&headers, header::ETAG).expect("the shell has an ETag");
    assert_eq!(body, SHELL);
    for path in [
        "/login",
        "/setup",
        "/c/one/shop",
        "/c/one/shop/t/public/users",
        "/c/one/shop/t/public/a.b",
        "/c/one/shop/t/public/a%2Fb.c",
        "/c/one/shop/t/public/a%2Fb",
        "/index.html",
    ] {
        let (status, _, body) = send_static(&state, Method::GET, path, &[], None).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(body, SHELL, "{path}");
    }

    let (status, headers, body) = send_static(
        &state,
        Method::GET,
        "/",
        &[("if-none-match", &shell_etag)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());
    assert_eq!(
        header(&headers, header::CACHE_CONTROL).as_deref(),
        Some("no-cache")
    );

    // A file under /assets/: brotli when it is accepted, immutable for a year.
    let (status, headers, body) = send_static(
        &state,
        Method::GET,
        "/assets/app.js",
        &[("accept-encoding", "gzip, br")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header(&headers, header::CONTENT_ENCODING).as_deref(),
        Some("br")
    );
    assert_eq!(
        header(&headers, header::CONTENT_TYPE).as_deref(),
        Some("text/javascript; charset=utf-8")
    );
    assert_eq!(
        header(&headers, header::CACHE_CONTROL).as_deref(),
        Some(IMMUTABLE)
    );
    assert_eq!(
        header(&headers, header::VARY).as_deref(),
        Some("accept-encoding")
    );
    assert_eq!(body, b"brotli-bytes");
    let br_etag = header(&headers, header::ETAG).expect("the file has an ETag");

    // The q values decide: gzip wins when br is refused or ranked lower; two
    // Accept-Encoding headers count as one list.
    for (accept, expected) in [
        (vec!["br;q=0.4, gzip;q=0.9"], "gzip"),
        (vec!["br;q=0", "gzip"], "gzip"),
        (vec!["gzip;q=0.5", "br;q=0.1"], "gzip"),
    ] {
        let headers: Vec<(&str, &str)> = accept
            .iter()
            .map(|value| ("accept-encoding", *value))
            .collect();
        let (status, headers, body) =
            send_static(&state, Method::GET, "/assets/app.js", &headers, None).await;
        assert_eq!(status, StatusCode::OK, "{accept:?}");
        assert_eq!(
            header(&headers, header::CONTENT_ENCODING).as_deref(),
            Some(expected),
            "{accept:?}"
        );
        assert_eq!(
            body,
            if expected == "gzip" {
                b"gzip-bytes".as_slice()
            } else {
                b"brotli-bytes".as_slice()
            },
            "{accept:?}"
        );
    }

    let (_, headers, body) = send_static(&state, Method::GET, "/assets/app.js", &[], None).await;
    assert_eq!(header(&headers, header::CONTENT_ENCODING), None);
    assert_eq!(body, b"console.log(1)");

    // The ETag of the brotli copy answers 304 for a weak match, with no body.
    let (status, headers, body) = send_static(
        &state,
        Method::GET,
        "/assets/app.js",
        &[
            ("accept-encoding", "br"),
            ("if-none-match", &format!("W/{br_etag}")),
        ],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());
    assert_eq!(
        header(&headers, header::CACHE_CONTROL).as_deref(),
        Some(IMMUTABLE)
    );

    // A range of the identity file.
    let (status, headers, body) = send_static(
        &state,
        Method::GET,
        "/assets/app.js",
        &[("range", "bytes=0-6")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, b"console");
    assert_eq!(
        header(&headers, header::CONTENT_RANGE).as_deref(),
        Some("bytes 0-6/14")
    );
    assert_eq!(
        header(&headers, header::CACHE_CONTROL).as_deref(),
        Some(IMMUTABLE)
    );

    let (status, headers, body) = send_static(
        &state,
        Method::HEAD,
        "/assets/app.js",
        &[("accept-encoding", "gzip")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
    assert_eq!(
        header(&headers, header::CONTENT_LENGTH).as_deref(),
        Some("10")
    );

    // A file without a precompressed copy is never compressed on the fly.
    let (status, headers, body) = send_static(
        &state,
        Method::GET,
        "/assets/notes.txt",
        &[("accept-encoding", "gzip, br")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header(&headers, header::CONTENT_ENCODING), None);
    assert_eq!(body, vec![b'a'; 2000]);

    let (status, headers, _) = send_static(&state, Method::GET, "/assets/app.css", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header(&headers, header::CONTENT_TYPE).as_deref(),
        Some("text/css; charset=utf-8")
    );
}

#[tokio::test]
async fn the_page_shell_answers_unknown_pages_and_methods() {
    let dir = TestDir::new("shell");
    let state = state(&dir).await;
    let (_, headers, _) = send_static(&state, Method::GET, "/", &[], None).await;
    let shell_etag = header(&headers, header::ETAG).expect("the shell has an ETag");

    // An unknown page is the shell with 404. A conditional or range header does not change that.
    for path in ["/whatever", "/c", "/login/extra", "/c/one/shop/extra"] {
        let (status, headers, body) = send_static(&state, Method::GET, path, &[], None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(
            header(&headers, header::CONTENT_TYPE).as_deref(),
            Some("text/html; charset=utf-8"),
            "{path}"
        );
        assert_eq!(body, SHELL, "{path}");
        for extra in [
            ("if-none-match", shell_etag.as_str()),
            ("range", "bytes=0-4"),
        ] {
            let (status, _, body) = send_static(&state, Method::GET, path, &[extra], None).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path} {extra:?}");
            assert_eq!(body, SHELL, "{path} {extra:?}");
        }
    }

    let (status, headers, body) = send_static(&state, Method::HEAD, "/", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
    assert_eq!(
        header(&headers, header::CONTENT_LENGTH),
        Some(SHELL.len().to_string())
    );
    let (status, _, body) = send_static(&state, Method::HEAD, "/whatever", &[], None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.is_empty());

    // Any other method on a page or a file is 405 with the methods it allows.
    for (method, path) in [
        (Method::POST, "/"),
        (Method::PUT, "/login"),
        (Method::DELETE, "/assets/app.js"),
    ] {
        let (status, headers, body) = send_static(&state, method.clone(), path, &[], None).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{method} {path}");
        assert_eq!(
            header(&headers, header::ALLOW).as_deref(),
            Some("GET,HEAD"),
            "{method} {path}"
        );
        assert!(body.is_empty(), "{method} {path}");
    }

    // A clearly static path that is missing is a plain 404, never cached.
    for path in [
        "/assets/nope.js",
        "/assets/",
        "/assets/../index.html",
        "/app.js.map",
        "/nope.ico",
        "/apple-touch-icon.png",
        "/whatever.bak",
        "/assets/%zz",
        "/c/%zz/x",
        "/c/%FF/x",
    ] {
        let (status, headers, body) = send_static(&state, Method::GET, path, &[], None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(
            header(&headers, header::CONTENT_TYPE).as_deref(),
            Some("text/plain; charset=utf-8"),
            "{path}"
        );
        assert_eq!(
            header(&headers, header::CACHE_CONTROL).as_deref(),
            Some("no-cache"),
            "{path}"
        );
        assert_eq!(body, b"Not Found", "{path}");
    }

    // A file of the build that is named by its own path is served as a file.
    let (status, _, body) = send_static(&state, Method::GET, "/favicon.ico", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"icon");

    // Under /api and /mcp, a path that no route matched is the JSON 404 for every method.
    for (method, path) in [
        (Method::GET, "/api"),
        (Method::GET, "/api/"),
        (Method::GET, "/api/nope"),
        (Method::POST, "/api/nope"),
        (Method::DELETE, "/api"),
        (Method::GET, "/mcp/x"),
    ] {
        let (status, headers, body) = send_static(&state, method.clone(), path, &[], None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}");
        assert_eq!(
            header(&headers, header::CONTENT_TYPE).as_deref(),
            Some("application/json"),
            "{method} {path}"
        );
        assert_eq!(
            json_body(&body)["error"]["code"],
            "not_found",
            "{method} {path}"
        );
    }

    // /mcp exists: GET is 405 (the endpoint accepts POST only).
    let (status, headers, _) = send_static(&state, Method::GET, "/mcp", &[], None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(header(&headers, header::ALLOW).as_deref(), Some("POST"));
}
