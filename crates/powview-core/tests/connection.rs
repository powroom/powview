//! Connections and pools against a real server.
//!
//! They need `POWVIEW_TEST_DATABASE_URL` (see `common`). `sign_in.rs` tests TLS and the ways to
//! sign in without a database.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::wait::wait_until;
use common::{TcpPassage, connect, connect_with, next_process, text};
use postgres_types::{ToSql, Type};
use powview_core::connections::types::{ConnectionConfig, SslMode};
use powview_core::postgres::{
    Cell, ConnectError, ConnectOptions, Connection, Letter, Notices, PgError, Pool, Query,
    TransactionStatus,
};
use powview_core::query::literal::quote_ident;
use serde::Deserialize;

/// The SQLSTATE of a statement that PostgreSQL must refuse.
async fn refusal(connection: &mut Connection, statement: &str) -> String {
    let error = connection.run(statement, 10).await.expect_err(statement);
    let code = error
        .code()
        .unwrap_or_else(|| panic!("{statement}: {error}"));
    code.to_owned()
}

/// The single value of a query that returns one column named `v`.
async fn value(connection: &mut Connection, sql: &str) -> String {
    let rows = connection.query(sql, &[]).await.expect(sql);
    rows[0].get("v").expect(sql)
}

#[tokio::test]
async fn an_answer_has_the_columns_the_rows_and_the_count() {
    let Some(mut connection) = connect().await else {
        return;
    };
    let answer = connection
        .run(
            "SELECT 1 AS one, NULL AS none, true AS yes, ARRAY[1, 2] AS list, 'é' AS letter",
            10,
        )
        .await
        .expect("a query");
    let columns: Vec<(String, u32)> = answer
        .columns
        .clone()
        .expect("columns")
        .into_iter()
        .map(|column| (column.name, column.type_oid))
        .collect();
    assert_eq!(
        columns,
        [
            ("one", 23),
            ("none", 25),
            ("yes", 16),
            ("list", 1007),
            ("letter", 25)
        ]
        .map(|(name, oid)| (name.to_owned(), oid))
    );
    assert_eq!(
        answer.rows,
        [vec![
            text("1"),
            Cell::Null,
            Cell::Bool(true),
            text("{1,2}"),
            text("é")
        ]]
    );

    // (statement, tag, count, whether it returns rows)
    let cases = [
        (
            "CREATE TEMP TABLE probe (id int PRIMARY KEY)",
            Some("CREATE TABLE"),
            None,
            false,
        ),
        (
            "INSERT INTO probe SELECT generate_series(1, 20)",
            Some("INSERT 0 20"),
            Some(20),
            false,
        ),
        (
            "UPDATE probe SET id = -id WHERE id < 4",
            Some("UPDATE 3"),
            Some(3),
            false,
        ),
        (
            "DELETE FROM probe WHERE id < 0 RETURNING id",
            Some("DELETE 3"),
            Some(3),
            true,
        ),
        (
            "CREATE TEMP TABLE copied AS SELECT * FROM probe",
            Some("SELECT 17"),
            Some(17),
            false,
        ),
        (
            "SELECT * FROM probe WHERE false",
            Some("SELECT 0"),
            Some(0),
            true,
        ),
        (
            "PREPARE removal AS DELETE FROM probe WHERE id < 6",
            Some("PREPARE"),
            None,
            false,
        ),
        ("EXECUTE removal", Some("DELETE 2"), Some(2), false),
        ("SHOW server_version_num", Some("SHOW"), None, true),
        ("-- nothing", None, None, false),
        ("SELECT", Some("SELECT 1"), Some(1), true),
    ];
    for (statement, tag, count, returns_rows) in cases {
        let answer = connection.run(statement, 100).await.expect(statement);
        assert_eq!(answer.tag.as_deref(), tag, "{statement}");
        assert_eq!(answer.count(), count, "{statement}");
        assert_eq!(answer.columns.is_some(), returns_rows, "{statement}");
        assert!(!answer.truncated, "{statement}");
    }
}

#[tokio::test]
async fn the_limit_cuts_the_rows_off_but_not_the_work() {
    let Some(mut connection) = connect().await else {
        return;
    };
    for (rows, truncated) in [(2, false), (3, false), (4, true), (5, true)] {
        let statement = format!("SELECT generate_series(1, {rows})");
        let answer = connection.run(&statement, 3).await.expect("a query");
        assert_eq!(answer.rows.len(), rows.min(3), "{rows} rows");
        assert_eq!(answer.truncated, truncated, "{rows} rows");
        assert_eq!(answer.tag.is_some(), !truncated, "{rows} rows");
    }
    let started = Instant::now();
    let endless = "SELECT * FROM pg_class a, pg_class b, pg_class c, pg_class d";
    let answer = connection.run(endless, 10).await.expect("a query");
    assert!(answer.truncated && started.elapsed() < Duration::from_secs(5));

    connection
        .run("CREATE TEMP TABLE probe (id int)", 0)
        .await
        .expect("a table");
    let insert = "INSERT INTO probe SELECT generate_series(1, 50) RETURNING id";
    let answer = connection.run(insert, 5).await.expect("an insert");
    assert_eq!((answer.rows.len(), answer.truncated), (5, true));
    let inserted = value(&mut connection, "SELECT count(*)::text AS v FROM probe").await;
    assert_eq!(inserted, "50", "every row is inserted");
}

