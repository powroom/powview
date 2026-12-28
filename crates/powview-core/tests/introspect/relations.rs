//! Schemas, relations, their columns, constraints and indexes, the completion lists and the types of
//! columns.

use powview_core::admin::error::AdminError;
use powview_core::admin::introspect::{
    ConstraintKind, RelationKind, RowIdentity, completion_schema, list_relations,
    list_schema_objects, list_schemas, relation_ddl, relation_details,
};
use powview_core::query::pg_types::ValueKind;

use super::run_statements;
use crate::common;

fn relations_script(schema: &str) -> String {
    format!(
        r#"
CREATE SCHEMA {schema};
COMMENT ON SCHEMA {schema} IS 'powview test schema';
CREATE TABLE {schema}.items (id integer PRIMARY KEY, name text);
COMMENT ON TABLE {schema}.items IS 'items comment';
CREATE SEQUENCE {schema}.item_seq;
CREATE TABLE {schema}.measurements (id integer, at date) PARTITION BY RANGE (at);
CREATE TABLE {schema}.measurements_2026 PARTITION OF {schema}.measurements
  FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');
CREATE TABLE {schema}.logs (id integer, note text);
CREATE VIEW {schema}.items_view AS SELECT id, name FROM {schema}.items;
CREATE MATERIALIZED VIEW {schema}.items_mat AS
  SELECT count(*) AS n FROM {schema}.items;
"#
    )
}

#[tokio::test]
async fn schemas_relations_and_partitions_are_listed() {
    let Some(mut connection) = common::transaction().await else {
        return;
    };
    let schema = common::unique_name("relations");
    run_statements(&mut connection, &relations_script(&schema)).await;

    let schemas = list_schemas(&mut connection).await.expect("schemas");
    assert_eq!(schemas[0].name, "public");
    assert!(
        schemas
            .iter()
            .any(|entry| entry.name == "pg_catalog" && entry.is_system)
    );
    let info = schemas
        .iter()
        .find(|entry| entry.name == schema)
        .expect("schema is listed");
    assert_eq!(info.owner, "demo");
    assert_eq!(info.comment.as_deref(), Some("powview test schema"));
    assert!(!info.is_system);
    // The partition counts with its parent: items, measurements, measurements_2026, logs,
    // items_view and items_mat.
    assert_eq!(info.relation_count, 6);

    let objects = list_schema_objects(&mut connection, &schema)
        .await
        .expect("schema objects");
    let items = objects
        .relations
        .iter()
        .find(|relation| relation.name == "items")
        .expect("items relation");
    assert_eq!(items.kind, RelationKind::Table);
    assert!(!items.is_partition);
    assert_eq!(items.partition_of, None);
    assert_eq!(items.comment.as_deref(), Some("items comment"));
    let measurements = objects
        .relations
        .iter()
        .find(|relation| relation.name == "measurements")
        .expect("measurements relation");
    assert_eq!(measurements.kind, RelationKind::PartitionedTable);
    let partition = objects
        .relations
        .iter()
        .find(|relation| relation.name == "measurements_2026")
        .expect("partition relation");
    assert!(partition.is_partition);
    assert_eq!(partition.partition_of.as_deref(), Some("measurements"));
    let view = objects
        .relations
        .iter()
        .find(|relation| relation.name == "items_view")
        .expect("view relation");
    assert_eq!(view.kind, RelationKind::View);
    let matview = objects
        .relations
        .iter()
        .find(|relation| relation.name == "items_mat")
        .expect("matview relation");
    assert_eq!(matview.kind, RelationKind::MaterializedView);
    assert!(
        !objects
            .relations
            .iter()
            .any(|relation| relation.name == "item_seq"),
        "a sequence is not a relation of the sidebar"
    );
    assert!(
        objects
            .sequences
            .iter()
            .any(|sequence| sequence.name == "item_seq")
    );

    let all = list_relations(&mut connection, None)
        .await
        .expect("all relations");
    assert!(
        all.iter()
            .any(|relation| relation.schema == schema && relation.name == "items")
    );
    let partition_in_all = all
        .iter()
        .find(|relation| relation.schema == schema && relation.name == "measurements_2026")
        .expect("the partition is listed with the relations");
    assert!(partition_in_all.is_partition);
    assert_eq!(
        partition_in_all.partition_of.as_deref(),
        Some("measurements")
    );

    // With a schema, only that schema's relations are listed.
    let only = list_relations(&mut connection, Some(schema.as_str()))
        .await
        .expect("relations of one schema");
    assert_eq!(only.len(), 6, "{only:?}");
    assert!(only.iter().all(|relation| relation.schema == schema));
    let none = list_relations(&mut connection, Some("powview_introspect_missing"))
        .await
        .expect("relations of a missing schema");
    assert!(none.is_empty());
}

