//! PostgreSQL integration tests for Phase 4C (agent queries, table export).
//!
//! Set `POWVIEW_TEST_DATABASE_URL` to a disposable database:
//!
//! ```text
//! docker run -d --name p4c-pg -p 127.0.0.1:55454:5432 \
//!   -e POSTGRES_USER=demo -e POSTGRES_PASSWORD=demo -e POSTGRES_DB=shop \
//!   postgres:17-alpine
//! POWVIEW_TEST_DATABASE_URL=postgres://demo:demo@127.0.0.1:55454/shop \
//!   cargo test -p powview-core --test phase4_agent_export
//! ```
//!
//! Every test uses its own `p4c_*` schema (dropped before and after, so reruns
//! and failures leave nothing behind) and never touches `public`. Without the
//! variable every test skips, so `cargo test -p powview-core` stays green on a
//! machine without PostgreSQL.

use powview_core::agent::{
    AgentQueryInput, agent_describe, agent_schemas, agent_tables, run_agent_query,
};
use powview_core::data::TableView;
use powview_core::export::{TableExportFormat, TableExportRequest, export_table};
use powview_core::literal::quote_ident;
use sqlx::postgres::{PgPool, PgPoolOptions};

fn database_url() -> Option<String> {
    match std::env::var("POWVIEW_TEST_DATABASE_URL") {
        Ok(url) if !url.is_empty() => Some(url),
        _ => {
            eprintln!(
                "skipping: set POWVIEW_TEST_DATABASE_URL to run the PostgreSQL integration tests"
            );
            None
        }
    }
}

async fn pool() -> Option<PgPool> {
    let url = database_url()?;
    Some(
        PgPoolOptions::new()
            .max_connections(8)
            .connect(&url)
            .await
            .expect("test database connects"),
    )
}

async fn run(pool: &PgPool, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap_or_else(|error| panic!("{sql}\n{error}"));
}

async fn fresh_schema(pool: &PgPool, schema: &str) {
    run(
        pool,
        &format!("DROP SCHEMA IF EXISTS {} CASCADE", quote_ident(schema)),
    )
    .await;
    run(pool, &format!("CREATE SCHEMA {}", quote_ident(schema))).await;
}

async fn drop_schema(pool: &PgPool, schema: &str) {
    run(
        pool,
        &format!("DROP SCHEMA IF EXISTS {} CASCADE", quote_ident(schema)),
    )
    .await;
}

fn read(sql: &str) -> AgentQueryInput {
    AgentQueryInput::read(sql.to_owned())
}

fn write(sql: &str) -> AgentQueryInput {
    AgentQueryInput::write(sql.to_owned())
}

// ---------------------------------------------------------------------------
// Agent reads
// ---------------------------------------------------------------------------

#[tokio::test]
async fn agent_read_returns_text_rows() {
    let Some(pool) = pool().await else { return };
    let schema = "p4c_agent_read";
    fresh_schema(&pool, schema).await;
    run(
        &pool,
        &format!(
            "CREATE TABLE {}.items (id int PRIMARY KEY, name text, ok bool, amount numeric(10,2))",
            quote_ident(schema)
        ),
    )
    .await;
    run(
        &pool,
        &format!(
            "INSERT INTO {}.items VALUES (1, 'plain', true, 1.50), (2, NULL, false, -12.75), (3, 'x', NULL, 0)",
            quote_ident(schema)
        ),
    )
    .await;

    let result = run_agent_query(
        &pool,
        &read(&format!(
            "SELECT id, name, ok, amount FROM {}.items ORDER BY id",
            quote_ident(schema)
        )),
    )
    .await
    .expect("read works");

    assert_eq!(
        result
            .columns
            .iter()
            .map(|column| (column.name.as_str(), column.type_name.as_str()))
            .collect::<Vec<_>>(),
        [
            ("id", "int4"),
            ("name", "text"),
            ("ok", "bool"),
            ("amount", "numeric")
        ]
    );
    assert_eq!(
        serde_json::to_value(&result.rows).expect("serializes"),
        serde_json::json!([
            {"id": "1", "name": "plain", "ok": "true", "amount": "1.50"},
            {"id": "2", "name": null, "ok": "false", "amount": "-12.75"},
            {"id": "3", "name": "x", "ok": null, "amount": "0.00"},
        ])
    );
    assert_eq!(result.row_count, Some(3));
    assert!(!result.truncated);
    assert_eq!(result.command.as_deref(), Some("SELECT"));
    drop_schema(&pool, schema).await;
}

