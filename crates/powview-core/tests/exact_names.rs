//! Integration tests for names that are used exactly as they are sent.
//!
//! PostgreSQL keeps a space in a name, so `" s "` and `"s"` are two schemas. These tests create
//! objects whose names differ only by spaces, and check that each change and each read reaches the
//! object with the exact name and not its neighbour.
//!
//! They need a PostgreSQL superuser. Set `POWVIEW_TEST_DATABASE_URL` (see `docs/development.md`).
//! Without the variable every test returns early. Object names carry the process id and a counter,
//! and every object is dropped at the end, also when a test fails.

mod common;

use postgres_types::Type;

use powview_core::admin::databases::{DatabaseDraft, alter_database, drop_database};
use powview_core::admin::roles::{DropRoleOptions, RoleDraft, alter_role, drop_role};
use powview_core::admin::statements::Run;
use powview_core::postgres::{Cell, Connection};
use powview_core::query::data::{CountRequest, RowsRequest, count_rows, fetch_rows};
use powview_core::query::literal::quote_ident;
use powview_core::query::lookup::lookup_references;
use powview_core::query::view::{RowFilter, TableView};

/// The comment of a database, looked up by its exact name.
async fn database_comment(connection: &mut Connection, database: &str) -> Option<String> {
    let rows = connection
        .query(
            "SELECT shobj_description(oid, 'pg_database') AS comment FROM pg_database WHERE datname = $1",
            &[(&database, Type::TEXT)],
        )
        .await
        .expect("pg_database is readable");
    let row = rows.first().expect("the database exists");
    row.get("comment").expect("text or null")
}

/// The connection limit of a role, looked up by its exact name.
async fn role_connection_limit(connection: &mut Connection, role: &str) -> i32 {
    connection
        .query_one(
            "SELECT rolconnlimit AS limit FROM pg_roles WHERE rolname = $1",
            &[(&role, Type::TEXT)],
        )
        .await
        .expect("pg_roles is readable")
        .get("limit")
        .expect("an integer")
}

/// A draft that keeps a role as it is, except for its connection limit.
fn role_draft(name: &str, connection_limit: Option<i32>) -> RoleDraft {
    RoleDraft {
        name: name.to_owned(),
        can_login: false,
        password: None,
        superuser: false,
        create_db: false,
        create_role: false,
        inherit: true,
        replication: false,
        bypass_rls: false,
        connection_limit,
        valid_until: None,
        member_of: Vec::new(),
        comment: None,
        settings: Vec::new(),
    }
}

/// The text of one column of each row, sorted.
fn column_text(rows: &[Vec<Cell>], column: usize) -> Vec<String> {
    let mut values: Vec<String> = rows
        .iter()
        .map(|row| match &row[column] {
            Cell::Text(text) => text.clone(),
            _ => panic!("a text value is expected"),
        })
        .collect();
    values.sort();
    values
}

#[tokio::test]
async fn a_database_with_a_trailing_space_is_its_own_database() {
    let folder = common::folder::Folder::new("exact-database");
    let Some(conn) = common::connection(&folder.settings()) else {
        return;
    };
    let registry = folder.registry();
    let mut checker = registry
        .session(&conn, None)
        .await
        .expect("a session on the test server");

    let plain = common::unique_name("shop");
    let spaced = format!("{plain} ");
    for database in [&plain, &spaced] {
        common::execute(
            &mut checker,
            &format!(
                "CREATE DATABASE {} TEMPLATE template0",
                quote_ident(database)
            ),
        )
        .await;
    }

    common::with_cleanup(
        async {
            // A comment change on the spaced name reaches only that database.
            let draft = DatabaseDraft {
                name: spaced.clone(),
                owner: conn.user.clone(),
                comment: Some("only the spaced one".to_owned()),
                connection_limit: None,
                allow_connections: true,
                settings: None,
            };
            let result = alter_database(&registry, &conn, &spaced, &draft, Run::Execute)
                .await
                .expect("the comment is changed");
            assert!(result.ok, "{:?}", result.statements);
            assert_eq!(
                database_comment(&mut checker, &spaced).await.as_deref(),
                Some("only the spaced one")
            );
            assert_eq!(database_comment(&mut checker, &plain).await, None);
            assert!(common::database_exists(&mut checker, &spaced).await);

            // Dropping the spaced name drops that database and leaves its neighbour.
            let result = drop_database(&registry, &conn, &spaced, false, Run::Execute)
                .await
                .expect("the spaced database is dropped");
            assert!(result.ok, "{:?}", result.statements);
            assert!(!common::database_exists(&mut checker, &spaced).await);
            assert!(common::database_exists(&mut checker, &plain).await);
        },
        async {
            common::drop_database(&spaced).await;
            common::drop_database(&plain).await;
        },
    )
    .await;
}

