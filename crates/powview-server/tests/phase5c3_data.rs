//! Phase 5C-3 in-process router tests for the data routes.
//!
//! The live half needs a PostgreSQL server and returns early without
//! `POWVIEW_TEST_DATABASE_URL`:
//!
//! ```text
//! docker run -d --name p5c3-pg -p 127.0.0.1:55465:5432 \
//!   -e POSTGRES_USER=demo -e POSTGRES_PASSWORD=demo -e POSTGRES_DB=shop postgres:17-alpine
//! POWVIEW_TEST_DATABASE_URL=postgres://demo:demo@127.0.0.1:55465/shop \
//!   cargo test -p powview-server --test phase5c3_data
//! ```
//!
//! Objects use a `p5c3_` prefix plus the process id and are dropped at the
//! end; the temp data dir removes itself.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use powview_core::store;
use powview_core::types::{AiAccess, ConnectionColor, ConnectionInput, SshInputUpdate, SslMode};
use powview_server::{ApiState, ServerConfig, build_router};
use serde_json::{Value, json};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{AssertSqlSafe, PgPool, Row};
use tower::ServiceExt;

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);
static NEXT_OBJECT: AtomicU64 = AtomicU64::new(0);

struct TestDir(PathBuf);

impl TestDir {
    fn new(name: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let path =
            std::env::temp_dir().join(format!("powview-5c3-{}-{id}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("temp dir creates");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn test_url() -> Option<String> {
    std::env::var("POWVIEW_TEST_DATABASE_URL").ok()
}

fn object_name(tag: &str) -> String {
    let index = NEXT_OBJECT.fetch_add(1, Ordering::SeqCst);
    format!("p5c3_{tag}_{}_{index}", std::process::id())
}

/// A data dir with a connection to the test database. The core store reads
/// `POWVIEW_DATA_DIR`, so the variable is set for this test process only (each
/// integration test binary is its own process).
fn create_connection(url: &str, read_only: bool) -> String {
    let options = PgConnectOptions::from_str(url).expect("test URL is a PostgreSQL URL");
    let password = url
        .split("://")
        .nth(1)
        .and_then(|rest| rest.split('@').next())
        .and_then(|credentials| credentials.split_once(':'))
        .map(|(_, password)| password.to_owned());
    let input = ConnectionInput {
        name: format!("Test {}", std::process::id()),
        color: ConnectionColor::Blue,
        host: options.get_host().to_owned(),
        port: options.get_port(),
        database: options.get_database().unwrap_or("shop").to_owned(),
        user: options.get_username().to_owned(),
        password,
        clear_password: false,
        ssl: SslMode::Disable,
        read_only,
        ai_access: Some(AiAccess::Write),
        production: None,
        ssh: SshInputUpdate::Keep,
    };
    store::create_connection(input)
        .expect("connection creates")
        .id
}

async fn setup(pool: &PgPool, sql: &str) {
    sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap_or_else(|error| panic!("{sql}\n{error}"));
}

async fn count(pool: &PgPool, schema: &str, table: &str) -> i64 {
    let sql = format!(
        "SELECT count(*)::int8 AS n FROM {}.{}",
        powview_core::literal::quote_ident(schema),
        powview_core::literal::quote_ident(table)
    );
    sqlx::query_scalar::<_, i64>(AssertSqlSafe(sql))
        .fetch_one(pool)
        .await
        .expect("count works")
}

struct Response {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Response {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|error| {
            panic!(
                "body is JSON: {error}\n{}",
                String::from_utf8_lossy(&self.body)
            )
        })
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

async fn send(
    router: &Router,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<Vec<u8>>,
) -> Response {
    let mut builder = Request::builder().method(method).uri(path);
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("host"))
    {
        builder = builder.header("host", "127.0.0.1:3333");
    }
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let request = builder
        .body(body.map_or_else(Body::empty, Body::from))
        .expect("request builds");
    let response = router
        .clone()
        .oneshot(request)
        .await
        .expect("router is infallible");
    let status = response.status();
    let headers = response.headers().clone();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body reads")
        .to_bytes()
        .to_vec();
    Response {
        status,
        headers,
        body,
    }
}

fn post(body: &Value) -> (Vec<(&'static str, &'static str)>, Option<Vec<u8>>) {
    (
        vec![("content-type", "application/json")],
        Some(serde_json::to_vec(body).expect("body serializes")),
    )
}

fn header_value(headers: &HeaderMap, name: header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

fn gunzip(bytes: &[u8]) -> Vec<u8> {
    let mut decoder = flate2::read::GzDecoder::new(bytes);
    let mut out = Vec::new();
    decoder.read_to_end(&mut out).expect("gzip decompresses");
    out
}

#[tokio::test]
async fn data_routes_match_the_reference() {
    let Some(url) = test_url() else {
        return;
    };
    let dir = TestDir::new("data");
    // The test binary is one process; these are the same process-wide settings
    // the reference reads. Existing live suites set them the same way.
    unsafe {
        std::env::set_var("POWVIEW_DATA_DIR", dir.path());
        std::env::remove_var("POWVIEW_MAX_IMPORT_MB");
    }

    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .expect("test database connects");
    let schema = object_name("data");
    setup(
        &pool,
        &format!(
            "CREATE SCHEMA {schema};
             CREATE TABLE {schema}.items (
                 id serial PRIMARY KEY,
                 name text NOT NULL,
                 qty integer NOT NULL DEFAULT 0,
                 note text
             );
             INSERT INTO {schema}.items (name, qty, note) VALUES
                 ('alpha', 3, 'first'), ('beta', 1, NULL), ('gamma', 2, 'third'),
                 ('delta', 4, 'fourth'), ('epsilon', 5, NULL);
             CREATE TABLE {schema}.nopk (a text, b text);
             INSERT INTO {schema}.nopk VALUES ('x', '1'), ('y', '2'), ('z', '3');
             CREATE TABLE {schema}.csv_target (
                 id serial PRIMARY KEY,
                 name text NOT NULL,
                 qty integer NOT NULL DEFAULT 0,
                 label text GENERATED ALWAYS AS (name || '!') STORED
             );"
        ),
    )
    .await;

    let writable = create_connection(&url, false);
    let read_only = create_connection(&url, true);

    let mut config = ServerConfig::for_tests(dir.path().to_owned());
    config.auth_enabled = false;
    let state = ApiState::new(config).await.expect("state builds");
    let router = build_router(state.clone());

    let target = json!({"connectionId": writable, "database": "shop"});

    // ------------------------------------------------------------------
    // SQL execution
    // ------------------------------------------------------------------
    let mut body = target.clone();
    body["sql"] = json!("SELECT 1 AS n, true AS b, null AS z");
    body["executionId"] = json!("exec-shape");
    let (headers, payload) = post(&body);
    let result = send(&router, Method::POST, "/api/query", &headers, payload).await;
    assert_eq!(result.status, StatusCode::OK, "{}", result.text());
    let value = result.json();
    assert_eq!(value["error"], Value::Null);
    assert_eq!(value["rolledBack"], false);
    assert_eq!(value["cancelled"], false);
    assert_eq!(value["results"][0]["command"], "SELECT");
    assert_eq!(value["results"][0]["rowCount"], 1);
    assert_eq!(value["results"][0]["rows"], json!([["1", true, null]]));
    assert_eq!(value["results"][0]["fields"][0]["typeName"], "int4");
    assert_eq!(value["results"][0]["fields"][0]["kind"], "number");
    assert_eq!(value["results"][0]["fields"][1]["kind"], "boolean");

    // Two statements keep the script offsets and the statement text.
    let mut body = target.clone();
    body["sql"] = json!("  SELECT 1;\n\nSELECT 2");
    body["executionId"] = json!("exec-two");
    let (headers, payload) = post(&body);
    let value = send(&router, Method::POST, "/api/query", &headers, payload)
        .await
        .json();
    assert_eq!(value["results"].as_array().map(Vec::len), Some(2));
    assert_eq!(value["results"][0]["from"], 2);
    assert_eq!(value["results"][0]["to"], 10);
    assert_eq!(value["results"][1]["from"], 13);

    // A database error stays in the result body with position and statement
    // index, exactly like executeSql.
    let mut body = target.clone();
    body["sql"] = json!(format!("SELECT * FROM {schema}.missing"));
    body["executionId"] = json!("exec-error");
    let (headers, payload) = post(&body);
    let value = send(&router, Method::POST, "/api/query", &headers, payload)
        .await
        .json();
    assert_eq!(value["error"]["code"], "42P01");
    assert_eq!(value["error"]["statementIndex"], 0);
    assert_eq!(
        value["error"]["message"],
        format!("relation \"{schema}.missing\" does not exist")
    );

    // maxRows asks for one extra row and marks the result truncated.
    let mut body = target.clone();
    body["sql"] = json!("SELECT generate_series(1, 5) AS n");
    body["maxRows"] = json!(2);
    body["executionId"] = json!("exec-trunc");
    let (headers, payload) = post(&body);
    let value = send(&router, Method::POST, "/api/query", &headers, payload)
        .await
        .json();
    assert_eq!(value["results"][0]["truncated"], true);
    assert_eq!(value["results"][0]["rowCount"], Value::Null);
    assert_eq!(value["results"][0]["rows"], json!([["1"], ["2"]]));

    // Read-only connections refuse transaction statements before connecting.
    let mut body = json!({"connectionId": read_only, "database": "shop",
        "sql": "BEGIN", "executionId": "exec-ro"});
    body["executionId"] = json!("exec-ro");
    let (headers, payload) = post(&body);
    let value = send(&router, Method::POST, "/api/query", &headers, payload)
        .await
        .json();
    assert_eq!(
        value["error"]["message"],
        "This connection is read-only, so transaction statements (BEGIN, COMMIT, ROLLBACK, SET TRANSACTION, ...) are not allowed."
    );
    assert_eq!(value["error"]["statementIndex"], 0);

    // COPY ... FROM STDIN is refused by the editor.
    let mut body = target.clone();
    body["sql"] = json!("COPY t FROM STDIN");
    body["executionId"] = json!("exec-copy");
    let (headers, payload) = post(&body);
    let value = send(&router, Method::POST, "/api/query", &headers, payload)
        .await
        .json();
    assert!(
        value["error"]["message"]
            .as_str()
            .is_some_and(|message| message.starts_with("COPY … FROM STDIN"))
    );

    // ------------------------------------------------------------------
    // Grid and count
    // ------------------------------------------------------------------
    let mut body = json!({
        "connectionId": writable, "database": "shop", "schema": schema,
        "table": "items", "page": 1, "pageSize": 2, "sort": [], "filters": []
    });
    let (headers, payload) = post(&body);
    let response = send(&router, Method::POST, "/api/grid", &headers, payload).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let value = response.json();
    assert_eq!(value["fields"].as_array().map(Vec::len), Some(4));
    assert_eq!(value["ctids"], Value::Null);
    assert_eq!(value["hasMore"], true);
    assert_eq!(value["rows"].as_array().map(Vec::len), Some(2));
    assert_eq!(
        value["sql"],
        format!("SELECT * FROM \"{schema}\".\"items\" ORDER BY \"id\" LIMIT 3 OFFSET 0")
    );

    body["page"] = json!(3);
    let (headers, payload) = post(&body);
    let value = send(&router, Method::POST, "/api/grid", &headers, payload)
        .await
        .json();
    assert_eq!(value["hasMore"], false);
    assert_eq!(value["rows"].as_array().map(Vec::len), Some(1));

    body["page"] = json!(1);
    body["pageSize"] = json!(10);
    body["filters"] = json!([{"column": "name", "op": "contains", "value": "a"}]);
    body["sort"] = json!([{"column": "qty", "direction": "desc"}]);
    let (headers, payload) = post(&body);
    let value = send(&router, Method::POST, "/api/grid", &headers, payload)
        .await
        .json();
    assert_eq!(value["hasMore"], false);
    assert_eq!(value["rows"][0][0], "4"); // delta (qty 4) before alpha (3)
    assert!(
        value["sql"].as_str().is_some_and(|sql| {
            sql.contains("WHERE \"name\"::text ILIKE $pv$%a%$pv$ ORDER BY \"qty\" DESC NULLS LAST")
        }),
        "{}",
        value["sql"]
    );

    // Unknown columns are 500 errors whose message is the reference's.
    body["sort"] = json!([{"column": "nope", "direction": "asc"}]);
    let (headers, payload) = post(&body);
    let response = send(&router, Method::POST, "/api/grid", &headers, payload).await;
    assert_eq!(response.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        response.json()["error"]["message"],
        "Unknown column \"nope\""
    );

    // A table without a primary key is addressed by ctid.
    let body = json!({
        "connectionId": writable, "database": "shop", "schema": schema,
        "table": "nopk", "page": 1, "pageSize": 10, "sort": [], "filters": []
    });
    let (headers, payload) = post(&body);
    let value = send(&router, Method::POST, "/api/grid", &headers, payload)
        .await
        .json();
    assert_eq!(value["fields"].as_array().map(Vec::len), Some(2));
    let ctids = value["ctids"].as_array().expect("ctids");
    assert_eq!(ctids.len(), 3);
    assert!(ctids.iter().all(Value::is_string));
    assert!(
        value["sql"]
            .as_str()
            .is_some_and(|sql| sql.ends_with("ORDER BY ctid LIMIT 11 OFFSET 0"))
    );

    let body = json!({
        "connectionId": writable, "database": "shop", "schema": schema,
        "table": "items", "filters": [], "search": "a"
    });
    let (headers, payload) = post(&body);
    let value = send(&router, Method::POST, "/api/count", &headers, payload)
        .await
        .json();
    assert_eq!(value["count"], 4);
    assert_eq!(value["exact"], true);

    // ------------------------------------------------------------------
    // Apply changes
    // ------------------------------------------------------------------
    let mut body = target.clone();
    body["schema"] = json!(schema);
    body["table"] = json!("items");
    body["updates"] = json!([{"key": {"id": "2"}, "values": {"name": "beta-2"}}]);
    body["inserts"] = json!([
        {"values": {"name": "new", "qty": {"default": true}}},
        {"values": {"name": "newer", "qty": "9"}}
    ]);
    body["deletes"] = json!([{"key": {"id": "5"}}]);
    let (headers, payload) = post(&body);
    let response = send(&router, Method::POST, "/api/apply", &headers, payload).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let value = response.json();
    assert_eq!(
        value,
        json!({"ok": true, "updated": 1, "inserted": 2, "deleted": 1})
    );
    assert_eq!(count(&pool, &schema, "items").await, 6);
    let beta: String = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT name FROM {schema}.items WHERE id = 2"
    )))
    .fetch_one(&pool)
    .await
    .expect("beta exists");
    assert_eq!(beta, "beta-2");
    let default_qty: i32 = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT qty FROM {schema}.items WHERE name = 'new'"
    )))
    .fetch_one(&pool)
    .await
    .expect("new exists");
    assert_eq!(default_qty, 0);

    // A failed row rolls the whole set back and points at the change.
    let mut body = target.clone();
    body["schema"] = json!(schema);
    body["table"] = json!("items");
    body["updates"] = json!([
        {"key": {"id": "1"}, "values": {"name": "rolled-back"}},
        {"key": {"id": "9999"}, "values": {"name": "missing"}}
    ]);
    body["inserts"] = json!([{"values": {"name": "not-committed"}}]);
    body["deletes"] = json!([]);
    let (headers, payload) = post(&body);
    let value = send(&router, Method::POST, "/api/apply", &headers, payload)
        .await
        .json();
    assert_eq!(value["ok"], false);
    assert_eq!(value["updated"], 0);
    assert_eq!(value["inserted"], 0);
    assert_eq!(value["deleted"], 0);
    assert_eq!(
        value["error"]["failed"],
        json!({"kind": "update", "index": 1})
    );
    assert_eq!(
        value["error"]["message"],
        "Could not update a row: it was not found. Someone else may have changed or deleted it. Refresh and try again."
    );
    let original: String = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT name FROM {schema}.items WHERE id = 1"
    )))
    .fetch_one(&pool)
    .await
    .expect("row 1 exists");
    assert_eq!(original, "alpha");
    let not_committed = sqlx::query_scalar::<_, i64>(AssertSqlSafe(format!(
        "SELECT count(*)::int8 FROM {schema}.items WHERE name = 'not-committed'"
    )))
    .fetch_one(&pool)
    .await
    .expect("count works");
    assert_eq!(not_committed, 0);

    // Inserts into a ctid-addressed table are refused.
    let mut body = target.clone();
    body["schema"] = json!(schema);
    body["table"] = json!("nopk");
    body["updates"] = json!([]);
    body["inserts"] = json!([{"values": {"a": "n"}}]);
    body["deletes"] = json!([]);
    let (headers, payload) = post(&body);
    let value = send(&router, Method::POST, "/api/apply", &headers, payload)
        .await
        .json();
    assert_eq!(value["ok"], true);
    assert_eq!(value["inserted"], 1);

    // ------------------------------------------------------------------
    // EXPLAIN
    // ------------------------------------------------------------------
    let mut body = target.clone();
    body["sql"] = json!(format!("SELECT * FROM {schema}.items WHERE id = 1"));
    body["analyze"] = json!(false);
    body["executionId"] = json!("explain-plain");
    let (headers, payload) = post(&body);
    let response = send(&router, Method::POST, "/api/explain", &headers, payload).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let value = response.json();
    assert_eq!(value["results"], json!([]));
    assert_eq!(value["analyzed"], false);
    assert_eq!(value["generic"], false);
    assert_eq!(value["unavailable"], Value::Null);
    assert!(value["plan"]["Plan"]["Node Type"].is_string());

    body["analyze"] = json!(true);
    body["executionId"] = json!("explain-analyze");
    let (headers, payload) = post(&body);
    let value = send(&router, Method::POST, "/api/explain", &headers, payload)
        .await
        .json();
    assert_eq!(value["analyzed"], true);
    assert!(value["plan"]["Plan"]["Actual Rows"].is_number());

    // One statement only.
    body["sql"] = json!("SELECT 1; SELECT 2");
    body["analyze"] = json!(false);
    body["executionId"] = json!("explain-two");
    let (headers, payload) = post(&body);
    let value = send(&router, Method::POST, "/api/explain", &headers, payload)
        .await
        .json();
    assert_eq!(
        value["error"]["message"],
        "Explain works on one statement at a time. Put the cursor in a statement or select it."
    );
    assert_eq!(value["error"]["statementIndex"], -1);

    // EXPLAIN itself is refused.
    body["sql"] = json!("EXPLAIN SELECT 1");
    body["executionId"] = json!("explain-explain");
    let (headers, payload) = post(&body);
    let value = send(&router, Method::POST, "/api/explain", &headers, payload)
        .await
        .json();
    assert_eq!(
        value["error"]["message"],
        "Remove EXPLAIN from the statement. The Explain button adds it."
    );

    // A statement with $1 gets a generic plan on PostgreSQL 16+.
    body["sql"] = json!("SELECT * FROM pg_class WHERE oid = $1");
    body["executionId"] = json!("explain-generic");
    let (headers, payload) = post(&body);
    let value = send(&router, Method::POST, "/api/explain", &headers, payload)
        .await
        .json();
    assert_eq!(value["generic"], true);
    assert!(value["plan"]["Plan"].is_object());

    // Explain Analyze cannot plan a statement without values.
    body["analyze"] = json!(true);
    body["executionId"] = json!("explain-values");
    let (headers, payload) = post(&body);
    let value = send(&router, Method::POST, "/api/explain", &headers, payload)
        .await
        .json();
    assert_eq!(value["unavailable"], "needs-values-analyze");
    assert_eq!(value["error"], Value::Null);

    // ------------------------------------------------------------------
    // CSV import
    // ------------------------------------------------------------------
    let csv = format!(
        "connection={writable}&database=shop&schema={schema}&table=csv_target&header=1&nullEmpty=1&mapping={}",
        percent_encode(
            &json!([
                {"column": "name", "source": 0},
                {"column": "qty", "source": 1}
            ])
            .to_string()
        )
    );
    let body = b"name,qty\nalpha,1\nbeta,2\n".to_vec();
    let response = send(
        &router,
        Method::POST,
        &format!("/api/import/csv?{csv}"),
        &[("content-type", "text/csv")],
        Some(body),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    assert_eq!(response.json(), json!({"inserted": 2}));
    assert_eq!(
        header_value(&response.headers, header::CACHE_CONTROL).as_deref(),
        Some("no-store")
    );
    assert_eq!(count(&pool, &schema, "csv_target").await, 2);

    // A bad row gives 422 with the line and the PostgreSQL message, and the
    // whole file rolls back.
    let body = b"name,qty\ngamma,3\ndelta,nope\n".to_vec();
    let response = send(
        &router,
        Method::POST,
        &format!("/api/import/csv?{csv}"),
        &[("content-type", "text/csv")],
        Some(body),
    )
    .await;
    assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY);
    let value = response.json();
    assert_eq!(value["error"]["code"], "import_failed");
    assert!(
        value["error"]["message"]
            .as_str()
            .is_some_and(|message| message.starts_with("Lines 2-3: "))
    );
    assert_eq!(count(&pool, &schema, "csv_target").await, 2);

    // Missing mapping and a generated column are 400s.
    let response = send(
        &router,
        Method::POST,
        &format!("/api/import/csv?connection={writable}&database=shop&schema={schema}&table=csv_target&header=0&nullEmpty=0"),
        &[("content-type", "text/csv")],
        Some(b"a,b\n".to_vec()),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(response.json()["error"]["message"], "mapping is required.");

    let mapping = percent_encode(&json!([{"column": "label", "source": 0}]).to_string());
    let response = send(
        &router,
        Method::POST,
        &format!("/api/import/csv?connection={writable}&database=shop&schema={schema}&table=csv_target&header=0&nullEmpty=0&mapping={mapping}"),
        &[("content-type", "text/csv")],
        Some(b"x\n".to_vec()),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        response.json()["error"]["message"],
        "\"label\" is generated by the database and cannot be imported."
    );

    // Missing flags are 400s.
    let response = send(
        &router,
        Method::POST,
        &format!("/api/import/csv?connection={writable}&database=shop&schema={schema}&table=csv_target&nullEmpty=0&mapping={mapping}"),
        &[("content-type", "text/csv")],
        Some(b"x\n".to_vec()),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        response.json()["error"]["message"],
        "header must be 0 or 1."
    );

    // A read-only connection refuses the upload.
    let mapping = percent_encode(&json!([{"column": "name", "source": 0}]).to_string());
    let response = send(
        &router,
        Method::POST,
        &format!("/api/import/csv?connection={read_only}&database=shop&schema={schema}&table=csv_target&header=0&nullEmpty=0&mapping={mapping}"),
        &[("content-type", "text/csv")],
        Some(b"x\n".to_vec()),
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    assert_eq!(response.json()["error"]["code"], "read_only");

    // The upload limit is checked from the declared size and from the bytes.
    unsafe { std::env::set_var("POWVIEW_MAX_IMPORT_MB", "0.001") };
    let response = send(
        &router,
        Method::POST,
        &format!("/api/import/csv?connection={writable}&database=shop&schema={schema}&table=csv_target&header=0&nullEmpty=0&mapping={mapping}"),
        &[("content-type", "text/csv")],
        Some(vec![b'x'; 2048]),
    )
    .await;
    unsafe { std::env::remove_var("POWVIEW_MAX_IMPORT_MB") };
    assert_eq!(response.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        response.json(),
        json!({"error": {"code": "too_large",
            "message": "The file is larger than 0.001 MB. Set POWVIEW_MAX_IMPORT_MB to allow more."}})
    );

    // ------------------------------------------------------------------
    // Compression (dynamic responses only, gzip, 1 KB threshold)
    // ------------------------------------------------------------------
    let sql = "SELECT repeat('x', 2000) AS s";
    let mut body = target.clone();
    body["sql"] = json!(sql);
    body["executionId"] = json!("compress-big");
    let (mut headers, _) = post(&body);
    let plain = send(&router, Method::POST, "/api/query", &headers, {
        let (_, payload) = post(&body);
        payload
    })
    .await;
    assert_eq!(plain.status, StatusCode::OK);
    assert_eq!(header_value(&plain.headers, header::CONTENT_ENCODING), None);
    assert_eq!(
        header_value(&plain.headers, header::VARY),
        None,
        "small/plain response has no Vary"
    );

    headers.push(("accept-encoding", "gzip"));
    let (_, payload) = post(&body);
    let compressed = send(&router, Method::POST, "/api/query", &headers, payload).await;
    assert_eq!(
        header_value(&compressed.headers, header::CONTENT_ENCODING).as_deref(),
        Some("gzip")
    );
    assert_eq!(
        header_value(&compressed.headers, header::VARY).as_deref(),
        Some("Accept-Encoding")
    );
    assert_eq!(
        header_value(&compressed.headers, header::CONTENT_LENGTH),
        None
    );
    assert_eq!(
        without_durations(
            serde_json::from_slice(&gunzip(&compressed.body)).expect("gzip body is JSON")
        ),
        without_durations(plain.json())
    );

    // gzip refused by q=0, `*;q=0`, and an unsupported coding.
    for coding in ["gzip;q=0", "gzip;q=0.000", "*;q=0", "br", "identity"] {
        let headers = vec![
            ("content-type", "application/json"),
            ("accept-encoding", coding),
        ];
        let (_, payload) = post(&body);
        let response = send(&router, Method::POST, "/api/query", &headers, payload).await;
        assert_eq!(
            header_value(&response.headers, header::CONTENT_ENCODING),
            None,
            "{coding}"
        );
        assert_eq!(
            header_value(&response.headers, header::VARY),
            None,
            "{coding}"
        );
        assert_eq!(response.status, StatusCode::OK, "{coding}");
        assert_eq!(
            without_durations(response.json()),
            without_durations(plain.json()),
            "{coding}"
        );
    }
    for coding in ["gzip", "x-gzip", "gzip;q=0.001", "*", "br, gzip;q=0.5"] {
        let headers = vec![
            ("content-type", "application/json"),
            ("accept-encoding", coding),
        ];
        let (_, payload) = post(&body);
        let response = send(&router, Method::POST, "/api/query", &headers, payload).await;
        assert_eq!(
            header_value(&response.headers, header::CONTENT_ENCODING).as_deref(),
            Some("gzip"),
            "{coding}"
        );
        assert_eq!(
            without_durations(
                serde_json::from_slice(&gunzip(&response.body)).expect("gzip body is JSON")
            ),
            without_durations(plain.json()),
            "{coding}"
        );
    }

    // A small dynamic response stays uncompressed even when accepted.
    let mut body = target.clone();
    body["sql"] = json!("SELECT 1");
    body["executionId"] = json!("compress-small");
    let headers = vec![
        ("content-type", "application/json"),
        ("accept-encoding", "gzip"),
    ];
    let (_, payload) = post(&body);
    let response = send(&router, Method::POST, "/api/query", &headers, payload).await;
    assert_eq!(
        header_value(&response.headers, header::CONTENT_ENCODING),
        None
    );
    assert_eq!(header_value(&response.headers, header::VARY), None);

    // ------------------------------------------------------------------
    // Cancel
    // ------------------------------------------------------------------
    let mut body = target.clone();
    body["sql"] = json!("SELECT pg_sleep(30)");
    body["executionId"] = json!("exec-cancel");
    let (headers, payload) = post(&body);
    let cancel_router = router.clone();
    let execution = tokio::spawn(async move {
        send(
            &cancel_router,
            Method::POST,
            "/api/query",
            &headers,
            payload,
        )
        .await
    });
    let pid = wait_for_pg_sleep(&pool, 1).await.expect("pg_sleep starts");
    let response = send(
        &router,
        Method::POST,
        "/api/cancel",
        &[("content-type", "application/json")],
        Some(b"{\"executionId\":\"exec-cancel\"}".to_vec()),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    assert_eq!(response.json(), json!({"cancelled": true}));
    let value = execution.await.expect("request finishes").json();
    assert_eq!(value["cancelled"], true);
    assert_eq!(value["error"]["message"], "Query cancelled");
    assert_eq!(value["error"]["code"], "57014");
    let _ = pid;

    // EXPLAIN ANALYZE uses the same cancel map and token.
    let mut body = target.clone();
    body["sql"] = json!("SELECT pg_sleep(30)");
    body["analyze"] = json!(true);
    body["executionId"] = json!("explain-cancel");
    let (headers, payload) = post(&body);
    let explain_router = router.clone();
    let execution = tokio::spawn(async move {
        send(
            &explain_router,
            Method::POST,
            "/api/explain",
            &headers,
            payload,
        )
        .await
    });
    wait_for_pg_sleep(&pool, 1)
        .await
        .expect("explain pg_sleep starts");
    let response = send(
        &router,
        Method::POST,
        "/api/cancel",
        &[("content-type", "application/json")],
        Some(b"{\"executionId\":\"explain-cancel\"}".to_vec()),
    )
    .await;
    assert_eq!(response.json(), json!({"cancelled": true}));
    let value = execution.await.expect("explain finishes").json();
    assert_eq!(value["cancelled"], true);
    assert_eq!(value["error"]["message"], "Query cancelled");

    // An unknown id answers false, like cancelExecution.
    let response = send(
        &router,
        Method::POST,
        "/api/cancel",
        &[("content-type", "application/json")],
        Some(b"{\"executionId\":\"never-started\"}".to_vec()),
    )
    .await;
    assert_eq!(response.json(), json!({"cancelled": false}));

    // Dropping the HTTP future (a browser abort) cancels the backend too.
    let mut body = target.clone();
    body["sql"] = json!("SELECT pg_sleep(30)");
    body["executionId"] = json!("exec-abort");
    let (headers, payload) = post(&body);
    let abort_router = router.clone();
    let execution = tokio::spawn(async move {
        send(&abort_router, Method::POST, "/api/query", &headers, payload).await
    });
    wait_for_pg_sleep(&pool, 1).await.expect("pg_sleep starts");
    execution.abort();
    let _ = execution.await;
    let stopped = wait_for_no_pg_sleep(&pool).await;
    assert!(stopped, "aborted request cancels the backend");

    // ------------------------------------------------------------------
    // Method and validation errors
    // ------------------------------------------------------------------
    let response = send(&router, Method::GET, "/api/query", &[], None).await;
    assert_eq!(response.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        header_value(&response.headers, header::ALLOW).as_deref(),
        Some("POST")
    );
    assert_eq!(
        response.json(),
        json!({"error": {"code": "method_not_allowed", "message": "Use POST for this endpoint."}})
    );

    let (headers, payload) = post(&json!({"connectionId": writable, "database": "shop"}));
    let response = send(&router, Method::POST, "/api/query", &headers, payload).await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(response.json()["error"]["code"], "invalid_request");
    assert_eq!(
        response.json()["error"]["message"],
        "sql: Invalid input: expected string, received undefined"
    );

    for (path, body) in [
        (
            "/api/grid",
            json!({"connectionId": writable, "database": "shop", "schema": schema, "table": "items", "page": 0, "pageSize": 2, "sort": [], "filters": []}),
        ),
        (
            "/api/grid",
            json!({"connectionId": writable, "database": "shop", "schema": schema, "table": "items", "page": 1, "pageSize": 5001, "sort": [], "filters": []}),
        ),
        (
            "/api/grid",
            json!({"connectionId": writable, "database": "shop", "schema": schema, "table": "items", "page": 1, "pageSize": 2, "sort": [{"column": "x", "direction": "sideways"}], "filters": []}),
        ),
    ] {
        let (headers, payload) = post(&body);
        let response = send(&router, Method::POST, path, &headers, payload).await;
        assert_eq!(response.status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(response.json()["error"]["code"], "invalid_request");
    }

    // Clean up.
    let _ = sqlx::query(AssertSqlSafe(format!(
        "DROP SCHEMA IF EXISTS {schema} CASCADE"
    )))
    .execute(&pool)
    .await;
}

/// Drops the wall-clock fields that differ between two otherwise identical
/// runs, so response shapes can be compared.
fn without_durations(value: Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.into_iter().map(without_durations).collect()),
        Value::Object(mut object) => {
            object.remove("durationMs");
            Value::Object(
                object
                    .into_iter()
                    .map(|(key, value)| (key, without_durations(value)))
                    .collect(),
            )
        }
        other => other,
    }
}

fn percent_encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(byte));
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

