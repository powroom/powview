//! Integration tests for agent queries: reads, writes, limits and schema helpers. They need
//! `POWVIEW_TEST_DATABASE_URL` (see `common`), and skip when it is not set.
//!
//! A test that needs tables creates them in its own schema from `common::schema` and drops it at the
//! end. No test touches `public`.

mod common;

use powview_core::admin::introspect::RelationKind;
use powview_core::postgres::{PgError, Pool, TransactionStatus};
use powview_core::query::agent::{
    AgentAccess, AgentError, AgentQueryInput, AgentQueryResult, agent_describe, agent_schemas,
    agent_tables, run_agent_query,
};
use powview_core::query::literal::quote_ident;

fn read(sql: &str) -> AgentQueryInput {
    AgentQueryInput {
        sql: sql.to_owned(),
        access: AgentAccess::Read,
        max_rows: None,
        explain: None,
    }
}

fn write(sql: &str) -> AgentQueryInput {
    AgentQueryInput {
        access: AgentAccess::Write,
        ..read(sql)
    }
}

/// The SQLSTATE and the message of a query that PostgreSQL must refuse.
async fn refusal(pool: &Pool, input: &AgentQueryInput) -> (String, String) {
    match run_agent_query(pool, input).await {
        Err(AgentError::Postgres(error)) => (
            error.code().expect("a SQLSTATE").to_owned(),
            error.to_string(),
        ),
        other => panic!("{input:?}: {other:?}"),
    }
}

/// The first value of the first row of a result, as JSON.
fn first_value(result: &AgentQueryResult) -> serde_json::Value {
    let rows = serde_json::to_value(&result.rows).expect("the rows serialize");
    rows[0]
        .as_object()
        .and_then(|row| row.values().next())
        .cloned()
        .expect("a value")
}

// ---------------------------------------------------------------------------
// Agent reads
// ---------------------------------------------------------------------------

#[tokio::test]
async fn agent_read_returns_text_rows() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "read").await;
    let schema = schema.as_str();
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.items (id int PRIMARY KEY, name text, ok bool, amount numeric(10,2))",
            quote_ident(schema)
        ),
    )
    .await;
    common::run(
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
    common::drop_schema(&pool, schema).await;
}

#[tokio::test]
async fn agent_read_refuses_writes_before_touching_data() {
    let Some(pool) = common::pool() else {
        return;
    };
    let error = run_agent_query(&pool, &read("DELETE FROM t"))
        .await
        .expect_err("write refused");
    assert_eq!(
        error.to_string(),
        "Only one read-only statement (SELECT, WITH, EXPLAIN, SHOW, VALUES, TABLE) is allowed with read access."
    );
}

#[tokio::test]
async fn agent_read_only_is_enforced_by_the_database() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "readonly").await;
    let schema = schema.as_str();
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.t (id int PRIMARY KEY)",
            quote_ident(schema)
        ),
    )
    .await;
    common::run(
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
        error.to_string().contains("read-only transaction"),
        "unexpected: {}",
        error
    );
    let count = common::count(&pool, schema, "t").await;
    assert_eq!(count, 1);
    common::drop_schema(&pool, schema).await;
}

#[tokio::test]
async fn an_agent_cannot_make_its_read_writable() {
    let Some(pool) = common::pool() else {
        return;
    };
    // The transaction has its snapshot, so its mode is fixed.
    let (code, _) = refusal(
        &pool,
        &read("SELECT set_config('transaction_read_only', 'off', false)"),
    )
    .await;
    assert_eq!(code, "25001");
}

#[tokio::test]
async fn an_agent_read_is_one_command_for_the_server_too() {
    let Some(pool) = common::pool_with_backslash_escapes("agent").await else {
        return;
    };
    // One statement for our lexer, three commands for this server.
    for prefix in ["", "EXPLAIN ", "EXPLAIN (ANALYZE) "] {
        let sql = format!("{prefix}SELECT {}", common::SMUGGLED);
        let (code, message) = refusal(&pool, &read(&sql)).await;
        assert_eq!(code, "42601", "{sql}");
        assert!(message.contains("multiple commands"), "{message}");
    }
    assert!(!common::table_exists(&pool, common::SMUGGLED_TABLE).await);
    common::drop_database(&pool.options().database).await;
}

// ---------------------------------------------------------------------------
// Agent writes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn agent_write_commits_one_transaction() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "write").await;
    let schema = schema.as_str();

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
    common::drop_schema(&pool, schema).await;
}

#[tokio::test]
async fn agent_write_rolls_back_on_error() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "rollback").await;
    let schema = schema.as_str();
    common::run(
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
        error.to_string().contains("invalid input syntax"),
        "unexpected: {}",
        error
    );
    let count = common::count(&pool, schema, "t").await;
    assert_eq!(count, 0);
    common::drop_schema(&pool, schema).await;
}

#[tokio::test]
async fn agent_write_refuses_transaction_statements() {
    let Some(pool) = common::pool() else {
        return;
    };
    let error = run_agent_query(&pool, &write("COMMIT"))
        .await
        .expect_err("COMMIT refused");
    assert!(
        error.to_string().starts_with("Transaction statements"),
        "unexpected: {}",
        error
    );
}

// ---------------------------------------------------------------------------
// Agent limits
// ---------------------------------------------------------------------------

#[tokio::test]
async fn agent_max_rows_defaults_truncates_and_caps() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "rows").await;
    let schema = schema.as_str();
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.t (id int PRIMARY KEY)",
            quote_ident(schema)
        ),
    )
    .await;
    common::run(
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

    // Fewer rows than there are: as many as asked for, and the mark that there are more.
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
    common::drop_schema(&pool, schema).await;
}

