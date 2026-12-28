//! Functions, procedures, aggregates and types: what the schema lists and how each one is defined.

use powview_core::admin::introspect::{
    FunctionKind, TypeKind, function_definition, list_schema_objects,
};
use powview_core::query::literal::quote_ident;

use super::{run_statements, type_definition_named};
use crate::common;

fn functions_script(schema: &str) -> String {
    format!(
        r#"
CREATE SCHEMA {schema};
COMMENT ON SCHEMA {schema} IS 'powview test schema';
CREATE TYPE {schema}.status AS ENUM ('new', 'done');
CREATE DOMAIN {schema}.positive AS integer CHECK (VALUE > 0);
CREATE TYPE {schema}.pair AS (a integer, b text);
CREATE TYPE {schema}.span AS RANGE (SUBTYPE = int4);
CREATE FUNCTION {schema}.add_one(i integer) RETURNS integer LANGUAGE sql AS $$ SELECT i + 1 $$;
CREATE PROCEDURE {schema}.noop() LANGUAGE plpgsql AS $$ BEGIN END $$;
CREATE AGGREGATE {schema}.my_sum(integer) (SFUNC = int4pl, STYPE = integer);
"#
    )
}

#[tokio::test]
async fn functions_and_types_are_listed_and_defined() {
    let Some(mut connection) = common::transaction().await else {
        return;
    };
    let schema = common::unique_name("functions");
    let quoted = quote_ident(&schema);
    run_statements(&mut connection, &functions_script(&schema)).await;

    let objects = list_schema_objects(&mut connection, &schema)
        .await
        .expect("schema objects");
    let add_one = objects
        .functions
        .iter()
        .find(|function| function.name == "add_one")
        .expect("add_one function");
    assert_eq!(add_one.kind, FunctionKind::Function);
    assert_eq!(add_one.language, "sql");
    assert_eq!(add_one.args, "i integer");
    assert_eq!(add_one.result.as_deref(), Some("integer"));
    let noop = objects
        .functions
        .iter()
        .find(|function| function.name == "noop")
        .expect("noop procedure");
    assert_eq!(noop.kind, FunctionKind::Procedure);
    let aggregate = objects
        .functions
        .iter()
        .find(|function| function.name == "my_sum")
        .expect("my_sum aggregate");
    assert_eq!(aggregate.kind, FunctionKind::Aggregate);

    let status_type = objects
        .types
        .iter()
        .find(|entry| entry.name == "status")
        .expect("status type");
    assert_eq!(status_type.kind, TypeKind::Enum);
    assert_eq!(
        status_type.labels.as_deref(),
        Some(["new".to_owned(), "done".to_owned()].as_slice())
    );
    assert_eq!(
        objects
            .types
            .iter()
            .find(|entry| entry.name == "positive")
            .expect("positive domain")
            .kind,
        TypeKind::Domain
    );
    assert_eq!(
        objects
            .types
            .iter()
            .find(|entry| entry.name == "pair")
            .expect("pair composite")
            .kind,
        TypeKind::Composite
    );
    assert_eq!(
        objects
            .types
            .iter()
            .find(|entry| entry.name == "span")
            .expect("span range")
            .kind,
        TypeKind::Range
    );

    let add_one_ddl = function_definition(&mut connection, add_one.oid)
        .await
        .expect("function definition");
    assert!(
        add_one_ddl.starts_with("CREATE OR REPLACE FUNCTION "),
        "{add_one_ddl}"
    );
    assert!(add_one_ddl.contains("add_one"), "{add_one_ddl}");
    assert!(add_one_ddl.ends_with(";\n"), "{add_one_ddl}");

    let aggregate_ddl = function_definition(&mut connection, aggregate.oid)
        .await
        .expect("aggregate definition");
    assert!(
        aggregate_ddl.starts_with(&format!("-- Aggregate {schema}.my_sum(")),
        "{aggregate_ddl}"
    );
    assert!(
        aggregate_ddl.contains("Definition is not available via pg_get_functiondef."),
        "{aggregate_ddl}"
    );

    assert_eq!(
        type_definition_named(&mut connection, &schema, "status").await,
        format!("CREATE TYPE {quoted}.\"status\" AS ENUM (\n  'new',\n  'done'\n);\n")
    );
    let domain_ddl = type_definition_named(&mut connection, &schema, "positive").await;
    assert!(
        domain_ddl.starts_with(&format!("CREATE DOMAIN {quoted}.\"positive\" AS integer\n")),
        "{domain_ddl}"
    );
    assert!(domain_ddl.contains("CHECK"), "{domain_ddl}");
    assert_eq!(
        type_definition_named(&mut connection, &schema, "pair").await,
        format!("CREATE TYPE {quoted}.\"pair\" AS (\n  a integer,\n  b text\n);\n")
    );
    assert_eq!(
        type_definition_named(&mut connection, &schema, "span").await,
        format!("CREATE TYPE {quoted}.\"span\" AS RANGE (SUBTYPE = integer);\n")
    );
}