async fn wait_for_pg_sleep(pool: &PgPool, expected: i64) -> Option<i32> {
    for _ in 0..500 {
        let rows = sqlx::query(
            "SELECT pid, query FROM pg_stat_activity
              WHERE application_name = 'powview' AND state = 'active' AND (query LIKE 'FETCH%' OR query LIKE 'EXPLAIN%')",
        )
        .fetch_all(pool)
        .await
        .ok()?;
        if rows.len() as i64 >= expected {
            return rows.first().and_then(|row| row.try_get("pid").ok());
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    None
}

async fn wait_for_no_pg_sleep(pool: &PgPool) -> bool {
    for _ in 0..500 {
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*)::int8 FROM pg_stat_activity
              WHERE application_name = 'powview' AND state = 'active' AND (query LIKE 'FETCH%' OR query LIKE 'EXPLAIN%')",
        )
        .fetch_one(pool)
        .await
        .unwrap_or(0);
        if count == 0 {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    false
}

// ---------------------------------------------------------------------------
// Route order, validation and compression, without PostgreSQL
// ---------------------------------------------------------------------------

#[tokio::test]
async fn data_route_order_and_validation() {
    let dir = TestDir::new("order");
    let mut config = ServerConfig::for_tests(dir.path().to_owned());
    config.auth_enabled = true;
    let state = ApiState::new(config).await.expect("state builds");
    let router = build_router(state);

    // Unknown endpoint is a JSON 404 before any guard.
    let response = send(&router, Method::POST, "/api/nope", &[], None).await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    assert_eq!(response.json()["error"]["code"], "not_found");
    assert_eq!(response.json()["error"]["message"], "No such endpoint.");

    // A known endpoint with the wrong method is 405 before authentication.
    let response = send(&router, Method::GET, "/api/query", &[], None).await;
    assert_eq!(response.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        header_value(&response.headers, header::ALLOW).as_deref(),
        Some("POST")
    );

    // The mutation guard runs before authentication.
    let response = send(
        &router,
        Method::POST,
        "/api/query",
        &[
            ("origin", "https://evil.test"),
            ("content-type", "application/json"),
        ],
        Some(b"{}".to_vec()),
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    assert_eq!(response.json()["error"]["code"], "cross_origin");

    let response = send(
        &router,
        Method::POST,
        "/api/query",
        &[
            ("cookie", "powview_session=abc"),
            ("content-type", "text/plain"),
        ],
        Some(b"{}".to_vec()),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(response.json()["error"]["code"], "content_type");

    // Without credentials a private data route is 401.
    let response = send(
        &router,
        Method::POST,
        "/api/query",
        &[("content-type", "application/json")],
        Some(b"{}".to_vec()),
    )
    .await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    assert_eq!(response.json()["error"]["code"], "unauthenticated");

    // With auth off, the JSON cap and schema messages apply.
    let dir = TestDir::new("validation");
    let mut config = ServerConfig::for_tests(dir.path().to_owned());
    config.auth_enabled = false;
    let state = ApiState::new(config).await.expect("state builds");
    let router = build_router(state);

    let response = send(
        &router,
        Method::POST,
        "/api/query",
        &[("content-type", "application/json")],
        Some(b"{".to_vec()),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(response.json()["error"]["code"], "invalid_json");
    assert_eq!(
        response.json()["error"]["message"],
        "The request body is not valid JSON."
    );

    let response = send(
        &router,
        Method::POST,
        "/api/query",
        &[("content-type", "application/json")],
        Some(b"[]".to_vec()),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        response.json()["error"]["message"],
        "Invalid input: expected object, received array"
    );

    let response = send(
        &router,
        Method::POST,
        "/api/grid",
        &[("content-type", "application/json")],
        Some(b"{}".to_vec()),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        response.json()["error"]["message"],
        "connectionId: Invalid input: expected string, received undefined"
    );

    let oversized = vec![b' '; 1024 * 1024 + 1];
    let response = send(
        &router,
        Method::POST,
        "/api/query",
        &[("content-type", "application/json")],
        Some(oversized.clone()),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(response.json()["error"]["code"], "body_too_large");
    let response = send(
        &router,
        Method::POST,
        "/api/query",
        &[
            ("content-type", "application/json"),
            ("content-length", "1048577"),
        ],
        Some(oversized),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(response.json()["error"]["code"], "body_too_large");
}

#[tokio::test]
async fn compression_rules_match_the_reference_decisions() {
    let dir = TestDir::new("compression");
    let state = ApiState::new(ServerConfig::for_tests(dir.path().to_owned()))
        .await
        .expect("state builds");
    let router = axum::Router::<ApiState>::new()
        .route(
            "/big",
            axum::routing::get(|| async {
                (
                    [(header::CONTENT_TYPE, "application/json;charset=utf-8")],
                    format!("{{\"text\":\"{}\"}}", "x".repeat(2000)),
                )
            }),
        )
        .route(
            "/small",
            axum::routing::get(|| async {
                ([(header::CONTENT_TYPE, "text/plain")], "small".to_owned())
            }),
        )
        .route(
            "/binary",
            axum::routing::get(|| async {
                (
                    [(header::CONTENT_TYPE, "application/octet-stream")],
                    "x".repeat(2000),
                )
            }),
        )
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            powview_server::http::mark_dynamic,
        ))
        .layer(powview_server::http::compression_layer())
        .layer(axum::middleware::from_fn(
            powview_server::http::reference_vary_header,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            powview_server::http::normalize_accept_encoding,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            powview_server::http::host_guard,
        ))
        .with_state(state);

    let response = send(
        &router,
        Method::GET,
        "/big",
        &[("accept-encoding", "gzip")],
        None,
    )
    .await;
    assert_eq!(
        header_value(&response.headers, header::CONTENT_ENCODING).as_deref(),
        Some("gzip")
    );
    assert_eq!(
        header_value(&response.headers, header::VARY).as_deref(),
        Some("Accept-Encoding")
    );
    assert_eq!(
        header_value(&response.headers, header::CONTENT_LENGTH),
        None
    );
    assert_eq!(
        gunzip(&response.body),
        format!("{{\"text\":\"{}\"}}", "x".repeat(2000)).into_bytes()
    );

    for coding in ["", "gzip;q=0", "*;q=0", "identity", "br"] {
        let headers: Vec<(&str, &str)> = if coding.is_empty() {
            vec![]
        } else {
            vec![("accept-encoding", coding)]
        };
        let response = send(&router, Method::GET, "/big", &headers, None).await;
        assert_eq!(
            header_value(&response.headers, header::CONTENT_ENCODING),
            None,
            "{coding}"
        );
        assert_eq!(
            header_value(&response.headers, header::VARY),
            None,
            "{coding}"
        );
    }

    for coding in ["gzip", "x-gzip", "gzip;q=0.001", "*", "br, gzip"] {
        let response = send(
            &router,
            Method::GET,
            "/big",
            &[("accept-encoding", coding)],
            None,
        )
        .await;
        assert_eq!(
            header_value(&response.headers, header::CONTENT_ENCODING).as_deref(),
            Some("gzip"),
            "{coding}"
        );
    }

    // Under 1 KB and non-text types are never compressed.
    let response = send(
        &router,
        Method::GET,
        "/small",
        &[("accept-encoding", "gzip")],
        None,
    )
    .await;
    assert_eq!(
        header_value(&response.headers, header::CONTENT_ENCODING),
        None
    );
    assert_eq!(header_value(&response.headers, header::VARY), None);
    let response = send(
        &router,
        Method::GET,
        "/binary",
        &[("accept-encoding", "gzip")],
        None,
    )
    .await;
    assert_eq!(
        header_value(&response.headers, header::CONTENT_ENCODING),
        None
    );
    assert_eq!(header_value(&response.headers, header::VARY), None);

    // A wrong Host is still the plain-text 403, never compressed.
    let response = send(
        &router,
        Method::GET,
        "/big",
        &[("host", "evil.test"), ("accept-encoding", "gzip")],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    assert_eq!(
        header_value(&response.headers, header::CONTENT_ENCODING),
        None
    );
}
