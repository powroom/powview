//! Integration tests for the SQL execution path: scripts, offsets, errors, notices, types and
//! cancellation. They need `POWVIEW_TEST_DATABASE_URL` (see `common`).

mod common;

use common::text;
use powview_core::admin::introspect::relation_details;
use powview_core::postgres::{Cell, MAX_CONNECTIONS, Pool};
use powview_core::query::cancel::CancelSignal;
use powview_core::query::execute::{ExecuteResult, execute_sql};
use powview_core::query::literal::quote_ident;
use powview_core::query::pg_types::ValueKind;
use powview_core::query::sql::split_statements;

/// The number of UTF-16 units of `text`, which is how the client counts offsets.
fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

#[tokio::test]
async fn executes_a_select_with_fields_rows_and_types() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "exec_select").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.items (id int PRIMARY KEY, name text, active boolean);\
             INSERT INTO {}.items VALUES (1, 'Ann', true), (2, 'Bo', false)",
            quote_ident(&schema),
            quote_ident(&schema)
        ),
    )
    .await;

    let sql = format!(
        "SELECT id, name, active FROM {}.items ORDER BY id",
        quote_ident(&schema)
    );
    let result = execute_sql(&pool, &sql, 100, &CancelSignal::new())
        .await
        .expect("run starts");
    assert!(result.error.is_none(), "{:?}", result.error);
    assert_eq!(result.results.len(), 1);
    let statement = &result.results[0];
    assert_eq!(statement.statement, sql);
    assert_eq!(statement.command.as_deref(), Some("SELECT"));
    assert_eq!(statement.row_count, Some(2));
    assert!(!statement.truncated);
    assert_eq!(
        statement
            .fields
            .iter()
            .map(|field| (
                field.name.as_str(),
                field.type_oid,
                field.type_name.as_str()
            ))
            .collect::<Vec<_>>(),
        [
            ("id", 23, "int4"),
            ("name", 25, "text"),
            ("active", 16, "bool")
        ]
    );
    assert_eq!(statement.fields[0].kind, ValueKind::Number);
    assert_eq!(statement.fields[2].kind, ValueKind::Boolean);
    assert_eq!(
        statement.rows,
        [
            vec![text("1"), text("Ann"), Cell::Bool(true)],
            vec![text("2"), text("Bo"), Cell::Bool(false)],
        ]
    );
    assert!(!result.rolled_back);
    assert!(!result.cancelled);
    assert!(result.notices.is_empty());
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn splits_scripts_and_reports_offsets_for_every_statement() {
    let Some(pool) = common::pool() else {
        return;
    };
    let sql = "SELECT 1;\nSELECT 2;";
    let result = execute_sql(&pool, sql, 100, &CancelSignal::new())
        .await
        .expect("run starts");
    assert_eq!(
        split_statements(sql)
            .into_iter()
            .map(|statement| (statement.text, statement.from, statement.to))
            .collect::<Vec<_>>(),
        [("SELECT 1", 0, 8), ("SELECT 2", 10, 18)]
    );
    assert_eq!(result.results.len(), 2);
    assert_eq!(result.results[1].from, 10);
    assert_eq!(result.results[1].to, 18);
    assert_eq!(result.results[1].rows, [vec![text("2")]]);
}

#[tokio::test]
async fn reports_columns_for_a_select_with_no_rows() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "exec_empty").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.t (id int, label varchar(20))",
            quote_ident(&schema)
        ),
    )
    .await;
    let sql = format!(
        "SELECT id, label FROM {}.t WHERE false",
        quote_ident(&schema)
    );
    let result = execute_sql(&pool, &sql, 100, &CancelSignal::new())
        .await
        .expect("run starts");
    let statement = &result.results[0];
    assert!(statement.rows.is_empty());
    assert_eq!(statement.row_count, Some(0));
    assert!(!statement.truncated);
    assert_eq!(
        statement
            .fields
            .iter()
            .map(|field| (
                field.name.as_str(),
                field.type_oid,
                field.type_name.as_str()
            ))
            .collect::<Vec<_>>(),
        [("id", 23, "int4"), ("label", 1043, "varchar")]
    );
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn truncates_at_max_rows_and_reports_it() {
    let Some(pool) = common::pool() else {
        return;
    };
    let result = execute_sql(
        &pool,
        "SELECT generate_series(1, 5) AS n",
        2,
        &CancelSignal::new(),
    )
    .await
    .expect("run starts");
    let statement = &result.results[0];
    assert!(statement.truncated);
    assert_eq!(statement.row_count, None);
    assert_eq!(statement.command, None);
    assert_eq!(statement.rows, [vec![text("1")], vec![text("2")]]);
}

