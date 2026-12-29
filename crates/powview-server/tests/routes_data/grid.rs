//! The table grid and the statements around it: pages, counts, changes, names with spaces and explain.

use super::*;

#[tokio::test(flavor = "multi_thread")]
async fn a_table_has_pages_and_a_count() {
    let Some(data) = Data::new("grid").await else {
        return;
    };
    let schema = &data.schema;
    let page = |changes: Value| {
        let mut body = json!({"schema": schema, "table": "items", "page": 1, "pageSize": 2,
            "sort": [], "filters": []});
        let fields = body.as_object_mut().expect("an object");
        fields.extend(changes.as_object().expect("an object").clone());
        body
    };
    let response = data.post("/api/grid", page(json!({}))).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let value = response.json();
    assert_eq!(value["fields"].as_array().map(Vec::len), Some(4));
    assert_eq!(value["rowKeys"], Value::Null);
    assert_eq!(value["hasMore"], true);
    assert_eq!(value["rows"].as_array().map(Vec::len), Some(2));
    assert_eq!(
        value["sql"],
        format!("SELECT * FROM \"{schema}\".\"items\" ORDER BY \"id\" LIMIT 3 OFFSET 0")
    );

    let value = data
        .post("/api/grid", page(json!({"page": 3})))
        .await
        .json();
    assert_eq!(value["hasMore"], false);
    assert_eq!(value["rows"].as_array().map(Vec::len), Some(1));

    let value = data
        .post(
            "/api/grid",
            page(json!({"pageSize": 10,
                "filters": [{"column": "name", "op": "contains", "value": "a"}],
                "sort": [{"column": "qty", "direction": "desc"}]})),
        )
        .await
        .json();
    assert_eq!(value["hasMore"], false);
    // delta (qty 4) comes before alpha (qty 3).
    assert_eq!(value["rows"][0], json!(["4", "delta", "4", "fourth"]));
    // The primary key completes the sort, so rows with equal qty keep one order.
    assert!(
        value["sql"].as_str().is_some_and(|sql| {
            sql.ends_with(
                "WHERE \"name\"::text ILIKE '%a%' ORDER BY \"qty\" DESC NULLS LAST, \"id\" LIMIT 11 OFFSET 0",
            )
        }),
        "{}",
        value["sql"]
    );

    // Unknown columns are 400 errors.
    let response = data
        .post(
            "/api/grid",
            page(json!({"sort": [{"column": "nope", "direction": "asc"}]})),
        )
        .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(response.json()["error"]["code"], "invalid_request");
    assert_eq!(
        response.json()["error"]["message"],
        "Unknown column \"nope\""
    );

    // A table without a primary key is addressed by its row address: tableoid, ctid and xmin.
    let value = data
        .post("/api/grid", page(json!({"table": "nopk", "pageSize": 10})))
        .await
        .json();
    assert_eq!(value["fields"].as_array().map(Vec::len), Some(2));
    let row_keys = value["rowKeys"].as_array().expect("rowKeys");
    assert_eq!(row_keys.len(), 3);
    for row_key in row_keys {
        let object = row_key.as_object().expect("an address is an object");
        assert_eq!(object.len(), 3, "{row_key}");
        for part in ["tableoid", "ctid", "xmin"] {
            assert!(object[part].is_string(), "{row_key}");
        }
    }
    assert!(
        row_keys[0]["ctid"]
            .as_str()
            .is_some_and(|ctid| ctid.starts_with('('))
    );
    assert_eq!(
        value["sql"],
        format!(
            "SELECT *, tableoid, ctid, xmin FROM \"{schema}\".\"nopk\" ORDER BY tableoid, ctid LIMIT 11 OFFSET 0"
        )
    );

    let value = data
        .post(
            "/api/count",
            json!({"schema": schema, "table": "items", "filters": [], "search": "a"}),
        )
        .await
        .json();
    assert_eq!(value, json!({"count": 4, "exact": true}));

    for changes in [
        json!({"page": 0}),
        json!({"pageSize": 5001}),
        json!({"sort": [{"column": "x", "direction": "sideways"}]}),
    ] {
        let response = data.post("/api/grid", page(changes.clone())).await;
        assert_eq!(response.status, StatusCode::BAD_REQUEST, "{changes}");
        assert_eq!(response.json()["error"]["code"], "invalid_request");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_are_applied_together_or_not_at_all() {
    let Some(data) = Data::new("apply").await else {
        return;
    };
    let schema = &data.schema;
    let response = data
        .post(
            "/api/apply",
            json!({"schema": schema, "table": "items",
                "updates": [{"key": {"id": "2"}, "values": {"name": "beta-2"}}],
                "inserts": [
                    {"values": {"name": "new"}},
                    {"values": {"name": "newer", "qty": "9"}}
                ],
                "deletes": [{"key": {"id": "5"}}]}),
        )
        .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    assert_eq!(
        response.json(),
        json!({"ok": true, "updated": 1, "inserted": 2, "deleted": 1})
    );
    let names = format!("SELECT string_agg(name, ' ' ORDER BY id) FROM {schema}.items");
    assert_eq!(
        data.value(&names).await,
        "alpha beta-2 gamma delta new newer"
    );
    let qty = format!("SELECT qty FROM {schema}.items WHERE name = 'new'");
    assert_eq!(data.value(&qty).await, "0");

    // A value is a text, a boolean or null. Anything else is refused.
    let response = data
        .post(
            "/api/apply",
            json!({"schema": schema, "table": "items",
                "updates": [], "inserts": [{"values": {"name": "marked", "qty": {"default": true}}}],
                "deletes": []}),
        )
        .await;
    assert_eq!(
        response.status,
        StatusCode::BAD_REQUEST,
        "{}",
        response.text()
    );
    assert_eq!(response.json()["error"]["code"], "invalid_request");

    // A failed row rolls the whole set back and points at the change.
    let value = data
        .post(
            "/api/apply",
            json!({"schema": schema, "table": "items",
                "updates": [
                    {"key": {"id": "1"}, "values": {"name": "rolled-back"}},
                    {"key": {"id": "9999"}, "values": {"name": "missing"}}
                ],
                "inserts": [{"values": {"name": "not-committed"}}],
                "deletes": []}),
        )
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
    assert_eq!(
        data.value(&names).await,
        "alpha beta-2 gamma delta new newer"
    );

    // A table without a primary key takes new rows.
    let value = data
        .post(
            "/api/apply",
            json!({"schema": schema, "table": "nopk", "updates": [], "deletes": [],
                "inserts": [{"values": {"a": "n"}}]}),
        )
        .await
        .json();
    assert_eq!(value["ok"], true);
    assert_eq!(value["inserted"], 1);
}

/// PostgreSQL keeps a space in a name, so `" t"` and `"t"` are two tables. Every route reaches
/// exactly the one it was asked for.
#[tokio::test(flavor = "multi_thread")]
async fn a_name_with_a_space_reaches_its_own_table_and_column() {
    let Some(data) = Data::new("spaces").await else {
        return;
    };
    let schema = format!(" {} ", data.schema);
    let _schema = Cleanup::new(
        &support::test_database_url().expect("the data has a database"),
        vec![format!(r#"DROP SCHEMA IF EXISTS "{schema}" CASCADE"#)],
    );
    data.run(&format!(
        r#"CREATE SCHEMA "{schema}";
           CREATE TABLE "{schema}"." t" (id integer PRIMARY KEY, "v" text, "v " text);
           INSERT INTO "{schema}"." t" VALUES (1, 'plain', 'spaced');
           CREATE TABLE "{schema}"."t" (id integer PRIMARY KEY, "v" text, "v " text);
           INSERT INTO "{schema}"."t" VALUES (1, 'other', 'other'), (2, 'other', 'other');"#
    ))
    .await;
    let get = async |path: String| {
        let response = send(&data.state, Method::GET, &path, &[], None).await;
        assert_eq!(
            response.status,
            StatusCode::OK,
            "{path}\n{}",
            response.text()
        );
        response
    };
    let names = |columns: &Value| -> Vec<String> {
        let columns = columns.as_array().expect("a list of columns");
        let name = |column: &Value| column["name"].as_str().expect("a name").to_owned();
        columns.iter().map(name).collect()
    };
    let connection = &data.writable;
    let encoded = query_value(&schema);
    let segment = path_segment(&schema);
    let relation = format!("schema={encoded}&table=%20t");

    // Reads
    let filters = json!([{"column": "v ", "op": "eq", "value": "spaced"}]);
    let response = data
        .post(
            "/api/grid",
            json!({"schema": schema, "table": " t", "page": 1, "pageSize": 10,
                "sort": [{"column": "v ", "direction": "asc"}], "filters": filters}),
        )
        .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    assert_eq!(response.json()["rows"], json!([["1", "plain", "spaced"]]));
    let response = data
        .post(
            "/api/count",
            json!({"schema": schema, "table": " t", "filters": filters}),
        )
        .await;
    assert_eq!(response.json(), json!({"count": 1, "exact": true}));
    let target = format!("connectionId={connection}&database=shop&{relation}");
    let details = get(format!("/api/explorer/relation-details?{target}")).await;
    assert_eq!(names(&details.json()["columns"]), ["id", "v", "v "]);
    assert_eq!(details.json()["name"], " t");
    let found = get(format!(
        "/api/explorer/lookup-references?{target}&column=id&search=1"
    ))
    .await;
    assert!(found.text().contains("plain"), "{}", found.text());
    assert!(!found.text().contains("other"), "{}", found.text());
    // The picker of a foreign key opens with an empty search, which shows the first rows.
    let first = get(format!(
        "/api/explorer/lookup-references?{target}&column=id&search=&limit=20"
    ))
    .await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text());
    assert!(
        first.text().contains("\"label\":\"plain\""),
        "{}",
        first.text()
    );

    // The doors for scripts and agents
    let described = get(format!(
        "/api/v1/connections/{connection}/tables/{segment}/%20t"
    ))
    .await;
    assert_eq!(names(&described.json()["columns"]), ["id", "v", "v "]);
    assert_eq!(described.json()["name"], " t");
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
        "name": "describe_object",
        "arguments": {"connection": connection, "name": format!(r#""{schema}"." t""#)},
    }});
    let auth_file = file::load(&data.dir.auth_path()).expect("the auth file");
    let headers = [
        ("content-type", "application/json"),
        ("accept", "application/json, text/event-stream"),
        ("x-powview-local-key", auth_file.local_key.as_str()),
    ];
    let body = Some(call.to_string().into_bytes());
    let answer = send(&data.state, Method::POST, "/mcp", &headers, body)
        .await
        .json();
    let text = answer["result"]["content"][0]["text"].as_str();
    let lines: Vec<&str> = text.expect("a text").lines().collect();
    assert!(
        lines[0].starts_with(&format!(r#""{schema}"." t" table"#)),
        "{lines:?}"
    );
    assert_eq!(
        lines[2..5],
        ["id integer pk", "v text null", r#""v " text null"#]
    );

    // Changes
    let response = data
        .post(
            "/api/apply",
            json!({"schema": schema, "table": " t", "inserts": [], "deletes": [],
                "updates": [{"key": {"id": "1"}, "values": {"v ": "changed"}}]}),
        )
        .await;
    assert_eq!(
        response.json(),
        json!({"ok": true, "updated": 1, "inserted": 0, "deleted": 0})
    );
    let mapping = json!([{"column": "id", "source": 0}, {"column": "v ", "source": 1}]);
    let import = format!(
        "/api/import/csv?connection={connection}&database=shop&{relation}&header=1&nullEmpty=1&delimiter=,&mapping={}",
        query_value(&mapping.to_string())
    );
    let response = send(
        &data.state,
        Method::POST,
        &import,
        &[("content-type", "text/csv")],
        Some(b"a,b\n7,imported\n".to_vec()),
    )
    .await;
    assert_eq!(response.json(), json!({"inserted": 1}));
    let sort = query_value(&json!([{"column": "id", "direction": "asc"}]).to_string());
    let file = get(format!(
        "/api/export/table?connection={connection}&{relation}&format=csv&sort={sort}"
    ))
    .await;
    assert_eq!(file.text(), "id,v,v \r\n1,plain,changed\r\n7,,imported\r\n");
    let neighbour = format!(r#"SELECT string_agg("v" || "v ", ',') FROM "{schema}"."t""#);
    assert_eq!(data.value(&neighbour).await, "otherother,otherother");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_statement_can_be_explained() {
    let Some(data) = Data::new("explain").await else {
        return;
    };
    let explain = |sql: &str, analyze: bool| {
        let body = json!({"sql": sql, "analyze": analyze, "executionId": "explain"});
        data.post("/api/explain", body)
    };
    let sql = format!("SELECT * FROM {}.items WHERE id = 1", data.schema);
    let response = explain(&sql, false).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let value = response.json();
    assert_eq!(value["results"], json!([]));
    assert_eq!(value["analyzed"], false);
    assert_eq!(value["generic"], false);
    assert_eq!(value["unavailable"], Value::Null);
    assert!(value["plan"]["Plan"]["Node Type"].is_string());

    let value = explain(&sql, true).await.json();
    assert_eq!(value["analyzed"], true);
    assert!(value["plan"]["Plan"]["Actual Rows"].is_number());

    // The error is about the whole script, so it names no statement.
    let value = explain("SELECT 1; SELECT 2", false).await.json();
    assert_eq!(
        value["error"]["message"],
        "Explain works on one statement at a time. Put the cursor in a statement or select it."
    );
    assert_eq!(value["error"]["statementIndex"], Value::Null);

    // Explain Analyze cannot plan a statement without values.
    let value = explain("SELECT * FROM pg_class WHERE oid = $1", true)
        .await
        .json();
    assert_eq!(value["unavailable"], "needs-values-analyze");
    assert_eq!(value["error"], Value::Null);
}
