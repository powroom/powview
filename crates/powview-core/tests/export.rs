//! Integration tests for table export: exact bytes per format, streaming, filters and errors.
//! They need `POWVIEW_TEST_DATABASE_URL` (see `common`), and skip when it is not set.
//!
//! Every test uses its own schema from `common::schema` and drops it at the end. No test touches
//! `public`.

mod common;

use powview_core::postgres::Pool;
use powview_core::query::literal::quote_ident;
use powview_core::query::view::{
    Filter, FilterOperator, RowFilter, Sort, SortDirection, TableView,
};
use powview_core::transfer::export::{TableExportFormat, TableExportRequest, export_table};

// ---------------------------------------------------------------------------
// Table export
// ---------------------------------------------------------------------------

fn export_request(schema: &str, table: &str, format: TableExportFormat) -> TableExportRequest {
    TableExportRequest {
        schema: schema.to_owned(),
        table: table.to_owned(),
        format,
        view: TableView::default(),
    }
}

/// Reads a whole export. Returns the bytes it gave and the error that stopped it, if any.
async fn export_bytes(pool: &Pool, request: &TableExportRequest) -> (Vec<u8>, Option<String>) {
    let mut body = Vec::new();
    let mut export = match export_table(pool, request).await {
        Ok(export) => export,
        Err(error) => return (body, Some(error.to_string())),
    };
    loop {
        match export.next_chunk().await {
            Ok(Some(piece)) => body.extend(piece),
            Ok(None) => return (body, None),
            Err(error) => return (body, Some(error.to_string())),
        }
    }
}

/// The bytes of an export that must succeed.
async fn export_ok(pool: &Pool, request: &TableExportRequest) -> Vec<u8> {
    let (body, error) = export_bytes(pool, request).await;
    assert_eq!(error, None);
    body
}

async fn setup_tricky_table(pool: &Pool, schema: &str) {
    common::run(
        pool,
        &format!(
            "CREATE TABLE {}.items (\
               id integer PRIMARY KEY, \"0\" text, name text, note text, \
               ok boolean, amount numeric(10,2), payload jsonb, \"Größe\" text)",
            quote_ident(schema)
        ),
    )
    .await;
    common::run(
        pool,
        &format!(
            "INSERT INTO {t}.items VALUES \
             (1, 'z0', 'plain', NULL, true, 1.50, '{{\"a\":[1,2]}}', 'p1'), \
             (2, 'a,b', 'say \"hi\"', 'line one\nC:\\temp', false, -12.75, '[1,\"two\"]', NULL), \
             (3, '', 'ünï 😀 O''Brien', 'cr\rhere', NULL, 0.00, '{{\"big\": 9007199254740993}}', 'x')",
            t = quote_ident(schema)
        ),
    )
    .await;
}

#[tokio::test]
async fn export_csv_writes_exact_bytes() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "csv").await;
    let schema = schema.as_str();
    setup_tricky_table(&pool, schema).await;

    let body = export_ok(
        &pool,
        &export_request(schema, "items", TableExportFormat::Csv),
    )
    .await;
    assert_eq!(
        String::from_utf8(body).expect("utf-8"),
        "id,0,name,note,ok,amount,payload,Größe\r\n\
         1,z0,plain,,true,1.50,\"{\"\"a\"\": [1, 2]}\",p1\r\n\
         2,\"a,b\",\"say \"\"hi\"\"\",\"line one\nC:\\temp\",false,-12.75,\"[1, \"\"two\"\"]\",\r\n\
         3,,ünï 😀 O'Brien,\"cr\rhere\",,0.00,\"{\"\"big\"\": 9007199254740993}\",x\r\n"
    );
    common::drop_schema(&pool, schema).await;
}