#[tokio::test]
async fn runs_dml_and_reports_row_counts_and_commands() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "exec_dml").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.t (id int PRIMARY KEY, name text NOT NULL)",
            quote_ident(&schema)
        ),
    )
    .await;
    let table = format!("{}.t", quote_ident(&schema));

    let returning = execute_sql(
        &pool,
        &format!("INSERT INTO {table} (id, name) VALUES (1, 'A'), (2, 'B') RETURNING id"),
        100,
        &CancelSignal::new(),
    )
    .await
    .expect("run starts");
    let statement = &returning.results[0];
    assert_eq!(statement.command.as_deref(), Some("INSERT"));
    assert_eq!(statement.row_count, Some(2));
    assert_eq!(statement.rows, [vec![text("1")], vec![text("2")]]);
    assert_eq!(statement.fields[0].name, "id");

    let update = execute_sql(
        &pool,
        &format!("UPDATE {table} SET name = 'C' WHERE id <= 2"),
        100,
        &CancelSignal::new(),
    )
    .await
    .expect("run starts");
    let statement = &update.results[0];
    assert_eq!(statement.command.as_deref(), Some("UPDATE"));
    assert_eq!(statement.row_count, Some(2));
    assert!(statement.fields.is_empty());
    assert!(statement.rows.is_empty());

    let ddl = execute_sql(
        &pool,
        &format!("CREATE TABLE {}.ddl (x int)", quote_ident(&schema)),
        100,
        &CancelSignal::new(),
    )
    .await
    .expect("run starts");
    let statement = &ddl.results[0];
    assert_eq!(statement.command.as_deref(), Some("CREATE TABLE"));
    assert_eq!(statement.row_count, None);
    assert!(statement.fields.is_empty());
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn commands_and_counts_of_one_script_with_many_kinds_of_statement() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "exec_kinds").await;
    let table = format!("{}.t", quote_ident(&schema));
    let procedure = format!("{}.next", quote_ident(&schema));
    let sql = format!(
        "CREATE TABLE {table} (id int);\n\
         INSERT INTO {table} VALUES (1), (2) RETURNING id;\n\
         CREATE PROCEDURE {procedure}(INOUT n int) LANGUAGE sql AS 'SELECT n + 1';\n\
         CALL {procedure}(1);\n\
         SHOW statement_timeout;\n\
         EXPLAIN SELECT 1;\n\
         VACUUM {table};\n\
         BEGIN;\n\
         DECLARE c CURSOR FOR SELECT generate_series(1, 3);\n\
         FETCH 2 FROM c;\n\
         MOVE 1 FROM c;\n\
         COMMIT;"
    );
    let result = execute_sql(&pool, &sql, 100, &CancelSignal::new())
        .await
        .expect("run starts");
    assert!(result.error.is_none(), "{:?}", result.error);
    let summary: Vec<(Option<&str>, Option<u64>)> = result
        .results
        .iter()
        .map(|statement| (statement.command.as_deref(), statement.row_count))
        .collect();
    assert_eq!(
        summary,
        [
            (Some("CREATE TABLE"), None),
            (Some("INSERT"), Some(2)),
            (Some("CREATE PROCEDURE"), None),
            (Some("CALL"), Some(1)),
            (Some("SHOW"), Some(1)),
            (Some("EXPLAIN"), Some(1)),
            (Some("VACUUM"), None),
            (Some("BEGIN"), None),
            (Some("DECLARE CURSOR"), None),
            (Some("FETCH"), Some(2)),
            (Some("MOVE"), Some(1)),
            (Some("COMMIT"), None),
        ]
    );
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn a_cut_off_select_and_a_cut_off_insert_have_no_count_and_no_command() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "exec_cut").await;
    common::run(
        &pool,
        &format!("CREATE TABLE {}.t (id int)", quote_ident(&schema)),
    )
    .await;
    let table = format!("{}.t", quote_ident(&schema));

    let select = execute_sql(
        &pool,
        "SELECT generate_series(1, 5)",
        2,
        &CancelSignal::new(),
    )
    .await
    .expect("run starts");
    let statement = &select.results[0];
    assert!(statement.truncated);
    assert_eq!(
        (statement.command.as_deref(), statement.row_count),
        (None, None)
    );

    let insert = execute_sql(
        &pool,
        &format!("INSERT INTO {table} SELECT generate_series(1, 5) RETURNING id"),
        2,
        &CancelSignal::new(),
    )
    .await
    .expect("run starts");
    let statement = &insert.results[0];
    assert!(statement.truncated);
    assert_eq!(
        (statement.command.as_deref(), statement.row_count),
        (None, None)
    );
    // The insert wrote all its rows, although only two came back.
    assert_eq!(common::count(&pool, &schema, "t").await, 5);
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn quotes_dollar_literals_and_reports_null_and_booleans_losslessly() {
    let Some(pool) = common::pool() else {
        return;
    };
    let result = execute_sql(
        &pool,
        "SELECT NULL::text AS a, true AS b, 'it''s $pv$ text'::text AS c",
        100,
        &CancelSignal::new(),
    )
    .await
    .expect("run starts");
    assert_eq!(
        result.results[0].rows,
        [vec![Cell::Null, Cell::Bool(true), text("it's $pv$ text")]]
    );
}

