//! The CSV import: whole or nothing, refusals, and the size limit.

use super::*;
use axum::body::Body;
use axum::http::Request;
use support::requests::send_request;

#[tokio::test(flavor = "multi_thread")]
async fn a_csv_file_is_imported_whole_or_not_at_all() {
    let Some(data) = Data::new("import").await else {
        return;
    };
    let items = CsvTarget::new(&data, "items");

    let response = items.import("name,qty", b"name,qty\nzeta,6\neta,7\n").await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    assert_eq!(response.json(), json!({"inserted": 2}));
    assert_eq!(
        header(&response.headers, header::CACHE_CONTROL).as_deref(),
        Some("no-store")
    );
    assert_eq!(items.rows().await, "7");

    // A bad row gives 422 with its lines and the message of PostgreSQL.
    let response = items
        .import("name,qty", b"name,qty\ntheta,8\niota,nope\n")
        .await;
    assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        response.json(),
        json!({"error": {"code": "import_failed",
            "message": "Lines 2-3: invalid input syntax for type integer: \"nope\""}})
    );
    assert_eq!(items.rows().await, "7");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_import_that_cannot_work_is_refused() {
    let Some(data) = Data::new("import_refused").await else {
        return;
    };
    let items = CsvTarget::new(&data, "items");
    let refused = async |target: &CsvTarget<'_>, columns: &str, file: &[u8]| {
        let response = target.import(columns, file).await;
        assert_eq!(response.status, StatusCode::BAD_REQUEST);
        let error = response.json()["error"].clone();
        let text = |key: &str| error[key].as_str().expect("a text").to_owned();
        (text("code"), text("message"))
    };
    let error = |code: &str, message: &str| (code.to_owned(), message.to_owned());

    // PostgreSQL knows the table and its columns.
    assert_eq!(
        refused(&items, "nope", b"nope\n1\n").await,
        error(
            "database_error",
            "column \"nope\" of relation \"items\" does not exist"
        )
    );
    let missing = CsvTarget::new(&data, "missing");
    assert_eq!(
        refused(&missing, "name", b"name\nx\n").await,
        error(
            "database_error",
            &format!("relation \"{}.missing\" does not exist", data.schema)
        )
    );
    // The file itself.
    assert_eq!(
        refused(&items, "name", b"name\nx\nRen\xE9\n").await,
        error(
            "invalid_request",
            "Line 3: this is not UTF-8 text. Save the file as UTF-8 and try again."
        )
    );
    assert_eq!(
        refused(&items, "name", b"name\n").await,
        error("invalid_request", "The file has no data rows.")
    );
    assert_eq!(
        refused(&items, "", b"name\nx\n").await,
        error("invalid_request", "Map at least one column.")
    );
    // The query string.
    for (from, to, message) in [
        ("mapping=", "other=", "missing field `mapping`"),
        ("header=1", "", "missing field `header`"),
        ("header=1", "header=yes", "unknown variant `yes`"),
        ("delimiter=,", "", "missing field `delimiter`"),
        (
            "delimiter=,",
            "delimiter=",
            "invalid value: string \"\", expected a character",
        ),
        (
            "delimiter=,",
            "delimiter=%22",
            "`delimiter` must be one ASCII character, and not a quote or a line break.",
        ),
        (
            "delimiter=,",
            "delimiter=%C2%A7",
            "`delimiter` must be one ASCII character, and not a quote or a line break.",
        ),
        (
            "database=shop",
            "database=",
            "database: a name must not be empty.",
        ),
    ] {
        let query = items.query("name").replace(from, to);
        let response = items.send(&data.state, &query, b"name\nx\n").await;
        assert_eq!(response.status, StatusCode::BAD_REQUEST, "{to}");
        let value = response.json();
        assert_eq!(value["error"]["code"], "invalid_request", "{to}");
        let text = value["error"]["message"].as_str().expect("a message");
        assert!(text.contains(message), "{text}");
    }

    // A read-only connection.
    let query = items.query("name").replace(&data.writable, &data.read_only);
    let response = items.send(&data.state, &query, b"name\nx\n").await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    assert_eq!(response.json()["error"]["code"], "read_only");
    assert_eq!(items.rows().await, "5");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_import_ends_at_the_limit() {
    let Some(data) = Data::new("import_limit").await else {
        return;
    };
    let items = CsvTarget::new(&data, "items");
    let limited = support::state_with(&data.dir, |config| {
        config.auth_enabled = false;
        config.import_limit = powview_core::config::import_limit(Some("1")).expect("one megabyte");
    })
    .await;

    let mut file = b"name\n".to_vec();
    while file.len() < 1024 * 1024 {
        file.extend_from_slice(b"one row of a file that is too large\n");
    }
    let pieces: Vec<_> = file
        .chunks(64 * 1024)
        .map(|piece| Ok::<_, std::io::Error>(piece.to_vec()))
        .collect();
    // One body declares its size, and the other is over the limit when most rows are inserted.
    for body in [
        Body::from(file),
        Body::from_stream(futures_util::stream::iter(pieces)),
    ] {
        let request = Request::post(format!("/api/import/csv?{}", items.query("name")))
            .header("host", "127.0.0.1:3333")
            .body(body)
            .expect("a request");
        let response: Response = send_request(build_router(limited.clone()), request)
            .await
            .into();
        assert_eq!(response.status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            response.json(),
            json!({"error": {"code": "too_large",
                "message": "The file is larger than 1 MB. Set POWVIEW_MAX_IMPORT_MB to allow more."}})
        );
    }
    assert_eq!(items.rows().await, "5");
}

/// A table that files are imported into.
struct CsvTarget<'a> {
    data: &'a Data,
    table: &'static str,
}

impl<'a> CsvTarget<'a> {
    fn new(data: &'a Data, table: &'static str) -> Self {
        Self { data, table }
    }

    /// The query string for a file with a header and commas. `columns` are the columns of the table
    /// in the order of the file, with commas between them.
    fn query(&self, columns: &str) -> String {
        let mapping: Vec<Value> = columns
            .split_terminator(',')
            .enumerate()
            .map(|(source, column)| json!({"column": column, "source": source}))
            .collect();
        format!(
            "connection={}&database=shop&schema={}&table={}&header=1&nullEmpty=1&delimiter=,&mapping={}",
            self.data.writable,
            self.data.schema,
            self.table,
            query_value(&Value::from(mapping).to_string())
        )
    }

    async fn send(&self, state: &ApiState, query: &str, file: &[u8]) -> Response {
        send(
            state,
            Method::POST,
            &format!("/api/import/csv?{query}"),
            &[("content-type", "text/csv")],
            Some(file.to_vec()),
        )
        .await
    }

    async fn import(&self, columns: &str, file: &[u8]) -> Response {
        self.send(&self.data.state, &self.query(columns), file)
            .await
    }

    /// The number of rows in the table.
    async fn rows(&self) -> String {
        let (schema, table) = (&self.data.schema, self.table);
        self.data
            .value(&format!("SELECT count(*) FROM {schema}.{table}"))
            .await
    }
}