#[tokio::test]
async fn a_text_with_more_than_one_command_never_runs() {
    let Some(mut connection) = connect().await else {
        return;
    };
    connection
        .batch("BEGIN READ ONLY; SELECT 1")
        .await
        .expect("a transaction");
    let hidden = [
        "SELECT 1; COMMIT",
        "SELECT 1; SELECT 2",
        "COMMIT; DROP TABLE missing",
        // A text that a wrong reading of the backslash takes for one statement.
        "SELECT E'a'\n'\\' , '; COMMIT; DROP TABLE missing; --'",
        "EXPLAIN SELECT 1; COMMIT",
    ];
    for statement in hidden {
        assert_eq!(
            refusal(&mut connection, statement).await,
            "42601",
            "{statement}"
        );
        assert_eq!(connection.transaction(), TransactionStatus::Failed);
        connection.batch("ROLLBACK").await.expect("a rollback");
        connection
            .batch("BEGIN READ ONLY")
            .await
            .expect("a transaction");
    }
}

#[tokio::test]
async fn a_statement_whose_parameters_have_no_values_is_one_statement_too() {
    let Some(mut connection) = connect().await else {
        return;
    };
    for hidden in ["SELECT 1; SELECT 2", "EXPLAIN SELECT $1::int; COMMIT"] {
        connection.batch("BEGIN").await.expect("a transaction");
        let error = connection.run_unbound(hidden).await.expect_err(hidden);
        assert_eq!(error.code(), Some("42601"), "{hidden}");
        assert_eq!(connection.transaction(), TransactionStatus::Failed);
        connection.batch("ROLLBACK").await.expect("a rollback");
    }
    let statement = "EXPLAIN (GENERIC_PLAN) SELECT * FROM pg_class WHERE oid = $1";
    // The parameter has no value on any version, so the bind step refuses first.
    assert_eq!(refusal(&mut connection, statement).await, "08P01");
    if connection.server_version() < 160_000 {
        // The GENERIC_PLAN option came with PostgreSQL 16. Before that, the simple query form has no
        // value for `$1`, and the server refuses the parameter before it reads the option.
        let error = connection
            .run_unbound(statement)
            .await
            .expect_err("no GENERIC_PLAN option before 16");
        assert_eq!(error.code(), Some("42P02"), "{error}");
        return;
    }
    let plan = connection.run_unbound(statement).await.expect("a plan");
    assert_eq!(plan.command(), Some("EXPLAIN"));
    let lines: Vec<&str> = plan
        .rows
        .iter()
        .map(|row| match row.as_slice() {
            [Cell::Text(line)] => line.as_str(),
            other => panic!("one text for each row, not {other:?}"),
        })
        .collect();
    assert!(lines.iter().any(|line| line.contains("$1")), "{lines:?}");
}

#[tokio::test]
async fn the_server_reports_the_transaction() {
    let Some(mut connection) = connect().await else {
        return;
    };
    let steps = [
        ("SELECT 1", TransactionStatus::Idle),
        ("BEGIN", TransactionStatus::Open),
        ("SELECT 1", TransactionStatus::Open),
        ("COMMIT AND CHAIN", TransactionStatus::Open),
        ("SELECT 1/0", TransactionStatus::Failed),
        ("COMMIT", TransactionStatus::Idle),
    ];
    for (statement, expected) in steps {
        // The division by zero is an answer too.
        let _ = connection.run(statement, 10).await;
        assert_eq!(connection.transaction(), expected, "{statement}");
    }
}

#[tokio::test]
async fn the_server_reports_its_version() {
    let Some(mut connection) = connect().await else {
        return;
    };
    let row = connection
        .query_one(
            "SELECT current_setting('server_version_num')::int AS v",
            &[],
        )
        .await
        .expect("a row");
    let number: i32 = row.get("v").expect("a number");
    assert_eq!(connection.server_version(), number.unsigned_abs());
}

#[tokio::test]
async fn an_error_has_the_fields_of_the_server() {
    let Some(mut connection) = connect().await else {
        return;
    };
    let table =
        "CREATE TEMP TABLE probe (id int CONSTRAINT one_id PRIMARY KEY, note text NOT NULL)";
    connection.run(table, 0).await.expect("a table");
    connection
        .run("INSERT INTO probe VALUES (1, '')", 0)
        .await
        .expect("a row");

    let error = connection
        .run("INSERT INTO probe VALUES (1, '')", 0)
        .await
        .expect_err("a duplicate");
    assert_eq!(
        error.to_string(),
        "duplicate key value violates unique constraint \"one_id\"\nKey (id)=(1) already exists."
    );
    let message = error.server().expect("an error of the server");
    assert_eq!(message.code, "23505");
    assert_eq!(message.severity, "ERROR");
    assert_eq!(message.constraint.as_deref(), Some("one_id"));

    let error = connection
        .run("INSERT INTO probe VALUES (2, NULL)", 0)
        .await
        .expect_err("a missing value");
    let message = error.server().expect("an error of the server");
    assert_eq!(message.column.as_deref(), Some("note"));

    // Characters are counted, not bytes.
    let error = connection
        .run("SELECT 'é', nope", 0)
        .await
        .expect_err("no such column");
    let message = error.server().expect("an error of the server");
    assert_eq!(
        (message.code.as_str(), message.position),
        ("42703", Some(13))
    );

    let error = connection
        .run("DO $$ BEGIN RAISE 'stop' USING HINT = 'go on'; END $$", 0)
        .await
        .expect_err("raised");
    assert_eq!(error.to_string(), "stop\nHint: go on");
    let message = error.server().expect("an error of the server");
    assert!(
        message
            .context
            .as_ref()
            .is_some_and(|context| context.contains("RAISE"))
    );

    // A character that cannot be sent leaves the connection usable.
    let error = connection.run("SELECT '\0'", 0).await.expect_err("NUL");
    assert!(matches!(error, PgError::Request(_)), "{error}");
    connection.run("SELECT 1", 1).await.expect("a query");
}