#[tokio::test]
async fn reports_the_failing_statement_and_its_offset() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "exec_error").await;
    // PostgreSQL counts the position in the statement; the result gives it in the script.
    let sql = format!(
        "SELECT 1;\nUPDATE {}.missing SET x = 1",
        quote_ident(&schema)
    );
    let result = execute_sql(&pool, &sql, 100, &CancelSignal::new())
        .await
        .expect("run starts");
    assert_eq!(result.results.len(), 1);
    let error = result.error.expect("error");
    assert_eq!(error.info.code.as_deref(), Some("42P01"));
    assert_eq!(error.statement_index, Some(1));
    assert_eq!(error.from, 10);
    assert_eq!(error.to, sql.len());
    assert!(error.info.message.contains("missing"));
    // PostgreSQL points at the start of the qualified relation reference.
    let local = sql[10..]
        .find(&quote_ident(&schema))
        .expect("relation name position");
    assert_eq!(error.info.position, Some(10 + local));

    // The same holds for a SELECT: the position is in the statement, which starts the script.
    let select_sql = format!("SELECT * FROM {}.missing", quote_ident(&schema));
    let select = execute_sql(&pool, &select_sql, 100, &CancelSignal::new())
        .await
        .expect("run starts");
    let error = select.error.expect("error");
    assert_eq!(error.info.code.as_deref(), Some("42P01"));
    assert_eq!(error.statement_index, Some(0));
    assert_eq!(error.info.position, Some("SELECT * FROM ".len()));
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn an_error_behind_an_emoji_counts_utf16_units_and_the_json_has_one_position() {
    let Some(pool) = common::pool() else {
        return;
    };
    // The emoji is one character but two UTF-16 units.
    let first = "SELECT '😀', nosuch_one";
    let second = "SELECT '😀', nosuch_two";
    let script = format!("{first};\n{second}");

    let result = execute_sql(&pool, &script, 100, &CancelSignal::new())
        .await
        .expect("run starts");
    let error = result.error.expect("error");
    assert_eq!(error.statement_index, Some(0));
    assert_eq!(error.info.position, Some(units("SELECT '😀', ")));

    let result = execute_sql(
        &pool,
        &format!("SELECT 1;\n{second}"),
        100,
        &CancelSignal::new(),
    )
    .await
    .expect("run starts");
    let error = result.error.expect("error");
    assert_eq!(error.statement_index, Some(1));
    assert_eq!(
        error.info.position,
        Some(units("SELECT 1;\n") + units("SELECT '😀', "))
    );
    let json = serde_json::to_string(&error).expect("JSON");
    assert_eq!(json.matches("\"position\"").count(), 1, "{json}");
}

#[tokio::test]
async fn copy_over_the_wire_is_refused_before_connecting() {
    let Some(pool) = common::pool() else {
        return;
    };
    let result = execute_sql(&pool, "COPY t FROM stdin", 100, &CancelSignal::new())
        .await
        .expect("run starts");
    let error = result.error.expect("error");
    assert_eq!(error.statement_index, Some(0));
    assert_eq!(
        error.info.message,
        "COPY … FROM STDIN / TO STDOUT is not supported here. Use COPY with a server-side file, or the export button on results."
    );
    assert_eq!(pool.size(), 0);
}

