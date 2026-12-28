//! The table export: the file, its headers, the refused condition, and an export that breaks off.

use super::*;
use axum::body::Body;
use axum::http::{HeaderName, Request};
use http_body_util::BodyExt;

#[tokio::test(flavor = "multi_thread")]
async fn the_table_export_answers_with_its_file_and_headers() {
    let Some(data) = Data::new("export").await else {
        return;
    };
    let schema = &data.schema;
    let sort = query_value(&json!([{"column": "id", "direction": "asc"}]).to_string());
    let path = format!(
        "/api/export/table?connection={}&schema={schema}&table=items&format=csv&sort={sort}",
        data.writable
    );

    let response = send(&data.state, Method::GET, &path, &[], None).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    assert_eq!(
        header(&response.headers, header::CONTENT_TYPE).as_deref(),
        Some("text/csv; charset=utf-8")
    );
    let disposition =
        header(&response.headers, header::CONTENT_DISPOSITION).expect("a disposition");
    assert!(
        disposition.starts_with("attachment; filename=\""),
        "{disposition}"
    );
    assert!(disposition.ends_with(".csv\""), "{disposition}");
    assert_eq!(
        header(&response.headers, header::CACHE_CONTROL).as_deref(),
        Some("no-store")
    );
    assert_eq!(
        header(
            &response.headers,
            HeaderName::from_static("x-content-type-options")
        )
        .as_deref(),
        Some("nosniff")
    );
    assert_eq!(
        response.text(),
        "id,name,qty,note\r\n\
         1,alpha,3,first\r\n\
         2,beta,1,\r\n\
         3,gamma,2,third\r\n\
         4,delta,4,fourth\r\n\
         5,epsilon,5,\r\n"
    );

    // HEAD gets the same headers and no body.
    let response = send(&data.state, Method::HEAD, &path, &[], None).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    assert_eq!(
        header(&response.headers, header::CONTENT_TYPE).as_deref(),
        Some("text/csv; charset=utf-8")
    );
    assert!(response.body.is_empty());

    // A condition that PostgreSQL refuses is an error answer, not a broken file.
    let refused = format!(
        "/api/export/table?connection={}&schema={schema}&table=items&format=csv&where={}",
        data.writable,
        query_value("this is not sql (((")
    );
    let response = send(&data.state, Method::GET, &refused, &[], None).await;
    assert_eq!(
        response.status,
        StatusCode::BAD_REQUEST,
        "{}",
        response.text()
    );
    assert_eq!(response.json()["error"]["code"], "query_failed");
    assert!(header(&response.headers, header::CONTENT_DISPOSITION).is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_export_that_fails_after_its_first_piece_breaks_off() {
    let Some(data) = Data::new("export_break").await else {
        return;
    };
    let schema = &data.schema;
    // A view has no order, so its rows come while the statement still runs.
    data.run(&format!(
        "CREATE VIEW {schema}.many AS SELECT generate_series(1, 20000) AS id"
    ))
    .await;
    let path = format!(
        "/api/export/table?connection={}&schema={schema}&table=many&format=csv&where={}",
        data.writable,
        query_value("1 / (id - 20000) <= 0")
    );
    // Plain and gzip-compressed answers both stream: the compression layer
    // hands each piece on, and the failure still reaches the client.
    for encoding in [None, Some("gzip")] {
        let mut builder = Request::builder()
            .uri(&path)
            .header(header::HOST, "127.0.0.1:3333");
        if let Some(encoding) = encoding {
            builder = builder.header(header::ACCEPT_ENCODING, encoding);
        }
        let request = builder.body(Body::empty()).expect("a request");
        let response = build_router(data.state.clone())
            .oneshot(request)
            .await
            .expect("an answer");
        assert_eq!(response.status(), StatusCode::OK, "{encoding:?}");
        let mut body = response.into_body();
        // The failure comes from PostgreSQL while the rows stream, so the reads end in an error
        // and never in the end of the body. A read that waits longer than 30 seconds fails the test.
        let (first, error) = tokio::time::timeout(Duration::from_secs(30), async {
            let first = body.frame().await.expect("a first piece");
            let error = loop {
                match body
                    .frame()
                    .await
                    .expect("the body must not end like a whole file")
                {
                    Ok(_) => {}
                    Err(error) => break error,
                }
            };
            (first, error)
        })
        .await
        .expect("the export breaks off within 30 seconds");
        assert!(
            first.expect("the first piece is whole").is_data(),
            "{encoding:?}"
        );
        assert!(
            error.to_string().contains("division by zero"),
            "{encoding:?}: {error}"
        );
    }
}