#[tokio::test]
async fn a_role_with_a_trailing_space_is_its_own_role() {
    let folder = common::folder::Folder::new("exact-role");
    let Some(conn) = common::connection(&folder.settings()) else {
        return;
    };
    let registry = folder.registry();
    let mut checker = registry
        .session(&conn, None)
        .await
        .expect("a session on the test server");

    let plain = common::unique_name("app");
    let spaced = format!("{plain} ");
    for role in [&plain, &spaced] {
        common::execute(
            &mut checker,
            &format!("CREATE ROLE {} NOLOGIN", quote_ident(role)),
        )
        .await;
    }

    common::with_cleanup(
        async {
            // A change to the spaced role changes only that role.
            let result = alter_role(
                &registry,
                &conn,
                &spaced,
                &role_draft(&spaced, Some(7)),
                Run::Execute,
            )
            .await
            .expect("the role is changed");
            assert!(result.ok, "{:?}", result.statements);
            assert_eq!(role_connection_limit(&mut checker, &spaced).await, 7);
            assert_eq!(role_connection_limit(&mut checker, &plain).await, -1);

            // Dropping the spaced role leaves the plain one in place.
            let options = DropRoleOptions {
                reassign_to: None,
                drop_owned: false,
            };
            let result = drop_role(&registry, &conn, &spaced, &options, Run::Execute)
                .await
                .expect("the spaced role is dropped");
            assert!(result.ok, "{:?}", result.statements);
            assert!(!common::role_exists(&mut checker, &spaced).await);
            assert!(common::role_exists(&mut checker, &plain).await);
        },
        async {
            common::drop_role(&spaced).await;
            common::drop_role(&plain).await;
        },
    )
    .await;
}