#[tokio::test]
async fn read_only_connections_refuse_transaction_statements_and_writes() {
    let (Some(setup), Some(pool)) = (common::pool(), common::read_only_pool()) else {
        return;
    };
    let result = execute_sql(&pool, "BEGIN", 100, &CancelSignal::new())
        .await
        .expect("run starts");
    assert_eq!(
        result.error.expect("error").info.message,
        "This connection is read-only, so transaction statements (BEGIN, COMMIT, ROLLBACK, SET TRANSACTION, ...) are not allowed."
    );

    let select = execute_sql(&pool, "SELECT 1 AS n", 100, &CancelSignal::new())
        .await
        .expect("run starts");
    assert!(select.error.is_none());
    assert_eq!(select.results[0].rows, [vec![text("1")]]);

    let schema = common::schema(&setup, "exec_readonly").await;
    common::run(
        &setup,
        &format!("CREATE TABLE {}.t (id int)", quote_ident(&schema)),
    )
    .await;
    let insert = execute_sql(
        &pool,
        &format!("INSERT INTO {}.t VALUES (1)", quote_ident(&schema)),
        100,
        &CancelSignal::new(),
    )
    .await
    .expect("run starts");
    let error = insert.error.expect("error");
    assert_eq!(error.info.code.as_deref(), Some("25006"));
    assert_eq!(common::count(&setup, &schema, "t").await, 0);
    common::drop_schema(&setup, &schema).await;
}

#[tokio::test]
async fn a_script_cannot_make_a_read_only_connection_writable() {
    // A database of its own: the table that a smuggled statement would create must not show up in
    // the other tests.
    let Some(database) = common::database("smuggle").await else {
        return;
    };
    let pool = common::read_only_pool_for(&database).expect("the test database is configured");
    let write = format!("CREATE TABLE {}()", common::SMUGGLED_TABLE);
    let version = pool.get().await.expect("a connection").server_version();
    // One statement for our lexer, three commands for a server that reads `\` as an escape. Without
    // such strings the server refuses the setting.
    let (smuggled_index, smuggled_code) = if common::has_backslash_escapes(version) {
        (1, "42601")
    } else {
        (0, "0A000")
    };
    for (script, index, code) in [
        // The transaction has its snapshot, so its mode is fixed.
        (
            format!("SET transaction_read_only = off; {write}"),
            0,
            "25001",
        ),
        (
            format!("SELECT set_config('transaction_read_only', 'off', false); {write}"),
            0,
            "25001",
        ),
        // This one is for later transactions.
        (
            format!("SET default_transaction_read_only = off; {write}"),
            1,
            "25006",
        ),
        // A block cannot end the transaction around it.
        (format!("DO $$ BEGIN COMMIT; {write}; END $$"), 0, "2D000"),
        (
            format!(
                "SET standard_conforming_strings = off; SELECT {}",
                common::SMUGGLED
            ),
            smuggled_index,
            smuggled_code,
        ),
    ] {
        let result = execute_sql(&pool, &script, 100, &CancelSignal::new())
            .await
            .expect("run starts");
        let error = result.error.expect(&script);
        assert_eq!(error.statement_index, Some(index), "{script}");
        assert_eq!(error.info.code.as_deref(), Some(code), "{script}");
        if code == "42601" {
            let message = error.info.message;
            assert!(message.contains("multiple commands"), "{message}");
        }
    }
    assert!(!common::table_exists(&pool, common::SMUGGLED_TABLE).await);

    let next = execute_sql(
        &pool,
        "SHOW default_transaction_read_only",
        1,
        &CancelSignal::new(),
    )
    .await
    .expect("run starts");
    assert_eq!(next.results[0].rows, [vec![text("on")]]);
    pool.close().await;
    common::drop_database(&database).await;
}