#[tokio::test]
async fn agent_read_refuses_writes_before_touching_data() {
    let Some(pool) = pool().await else { return };
    let error = run_agent_query(&pool, &read("DELETE FROM t"))
        .await
        .expect_err("write refused");
    assert_eq!(
        error.message(),
        "Only one read-only statement (SELECT, WITH, EXPLAIN, SHOW, VALUES, TABLE) is allowed with read access."
    );
}

#[tokio::test]
async fn agent_read_only_is_enforced_by_the_database() {
    let Some(pool) = pool().await else { return };
    let schema = "p4c_agent_readonly";
    fresh_schema(&pool, schema).await;
    run(
        &pool,
        &format!(
            "CREATE TABLE {}.t (id int PRIMARY KEY)",
            quote_ident(schema)
        ),
    )
    .await;
    run(
        &pool,
        &format!("INSERT INTO {}.t VALUES (1)", quote_ident(schema)),
    )
    .await;

    // WITH passes the keyword gate; the READ ONLY transaction refuses the write.
    let error = run_agent_query(
        &pool,
        &read(&format!(
            "WITH d AS (DELETE FROM {}.t RETURNING *) SELECT * FROM d",
            quote_ident(schema)
        )),
    )
    .await
    .expect_err("database refuses the write");
    assert!(
        error.message().contains("read-only transaction"),
        "unexpected: {}",
        error.message()
    );
    let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM {}.t",
        quote_ident(schema)
    )))
    .fetch_one(&pool)
    .await
    .expect("count works");
    assert_eq!(count, 1);
    drop_schema(&pool, schema).await;
}

// ---------------------------------------------------------------------------
// Agent writes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn agent_write_commits_one_transaction() {
    let Some(pool) = pool().await else { return };
    let schema = "p4c_agent_write";
    fresh_schema(&pool, schema).await;

    let created = run_agent_query(
        &pool,
        &write(&format!(
            "CREATE TABLE {}.t (id int PRIMARY KEY, name text)",
            quote_ident(schema)
        )),
    )
    .await
    .expect("DDL works");
    assert_eq!(created.command.as_deref(), Some("CREATE TABLE"));
    assert_eq!(created.row_count, None);

    let inserted = run_agent_query(
        &pool,
        &write(&format!(
            "INSERT INTO {}.t VALUES (1, 'a'); INSERT INTO {}.t VALUES (2, 'b'), (3, 'c')",
            quote_ident(schema),
            quote_ident(schema)
        )),
    )
    .await
    .expect("multi-statement write works");
    assert_eq!(inserted.command.as_deref(), Some("INSERT"));
    assert_eq!(inserted.row_count, Some(3));
    assert!(!inserted.truncated);

    let returning = run_agent_query(
        &pool,
        &write(&format!(
            "UPDATE {}.t SET name = 'z' WHERE id = 1 RETURNING id, name",
            quote_ident(schema)
        )),
    )
    .await
    .expect("RETURNING works");
    assert_eq!(returning.command.as_deref(), Some("UPDATE"));
    assert_eq!(returning.row_count, Some(1));
    assert_eq!(
        serde_json::to_value(&returning.rows).expect("serializes"),
        serde_json::json!([{"id": "1", "name": "z"}])
    );

    // The writes above committed: a read sees them.
    let read_back = run_agent_query(
        &pool,
        &read(&format!(
            "SELECT count(*) AS n FROM {}.t",
            quote_ident(schema)
        )),
    )
    .await
    .expect("read back works");
    assert_eq!(
        serde_json::to_value(&read_back.rows).expect("serializes"),
        serde_json::json!([{"n": "3"}])
    );
    drop_schema(&pool, schema).await;
}

