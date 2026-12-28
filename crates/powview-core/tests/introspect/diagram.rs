//! The schema diagram: its tables, their columns and the foreign keys between them, also across
//! schemas.

use powview_core::admin::diagram::schema_diagram;
use powview_core::admin::introspect::RelationKind;

use super::run_statements;
use crate::common;

fn diagram_script(schema: &str, other: &str) -> String {
    format!(
        r#"
CREATE SCHEMA {schema};
CREATE SCHEMA {other};
CREATE TABLE {other}.people (id integer PRIMARY KEY, name text);
CREATE TABLE {schema}.authors (id integer PRIMARY KEY, name text NOT NULL);
CREATE TABLE {schema}.books (
  id integer PRIMARY KEY,
  author_id integer REFERENCES {schema}.authors(id),
  person_id integer REFERENCES {other}.people(id),
  title text
);
CREATE VIEW {schema}.book_titles AS
  SELECT id, title FROM {schema}.books;
CREATE TABLE {schema}.events (id integer, at date) PARTITION BY RANGE (at);
CREATE TABLE {schema}.events_2026 PARTITION OF {schema}.events
  FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');
ANALYZE {schema}.authors;
ANALYZE {schema}.books;
"#
    )
}

#[tokio::test]
async fn diagram_reads_tables_columns_and_foreign_keys() {
    let Some(mut connection) = common::transaction().await else {
        return;
    };
    let schema = common::unique_name("diagram");
    let other = common::unique_name("diagram_other");
    run_statements(&mut connection, &diagram_script(&schema, &other)).await;

    let diagram = schema_diagram(&mut connection, &schema)
        .await
        .expect("diagram");
    assert_eq!(diagram.schema, schema);
    assert!(!diagram.truncated);
    let names: Vec<&str> = diagram
        .tables
        .iter()
        .map(|table| table.name.as_str())
        .collect();
    assert_eq!(names, vec!["authors", "book_titles", "books", "events"]);
    assert!(!names.contains(&"events_2026"));

    let authors = diagram
        .tables
        .iter()
        .find(|table| table.name == "authors")
        .expect("authors table");
    assert_eq!(authors.kind, RelationKind::Table);
    assert_eq!(authors.columns.len(), 2);
    assert_eq!(authors.columns[0].name, "id");
    assert_eq!(authors.columns[0].type_name, "integer");
    assert!(!authors.columns[0].nullable);
    assert!(authors.columns[0].is_primary_key);
    assert!(!authors.columns[0].is_foreign_key);
    assert_eq!(authors.columns[1].name, "name");
    assert!(!authors.columns[1].nullable);

    let books = diagram
        .tables
        .iter()
        .find(|table| table.name == "books")
        .expect("books table");
    let author_id = books
        .columns
        .iter()
        .find(|column| column.name == "author_id")
        .expect("author_id column");
    assert!(author_id.is_foreign_key);
    assert!(!author_id.is_primary_key);

    assert_eq!(diagram.foreign_keys.len(), 2);
    let authors_fk = diagram
        .foreign_keys
        .iter()
        .find(|foreign_key| foreign_key.name == "books_author_id_fkey")
        .expect("authors foreign key");
    assert_eq!(authors_fk.from_table, "books");
    assert_eq!(authors_fk.from_columns, vec!["author_id"]);
    assert_eq!(authors_fk.to_schema, schema);
    assert_eq!(authors_fk.to_table, "authors");
    assert_eq!(authors_fk.to_columns, vec!["id"]);
    let people_fk = diagram
        .foreign_keys
        .iter()
        .find(|foreign_key| foreign_key.name == "books_person_id_fkey")
        .expect("people foreign key");
    assert_eq!(people_fk.to_schema, other);
    assert_eq!(people_fk.to_table, "people");
}