#[tokio::test]
async fn an_open_transaction_is_rolled_back_with_a_warning() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "exec_rollback").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.t (id int PRIMARY KEY)",
            quote_ident(&schema)
        ),
    )
    .await;
    let table = format!("{}.t", quote_ident(&schema));

    let unfinished = execute_sql(
        &pool,
        &format!("BEGIN;\nINSERT INTO {table} VALUES (1);"),
        100,
        &CancelSignal::new(),
    )
    .await
    .expect("run starts");
    assert!(unfinished.error.is_none());
    assert!(unfinished.rolled_back);
    assert_eq!(unfinished.notices.len(), 1);
    assert_eq!(unfinished.notices[0].severity, "WARNING");
    assert_eq!(
        unfinished.notices[0].message,
        "The script left a transaction open, so it was rolled back. Include COMMIT in the same run to keep the changes."
    );
    assert_eq!(common::count(&pool, &schema, "t").await, 0);

    let finished = execute_sql(
        &pool,
        &format!("BEGIN;\nINSERT INTO {table} VALUES (2);\nCOMMIT;"),
        100,
        &CancelSignal::new(),
    )
    .await
    .expect("run starts");
    assert!(finished.error.is_none());
    assert!(!finished.rolled_back);
    assert!(finished.notices.is_empty());
    assert_eq!(common::count(&pool, &schema, "t").await, 1);
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn a_procedure_that_commits_leaves_no_transaction_open() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "exec_call").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.t (id int PRIMARY KEY);\
             CREATE PROCEDURE {}.p_chain() LANGUAGE plpgsql AS $$\
             BEGIN INSERT INTO {}.t VALUES (30); COMMIT AND CHAIN; END $$",
            quote_ident(&schema),
            quote_ident(&schema),
            quote_ident(&schema)
        ),
    )
    .await;

    let result = execute_sql(
        &pool,
        &format!("CALL {}.p_chain()", quote_ident(&schema)),
        100,
        &CancelSignal::new(),
    )
    .await
    .expect("run starts");
    assert!(result.error.is_none(), "{:?}", result.error);
    // The procedure commits its insert. A CALL returns with no open
    // transaction, so the run neither rolls back nor warns.
    assert!(!result.rolled_back);
    assert!(result.notices.is_empty());
    assert_eq!(common::count(&pool, &schema, "t").await, 1);
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn notices_come_in_order_with_their_detail_and_hint() {
    let Some(pool) = common::pool() else {
        return;
    };
    let sql = "DO $$ BEGIN \
               RAISE NOTICE 'first' USING DETAIL = 'the detail', HINT = 'the hint'; \
               RAISE WARNING 'second'; \
               END $$";
    let result = execute_sql(&pool, sql, 100, &CancelSignal::new())
        .await
        .expect("run starts");
    assert!(result.error.is_none(), "{:?}", result.error);
    let notices: Vec<(&str, &str)> = result
        .notices
        .iter()
        .map(|notice| (notice.severity.as_str(), notice.message.as_str()))
        .collect();
    assert_eq!(
        notices,
        [
            ("NOTICE", "first\nthe detail\nHint: the hint"),
            ("WARNING", "second"),
        ]
    );
}

#[tokio::test]
async fn notices_beyond_the_limit_are_counted_and_the_next_run_has_none() {
    let Some(pool) = common::pool() else {
        return;
    };
    let sql = "DO $$ BEGIN FOR i IN 1..1005 LOOP RAISE NOTICE 'n%', i; END LOOP; END $$";
    let result = execute_sql(&pool, sql, 100, &CancelSignal::new())
        .await
        .expect("run starts");
    assert_eq!(result.notices.len(), 1001);
    let last = result.notices.last().expect("a last line");
    assert_eq!(last.severity, "INFO");
    assert_eq!(last.message, "5 more messages were left out.");

    let next = execute_sql(&pool, "SELECT 1", 100, &CancelSignal::new())
        .await
        .expect("run starts");
    assert!(next.notices.is_empty());
}

#[tokio::test]
async fn settings_temporary_tables_and_transactions_do_not_reach_the_next_run() {
    let Some(pool) = common::pool() else {
        return;
    };
    let first = execute_sql(
        &pool,
        "SET powview.flag = 'on'; CREATE TEMP TABLE powview_tmp (a int); BEGIN; SELECT 1",
        100,
        &CancelSignal::new(),
    )
    .await
    .expect("run starts");
    assert!(first.error.is_none(), "{:?}", first.error);
    assert!(first.rolled_back);

    let second = execute_sql(
        &pool,
        "SELECT current_setting('powview.flag', true) IS DISTINCT FROM 'on' AS unset, \
                to_regclass('powview_tmp') IS NULL AS gone; COMMIT",
        100,
        &CancelSignal::new(),
    )
    .await
    .expect("run starts");
    assert!(second.error.is_none(), "{:?}", second.error);
    assert_eq!(
        second.results[0].rows,
        [vec![Cell::Bool(true), Cell::Bool(true)]]
    );
    // No transaction is open, so COMMIT only warns.
    assert_eq!(second.notices.len(), 1);
    assert_eq!(second.notices[0].severity, "WARNING");
}