#[tokio::test]
async fn agent_write_rolls_back_on_error() {
    let Some(pool) = pool().await else { return };
    let schema = "p4c_agent_rollback";
    fresh_schema(&pool, schema).await;
    run(
        &pool,
        &format!(
            "CREATE TABLE {}.t (id int PRIMARY KEY)",
            quote_ident(schema)
        ),
    )
    .await;

    let error = run_agent_query(
        &pool,
        &write(&format!(
            "INSERT INTO {}.t VALUES (1); INSERT INTO {}.t VALUES ('nope')",
            quote_ident(schema),
            quote_ident(schema)
        )),
    )
    .await
    .expect_err("bad write fails");
    assert!(
        error.message().contains("invalid input syntax"),
        "unexpected: {}",
        error.message()
    );
    let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM {}.t",
        quote_ident(schema)
    )))
    .fetch_one(&pool)
    .await
    .expect("count works");
    assert_eq!(count, 0);
    drop_schema(&pool, schema).await;
}

#[tokio::test]
async fn agent_write_refuses_transaction_statements() {
    let Some(pool) = pool().await else { return };
    let error = run_agent_query(&pool, &write("COMMIT"))
        .await
        .expect_err("COMMIT refused");
    assert!(
        error.message().starts_with("Transaction statements"),
        "unexpected: {}",
        error.message()
    );
}

// ---------------------------------------------------------------------------
// Agent limits
// ---------------------------------------------------------------------------

#[tokio::test]
async fn agent_max_rows_defaults_truncates_and_caps() {
    let Some(pool) = pool().await else { return };
    let schema = "p4c_agent_rows";
    fresh_schema(&pool, schema).await;
    run(
        &pool,
        &format!(
            "CREATE TABLE {}.t (id int PRIMARY KEY)",
            quote_ident(schema)
        ),
    )
    .await;
    run(
        &pool,
        &format!(
            "INSERT INTO {}.t SELECT g FROM generate_series(1, 1200) g",
            quote_ident(schema)
        ),
    )
    .await;
    let sql = format!("SELECT id FROM {}.t ORDER BY id", quote_ident(schema));

    // Default: 200 rows, truncated, no total.
    let defaulted = run_agent_query(&pool, &read(&sql))
        .await
        .expect("read works");
    assert_eq!(defaulted.rows.len(), 200);
    assert!(defaulted.truncated);
    assert_eq!(defaulted.row_count, None);

    // The cap: a request for 5000 clamps to 1000.
    let capped = run_agent_query(
        &pool,
        &AgentQueryInput {
            max_rows: Some(5000),
            ..read(&sql)
        },
    )
    .await
    .expect("read works");
    assert_eq!(capped.rows.len(), 1000);
    assert!(capped.truncated);
    assert_eq!(capped.row_count, None);

    // Under the total: exact rows and count.
    let small = run_agent_query(
        &pool,
        &AgentQueryInput {
            max_rows: Some(50),
            ..read(&sql)
        },
    )
    .await
    .expect("read works");
    assert_eq!(small.rows.len(), 50);
    assert!(small.truncated);

    // Over the total: everything, with a count.
    let all = run_agent_query(
        &pool,
        &AgentQueryInput {
            max_rows: Some(1000),
            ..read(&format!(
                "SELECT id FROM {}.t WHERE id <= 10 ORDER BY id",
                quote_ident(schema)
            ))
        },
    )
    .await
    .expect("read works");
    assert_eq!(all.rows.len(), 10);
    assert!(!all.truncated);
    assert_eq!(all.row_count, Some(10));
    drop_schema(&pool, schema).await;
}

