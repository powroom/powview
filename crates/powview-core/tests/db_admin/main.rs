//! Integration tests for database administration: ALTER, CREATE and DROP.
//!
//! They need a PostgreSQL superuser. Set `POWVIEW_TEST_DATABASE_URL` (see `docs/development.md`).
//! Without the variable every test returns early. Object names carry the process id and a counter,
//! and every created database and schema is dropped, also when a test fails.

#[path = "../common/mod.rs"]
mod common;

mod alter;
mod create;
mod drop_sessions;
mod previews;
mod statements;

use postgres_types::Type;

use powview_core::admin::databases::DatabaseCreateDraft;
use powview_core::admin::statements::AdminResult;
use powview_core::postgres::Connection;

/// A result without a failed statement and without an error.
fn assert_ok(result: &AdminResult) {
    assert!(result.ok, "{result:?}");
    assert_eq!(result.failed_statement, None);
    assert_eq!(result.error, None);
}

/// The attributes of a database that the dialog shows.
struct DatabaseRow {
    connection_limit: Option<i32>,
    allow_connections: bool,
    comment: Option<String>,
}

/// The attributes of a database, or `None` when it does not exist.
async fn database_row(connection: &mut Connection, database: &str) -> Option<DatabaseRow> {
    let rows = connection
        .query(
            r#"SELECT CASE WHEN datconnlimit = -1 THEN NULL ELSE datconnlimit END AS connection_limit,
                      datallowconn AS allow_connections,
                      shobj_description(oid, 'pg_database') AS comment
                 FROM pg_database
                WHERE datname = $1"#,
            &[(&database, Type::TEXT)],
        )
        .await
        .expect("pg_database is readable");
    rows.first().map(|row| DatabaseRow {
        connection_limit: row.get("connection_limit").expect("an integer or null"),
        allow_connections: row.get("allow_connections").expect("a boolean"),
        comment: row.get("comment").expect("text or null"),
    })
}

/// The settings that a database has for every user, as `name=value` text.
async fn database_settings(connection: &mut Connection, database: &str) -> Vec<String> {
    let rows = connection
        .query(
            r#"SELECT s.setconfig AS settings
                 FROM pg_db_role_setting s
                 JOIN pg_database d ON d.oid = s.setdatabase
                WHERE d.datname = $1 AND s.setrole = 0"#,
            &[(&database, Type::TEXT)],
        )
        .await
        .expect("pg_db_role_setting is readable");
    let settings: Option<Vec<String>> = match rows.first() {
        Some(row) => row.get("settings").expect("text[] or null"),
        None => None,
    };
    settings.unwrap_or_default()
}

/// A draft with the defaults of the create dialog, named `name`.
fn create_draft(name: &str) -> DatabaseCreateDraft {
    DatabaseCreateDraft {
        name: name.to_owned(),
        owner: Some("demo".to_owned()),
        template: None,
        encoding: None,
        locale_provider: None,
        locale: None,
        lc_collate: None,
        lc_ctype: None,
        icu_locale: None,
        icu_rules: None,
        builtin_locale: None,
        collation_version: None,
        tablespace: None,
        strategy: None,
        allow_connections: true,
        connection_limit: None,
        is_template: false,
        oid: None,
        comment: None,
        settings: Vec::new(),
    }
}