#[tokio::test]
async fn types_of_a_result_have_their_names_and_kinds() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "exec_types").await;
    let s = quote_ident(&schema);
    common::run(
        &pool,
        &format!(
            "CREATE TYPE {s}.mood AS ENUM ('ok', 'bad');\
             CREATE DOMAIN {s}.posint AS int CHECK (VALUE > 0);\
             CREATE TYPE {s}.pair AS (a int, b text);\
             CREATE TYPE {s}.json AS ENUM ('a');\
             CREATE TABLE {s}.t (m {s}.mood, mm {s}.mood[], d {s}.posint, p {s}.pair, \
               j {s}.json);\
             INSERT INTO {s}.t VALUES ('ok', ARRAY['bad']::{s}.mood[], 3, ROW(1, 'x'), 'a')"
        ),
    )
    .await;

    let sql =
        format!("SELECT m, mm, d, p, j, ARRAY[1, 2] AS ints, '1 2'::int2vector AS v FROM {s}.t");
    let result = execute_sql(&pool, &sql, 100, &CancelSignal::new())
        .await
        .expect("run starts");
    assert!(result.error.is_none(), "{:?}", result.error);
    let fields: Vec<(&str, &str, ValueKind)> = result.results[0]
        .fields
        .iter()
        .map(|field| (field.name.as_str(), field.type_name.as_str(), field.kind))
        .collect();
    assert_eq!(
        fields,
        [
            ("m", "mood", ValueKind::Enum),
            ("mm", "mood[]", ValueKind::Array),
            ("d", "int4", ValueKind::Number),
            ("p", "pair", ValueKind::Other),
            // A user type named json in its own schema is not the JSON type.
            ("j", "json", ValueKind::Enum),
            ("ints", "int4[]", ValueKind::Array),
            ("v", "int2vector", ValueKind::Array),
        ]
    );

    // A type that the same open transaction made is known too.
    let made = execute_sql(
        &pool,
        &format!(
            "BEGIN; CREATE TYPE {s}.made AS ENUM ('x'); CREATE TABLE {s}.u (v {s}.made); \
             INSERT INTO {s}.u VALUES ('x'); SELECT v FROM {s}.u; COMMIT"
        ),
        100,
        &CancelSignal::new(),
    )
    .await
    .expect("run starts");
    assert!(made.error.is_none(), "{:?}", made.error);
    let field = &made.results[made.results.len() - 2].fields[0];
    assert_eq!(
        (field.type_name.as_str(), field.kind),
        ("made", ValueKind::Enum)
    );
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn a_built_in_type_has_one_kind_on_the_table_page_and_in_a_result() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "exec_kinds_of_types").await;
    let mut connection = pool.get().await.expect("a connection");
    // Every type of PostgreSQL that a column can have: base types, ranges and multiranges, and
    // their arrays. (The row types of the catalog tables have arrays too.)
    let types: Vec<(String, String)> = connection
        .query(
            "SELECT t.typname, t.typcategory::text AS category
               FROM pg_type t LEFT JOIN pg_type e ON e.typarray = t.oid
              WHERE t.typnamespace = 'pg_catalog'::regnamespace
                AND coalesce(e.typtype, t.typtype) IN ('b', 'r', 'm')
              ORDER BY t.typname",
            &[],
        )
        .await
        .expect("the types are read")
        .iter()
        .map(|row| {
            (
                row.get("typname").expect("a name"),
                row.get("category").expect("a category"),
            )
        })
        .collect();
    assert!(types.len() > 100, "{}", types.len());
    let columns: Vec<String> = types
        .iter()
        .map(|(name, _)| format!("{0} pg_catalog.{0}", quote_ident(name)))
        .collect();
    let table = format!("{}.t", quote_ident(&schema));
    common::run(
        &pool,
        &format!("CREATE TABLE {table} ({})", columns.join(", ")),
    )
    .await;

    let page = relation_details(&mut connection, &schema, "t")
        .await
        .expect("the table is described")
        .columns;
    let result = execute_sql(&pool, &format!("TABLE {table}"), 1, &CancelSignal::new())
        .await
        .expect("run starts");
    assert!(result.error.is_none(), "{:?}", result.error);
    let fields = &result.results[0].fields;
    assert_eq!((page.len(), fields.len()), (types.len(), types.len()));
    for (((name, category), column), field) in types.iter().zip(&page).zip(fields) {
        assert_eq!((&column.name, &field.name), (name, name));
        assert_eq!(column.kind, field.kind, "{name}");
        assert_eq!(column.udt_name, field.type_name, "{name}");
        let fits = match category.as_str() {
            "A" => field.kind == ValueKind::Array,
            "B" => field.kind == ValueKind::Boolean,
            "D" => matches!(
                field.kind,
                ValueKind::Date | ValueKind::Time | ValueKind::Timestamp
            ),
            "I" => field.kind == ValueKind::Network,
            // PostgreSQL counts the names of its objects, such as `regclass`, as numbers.
            "N" if name.starts_with("reg") => field.kind == ValueKind::Text,
            "N" => field.kind == ValueKind::Number,
            // The internal types, such as `pg_node_tree`, are strings until PostgreSQL 14 and have
            // the category Z since then.
            "S" | "V" | "Z" => field.kind == ValueKind::Text,
            "T" => field.kind == ValueKind::Interval,
            "G" | "R" => field.kind == ValueKind::Other,
            // This category holds types of several kinds, such as `xml` and `uuid`, so only the
            // table page and the result are compared, above.
            "U" => true,
            other => panic!("the category {other} of {name} has no expectation"),
        };
        assert!(
            fits,
            "{name} of the category {category} is {:?}",
            field.kind
        );
    }
    common::drop_schema(&pool, &schema).await;
}