#[tokio::test]
async fn agent_timeout_aborts_the_statement() {
    let Some(pool) = pool().await else { return };
    let error = run_agent_query(
        &pool,
        &AgentQueryInput {
            timeout_ms: Some(500),
            ..read("SELECT pg_sleep(5)")
        },
    )
    .await
    .expect_err("slow query times out");
    assert!(
        error.message().contains("statement timeout"),
        "unexpected: {}",
        error.message()
    );

    // A generous timeout lets the same shape through.
    let ok = run_agent_query(
        &pool,
        &AgentQueryInput {
            timeout_ms: Some(10_000),
            ..read("SELECT pg_sleep(0.1) IS NULL AS slept")
        },
    )
    .await
    .expect("fast query works");
    assert_eq!(
        serde_json::to_value(&ok.rows).expect("serializes"),
        serde_json::json!([{"slept": "false"}])
    );
}

// ---------------------------------------------------------------------------
// Agent schema helpers
// ---------------------------------------------------------------------------

#[tokio::test]
async fn agent_schema_helpers_list_and_describe() {
    let Some(pool) = pool().await else { return };
    let schema = "p4c_agent_meta";
    fresh_schema(&pool, schema).await;
    run(
        &pool,
        &format!(
            "CREATE TABLE {}.orders (id int PRIMARY KEY, customer text NOT NULL DEFAULT 'n/a')",
            quote_ident(schema)
        ),
    )
    .await;
    run(
        &pool,
        &format!(
            "COMMENT ON TABLE {}.orders IS 'test orders'",
            quote_ident(schema)
        ),
    )
    .await;

    let schemas = agent_schemas(&pool).await.expect("schemas work");
    assert!(
        schemas
            .iter()
            .any(|entry| entry.name == schema && !entry.is_system),
        "own schema listed"
    );

    let tables = agent_tables(&pool, None).await.expect("tables work");
    let found = tables
        .iter()
        .find(|table| table.schema == schema && table.name == "orders")
        .expect("table listed");
    assert_eq!(found.kind, "r");
    assert_eq!(found.comment.as_deref(), Some("test orders"));

    let filtered = agent_tables(&pool, Some(schema))
        .await
        .expect("filtered tables work");
    assert!(filtered.iter().all(|table| table.schema == schema));
    assert!(filtered.iter().any(|table| table.name == "orders"));
    let missing = agent_tables(&pool, Some("p4c_agent_nope"))
        .await
        .expect("missing schema works");
    assert!(missing.is_empty());

    let described = agent_describe(&pool, schema, "orders")
        .await
        .expect("describe works");
    assert_eq!(described.schema, schema);
    assert_eq!(described.name, "orders");
    assert_eq!(described.kind, "r");
    assert_eq!(described.comment.as_deref(), Some("test orders"));
    assert_eq!(described.columns.len(), 2);
    assert_eq!(described.columns[0].name, "id");
    assert_eq!(described.columns[0].type_name, "integer");
    assert!(!described.columns[0].nullable);
    assert!(described.columns[0].primary_key);
    assert_eq!(described.columns[1].name, "customer");
    assert!(described.columns[1].default_value.is_some());
    assert!(
        described
            .indexes
            .iter()
            .any(|index| index.name == "orders_pkey"),
        "primary key index listed: {:?}",
        described.indexes
    );
    // The wire shape renames `type` and `default`.
    let wire = serde_json::to_value(&described).expect("serializes");
    assert_eq!(wire["columns"][0]["type"], serde_json::json!("integer"));
    assert_eq!(wire["columns"][0]["default"], serde_json::Value::Null);
    assert_eq!(wire["columns"][0]["primaryKey"], serde_json::json!(true));
    assert_eq!(wire["kind"], serde_json::json!("r"));
    drop_schema(&pool, schema).await;
}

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