#[tokio::test]
async fn export_json_writes_exact_bytes() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "json").await;
    let schema = schema.as_str();
    setup_tricky_table(&pool, schema).await;

    let body = export_ok(
        &pool,
        &export_request(schema, "items", TableExportFormat::Json),
    )
    .await;
    // Columns keep their order, numeric text becomes numbers, and jsonb
    // values are written as PostgreSQL returns them, so the big embedded
    // integer stays exact.
    assert_eq!(
        String::from_utf8(body).expect("utf-8"),
        "[\n\
         {\"id\":1,\"0\":\"z0\",\"name\":\"plain\",\"note\":null,\"ok\":true,\"amount\":1.50,\"payload\":{\"a\": [1, 2]},\"Größe\":\"p1\"},\n\
         {\"id\":2,\"0\":\"a,b\",\"name\":\"say \\\"hi\\\"\",\"note\":\"line one\\nC:\\\\temp\",\"ok\":false,\"amount\":-12.75,\"payload\":[1, \"two\"],\"Größe\":null},\n\
         {\"id\":3,\"0\":\"\",\"name\":\"ünï 😀 O'Brien\",\"note\":\"cr\\rhere\",\"ok\":null,\"amount\":0.00,\"payload\":{\"big\": 9007199254740993},\"Größe\":\"x\"}\n\
         ]\n"
    );
    common::drop_schema(&pool, schema).await;
}

#[tokio::test]
async fn export_ndjson_writes_exact_bytes() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "ndjson").await;
    let schema = schema.as_str();
    setup_tricky_table(&pool, schema).await;

    let body = export_ok(
        &pool,
        &export_request(schema, "items", TableExportFormat::Ndjson),
    )
    .await;
    let text = String::from_utf8(body).expect("utf-8");
    let mut lines = text.split('\n').collect::<Vec<_>>();
    assert_eq!(lines.pop(), Some(""));
    assert_eq!(lines.len(), 3);
    assert_eq!(
        lines[0],
        "{\"id\":1,\"0\":\"z0\",\"name\":\"plain\",\"note\":null,\"ok\":true,\"amount\":1.50,\"payload\":{\"a\": [1, 2]},\"Größe\":\"p1\"}"
    );
    assert_eq!(
        lines[2],
        "{\"id\":3,\"0\":\"\",\"name\":\"ünï 😀 O'Brien\",\"note\":\"cr\\rhere\",\"ok\":null,\"amount\":0.00,\"payload\":{\"big\": 9007199254740993},\"Größe\":\"x\"}"
    );
    // Every line parses on its own.
    for line in &lines {
        serde_json::from_str::<serde_json::Value>(line).expect("valid JSON");
    }
    common::drop_schema(&pool, schema).await;
}

#[tokio::test]
async fn export_sql_writes_exact_bytes() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "sql").await;
    let schema = schema.as_str();
    setup_tricky_table(&pool, schema).await;

    let body = export_ok(
        &pool,
        &export_request(schema, "items", TableExportFormat::Sql),
    )
    .await;
    let table = format!("\"{schema}\".\"items\"");
    assert_eq!(
        String::from_utf8(body).expect("utf-8"),
        format!(
            "INSERT INTO {table} (id, \"0\", name, note, ok, amount, payload, \"Größe\") VALUES (1, 'z0', 'plain', NULL, TRUE, 1.50, '{{\"a\": [1, 2]}}', 'p1');\n\
             INSERT INTO {table} (id, \"0\", name, note, ok, amount, payload, \"Größe\") VALUES (2, 'a,b', 'say \"hi\"', E'line one\nC:\\\\temp', FALSE, -12.75, '[1, \"two\"]', NULL);\n\
             INSERT INTO {table} (id, \"0\", name, note, ok, amount, payload, \"Größe\") VALUES (3, '', 'ünï 😀 O''Brien', 'cr\rhere', NULL, 0.00, '{{\"big\": 9007199254740993}}', 'x');\n"
        )
    );
    common::drop_schema(&pool, schema).await;
}