/// Commands of a block that catch a stop. PostgreSQL before 18 signals the process and then its
/// group, so one request can arrive twice. The outer block catches the second one, also when it
/// arrives between the inner block and the short sleep.
const CATCH_STOP: &str = "BEGIN \
     BEGIN PERFORM pg_sleep(30); EXCEPTION WHEN query_canceled THEN NULL; END; \
     PERFORM pg_sleep(0.2); EXCEPTION WHEN query_canceled THEN NULL; END;";

/// Runs a script and stops it each time it sleeps under the next one of these application names.
async fn run_and_stop(pool: &Pool, sql: &str, names: &[&str]) -> ExecuteResult {
    let process = common::next_process(pool).await;
    let signal = CancelSignal::new();
    let stops = async {
        for name in names {
            common::wait::wait_for_sleep(process, name).await;
            signal.cancel();
        }
    };
    let (result, ()) = tokio::join!(execute_sql(pool, sql, 10, &signal), stops);
    // A stopped run gives up its connection.
    assert_eq!(pool.size(), 0);
    result.expect("run starts")
}

#[tokio::test]
async fn a_stop_ends_the_running_statement() {
    let Some(pool) = common::pool() else {
        return;
    };
    let result = run_and_stop(&pool, "SELECT 1; SELECT pg_sleep(30)", &["powview"]).await;
    assert!(result.cancelled);
    assert_eq!(result.results.len(), 1);
    let error = result.error.expect("error");
    assert_eq!(error.info.code.as_deref(), Some("57014"));
    assert_eq!(error.info.message, "Query cancelled");
    assert_eq!(error.statement_index, Some(1));
}

#[tokio::test]
async fn a_statement_that_catches_the_stop_is_the_last_one() {
    let Some(pool) = common::pool() else {
        return;
    };
    let script = format!("DO $$ BEGIN {CATCH_STOP} END $$; SELECT 2 AS second");
    let result = run_and_stop(&pool, &script, &["powview"]).await;
    // The block caught the stop and finished, so it has a result. The SELECT never starts.
    assert!(result.cancelled);
    assert_eq!(result.results.len(), 1);
    let error = result.error.expect("error");
    assert_eq!(error.statement_index, Some(1));
    assert_eq!(error.info.message, "Query cancelled");
    assert_eq!(error.info.code, None);
}

#[tokio::test]
async fn every_stop_reaches_the_statement() {
    let Some(pool) = common::pool() else {
        return;
    };
    let script = format!(
        "DO $$ BEGIN {CATCH_STOP} SET application_name = 'again'; PERFORM pg_sleep(30); END $$"
    );
    let result = run_and_stop(&pool, &script, &["powview", "again"]).await;
    assert!(result.cancelled);
    let error = result.error.expect("error");
    assert_eq!(error.info.code.as_deref(), Some("57014"));
    assert_eq!(error.info.message, "Query cancelled");
}