fn columns_script(schema: &str) -> String {
    format!(
        r#"
CREATE SCHEMA {schema};
CREATE TYPE {schema}.status AS ENUM ('new', 'done');
CREATE DOMAIN {schema}.positive AS integer CHECK (VALUE > 0);
CREATE TYPE {schema}.pair AS (a integer, b text);
CREATE TYPE {schema}.span AS RANGE (SUBTYPE = int4);
CREATE TABLE {schema}.items (
  id serial PRIMARY KEY,
  name text NOT NULL UNIQUE,
  status {schema}.status NOT NULL DEFAULT 'new',
  price numeric(12,2),
  qty {schema}.positive,
  tags text[],
  pair {schema}.pair,
  span {schema}.span,
  parent_id integer REFERENCES {schema}.items(id)
);
COMMENT ON TABLE {schema}.items IS 'items comment';
COMMENT ON COLUMN {schema}.items.name IS 'item name';
CREATE INDEX items_price_idx ON {schema}.items (price);
CREATE INDEX items_lower_name_idx ON {schema}.items (lower(name));
CREATE FUNCTION {schema}.touch() RETURNS trigger LANGUAGE plpgsql AS
  $$ BEGIN NEW.name := NEW.name; RETURN NEW; END $$;
CREATE TRIGGER items_touch BEFORE UPDATE ON {schema}.items
  FOR EACH ROW EXECUTE FUNCTION {schema}.touch();
CREATE TABLE {schema}.logs (id integer, note text);
INSERT INTO {schema}.items(name) VALUES ('one'),('two');
ANALYZE {schema}.items;
"#
    )
}

