//! Integration tests for the catalog reads of `admin::introspect`, the schema diagram and the
//! definitions they produce.
//!
//! Set `POWVIEW_TEST_DATABASE_URL` to a superuser connection (see `docs/development.md`). Most tests
//! run in a transaction that is rolled back when the connection closes, so the schemas and objects
//! they create are never committed. The tests that read the database overview run in a database of
//! their own, see `server.rs`. Without the variable every test skips.

#[path = "../common/mod.rs"]
mod common;

mod definitions;
mod diagram;
mod functions;
mod relations;
mod server;

use powview_core::admin::introspect::{list_schema_objects, type_definition};
use powview_core::postgres::Connection;
use powview_core::query::sql::split_statements;

/// Runs a script of several statements, one after the other.
async fn run_statements(connection: &mut Connection, script: &str) {
    for statement in split_statements(script) {
        connection
            .execute(statement.text)
            .await
            .unwrap_or_else(|error| panic!("{error}\n{}", statement.text));
    }
}

/// The definition of a type, found by its name in a schema.
async fn type_definition_named(connection: &mut Connection, schema: &str, name: &str) -> String {
    let objects = list_schema_objects(connection, schema)
        .await
        .expect("schema objects");
    let entry = objects
        .types
        .iter()
        .find(|entry| entry.name == name)
        .unwrap_or_else(|| panic!("type {name} is listed"));
    type_definition(connection, entry.oid)
        .await
        .expect("type definition")
}