#[tokio::test]
async fn a_run_that_is_stopped_before_its_first_statement_runs_nothing() {
    let Some(pool) = common::pool() else {
        return;
    };
    // Stopped before it starts.
    let signal = CancelSignal::new();
    signal.cancel();
    let early = execute_sql(&pool, "SELECT 1", 10, &signal)
        .await
        .expect("run starts");
    assert_eq!(pool.size(), 0);
    // Stopped while it waits for a connection, because all of them are taken.
    let mut taken = Vec::new();
    for _ in 0..MAX_CONNECTIONS {
        taken.push(pool.get().await.expect("a connection"));
    }
    let signal = CancelSignal::new();
    let run = execute_sql(&pool, "SELECT 1", 10, &signal);
    let (waiting, ()) = tokio::join!(run, async { signal.cancel() });

    for result in [early, waiting.expect("run starts")] {
        assert!(result.cancelled);
        assert!(result.results.is_empty());
        let error = result.error.expect("error");
        assert_eq!(error.info.message, "Query cancelled");
        assert_eq!(error.statement_index, Some(0));
    }
}

#[tokio::test]
async fn a_statement_timeout_is_an_error_and_not_a_stop() {
    let Some(pool) = common::pool() else {
        return;
    };
    let result = execute_sql(
        &pool,
        "SET statement_timeout = '50ms'; SELECT pg_sleep(1)",
        10,
        &CancelSignal::new(),
    )
    .await
    .expect("run starts");
    assert!(!result.cancelled);
    let error = result.error.expect("error");
    assert_eq!(error.info.code.as_deref(), Some("57014"));
    assert!(
        error.info.message.contains("statement timeout"),
        "{}",
        error.info.message
    );
}

#[tokio::test]
async fn names_create_table_as_and_counts_its_rows() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "exec_ctas").await;
    let result = execute_sql(
        &pool,
        &format!("CREATE TABLE {}.t AS SELECT 42 AS a", quote_ident(&schema)),
        100,
        &CancelSignal::new(),
    )
    .await
    .expect("run starts");
    let statement = &result.results[0];
    assert_eq!(statement.command.as_deref(), Some("SELECT"));
    assert_eq!(statement.row_count, Some(1));
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn parenthesized_with_main_returns_its_rows() {
    let Some(pool) = common::pool() else {
        return;
    };
    let result = execute_sql(
        &pool,
        "WITH x AS (SELECT 1 AS a) (SELECT * FROM x)",
        100,
        &CancelSignal::new(),
    )
    .await
    .expect("run starts");
    let statement = &result.results[0];
    assert_eq!(statement.command.as_deref(), Some("SELECT"));
    assert_eq!(statement.rows, [vec![text("1")]]);
}

#[tokio::test]
async fn execute_is_named_after_its_statement_and_counts_its_rows() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "exec_prep").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.t (a int); INSERT INTO {}.t VALUES (1), (2)",
            quote_ident(&schema),
            quote_ident(&schema)
        ),
    )
    .await;
    // PREPARE is session-local, so both statements of one script share one connection.
    let script = format!(
        "PREPARE powview_test_del AS DELETE FROM {}.t; EXECUTE powview_test_del",
        quote_ident(&schema)
    );
    let result = execute_sql(&pool, &script, 101, &CancelSignal::new())
        .await
        .expect("run starts");
    assert!(result.error.is_none(), "{:?}", result.error);
    let statement = &result.results[1];
    assert_eq!(statement.statement, "EXECUTE powview_test_del");
    assert_eq!(statement.command.as_deref(), Some("DELETE"));
    assert_eq!(statement.row_count, Some(2));
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn a_routine_body_with_semicolons_is_one_statement_and_runs() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "exec_routine").await;
    let quoted = quote_ident(&schema);
    // The function lives in the test schema, so the script names it there.
    let script = format!(
        "CREATE FUNCTION {quoted}.one() RETURNS int LANGUAGE sql\nBEGIN ATOMIC\n  SELECT 1;\nEND;\nSELECT {quoted}.one()"
    );
    let result = ok(execute_sql(&pool, &script, 10, &CancelSignal::new())
        .await
        .expect("run starts"));
    assert_eq!(result.results.len(), 2);
    assert_eq!(
        result.results[0].command.as_deref(),
        Some("CREATE FUNCTION")
    );
    assert_eq!(result.results[1].rows, [vec![text("1")]]);
    common::drop_schema(&pool, &schema).await;
}

/// Asserts that a run had no error and no stop, and returns it.
fn ok(result: ExecuteResult) -> ExecuteResult {
    assert!(result.error.is_none(), "{:?}", result.error);
    assert!(!result.cancelled);
    result
}

#[tokio::test]
async fn a_run_without_a_stop_reports_no_cancellation() {
    let Some(pool) = common::pool() else {
        return;
    };
    let result = ok(execute_sql(&pool, "SELECT 1", 10, &CancelSignal::new())
        .await
        .expect("run starts"));
    assert_eq!(result.results.len(), 1);
}