async fn setup_tricky_table(pool: &PgPool, schema: &str) {
    fresh_schema(pool, schema).await;
    run(
        pool,
        &format!(
            "CREATE TABLE {}.items (\
               id integer PRIMARY KEY, \"0\" text, name text, note text, \
               ok boolean, amount numeric(10,2), payload jsonb, \"__proto__\" text)",
            quote_ident(schema)
        ),
    )
    .await;
    run(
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
    let Some(pool) = pool().await else { return };
    let schema = "p4c_export_csv";
    setup_tricky_table(&pool, schema).await;

    let mut body: Vec<u8> = Vec::new();
    let rows = export_table(
        &pool,
        &export_request(schema, "items", TableExportFormat::Csv),
        &mut body,
    )
    .await
    .expect("csv export works");
    assert_eq!(rows, 3);
    assert_eq!(
        String::from_utf8(body).expect("utf-8"),
        "id,0,name,note,ok,amount,payload,__proto__\r\n\
         1,z0,plain,,true,1.50,\"{\"\"a\"\": [1, 2]}\",p1\r\n\
         2,\"a,b\",\"say \"\"hi\"\"\",\"line one\nC:\\temp\",false,-12.75,\"[1, \"\"two\"\"]\",\r\n\
         3,,ünï 😀 O'Brien,\"cr\rhere\",,0.00,\"{\"\"big\"\": 9007199254740993}\",x\r\n"
    );
    drop_schema(&pool, schema).await;
}

#[tokio::test]
async fn export_json_writes_exact_bytes() {
    let Some(pool) = pool().await else { return };
    let schema = "p4c_export_json";
    setup_tricky_table(&pool, schema).await;

    let mut body: Vec<u8> = Vec::new();
    let rows = export_table(
        &pool,
        &export_request(schema, "items", TableExportFormat::Json),
        &mut body,
    )
    .await
    .expect("json export works");
    assert_eq!(rows, 3);
    // The "0" column sorts first (integer-like keys), numeric text becomes
    // numbers, the big embedded integer rounds the way JSON.parse rounds it.
    assert_eq!(
        String::from_utf8(body).expect("utf-8"),
        "[\n\
         {\"0\":\"z0\",\"id\":1,\"name\":\"plain\",\"note\":null,\"ok\":true,\"amount\":1.5,\"payload\":{\"a\":[1,2]},\"__proto__\":\"p1\"},\n\
         {\"0\":\"a,b\",\"id\":2,\"name\":\"say \\\"hi\\\"\",\"note\":\"line one\\nC:\\\\temp\",\"ok\":false,\"amount\":-12.75,\"payload\":[1,\"two\"],\"__proto__\":null},\n\
         {\"0\":\"\",\"id\":3,\"name\":\"ünï 😀 O'Brien\",\"note\":\"cr\\rhere\",\"ok\":null,\"amount\":0,\"payload\":{\"big\":9007199254740992},\"__proto__\":\"x\"}\n\
         ]\n"
    );
    drop_schema(&pool, schema).await;
}

#[tokio::test]
async fn export_ndjson_writes_exact_bytes() {
    let Some(pool) = pool().await else { return };
    let schema = "p4c_export_ndjson";
    setup_tricky_table(&pool, schema).await;

    let mut body: Vec<u8> = Vec::new();
    let rows = export_table(
        &pool,
        &export_request(schema, "items", TableExportFormat::Ndjson),
        &mut body,
    )
    .await
    .expect("ndjson export works");
    assert_eq!(rows, 3);
    let text = String::from_utf8(body).expect("utf-8");
    let mut lines = text.split('\n').collect::<Vec<_>>();
    assert_eq!(lines.pop(), Some(""));
    assert_eq!(lines.len(), 3);
    assert_eq!(
        lines[0],
        "{\"0\":\"z0\",\"id\":1,\"name\":\"plain\",\"note\":null,\"ok\":true,\"amount\":1.5,\"payload\":{\"a\":[1,2]},\"__proto__\":\"p1\"}"
    );
    assert_eq!(
        lines[2],
        "{\"0\":\"\",\"id\":3,\"name\":\"ünï 😀 O'Brien\",\"note\":\"cr\\rhere\",\"ok\":null,\"amount\":0,\"payload\":{\"big\":9007199254740992},\"__proto__\":\"x\"}"
    );
    // Every line parses on its own.
    for line in &lines {
        serde_json::from_str::<serde_json::Value>(line).expect("valid JSON");
    }
    drop_schema(&pool, schema).await;
}

#[tokio::test]
async fn export_sql_writes_exact_bytes() {
    let Some(pool) = pool().await else { return };
    let schema = "p4c_export_sql";
    setup_tricky_table(&pool, schema).await;

    let mut body: Vec<u8> = Vec::new();
    let rows = export_table(
        &pool,
        &export_request(schema, "items", TableExportFormat::Sql),
        &mut body,
    )
    .await
    .expect("sql export works");
    assert_eq!(rows, 3);
    let table = format!("\"{schema}\".\"items\"");
    assert_eq!(
        String::from_utf8(body).expect("utf-8"),
        format!(
            "INSERT INTO {table} (id, \"0\", name, note, ok, amount, payload, __proto__) VALUES (1, 'z0', 'plain', NULL, TRUE, 1.50, '{{\"a\": [1, 2]}}', 'p1');\n\
             INSERT INTO {table} (id, \"0\", name, note, ok, amount, payload, __proto__) VALUES (2, 'a,b', 'say \"hi\"', E'line one\nC:\\\\temp', FALSE, -12.75, '[1, \"two\"]', NULL);\n\
             INSERT INTO {table} (id, \"0\", name, note, ok, amount, payload, __proto__) VALUES (3, '', 'ünï 😀 O''Brien', 'cr\rhere', NULL, 0.00, '{{\"big\": 9007199254740993}}', 'x');\n"
        )
    );
    drop_schema(&pool, schema).await;
}

#[tokio::test]
async fn export_empty_table_matches_each_format() {
    let Some(pool) = pool().await else { return };
    let schema = "p4c_export_empty";
    fresh_schema(&pool, schema).await;
    run(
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
        let mut body: Vec<u8> = Vec::new();
        let rows = export_table(&pool, &export_request(schema, "t", format), &mut body)
            .await
            .expect("empty export works");
        assert_eq!(rows, 0);
        assert_eq!(String::from_utf8(body).expect("utf-8"), expected);
    }
    drop_schema(&pool, schema).await;
}

#[tokio::test]
async fn export_streams_past_one_batch() {
    let Some(pool) = pool().await else { return };
    let schema = "p4c_export_big";
    fresh_schema(&pool, schema).await;
    run(
        &pool,
        &format!(
            "CREATE TABLE {}.t (id int PRIMARY KEY)",
            quote_ident(schema)
        ),
    )
    .await;
    // 2500 rows cross the 1000-row batch size twice.
    run(
        &pool,
        &format!(
            "INSERT INTO {}.t SELECT g FROM generate_series(1, 2500) g",
            quote_ident(schema)
        ),
    )
    .await;

    let mut csv: Vec<u8> = Vec::new();
    let rows = export_table(
        &pool,
        &export_request(schema, "t", TableExportFormat::Csv),
        &mut csv,
    )
    .await
    .expect("big csv export works");
    assert_eq!(rows, 2500);
    let csv = String::from_utf8(csv).expect("utf-8");
    assert_eq!(csv.lines().count(), 2501);
    assert!(csv.starts_with("id\r\n1\r\n"));
    assert!(csv.ends_with("2500\r\n"));

    let mut json: Vec<u8> = Vec::new();
    let rows = export_table(
        &pool,
        &export_request(schema, "t", TableExportFormat::Json),
        &mut json,
    )
    .await
    .expect("big json export works");
    assert_eq!(rows, 2500);
    // Valid across batches: the commas between them are exact.
    let parsed: Vec<serde_json::Value> = serde_json::from_slice(&json).expect("valid JSON");
    assert_eq!(parsed.len(), 2500);
    assert_eq!(parsed[0]["id"], serde_json::json!(1));
    assert_eq!(parsed[2499]["id"], serde_json::json!(2500));

    let mut ndjson: Vec<u8> = Vec::new();
    let rows = export_table(
        &pool,
        &export_request(schema, "t", TableExportFormat::Ndjson),
        &mut ndjson,
    )
    .await
    .expect("big ndjson export works");
    assert_eq!(rows, 2500);
    assert_eq!(ndjson.split(|byte| *byte == b'\n').count(), 2501);
    drop_schema(&pool, schema).await;
}

#[tokio::test]
async fn export_honors_filters_and_sort() {
    let Some(pool) = pool().await else { return };
    let schema = "p4c_export_filter";
    setup_tricky_table(&pool, schema).await;

    let mut request = export_request(schema, "items", TableExportFormat::Csv);
    request.view = serde_json::from_value(serde_json::json!({
        "filters": [{"column": "name", "op": "contains", "value": "hi"}],
        "sort": [{"column": "id", "direction": "desc"}],
    }))
    .expect("view parses");
    let mut body: Vec<u8> = Vec::new();
    let rows = export_table(&pool, &request, &mut body)
        .await
        .expect("filtered export works");
    assert_eq!(rows, 1);
    assert_eq!(
        String::from_utf8(body).expect("utf-8"),
        "id,0,name,note,ok,amount,payload,__proto__\r\n\
         2,\"a,b\",\"say \"\"hi\"\"\",\"line one\nC:\\temp\",false,-12.75,\"[1, \"\"two\"\"]\",\r\n"
    );
    drop_schema(&pool, schema).await;
}

#[tokio::test]
async fn export_errors_leave_no_bytes_and_name_the_problem() {
    let Some(pool) = pool().await else { return };
    let schema = "p4c_export_err";
    fresh_schema(&pool, schema).await;
    run(
        &pool,
        &format!(
            "CREATE TABLE {}.t (id int PRIMARY KEY)",
            quote_ident(schema)
        ),
    )
    .await;

    // A bad WHERE fails the probe: nothing is written.
    let mut bad_where = export_request(schema, "t", TableExportFormat::Csv);
    bad_where.view.where_clause = Some("this is not sql (((".to_owned());
    let mut body: Vec<u8> = Vec::new();
    let error = export_table(&pool, &bad_where, &mut body)
        .await
        .expect_err("bad WHERE fails");
    assert!(body.is_empty());
    assert!(!error.message().is_empty());

    // Unknown relations and columns report the reference messages.
    let mut body: Vec<u8> = Vec::new();
    let error = export_table(
        &pool,
        &export_request(schema, "nope", TableExportFormat::Csv),
        &mut body,
    )
    .await
    .expect_err("unknown table fails");
    assert_eq!(
        error.message(),
        format!("Relation {schema}.nope does not exist")
    );

    let mut bad_column = export_request(schema, "t", TableExportFormat::Csv);
    bad_column.view = serde_json::from_value(serde_json::json!({
        "filters": [{"column": "nope", "op": "eq", "value": "x"}],
        "sort": [],
    }))
    .expect("view parses");
    let error = export_table(&pool, &bad_column, &mut body)
        .await
        .expect_err("unknown column fails");
    assert_eq!(error.message(), "Unknown column \"nope\"");
    drop_schema(&pool, schema).await;
}

struct FailWriter;

impl tokio::io::AsyncWrite for FailWriter {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        _context: &mut std::task::Context<'_>,
        _bytes: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::task::Poll::Ready(Err(std::io::Error::other("boom")))
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn export_writer_errors_surface() {
    let Some(pool) = pool().await else { return };
    let schema = "p4c_export_io";
    fresh_schema(&pool, schema).await;
    run(
        &pool,
        &format!(
            "CREATE TABLE {}.t (id int PRIMARY KEY)",
            quote_ident(schema)
        ),
    )
    .await;
    run(
        &pool,
        &format!("INSERT INTO {}.t VALUES (1)", quote_ident(schema)),
    )
    .await;

    let mut writer = FailWriter;
    let error = export_table(
        &pool,
        &export_request(schema, "t", TableExportFormat::Csv),
        &mut writer,
    )
    .await
    .expect_err("writer error fails");
    assert_eq!(error.message(), "boom");
    drop_schema(&pool, schema).await;
}