#[tokio::test]
async fn notices_arrive_in_order_and_the_first_thousand_are_kept() {
    let Some(mut connection) = connect().await else {
        return;
    };
    let script = "DO $$ BEGIN RAISE NOTICE 'one'; RAISE WARNING 'two'; PERFORM 1/0; END $$";
    connection
        .run(script, 0)
        .await
        .expect_err("it divides by zero");
    let notices = connection.take_notices();
    let messages: Vec<(&str, &str)> = notices
        .messages
        .iter()
        .map(|notice| (notice.severity.as_str(), notice.message.as_str()))
        .collect();
    assert_eq!(messages, [("NOTICE", "one"), ("WARNING", "two")]);
    assert_eq!(notices.left_out, 0);

    let script = "DO $$ BEGIN FOR i IN 1..1200 LOOP RAISE NOTICE '%', i; END LOOP; END $$";
    connection.run(script, 0).await.expect("a loop");
    let notices = connection.take_notices();
    assert_eq!((notices.messages.len(), notices.left_out), (1000, 200));
    assert_eq!(notices.messages[999].message, "1000");
    assert!(connection.take_notices().messages.is_empty());
}

#[tokio::test]
async fn queries_have_typed_parameters_and_columns() {
    let Some(mut connection) = connect().await else {
        return;
    };
    let names = ["pg_class", "pg_type"].map(str::to_owned).to_vec();
    let nothing: Option<i32> = None;
    let sql = "SELECT c.oid, c.relname, c.relhasindex, c.relnatts, c.reltuples::float8 AS rows,
                      $2::int4 AS nothing, ARRAY[c.relname::text] AS names
               FROM pg_class c
               WHERE c.relname = ANY($1) AND c.relnamespace = 'pg_catalog'::regnamespace
               ORDER BY c.relname";
    let params: [(&(dyn ToSql + Sync), Type); 2] =
        [(&names, Type::TEXT_ARRAY), (&nothing, Type::INT4)];
    let rows = connection.query(sql, &params).await.expect("a query");
    assert_eq!(rows.len(), 2);
    let row = &rows[0];
    assert_eq!(row.get::<u32>("oid").expect("oid"), 1259);
    assert_eq!(row.get::<&str>("relname").expect("name"), "pg_class");
    assert!(row.get::<bool>("relhasindex").expect("bool"));
    assert!(row.get::<i16>("relnatts").expect("int2") > 0);
    assert!(row.get::<f64>("rows").is_ok());
    assert_eq!(row.get::<Option<i32>>("nothing").expect("int4"), None);
    assert_eq!(
        row.get::<Vec<String>>("names").expect("text[]"),
        ["pg_class"]
    );

    let errors = [
        (
            row.get::<String>("oid")
                .expect_err("not a text")
                .to_string(),
            "oid",
        ),
        (
            row.get::<i32>("nothing").expect_err("NULL").to_string(),
            "nothing",
        ),
        (
            row.get::<i32>("missing").expect_err("missing").to_string(),
            "missing",
        ),
    ];
    for (error, column) in errors {
        assert!(
            error.starts_with(&format!("Could not read the column {column}: ")),
            "{error}"
        );
    }

    // A value that does not fit its declared type is refused before anything is sent.
    let error = connection
        .query("SELECT $1", &[(&"text", Type::INT4)])
        .await
        .expect_err("a text is not an integer");
    assert!(matches!(error, PgError::Request(_)), "{error}");
    connection.query("SELECT 1", &[]).await.expect("a query");
}