#[tokio::test]
async fn export_empty_table_matches_each_format() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "empty").await;
    let schema = schema.as_str();
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.t (id int PRIMARY KEY, name text)",
            quote_ident(schema)
        ),
    )
    .await;

    for (format, expected) in [
        (TableExportFormat::Csv, "id,name\r\n"),
        (TableExportFormat::Json, "[\n]\n"),
        (TableExportFormat::Ndjson, ""),
        (TableExportFormat::Sql, "-- no rows\n"),
    ] {
        let body = export_ok(&pool, &export_request(schema, "t", format)).await;
        assert_eq!(String::from_utf8(body).expect("utf-8"), expected);
    }
    common::drop_schema(&pool, schema).await;
}

#[tokio::test]
async fn a_csv_row_with_one_empty_text_column_is_quoted() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "one_column").await;
    let schema = schema.as_str();
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {s}.t (name text);\
             INSERT INTO {s}.t VALUES (''), (NULL)",
            s = quote_ident(schema)
        ),
    )
    .await;

    // A record with one empty field would read as an empty line, so it is quoted.
    let body = export_ok(&pool, &export_request(schema, "t", TableExportFormat::Csv)).await;
    assert_eq!(
        String::from_utf8(body).expect("utf-8"),
        "name\r\n\"\"\r\n\"\"\r\n"
    );
    common::drop_schema(&pool, schema).await;
}

#[tokio::test]
async fn an_ndjson_line_holds_a_whole_row_when_its_json_has_line_breaks() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "json_lines").await;
    let schema = schema.as_str();
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {s}.t (doc json);\
             INSERT INTO {s}.t VALUES ('{{\n  \"a\": 1\n}}'), ('[]')",
            s = quote_ident(schema)
        ),
    )
    .await;

    let body = export_ok(
        &pool,
        &export_request(schema, "t", TableExportFormat::Ndjson),
    )
    .await;
    assert_eq!(
        String::from_utf8(body).expect("utf-8"),
        "{\"doc\":{   \"a\": 1 }}\n{\"doc\":[]}\n"
    );
    common::drop_schema(&pool, schema).await;
}

#[tokio::test]
async fn export_numbers_follow_the_number_rule() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "numbers").await;
    let schema = schema.as_str();
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {s}.t (id int PRIMARY KEY, tiny float8, nan float8, price money);\
             INSERT INTO {s}.t VALUES (1, 1e-7, 'NaN', 1.00), (2, 3, 2.5, 2.00)",
            s = quote_ident(schema)
        ),
    )
    .await;

    let body = export_ok(&pool, &export_request(schema, "t", TableExportFormat::Json)).await;
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&body).expect("valid JSON");
    // An exponent is still a JSON number, NaN is not, and money is text
    // whatever the server's locale writes for it.
    assert_eq!(rows[0]["tiny"], serde_json::json!(1e-7));
    assert_eq!(rows[0]["nan"], serde_json::json!("NaN"));
    assert!(rows[0]["price"].is_string(), "{}", rows[0]["price"]);
    assert_eq!(rows[1]["tiny"], serde_json::json!(3));
    assert_eq!(rows[1]["nan"], serde_json::json!(2.5));

    // The same rule in SQL: a number is written bare, NaN and money are quoted.
    let body = export_ok(&pool, &export_request(schema, "t", TableExportFormat::Sql)).await;
    let sql = String::from_utf8(body).expect("utf-8");
    assert!(sql.contains("VALUES (1, 1e-07, 'NaN', '"), "{sql}");
    assert!(sql.contains("VALUES (2, 3, 2.5, '"), "{sql}");
    common::drop_schema(&pool, schema).await;
}