#[tokio::test]
async fn columns_constraints_and_indexes_are_read() {
    let Some(mut connection) = common::transaction().await else {
        return;
    };
    let schema = common::unique_name("columns");
    run_statements(&mut connection, &columns_script(&schema)).await;

    let details = relation_details(&mut connection, &schema, "items")
        .await
        .expect("items details");
    assert_eq!(details.kind, RelationKind::Table);
    assert_eq!(details.owner, "demo");
    assert_eq!(details.comment.as_deref(), Some("items comment"));
    assert_eq!(details.row_identity, RowIdentity::Pk);
    assert!(details.editable);
    assert_eq!(details.primary_key, vec!["id"]);
    assert!(details.table_bytes > 0);
    assert!(details.index_bytes > 0);
    assert!(details.total_bytes >= details.table_bytes + details.index_bytes);
    assert!(details.stats.is_some());
    assert_eq!(details.triggers.len(), 1);
    assert_eq!(details.triggers[0].name, "items_touch");
    assert!(details.triggers[0].enabled);

    let id = details
        .columns
        .iter()
        .find(|column| column.name == "id")
        .expect("id column");
    assert!(id.is_primary_key);
    assert!(!id.nullable);
    assert_eq!(id.udt_name, "int4");
    assert!(id.default_value.is_some());

    let name = details
        .columns
        .iter()
        .find(|column| column.name == "name")
        .expect("name column");
    assert!(name.is_unique);
    assert_eq!(name.comment.as_deref(), Some("item name"));

    let status = details
        .columns
        .iter()
        .find(|column| column.name == "status")
        .expect("status column");
    assert_eq!(
        status.enum_values.as_deref(),
        Some(["new".to_owned(), "done".to_owned()].as_slice())
    );

    let tags = details
        .columns
        .iter()
        .find(|column| column.name == "tags")
        .expect("tags column");
    assert_eq!(tags.udt_name, "text[]");

    let parent = details
        .columns
        .iter()
        .find(|column| column.name == "parent_id")
        .expect("parent_id column");
    let foreign_key = parent.foreign_key.as_ref().expect("foreign key");
    assert_eq!(foreign_key.schema, schema);
    assert_eq!(foreign_key.table, "items");
    assert_eq!(foreign_key.column, "id");

    let primary = details
        .constraints
        .iter()
        .find(|constraint| constraint.kind == ConstraintKind::PrimaryKey)
        .expect("primary key");
    assert_eq!(primary.name, "items_pkey");
    assert_eq!(primary.columns, vec!["id"]);
    let unique = details
        .constraints
        .iter()
        .find(|constraint| constraint.kind == ConstraintKind::Unique)
        .expect("unique constraint");
    assert_eq!(unique.columns, vec!["name"]);
    let foreign = details
        .constraints
        .iter()
        .find(|constraint| constraint.kind == ConstraintKind::ForeignKey)
        .expect("foreign key constraint");
    assert_eq!(foreign.ref_table.as_deref(), Some("items"));
    assert_eq!(
        foreign.ref_columns.as_deref(),
        Some(["id".to_owned()].as_slice())
    );

    let price_index = details
        .indexes
        .iter()
        .find(|index| index.name == "items_price_idx")
        .expect("price index");
    assert!(!price_index.is_constraint);
    assert!(!price_index.is_primary);
    assert!(price_index.size > 0);
    assert_eq!(price_index.columns, vec!["price"]);
    let expression_index = details
        .indexes
        .iter()
        .find(|index| index.name == "items_lower_name_idx")
        .expect("expression index");
    assert_eq!(expression_index.columns, vec!["lower(name)"]);

    assert_eq!(details.referenced_by.len(), 1);
    assert_eq!(details.referenced_by[0].table, "items");
    assert_eq!(details.referenced_by[0].columns, vec!["parent_id"]);
    assert_eq!(details.referenced_by[0].ref_columns, vec!["id"]);

    let logs = relation_details(&mut connection, &schema, "logs")
        .await
        .expect("logs details");
    assert!(logs.primary_key.is_empty());
    assert_eq!(logs.row_identity, RowIdentity::Address);
    assert!(logs.editable);
}

fn missing_script(schema: &str) -> String {
    format!(
        r#"
CREATE SCHEMA {schema};
CREATE SEQUENCE {schema}.item_seq;
"#
    )
}

#[tokio::test]
async fn missing_objects_are_not_found() {
    let Some(mut connection) = common::transaction().await else {
        return;
    };
    let schema = common::unique_name("missing");
    run_statements(&mut connection, &missing_script(&schema)).await;

    let error = relation_details(&mut connection, "nope", "nope")
        .await
        .expect_err("missing relation");
    assert!(matches!(error, AdminError::NotFound(_)), "{error:?}");
    assert_eq!(error.to_string(), "Relation nope.nope does not exist");

    // A sequence is not a relation of the sidebar, so its details are not found either.
    let error = relation_details(&mut connection, &schema, "item_seq")
        .await
        .expect_err("a sequence is no relation");
    assert!(matches!(error, AdminError::NotFound(_)), "{error:?}");
    let error = relation_ddl(&mut connection, &schema, "item_seq")
        .await
        .expect_err("a sequence has no definition");
    assert!(matches!(error, AdminError::NotFound(_)), "{error:?}");
}

fn completion_script(schema: &str) -> String {
    format!(
        r#"
CREATE SCHEMA {schema};
CREATE TYPE {schema}.status AS ENUM ('new', 'done');
CREATE TABLE {schema}.items (
  id integer PRIMARY KEY,
  name text,
  status {schema}.status,
  tags text[]
);
"#
    )
}

