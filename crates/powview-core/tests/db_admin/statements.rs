//! Statement runs: a script keeps the statements before its first error, and a transaction keeps
//! none of them.

use postgres_types::Type;

use powview_core::admin::statements::{run_statements, run_transaction};
use powview_core::postgres::Connection;
use powview_core::query::literal::quote_ident;

use super::assert_ok;
use crate::common;

/// Whether a relation exists in a schema.
async fn relation_exists(connection: &mut Connection, schema: &str, relation: &str) -> bool {
    connection
        .query_one(
            r#"SELECT EXISTS (
                 SELECT 1
                   FROM pg_class c
                   JOIN pg_namespace n ON n.oid = c.relnamespace
                  WHERE n.nspname = $1 AND c.relname = $2) AS found"#,
            &[(&schema, Type::TEXT), (&relation, Type::TEXT)],
        )
        .await
        .expect("pg_class is readable")
        .get("found")
        .expect("the flag is a boolean")
}

#[tokio::test]
async fn run_statements_stops_at_the_first_error_and_keeps_earlier_commits() {
    let Some(mut connection) = common::connect().await else {
        return;
    };
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "stmt").await;
    common::with_cleanup(
        async {
            let table = format!("{}.{}", quote_ident(&schema), quote_ident("t"));
            let statements = vec![
                format!("CREATE TABLE {table} (id int)"),
                format!("INSERT INTO {table} VALUES (1)"),
                format!("INSERT INTO {table} VALUES ('not an integer')"),
                format!("INSERT INTO {table} VALUES (2)"),
            ];
            let result = run_statements(&mut connection, statements.clone()).await;
            assert!(!result.ok, "{result:?}");
            assert_eq!(result.ran, 2);
            assert_eq!(result.statements, statements);
            assert_eq!(result.failed_statement, Some(statements[2].clone()));
            assert_eq!(
                result
                    .error
                    .as_ref()
                    .and_then(|error| error.code.as_deref()),
                Some("22P02")
            );
            // The first insert is kept, and the statement after the error never ran.
            assert_eq!(common::count(&pool, &schema, "t").await, 1);

            let second = format!("{}.{}", quote_ident(&schema), quote_ident("t2"));
            let succeeding = vec![
                format!("CREATE TABLE {second} (id int)"),
                format!("INSERT INTO {second} VALUES (1)"),
            ];
            let result = run_statements(&mut connection, succeeding).await;
            assert_ok(&result);
            assert_eq!(result.ran, 2);
        },
        async {
            common::drop_schema(&pool, &schema).await;
        },
    )
    .await;
}

#[tokio::test]
async fn run_transaction_rolls_back_everything_or_commits_everything() {
    let Some(mut connection) = common::connect().await else {
        return;
    };
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "txn").await;
    common::with_cleanup(
        async {
            let table = format!("{}.{}", quote_ident(&schema), quote_ident("t"));
            let failing = vec![
                format!("CREATE TABLE {table} (id int)"),
                format!("INSERT INTO {table} VALUES (1)"),
                format!("INSERT INTO {table} VALUES ('not an integer')"),
            ];
            let result = run_transaction(&mut connection, failing.clone()).await;
            assert!(!result.ok, "{result:?}");
            assert_eq!(result.ran, 0);
            assert_eq!(result.failed_statement, Some(failing[2].clone()));
            assert_eq!(
                result
                    .error
                    .as_ref()
                    .and_then(|error| error.code.as_deref()),
                Some("22P02")
            );
            assert!(!relation_exists(&mut connection, &schema, "t").await);

            let succeeding = vec![
                format!("CREATE TABLE {table} (id int)"),
                format!("INSERT INTO {table} VALUES (1)"),
                format!("INSERT INTO {table} VALUES (2)"),
            ];
            let result = run_transaction(&mut connection, succeeding).await;
            assert_ok(&result);
            assert_eq!(result.ran, 3);
            assert_eq!(common::count(&pool, &schema, "t").await, 2);
        },
        async {
            common::drop_schema(&pool, &schema).await;
        },
    )
    .await;
}