#[tokio::test]
async fn export_streams_in_pieces_past_one_batch() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "big").await;
    let schema = schema.as_str();
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {s}.t (id int PRIMARY KEY, note text);\
             INSERT INTO {s}.t SELECT g, NULL FROM generate_series(1, 20000) g",
            s = quote_ident(schema)
        ),
    )
    .await;

    let mut export = export_table(&pool, &export_request(schema, "t", TableExportFormat::Csv))
        .await
        .expect("export starts");
    let mut pieces = Vec::new();
    while let Some(piece) = export.next_chunk().await.expect("a piece is read") {
        pieces.push(piece);
    }
    // A piece ends with the row that brings it to 64 KB, and 64 bytes leave room for that row. The
    // rows of NULLs do not pile up in one piece.
    assert!(pieces.len() > 1, "{} piece(s)", pieces.len());
    for piece in &pieces {
        assert!(piece.len() < 64 * 1024 + 64, "{} bytes", piece.len());
    }
    let csv = String::from_utf8(pieces.concat()).expect("utf-8");
    assert_eq!(csv.lines().count(), 20_001);
    assert!(csv.starts_with("id,note\r\n1,\r\n"));
    assert!(csv.ends_with("20000,\r\n"));
    common::drop_schema(&pool, schema).await;
}

#[tokio::test]
async fn export_honors_filters_and_sort() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "filter").await;
    let schema = schema.as_str();
    setup_tricky_table(&pool, schema).await;

    // The filter keeps the rows 1 and 2 (`plain` and `say "hi"`), so the descending sort has two
    // rows to put in order. Row 3 has no `a` in its name and is left out.
    let mut request = export_request(schema, "items", TableExportFormat::Csv);
    request.view = TableView {
        rows: RowFilter {
            filters: vec![Filter {
                column: "name".to_owned(),
                op: FilterOperator::Contains,
                value: Some("a".to_owned()),
            }],
            ..RowFilter::default()
        },
        sort: vec![Sort {
            column: "id".to_owned(),
            direction: SortDirection::Desc,
        }],
    };
    let body = export_ok(&pool, &request).await;
    assert_eq!(
        String::from_utf8(body).expect("utf-8"),
        "id,0,name,note,ok,amount,payload,Größe\r\n\
         2,\"a,b\",\"say \"\"hi\"\"\",\"line one\nC:\\temp\",false,-12.75,\"[1, \"\"two\"\"]\",\r\n\
         1,z0,plain,,true,1.50,\"{\"\"a\"\": [1, 2]}\",p1\r\n"
    );
    common::drop_schema(&pool, schema).await;
}

#[tokio::test]
async fn export_errors_name_the_problem() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "err").await;
    let schema = schema.as_str();
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.t (id int PRIMARY KEY)",
            quote_ident(schema)
        ),
    )
    .await;

    // A bad WHERE is refused before the first piece: nothing is written.
    let mut bad_where = export_request(schema, "t", TableExportFormat::Csv);
    bad_where.view.rows.where_clause = Some("this is not sql (((".to_owned());
    let (body, error) = export_bytes(&pool, &bad_where).await;
    assert!(body.is_empty());
    // The text is PostgreSQL's own parse error.
    let message = error.expect("the refusal is an error");
    assert!(message.contains("syntax error"), "{message}");

    // Unknown relations and columns report fixed messages.
    let (body, error) = export_bytes(
        &pool,
        &export_request(schema, "nope", TableExportFormat::Csv),
    )
    .await;
    assert!(body.is_empty());
    assert_eq!(
        error,
        Some(format!("Relation {schema}.nope does not exist"))
    );

    let mut bad_column = export_request(schema, "t", TableExportFormat::Csv);
    bad_column.view.rows.filters = vec![Filter {
        column: "nope".to_owned(),
        op: FilterOperator::Eq,
        value: Some("x".to_owned()),
    }];
    let (body, error) = export_bytes(&pool, &bad_column).await;
    assert!(body.is_empty());
    assert_eq!(error, Some("Unknown column \"nope\"".to_owned()));
    common::drop_schema(&pool, schema).await;
}