#[tokio::test]
async fn reads_reach_the_schema_and_table_with_the_exact_names() {
    let folder = common::folder::Folder::new("exact-relations");
    let Some(conn) = common::connection(&folder.settings()) else {
        return;
    };
    let registry = folder.registry();
    let mut checker = registry
        .session(&conn, None)
        .await
        .expect("a session on the test server");

    let plain = common::unique_name("s");
    let spaced_schema = format!(" {plain} ");
    let spaced_table = " t".to_owned();
    for schema in [&plain, &spaced_schema] {
        common::execute(
            &mut checker,
            &format!("CREATE SCHEMA {}", quote_ident(schema)),
        )
        .await;
    }

    // The plain schema has one row in its "t". The spaced schema has two rows in its "t", and
    // three rows in " t", whose column has a trailing space. Each count tells the objects apart.
    let qualified =
        |schema: &str, table: &str| format!("{}.{}", quote_ident(schema), quote_ident(table));
    common::execute(
        &mut checker,
        &format!(
            "CREATE TABLE {} (id int PRIMARY KEY, v text)",
            qualified(&plain, "t")
        ),
    )
    .await;
    common::execute(
        &mut checker,
        &format!(
            "INSERT INTO {} VALUES (1, 'plain schema')",
            qualified(&plain, "t")
        ),
    )
    .await;
    common::execute(
        &mut checker,
        &format!(
            "CREATE TABLE {} (id int PRIMARY KEY, v text)",
            qualified(&spaced_schema, "t")
        ),
    )
    .await;
    common::execute(
        &mut checker,
        &format!(
            "INSERT INTO {} VALUES (1, 'spaced schema'), (2, 'spaced schema, row two')",
            qualified(&spaced_schema, "t")
        ),
    )
    .await;
    common::execute(
        &mut checker,
        &format!(
            "CREATE TABLE {} (id int PRIMARY KEY, {} text)",
            qualified(&spaced_schema, &spaced_table),
            quote_ident("v "),
        ),
    )
    .await;
    common::execute(
        &mut checker,
        &format!(
            "INSERT INTO {} VALUES (2, 'spaced table'), (3, 'spaced table, row two'), (4, 'spaced table, row three')",
            qualified(&spaced_schema, &spaced_table),
        ),
    )
    .await;

    common::with_cleanup(
        async {
            let pool = registry
                .pool_for_connection(&conn, None)
                .await
                .expect("a pool on the test server");

            // The plain schema reads its own table.
            let rows = fetch_rows(
                pool.pool(),
                &RowsRequest {
                    schema: plain.clone(),
                    table: "t".to_owned(),
                    page: 1,
                    page_size: 10,
                    view: TableView::default(),
                },
            )
            .await
            .expect("the plain schema's t is read");
            assert_eq!(column_text(&rows.rows, 1), ["plain schema"]);

            // Each read of the spaced schema reaches its own "t", with its own values.
            let rows = fetch_rows(
                pool.pool(),
                &RowsRequest {
                    schema: spaced_schema.clone(),
                    table: "t".to_owned(),
                    page: 1,
                    page_size: 10,
                    view: TableView::default(),
                },
            )
            .await
            .expect("the spaced schema's t is read");
            assert_eq!(
                column_text(&rows.rows, 1),
                ["spaced schema", "spaced schema, row two"]
            );

            // The table with a space is read, and its column keeps the trailing space.
            let rows = fetch_rows(
                pool.pool(),
                &RowsRequest {
                    schema: spaced_schema.clone(),
                    table: spaced_table.clone(),
                    page: 1,
                    page_size: 10,
                    view: TableView::default(),
                },
            )
            .await
            .expect("the table with a space is read");
            assert_eq!(
                column_text(&rows.rows, 1),
                [
                    "spaced table",
                    "spaced table, row three",
                    "spaced table, row two"
                ]
            );
            assert!(rows.fields.iter().any(|field| field.name == "v "));

            // Counts follow the same names.
            for (schema, table, wanted) in [
                (plain.as_str(), "t", 1),
                (spaced_schema.as_str(), "t", 2),
                (spaced_schema.as_str(), spaced_table.as_str(), 3),
            ] {
                let count = count_rows(
                    pool.pool(),
                    &CountRequest {
                        schema: schema.to_owned(),
                        table: table.to_owned(),
                        rows: RowFilter::default(),
                    },
                )
                .await
                .expect("the rows are counted");
                assert_eq!(count.count, Some(wanted), "{schema:?}.{table:?}");
            }

            // Reference lookups follow the same names: the spaced table has the ids 2, 3 and 4.
            let mut lookup = registry
                .session(&conn, None)
                .await
                .expect("a session on the test server");
            let found = lookup_references(&mut lookup, &spaced_schema, &spaced_table, "id", "", 10)
                .await
                .expect("the lookup runs");
            let mut ids: Vec<String> = found.items.iter().map(|item| item.value.clone()).collect();
            ids.sort();
            assert_eq!(ids, ["2", "3", "4"]);
        },
        async {
            let pool = common::pool().expect("the test database is configured");
            common::drop_schema(&pool, &spaced_schema).await;
            common::drop_schema(&pool, &plain).await;
        },
    )
    .await;
}