#[tokio::test]
async fn letters_of_the_catalogs_become_variants() {
    #[derive(Debug, PartialEq, Deserialize)]
    enum Identity {
        #[serde(rename = "")]
        No,
        #[serde(rename = "a")]
        Always,
    }
    let Some(mut connection) = connect().await else {
        return;
    };
    let mut identity = async |value: &str| {
        let sql = format!("SELECT {value} AS v");
        let row = connection.query_one(&sql, &[]).await.expect("a row");
        row.get::<Letter<Identity>>("v").map(|letter| letter.0)
    };
    assert_eq!(
        identity(r#"'a'::"char""#).await.expect("known"),
        Identity::Always
    );
    assert_eq!(
        identity(r#"''::"char""#).await.expect("known"),
        Identity::No
    );
    let error = identity(r#"'d'::"char""#).await.expect_err("unknown");
    assert!(error.to_string().contains("unknown variant `d`"), "{error}");
    let error = identity("'a'").await.expect_err("a text is no letter");
    assert!(error.to_string().contains("cannot convert"), "{error}");
}

#[tokio::test]
async fn a_cell_as_a_parameter_takes_the_type_of_its_column() {
    let Some(mut connection) = connect().await else {
        return;
    };
    connection
        .execute(
            "CREATE TEMP TABLE probe (n int, at timestamptz, doc jsonb, tags text[], raw bytea)",
        )
        .await
        .expect("a table");
    let values = [
        text("42"),
        text("2026-01-02 03:04:05+00"),
        text("{\"a\": 1}"),
        text("{x,\"y z\"}"),
        Cell::Null,
    ];
    let params: Vec<(&(dyn ToSql + Sync), Type)> = values
        .iter()
        .map(|value| (value as &(dyn ToSql + Sync), Type::UNKNOWN))
        .collect();
    let insert = Query {
        sql: "INSERT INTO probe VALUES ($1, $2, $3, $4, $5)",
        params: &params,
    };
    assert_eq!(connection.execute(insert).await.expect("an insert"), 1);
    let answer = connection
        .read(
            "SELECT n, at AT TIME ZONE 'UTC', doc, tags, raw FROM probe",
            10,
        )
        .await
        .expect("a query");
    assert_eq!(
        answer.rows,
        [vec![
            text("42"),
            text("2026-01-02 03:04:05"),
            text("{\"a\": 1}"),
            text("{x,\"y z\"}"),
            Cell::Null,
        ]]
    );
}

#[tokio::test]
async fn queries_that_share_a_round_trip_fail_together() {
    let Some(mut connection) = connect().await else {
        return;
    };
    let [first, second] = connection
        .query_all([
            "SELECT 1 AS n".into(),
            "SELECT 2 AS n UNION SELECT 3".into(),
        ])
        .await
        .expect("two queries");
    assert_eq!((first.len(), second.len()), (1, 2));

    let failed = connection
        .query_all([
            "SELECT 1".into(),
            "SELECT 1/0".into(),
            "SELECT nope".into(),
            "SELECT 1".into(),
        ])
        .await
        .expect_err("two of them fail");
    assert_eq!(failed.code(), Some("22012"), "the first error counts");
    connection.query("SELECT 1", &[]).await.expect("a query");
}

/// The start of an agent read, with a short limit so that a timeout test is quick.
const READ_COMMANDS: &[&str] = &["BEGIN READ ONLY", "SET LOCAL statement_timeout = '100ms'"];

#[tokio::test]
async fn read_after_runs_its_commands_before_the_statement() {
    let Some(mut connection) = connect().await else {
        return;
    };
    let answer = connection
        .read_after(
            &["BEGIN READ ONLY", "SET LOCAL application_name = 'first'"],
            "SELECT current_setting('application_name') AS name, \
                    current_setting('transaction_read_only') AS read_only",
            10,
        )
        .await
        .expect("the read");
    assert_eq!(answer.rows, [vec![text("first"), text("on")]]);
    assert_eq!(answer.command(), Some("SELECT"));
    // The transaction that the commands opened is still open after the answer.
    assert_eq!(connection.transaction(), TransactionStatus::Open);
    connection.reset().await.expect("a reset");
    assert_eq!(connection.transaction(), TransactionStatus::Idle);
    assert_eq!(
        value(
            &mut connection,
            "SELECT current_setting('application_name') AS v"
        )
        .await,
        "powview"
    );
}

#[tokio::test]
async fn read_after_keeps_the_limit_and_says_that_there_are_more_rows() {
    let Some(mut connection) = connect().await else {
        return;
    };
    let answer = connection
        .read_after(
            &["BEGIN READ ONLY"],
            "SELECT g FROM generate_series(1, 5) AS g ORDER BY g",
            2,
        )
        .await
        .expect("the read");
    assert_eq!(answer.rows, [vec![text("1")], vec![text("2")]]);
    assert!(answer.truncated);
    assert_eq!(answer.tag, None);
    connection.reset().await.expect("a reset");
}

#[tokio::test]
async fn read_after_reports_an_error_of_the_statement_at_its_own_position() {
    let Some(mut connection) = connect().await else {
        return;
    };
    let error = connection
        .read_after(READ_COMMANDS, "SELECT nope", 1)
        .await
        .expect_err("the column does not exist");
    let PgError::Server(message) = &error else {
        panic!("a server error was expected: {error}");
    };
    assert_eq!(message.code, "42703");
    // The position counts from the statement, not from the commands in front of it.
    assert_eq!(message.position, Some(8));
    connection.reset().await.expect("a reset");
}

#[tokio::test]
async fn read_after_refuses_a_write_in_its_read_only_transaction() {
    let (Some(setup), Some(mut connection)) = (common::pool(), connect().await) else {
        return;
    };
    let schema = common::schema(&setup, "read_after_write").await;
    common::run(
        &setup,
        &format!("CREATE SEQUENCE {}.seq", quote_ident(&schema)),
    )
    .await;
    let next = format!("SELECT nextval('{}.seq')", quote_ident(&schema));
    let error = connection
        .read_after(READ_COMMANDS, next.as_str(), 1)
        .await
        .expect_err("a sequence cannot be advanced in a read-only transaction");
    assert_eq!(error.code(), Some("25006"));
    connection.reset().await.expect("a reset");
    common::drop_schema(&setup, &schema).await;
}

#[tokio::test]
async fn a_failing_command_means_that_the_statement_does_not_run() {
    let (Some(setup), Some(mut connection)) = (common::pool(), connect().await) else {
        return;
    };
    let schema = common::schema(&setup, "read_after_command").await;
    common::run(
        &setup,
        &format!("CREATE SEQUENCE {}.seq", quote_ident(&schema)),
    )
    .await;
    // A sequence advances even in a rolled back transaction, so a statement that ran would show.
    let next = format!("SELECT nextval('{}.seq')", quote_ident(&schema));
    let sequence = format!(
        "SELECT is_called::text AS v FROM {}.seq",
        quote_ident(&schema)
    );

    // A setting that does not exist: the command fails and the statement is skipped.
    let error = connection
        .read_after(
            &["BEGIN READ ONLY", "SET LOCAL no_such_setting = 1"],
            next.as_str(),
            1,
        )
        .await
        .expect_err("the setting does not exist");
    assert_eq!(error.code(), Some("42704"), "{error}");
    assert_eq!(connection.transaction(), TransactionStatus::Failed);
    connection.reset().await.expect("a reset");
    assert_eq!(value(&mut connection, &sequence).await, "false");

    // A command that fails first: the others and the statement are skipped.
    let error = connection
        .read_after(&["SELECT 1/0", "BEGIN READ ONLY"], next.as_str(), 1)
        .await
        .expect_err("the division fails");
    assert_eq!(error.code(), Some("22012"));
    connection.reset().await.expect("a reset");
    assert_eq!(value(&mut connection, &sequence).await, "false");

    // The same statement after valid commands is refused by the read-only transaction, which
    // shows that the commands did open it.
    let error = connection
        .read_after(READ_COMMANDS, next.as_str(), 1)
        .await
        .expect_err("the transaction is read-only");
    assert_eq!(error.code(), Some("25006"));
    connection.reset().await.expect("a reset");
    assert_eq!(value(&mut connection, &sequence).await, "false");
    common::drop_schema(&setup, &schema).await;
}

#[tokio::test]
async fn read_after_stops_at_the_statement_timeout_of_its_commands() {
    let Some(mut connection) = connect().await else {
        return;
    };
    let error = connection
        .read_after(READ_COMMANDS, "SELECT pg_sleep(5)", 1)
        .await
        .expect_err("the statement is stopped");
    assert_eq!(error.code(), Some("57014"));
    assert_eq!(connection.transaction(), TransactionStatus::Failed);
    connection.reset().await.expect("a reset");
    assert_eq!(connection.transaction(), TransactionStatus::Idle);
    assert_eq!(
        value(
            &mut connection,
            "SELECT current_setting('statement_timeout') AS v"
        )
        .await,
        "0"
    );
    assert_eq!(
        value(
            &mut connection,
            "SELECT current_setting('transaction_read_only') AS v"
        )
        .await,
        "off"
    );
}

#[tokio::test]
async fn read_after_refuses_a_hidden_commit_and_stays_in_its_transaction() {
    let Some(mut connection) = connect().await else {
        return;
    };
    let error = connection
        .read_after(READ_COMMANDS, "SELECT 1; COMMIT", 1)
        .await
        .expect_err("two commands are refused");
    assert_eq!(error.code(), Some("42601"));
    // The COMMIT did not run: the transaction is still there, and failed.
    assert_eq!(connection.transaction(), TransactionStatus::Failed);
    connection.reset().await.expect("a reset");
}

#[tokio::test]
async fn rows_can_be_read_one_by_one() {
    let Some(options) = common::options() else {
        return;
    };
    let (pool, tasks) = common::tracked_pool(options);
    let first = next_process(&pool).await;
    let mut rows = pool
        .get()
        .await
        .expect("a connection")
        .stream("SELECT n, repeat('x', 1000) AS filler FROM generate_series(1, 20000) n")
        .await
        .expect("a query");
    assert_eq!(rows.columns()[0].name, "n");
    let mut count = 0;
    while let Some(row) = rows.next().await.expect("a row") {
        count += 1;
        assert_eq!(row[0], text(&count.to_string()));
    }
    assert_eq!(count, 20000);
    assert!(rows.next().await.expect("the end").is_none());
    rows.release();
    common::settle(&tasks).await;
    assert_eq!(next_process(&pool).await, first);

    // An error after the first rows arrives as an error, and the connection goes on.
    let mut rows = pool
        .get()
        .await
        .expect("a connection")
        .stream("SELECT 1 / (3000 - n) FROM generate_series(1, 5000) n")
        .await
        .expect("a query");
    let mut count = 0;
    let error = loop {
        match rows.next().await {
            Ok(Some(_)) => count += 1,
            Ok(None) => panic!("the query must fail"),
            Err(error) => break error,
        }
    };
    assert_eq!((count, error.code()), (2999, Some("22012")));
    rows.release();
    common::settle(&tasks).await;
    assert_eq!(next_process(&pool).await, first);

    // So does an error before the first row, also inside a transaction.
    let mut connection = pool.get().await.expect("a connection");
    connection.batch("BEGIN READ ONLY").await.expect("a start");
    let error = connection
        .stream("SELECT nope")
        .await
        .expect_err("there is no such column");
    assert_eq!(error.code(), Some("42703"));
    common::settle(&tasks).await;
    assert_eq!(next_process(&pool).await, first);

    // Rows that nobody reads to the end stop the statement and close the connection.
    let mut rows = pool
        .get()
        .await
        .expect("a connection")
        .stream("SELECT generate_series(1, 100000000) AS n")
        .await
        .expect("a query");
    assert!(rows.next().await.expect("a row").is_some());
    rows.release();
    assert_ne!(next_process(&pool).await, first);
}

#[tokio::test]
async fn a_prepared_statement_runs_with_many_values() {
    let Some(mut connection) = connect().await else {
        return;
    };
    connection
        .execute("CREATE TEMP TABLE probe (n int PRIMARY KEY, at date, doc jsonb, tags text[])")
        .await
        .expect("a table");
    let mut insert = connection
        .prepare("INSERT INTO probe VALUES ($1, $2, $3, $4), ($5, $6, $7, $8)")
        .await
        .expect("a statement");
    assert_eq!(insert.columns(), []);
    let count = insert
        .execute([
            Some("1"),
            Some("2026-01-02"),
            Some("{\"a\": 1}"),
            Some("{x,\"y z\"}"),
            Some("2"),
            None,
            None,
            None,
        ])
        .await
        .expect("two rows");
    assert_eq!(count, 2);

    // A refused value is an error of that run only.
    let refused = [Some("3"), None, None, None, Some("four"), None, None, None];
    let error = insert.execute(refused).await.expect_err("not a number");
    assert_eq!(error.code(), Some("22P02"));
    let count = insert
        .execute([Some("3"), None, None, None, Some("4"), None, None, None])
        .await
        .expect("two more rows");
    assert_eq!(count, 2);
    let error = insert.execute([Some("5")]).await.expect_err("too few");
    assert_eq!(error.code(), Some("08P01"));

    let answer = connection
        .read("SELECT n, at::text, doc, tags FROM probe ORDER BY n", 10)
        .await
        .expect("a query");
    assert_eq!(answer.rows.len(), 4);
    assert_eq!(
        answer.rows[0],
        [
            text("1"),
            text("2026-01-02"),
            text("{\"a\": 1}"),
            text("{x,\"y z\"}")
        ]
    );
    assert_eq!(
        answer.rows[3],
        [text("4"), Cell::Null, Cell::Null, Cell::Null]
    );
}

#[tokio::test]
async fn preparing_a_statement_shows_its_columns_and_runs_nothing() {
    let Some(mut connection) = connect().await else {
        return;
    };
    connection
        .batch("CREATE TEMP SEQUENCE probe")
        .await
        .expect("a sequence");
    let prepared = connection
        .prepare("SELECT nextval('probe') AS n, true AS yes, $1::date AS at")
        .await
        .expect("a statement");
    let columns: Vec<(&str, u32)> = prepared
        .columns()
        .iter()
        .map(|column| (column.name.as_str(), column.type_oid))
        .collect();
    assert_eq!(columns, [("n", 20), ("yes", 16), ("at", 1082)]);
    let next = value(&mut connection, "SELECT nextval('probe')::text AS v").await;
    assert_eq!(next, "1");

    for (statement, code) in [("SELECT nope", "42703"), ("SELECT 1; SELECT 2", "42601")] {
        let error = connection.prepare(statement).await.expect_err(statement);
        assert_eq!(error.code(), Some(code), "{statement}");
    }
    connection.query("SELECT 1", &[]).await.expect("a query");
}

#[tokio::test]
async fn large_statements_and_values_pass() {
    let Some(mut connection) = connect().await else {
        return;
    };
    let large = "x".repeat(5_000_000);
    let answer = connection
        .run(&format!("SELECT length('{large}'), '{large}'"), 1)
        .await
        .expect("a large statement");
    assert_eq!(answer.rows, [vec![text("5000000"), text(&large)]]);
}

#[tokio::test]
async fn cancelling_stops_the_statement_and_keeps_the_connection() {
    let Some(mut connection) = connect().await else {
        return;
    };
    let token = connection.cancel_token();
    let started = Instant::now();
    let cancel = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        token.cancel().await.expect("the request is sent");
    };
    let (answer, ()) = tokio::join!(connection.run("SELECT pg_sleep(20)", 1), cancel);
    assert_eq!(answer.expect_err("cancelled").code(), Some("57014"));
    assert!(started.elapsed() < Duration::from_secs(10));
    // A request is handled before `cancel` returns, so it cannot stop a later statement.
    for _ in 0..50 {
        token.cancel().await.expect("the request is sent");
        connection.query("SELECT 1", &[]).await.expect("a query");
    }
}

#[tokio::test]
async fn a_request_to_stop_that_cannot_be_sent_is_an_error() {
    let Some(options) = common::options() else {
        return;
    };
    // The passage opens one stream, for the connection. The request to stop needs a second one,
    // which the passage refuses, as a tunnel does when its SSH session is gone.
    let passage = TcpPassage::limited(&options.host, options.port, 1);
    let mut connection = connect_with(ConnectOptions {
        tunnel: Some(Arc::new(passage)),
        ..options
    })
    .await
    .expect("the test database");
    let error = connection
        .cancel_token()
        .cancel()
        .await
        .expect_err("nobody listens");
    assert!(
        matches!(
            &error,
            PgError::Cancel {
                source: ConnectError::Io(_),
                ..
            }
        ),
        "{error:?}"
    );
    assert!(
        error
            .to_string()
            .starts_with("Could not stop the statement, so it may still be running. "),
        "{error}"
    );
    connection.query("SELECT 1", &[]).await.expect("a query");
    connection.close().await;
}

/// What a session can change and the next one must not see.
const SESSION_STATE: &str = "
    SELECT concat_ws(' ', current_user, session_user, current_setting('search_path'),
        current_setting('statement_timeout'), current_setting('application_name'),
        current_setting('default_transaction_read_only'), current_setting('TimeZone'),
        to_regclass('pg_temp.leftover'), (SELECT count(*) FROM pg_prepared_statements),
        (SELECT count(*) FROM pg_cursors WHERE name <> ''),
        (SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND pid = pg_backend_pid()),
        (SELECT count(*) FROM pg_listening_channels())) AS v";

#[tokio::test]
async fn a_reset_connection_is_as_good_as_new() {
    let Some(options) = common::options() else {
        return;
    };
    let read_only = ConnectOptions {
        read_only: true,
        ..options
    };
    let mut connection = connect_with(read_only).await.expect("a connection");
    let fresh = value(&mut connection, SESSION_STATE).await;
    assert!(fresh.contains(" powview on "), "{fresh}");
    let statements = [
        "SET default_transaction_read_only = off",
        "SET search_path = nowhere",
        "SET statement_timeout = '7s'",
        "SET application_name = 'other'",
        "SET TimeZone = 'Asia/Tokyo'",
        "SET ROLE pg_monitor",
        "CREATE TEMP TABLE leftover (id int)",
        "PREPARE leftover AS SELECT 1",
        "DECLARE leftover CURSOR WITH HOLD FOR SELECT 1",
        "SELECT pg_advisory_lock(4711)",
        "LISTEN leftover",
        "BEGIN",
        "SELECT 1/0",
    ];
    for statement in statements {
        let result = connection.run(statement, 1).await;
        // Only the division by zero is meant to fail. Every other setup statement must work, or
        // the reset would have nothing to undo.
        assert_eq!(
            result.is_err(),
            statement == "SELECT 1/0",
            "{statement}: {result:?}"
        );
    }
    assert_eq!(connection.transaction(), TransactionStatus::Failed);
    connection.reset().await.expect("a reset");
    assert_eq!(value(&mut connection, SESSION_STATE).await, fresh);
    assert_eq!(
        refusal(&mut connection, "CREATE TABLE nope (id int)").await,
        "25006"
    );
}

#[tokio::test]
async fn new_types_can_be_read_after_a_reset() {
    let Some(mut connection) = connect().await else {
        return;
    };
    for name in ["first_pair", "second_pair"] {
        connection
            .run(&format!("CREATE TYPE pg_temp.{name} AS (a int, b text)"), 0)
            .await
            .expect("a type");
        let answer = connection
            .run(&format!("SELECT (1, 'x')::pg_temp.{name}"), 1)
            .await
            .expect("a value of the new type");
        assert_eq!(answer.rows, [vec![text("(1,x)")]]);
        connection.reset().await.expect("a reset");
    }
}

#[tokio::test]
async fn a_pool_keeps_only_connections_that_are_as_it_handed_them_out() {
    let Some(options) = common::options() else {
        return;
    };
    let (pool, tasks) = common::tracked_pool(options);
    let process = next_process(&pool).await;
    assert_eq!(
        next_process(&pool).await,
        process,
        "the connection is used again"
    );

    let mut session = pool.get().await.expect("a connection");
    session
        .run("SET search_path = nowhere", 0)
        .await
        .expect("SET");
    session.release();
    common::settle(&tasks).await;
    assert_eq!(
        next_process(&pool).await,
        process,
        "a cleared session is used again"
    );

    let mut session = pool.get().await.expect("a connection");
    session.run("SELECT 1", 1).await.expect("a query");
    drop(session);
    let process = {
        assert_eq!(pool.size(), 0, "a session that was not cleared is closed");
        next_process(&pool).await
    };

    let mut open = pool.get().await.expect("a connection");
    open.batch("BEGIN").await.expect("a transaction");
    drop(open);
    assert_eq!(pool.size(), 0, "an open transaction is closed");
    let after = next_process(&pool).await;
    assert_ne!(after, process);
}

#[tokio::test]
async fn a_connection_starts_without_the_notices_of_its_last_user() {
    let Some(options) = common::options() else {
        return;
    };
    let (pool, tasks) = common::tracked_pool(options);
    let mut connection = pool.get().await.expect("a connection");
    connection
        .batch("DO $$ BEGIN RAISE NOTICE 'mine'; END $$")
        .await
        .expect("a notice");
    connection.release();
    common::settle(&tasks).await;
    assert_eq!(pool.size(), 1, "the connection is used again");
    let mut connection = pool.get().await.expect("a connection");
    assert_eq!(connection.take_notices(), Notices::default());
}

#[tokio::test]
async fn a_pool_replaces_a_connection_that_the_server_ended() {
    let Some(options) = common::options() else {
        return;
    };
    let pool = Pool::new(options.clone()).expect("the options are valid");
    let process = next_process(&pool).await;
    let mut other = connect_with(options).await.expect("a connection");
    other
        .query(
            "SELECT pg_terminate_backend($1, 5000)",
            &[(&process, Type::INT4)],
        )
        .await
        .expect("the session ends");
    assert_ne!(next_process(&pool).await, process);
    assert_eq!(pool.size(), 1);
}

#[tokio::test]
async fn an_abandoned_statement_stops_on_the_server() {
    let Some(options) = common::options() else {
        return;
    };
    let pool = Pool::new(options.clone()).expect("the options are valid");
    let mut session = pool.get().await.expect("a connection");
    let process = value(&mut session, "SELECT pg_backend_pid()::text AS v").await;
    let statement = session.run("SELECT pg_sleep(20)", 1);
    tokio::time::timeout(Duration::from_millis(200), statement)
        .await
        .expect_err("the statement is still running");
    drop(session);
    assert_eq!(pool.size(), 0);

    let mut other = connect_with(options).await.expect("a connection");
    let running = format!("SELECT count(*)::text AS v FROM pg_stat_activity WHERE pid = {process}");
    wait_until("the process of the dropped connection ends", async || {
        value(&mut other, &running).await == "0"
    })
    .await;
}

#[tokio::test]
async fn a_statement_that_transfers_a_file_ends_its_connection() {
    let Some(options) = common::options() else {
        return;
    };
    let pool = Pool::new(options).expect("the options are valid");
    for statement in ["COPY (SELECT 1) TO STDOUT", "COPY pg_class FROM STDIN"] {
        let process = next_process(&pool).await;
        let mut session = pool.get().await.expect("a connection");
        // The program refuses both directions before the server sees the statement, so the
        // refusal has no SQLSTATE.
        let error = session.run(statement, 1).await.expect_err(statement);
        assert!(
            matches!(error, PgError::CopyTransfer),
            "{statement}: {error}"
        );
        session.release();
        assert_ne!(next_process(&pool).await, process, "{statement}");
    }
    // Copying to a program on the server runs a shell there. The test database user must be a
    // superuser, or a member of pg_execute_server_program, for this to work.
    let mut session = pool.get().await.expect("a connection");
    let answer = session
        .run("COPY (SELECT 1) TO PROGRAM 'cat > /dev/null'", 1)
        .await;
    assert_eq!(answer.expect("a copy").count(), Some(1));
}

#[tokio::test]
async fn a_closed_pool_hands_out_nothing() {
    let Some(options) = common::options() else {
        return;
    };
    let pool = Pool::new(options).expect("the options are valid");
    let in_use = pool.get().await.expect("a connection");
    next_process(&pool).await;
    pool.close().await;
    let error = pool.get().await.expect_err("the pool is closed");
    assert!(matches!(error, PgError::PoolClosed), "{error}");
    drop(in_use);
    assert_eq!(pool.size(), 0);
}

#[tokio::test]
async fn more_requests_than_connections_wait_for_their_turn() {
    let Some(options) = common::options() else {
        return;
    };
    let pool = Pool::new(options).expect("the options are valid");
    let requests = (0..40).map(|number: i32| {
        let pool = pool.clone();
        tokio::spawn(async move {
            let mut connection = pool.get().await.expect("a connection");
            let rows = connection
                .query(
                    "SELECT $1 + 0 * length(pg_sleep(0.01)::text) AS n",
                    &[(&number, Type::INT4)],
                )
                .await
                .expect("a query");
            assert_eq!(rows[0].get::<i32>("n").expect("a number"), number);
        })
    });
    for request in requests.collect::<Vec<_>>() {
        request.await.expect("the request succeeds");
    }
    assert!(pool.size() <= powview_core::postgres::MAX_CONNECTIONS);
}

#[tokio::test]
async fn a_refused_sign_in_says_what_the_server_said() {
    let Some(options) = common::options() else {
        return;
    };
    let missing = ConnectOptions {
        database: "powview_no_such_database".to_owned(),
        ..options.clone()
    };
    let wrong = ConnectOptions {
        password: Some("wrong".to_owned()),
        ..options
    };
    for (options, code) in [(missing, "3D000"), (wrong, "28P01")] {
        let pool = Pool::new(options).expect("the options are valid");
        let error = pool.get().await.expect_err("the server refuses");
        assert_eq!(error.code(), Some(code), "{error}");
        assert_eq!(pool.size(), 0);
    }
}

#[tokio::test]
async fn closing_the_registry_waits_until_the_server_got_the_cancel_of_an_abandoned_statement() {
    let folder = common::folder::Folder::new("close-abandoned");
    let settings = folder.settings();
    let Some(saved) = common::connection(&settings) else {
        return;
    };
    assert!(
        matches!(saved.ssl, SslMode::Disable),
        "the proxy reads the cancel requests, so the test database needs no TLS"
    );
    let proxy = common::proxy::Proxy::start(&saved.host, saved.port).await;
    let saved = ConnectionConfig {
        host: "127.0.0.1".to_owned(),
        port: proxy.port(),
        ..saved
    };
    let registry = folder.registry();
    let pool = registry
        .pool_for_connection(&saved, None)
        .await
        .expect("a pool")
        .pool()
        .clone();

    let mut session = pool.get().await.expect("a connection");
    let process = value(&mut session, "SELECT pg_backend_pid()::text AS v").await;
    let statement = session.run("SELECT pg_sleep(60)", 1);
    tokio::time::timeout(Duration::from_millis(200), statement)
        .await
        .expect_err("the statement is still running");
    // The dropped connection asks the server to stop the statement in a task of the registry.
    drop(session);
    registry.close().await;
    // The close waits for that task, and the task ends when the request has been sent. The proxy
    // counts the request when it arrives, so the request has reached the proxy when the close
    // returns. The statement itself may still be on its way to its end, which is why the state is
    // checked below.
    assert_eq!(
        proxy.cancels(),
        1,
        "the cancel request reached the proxy before the close returned"
    );

    let mut other = connect().await.expect("a connection");
    let running = format!(
        "SELECT count(*)::text AS v FROM pg_stat_activity WHERE pid = {process} AND state = 'active'"
    );
    wait_until("the cancelled statement ends", async || {
        value(&mut other, &running).await == "0"
    })
    .await;
}