#[tokio::test]
async fn completion_lists_schemas_tables_and_columns() {
    let Some(mut connection) = common::transaction().await else {
        return;
    };
    let schema = common::unique_name("completion");
    run_statements(&mut connection, &completion_script(&schema)).await;

    let completion = completion_schema(&mut connection)
        .await
        .expect("completion");
    assert!(completion.schemas.contains(&schema));
    let items = completion
        .tables
        .iter()
        .find(|table| table.schema == schema && table.name == "items")
        .expect("items in completion");
    assert_eq!(items.columns, vec!["id", "name", "status", "tags"]);
}

fn type_columns_script(schema: &str) -> String {
    format!(
        r#"
CREATE SCHEMA {schema};
CREATE TYPE {schema}.size AS ENUM ('small', 'it''s large');
CREATE DOMAIN {schema}.day AS date;
CREATE DOMAIN {schema}.business_day AS {schema}.day
  CHECK (VALUE > '2000-01-01');
CREATE DOMAIN {schema}.picked AS {schema}.size NOT NULL;
CREATE TYPE {schema}._odd AS (a integer);
CREATE TABLE {schema}.samples (
  id integer,
  due {schema}.business_day,
  choice {schema}.picked,
  sizes {schema}.size[],
  odd {schema}._odd,
  odds {schema}._odd[]
);
"#
    )
}

#[tokio::test]
async fn columns_over_domains_enums_and_arrays_are_described() {
    let Some(mut connection) = common::transaction().await else {
        return;
    };
    let schema = common::unique_name("type_columns");
    run_statements(&mut connection, &type_columns_script(&schema)).await;

    let details = relation_details(&mut connection, &schema, "samples")
        .await
        .expect("samples details");
    let column = |name: &str| {
        details
            .columns
            .iter()
            .find(|column| column.name == name)
            .unwrap_or_else(|| panic!("{name} column"))
    };

    // A domain over a domain over date: the kind comes from the base type, the name from the
    // column's own domain.
    let due = column("due");
    assert_eq!(due.udt_name, "business_day");
    assert!(due.type_name.ends_with("business_day"), "{}", due.type_name);
    assert_eq!(due.kind, ValueKind::Date);
    assert_eq!(due.enum_values, None);

    // A domain over an enum: the labels come from the enum.
    let choice = column("choice");
    assert_eq!(choice.udt_name, "picked");
    assert_eq!(choice.kind, ValueKind::Enum);
    assert_eq!(
        choice.enum_values.as_deref(),
        Some(["small".to_owned(), "it's large".to_owned()].as_slice())
    );
    // The NOT NULL of the domain is a rule for its values; the column itself has no NOT NULL.
    assert!(choice.nullable);

    // An array of an enum is named by its element.
    let sizes = column("sizes");
    assert_eq!(sizes.udt_name, "size[]");
    assert_eq!(sizes.kind, ValueKind::Array);
    assert_eq!(sizes.enum_values, None);

    // A type whose name starts with an underscore is not taken for an array.
    let odd = column("odd");
    assert_eq!(odd.udt_name, "_odd");
    assert_eq!(odd.kind, ValueKind::Other);
    let odds = column("odds");
    assert_eq!(odds.udt_name, "_odd[]");
    assert_eq!(odds.kind, ValueKind::Array);
    assert_ne!(odds.type_oid, odd.type_oid);
}

#[tokio::test]
async fn list_relations_returns_every_relation_of_a_large_schema() {
    let Some(mut connection) = common::transaction().await else {
        return;
    };
    let schema = common::unique_name("many");
    // More relations than any fixed cap would allow: the list keeps every one of them.
    let script = format!(
        "CREATE SCHEMA {schema};
         DO $$ BEGIN
             FOR i IN 1..5001 LOOP
                 EXECUTE format('CREATE TABLE {schema}.t%s ()', i);
             END LOOP;
         END $$;"
    );
    run_statements(&mut connection, &script).await;

    let relations = list_relations(&mut connection, Some(schema.as_str()))
        .await
        .expect("relations of the schema");
    assert_eq!(relations.len(), 5001);
}