#[tokio::test]
async fn agent_statements_have_15_seconds_and_leave_no_settings() {
    let Some(options) = common::options() else {
        return;
    };
    let (pool, tasks) = common::tracked_pool(options);
    for input in [
        read("SHOW statement_timeout"),
        write("SET application_name = 'agent'; SHOW statement_timeout"),
    ] {
        let result = run_agent_query(&pool, &input).await.expect("it runs");
        assert_eq!(first_value(&result), "15s");
        // The next user of the connection has the settings of a new one.
        common::settle(&tasks).await;
        let mut connection = pool.get().await.expect("a connection");
        let row = connection
            .query_one(
                "SELECT current_setting('statement_timeout') AS timeout,
                        current_setting('application_name') AS name",
                &[],
            )
            .await
            .expect("settings");
        assert_eq!(row.get::<String>("timeout").expect("text"), "0");
        assert_eq!(row.get::<String>("name").expect("text"), "powview");
        assert_eq!(connection.transaction(), TransactionStatus::Idle);
    }
    assert_eq!(pool.size(), 1);
}

#[tokio::test]
async fn agent_rows_number_repeated_names_and_keep_every_value() {
    let Some(pool) = common::pool() else {
        return;
    };
    // The second `id` becomes `id_3`, because `id_2` is the name of another column.
    let result = run_agent_query(&pool, &read("SELECT 1 AS id, 2 AS id, 3 AS id_2, 4 AS id"))
        .await
        .expect("read works");
    assert_eq!(column_names(&result), ["id", "id_3", "id_2", "id_4"]);
    assert_eq!(
        serde_json::to_string(&result.rows).expect("serializes"),
        r#"[{"id":"1","id_3":"2","id_2":"3","id_4":"4"}]"#
    );
    assert_eq!(result.row_count, Some(1));

    let quoted = run_agent_query(
        &pool,
        &read(r#"SELECT 1 AS "a""b", 2 AS "x\y", 3 AS "a""b""#),
    )
    .await
    .expect("read works");
    assert_eq!(column_names(&quoted), ["a\"b", "x\\y", "a\"b_2"]);
    assert_eq!(
        serde_json::to_string(&quoted.rows).expect("serializes"),
        r#"[{"a\"b":"1","x\\y":"2","a\"b_2":"3"}]"#
    );
}

/// The column names of a result, in order.
fn column_names(result: &AgentQueryResult) -> Vec<&str> {
    result
        .columns
        .iter()
        .map(|column| column.name.as_str())
        .collect()
}

#[tokio::test]
async fn agent_rows_without_columns_or_without_rows() {
    let Some(pool) = common::pool() else {
        return;
    };
    // `SELECT FROM` returns rows that have no column.
    let rows = run_agent_query(&pool, &read("SELECT FROM generate_series(1, 2)"))
        .await
        .expect("read works");
    assert!(rows.columns.is_empty());
    assert_eq!(
        serde_json::to_string(&rows.rows).expect("serializes"),
        "[{},{}]"
    );
    assert_eq!(rows.row_count, Some(2));

    let none = run_agent_query(&pool, &read("SELECT 1 AS a WHERE false"))
        .await
        .expect("read works");
    assert_eq!(none.columns.len(), 1);
    assert!(none.rows.is_empty());
    assert_eq!(serde_json::to_string(&none.rows).expect("serializes"), "[]");
    assert_eq!(none.row_count, Some(0));
}

#[tokio::test]
async fn agent_read_reports_the_position_in_its_own_statement() {
    let Some(pool) = common::pool() else {
        return;
    };
    let error = run_agent_query(&pool, &read("SELECT nope"))
        .await
        .expect_err("the column does not exist");
    let AgentError::Postgres(PgError::Server(message)) = error else {
        panic!("a server error was expected");
    };
    assert_eq!(message.code, "42703");
    assert_eq!(message.position, Some(8));
}

// ---------------------------------------------------------------------------
// Agent schema helpers
// ---------------------------------------------------------------------------

#[tokio::test]
async fn agent_schema_helpers_list_and_describe() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "meta").await;
    let schema = schema.as_str();
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.orders (id int PRIMARY KEY, customer text NOT NULL DEFAULT 'n/a')",
            quote_ident(schema)
        ),
    )
    .await;
    common::run(
        &pool,
        &format!(
            "COMMENT ON TABLE {}.orders IS 'test orders'",
            quote_ident(schema)
        ),
    )
    .await;

    let mut connection = common::connect().await.expect("connects");
    let schemas = agent_schemas(&mut connection).await.expect("schemas work");
    assert!(
        schemas
            .iter()
            .any(|entry| entry.name == schema && !entry.is_system),
        "own schema listed"
    );

    let tables = agent_tables(&mut connection, None)
        .await
        .expect("tables work");
    let found = tables
        .iter()
        .find(|table| table.schema == schema && table.name == "orders")
        .expect("table listed");
    assert_eq!(found.kind, RelationKind::Table);
    assert_eq!(found.comment.as_deref(), Some("test orders"));

    let filtered = agent_tables(&mut connection, Some(schema))
        .await
        .expect("filtered tables work");
    assert!(filtered.iter().all(|table| table.schema == schema));
    assert!(filtered.iter().any(|table| table.name == "orders"));
    let missing = agent_tables(&mut connection, Some("powview_test_agent_nope"))
        .await
        .expect("missing schema works");
    assert!(missing.is_empty());

    let described = agent_describe(&mut connection, schema, "orders")
        .await
        .expect("describe works");
    assert_eq!(described.schema, schema);
    assert_eq!(described.name, "orders");
    assert_eq!(described.kind, RelationKind::Table);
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
    common::drop_schema(&pool, schema).await;
}
