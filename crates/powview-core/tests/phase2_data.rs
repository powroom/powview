//! Integration tests for grid edits, foreign-key lookups and CSV import. They
//! need `POWVIEW_TEST_DATABASE_URL` (see `common`).

mod common;

use powview_core::apply::{
    DefaultValue, DeleteChange, EditValue, InsertChange, OrderedMap, RowChanges, UpdateChange,
    apply_changes, change_statements,
};
use powview_core::import_csv::{ImportMapping, ImportRequest, ImportTarget, import_csv};
use powview_core::literal::quote_ident;
use powview_core::lookup::{lookup_references, reference_labels};
use powview_core::rows::Cell;
use sqlx::AssertSqlSafe;

fn text(value: &str) -> Cell {
    Cell::Text(value.to_owned())
}

#[tokio::test]
async fn applies_updates_inserts_and_deletes_in_one_transaction() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let schema = common::schema(&pool, "apply").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.orders (id int PRIMARY KEY, name text NOT NULL, note text);\
             INSERT INTO {}.orders VALUES (1, 'Ann', 'old'), (2, 'Bo', NULL)",
            quote_ident(&schema),
            quote_ident(&schema)
        ),
    )
    .await;

    let mut updates = OrderedMap::new();
    updates.insert("name".to_owned(), text("Ann2"));
    updates.insert("note".to_owned(), Cell::Null);
    let mut update_key = OrderedMap::new();
    update_key.insert("id".to_owned(), text("1"));
    let mut insert_values = OrderedMap::new();
    insert_values.insert("id".to_owned(), EditValue::Value(text("3")));
    insert_values.insert("name".to_owned(), EditValue::Value(text("Cy")));
    insert_values.insert(
        "note".to_owned(),
        EditValue::Default(DefaultValue { default: true }),
    );
    let mut delete_key = OrderedMap::new();
    delete_key.insert("id".to_owned(), text("2"));

    let request = RowChanges {
        schema: schema.clone(),
        table: "orders".to_owned(),
        updates: vec![UpdateChange {
            key: update_key,
            values: updates,
        }],
        inserts: vec![InsertChange {
            values: insert_values,
        }],
        deletes: vec![DeleteChange { key: delete_key }],
    };
    let result = apply_changes(&pool, &request).await.expect("apply starts");
    assert!(result.ok, "{:?}", result.error);
    assert_eq!((result.updated, result.inserted, result.deleted), (1, 1, 1));

    let rows = sqlx::query_as::<_, (i32, String, Option<String>)>(AssertSqlSafe(format!(
        "SELECT id, name, note FROM {}.orders ORDER BY id",
        quote_ident(&schema)
    )))
    .fetch_all(&pool)
    .await
    .expect("query works");
    assert_eq!(
        rows,
        [(1, "Ann2".to_owned(), None), (3, "Cy".to_owned(), None)]
    );
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn a_failed_apply_rolls_every_change_back_and_names_the_failed_change() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let schema = common::schema(&pool, "apply_fail").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.t (id int PRIMARY KEY, name text NOT NULL);\
             INSERT INTO {}.t VALUES (1, 'one'), (2, 'two')",
            quote_ident(&schema),
            quote_ident(&schema)
        ),
    )
    .await;

    let mut first_key = OrderedMap::new();
    first_key.insert("id".to_owned(), text("1"));
    let mut first_values = OrderedMap::new();
    first_values.insert("name".to_owned(), text("changed"));
    let mut second_key = OrderedMap::new();
    second_key.insert("id".to_owned(), text("2"));
    let mut second_values = OrderedMap::new();
    second_values.insert("name".to_owned(), Cell::Null);
    let request = RowChanges {
        schema: schema.clone(),
        table: "t".to_owned(),
        updates: vec![
            UpdateChange {
                key: first_key,
                values: first_values,
            },
            UpdateChange {
                key: second_key,
                values: second_values,
            },
        ],
        inserts: Vec::new(),
        deletes: Vec::new(),
    };
    let result = apply_changes(&pool, &request).await.expect("apply starts");
    assert!(!result.ok);
    assert_eq!((result.updated, result.inserted, result.deleted), (0, 0, 0));
    let error = result.error.expect("error");
    assert_eq!(error.info.code.as_deref(), Some("23502"));
    let failed = error.failed.expect("failed change");
    assert_eq!(failed.index, 1);
    assert!(!error.change.unwrap_or_default().contains("'changed'"));
    let rows = sqlx::query_as::<_, (i32, String)>(AssertSqlSafe(format!(
        "SELECT id, name FROM {}.t ORDER BY id",
        quote_ident(&schema)
    )))
    .fetch_all(&pool)
    .await
    .expect("query works");
    assert_eq!(rows, [(1, "one".to_owned()), (2, "two".to_owned())]);
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn edits_a_table_without_a_primary_key_by_ctid() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let schema = common::schema(&pool, "apply_ctid").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.nokey (name text);\
             INSERT INTO {}.nokey VALUES ('first'), ('second')",
            quote_ident(&schema),
            quote_ident(&schema)
        ),
    )
    .await;
    let ctids: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT ctid::text FROM {}.nokey ORDER BY name",
        quote_ident(&schema)
    )))
    .fetch_all(&pool)
    .await
    .expect("ctid query");
    let mut update_key = OrderedMap::new();
    update_key.insert("ctid".to_owned(), text(&ctids[0]));
    let mut update_values = OrderedMap::new();
    update_values.insert("name".to_owned(), text("first updated"));
    let mut delete_key = OrderedMap::new();
    delete_key.insert("ctid".to_owned(), text(&ctids[1]));
    let request = RowChanges {
        schema: schema.clone(),
        table: "nokey".to_owned(),
        updates: vec![UpdateChange {
            key: update_key,
            values: update_values,
        }],
        inserts: Vec::new(),
        deletes: vec![DeleteChange { key: delete_key }],
    };
    let result = apply_changes(&pool, &request).await.expect("apply starts");
    assert!(result.ok, "{:?}", result.error);
    let names: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT name FROM {}.nokey ORDER BY name",
        quote_ident(&schema)
    )))
    .fetch_all(&pool)
    .await
    .expect("name query");
    assert_eq!(names, ["first updated"]);
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn an_insert_with_only_defaults_uses_default_values() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let schema = common::schema(&pool, "apply_default").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.t (id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, note text DEFAULT 'x')",
            quote_ident(&schema)
        ),
    )
    .await;
    let request = RowChanges {
        schema: schema.clone(),
        table: "t".to_owned(),
        updates: Vec::new(),
        inserts: vec![InsertChange {
            values: OrderedMap::new(),
        }],
        deletes: Vec::new(),
    };
    let result = apply_changes(&pool, &request).await.expect("apply starts");
    assert!(result.ok, "{:?}", result.error);
    assert_eq!(result.inserted, 1);
    let note: String = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT note FROM {}.t",
        quote_ident(&schema)
    )))
    .fetch_one(&pool)
    .await
    .expect("note query");
    assert_eq!(note, "x");
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn apply_validation_messages_match_the_reference() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let schema = common::schema(&pool, "apply_check").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.t (id int PRIMARY KEY, name text)",
            quote_ident(&schema)
        ),
    )
    .await;
    let mut key = OrderedMap::new();
    key.insert("id".to_owned(), text("1"));
    let mut values = OrderedMap::new();
    values.insert("nope".to_owned(), Cell::Null);
    let request = RowChanges {
        schema: schema.clone(),
        table: "t".to_owned(),
        updates: vec![UpdateChange { key, values }],
        inserts: Vec::new(),
        deletes: Vec::new(),
    };
    let result = apply_changes(&pool, &request).await.expect("apply starts");
    assert_eq!(
        result.error.expect("error").info.message,
        "Unknown column \"nope\""
    );

    let missing = RowChanges {
        schema: schema.clone(),
        table: "missing".to_owned(),
        updates: Vec::new(),
        inserts: Vec::new(),
        deletes: Vec::new(),
    };
    let result = apply_changes(&pool, &missing).await.expect("apply starts");
    assert_eq!(
        result.error.expect("error").info.message,
        format!("Relation {schema}.missing does not exist")
    );

    let mut key = OrderedMap::new();
    key.insert("name".to_owned(), text("x"));
    let missing_key = RowChanges {
        schema: schema.clone(),
        table: "t".to_owned(),
        updates: Vec::new(),
        inserts: Vec::new(),
        deletes: vec![DeleteChange { key }],
    };
    let result = apply_changes(&pool, &missing_key)
        .await
        .expect("apply starts");
    assert_eq!(
        result.error.expect("error").info.message,
        "Missing key column \"id\""
    );
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn change_statements_can_be_built_without_a_database() {
    let mut key = OrderedMap::new();
    key.insert("id".to_owned(), text("1"));
    let request = RowChanges {
        schema: "public".to_owned(),
        table: "t".to_owned(),
        updates: Vec::new(),
        inserts: Vec::new(),
        deletes: vec![DeleteChange { key }],
    };
    let shape = powview_core::apply::RelationShape {
        kind: "r".to_owned(),
        columns: vec!["id".to_owned()],
        primary_key: vec!["id".to_owned()],
        estimated_rows: None,
    };
    let statements = change_statements(&shape, &request).expect("statements");
    assert_eq!(
        statements[0].sql,
        "DELETE FROM \"public\".\"t\" WHERE \"id\" = $pv$1$pv$"
    );
}

#[tokio::test]
async fn deserializes_the_grid_request_shape() {
    let json = r#"{
        "schema": "public",
        "table": "t",
        "updates": [{"key": {"id": "1"}, "values": {"name": "Ann", "note": null}}],
        "inserts": [{"values": {"name": "Bo", "active": {"default": true}}}],
        "deletes": [{"key": {"id": null}}]
    }"#;
    let request: RowChanges = serde_json::from_str(json).expect("request shape");
    assert_eq!(
        request.updates[0].values.keys().next().map(String::as_str),
        Some("name")
    );
    assert!(matches!(
        request.inserts[0].values.get("active"),
        Some(EditValue::Default(DefaultValue { default: true }))
    ));
    let serialized = serde_json::to_string(&request).expect("serializes");
    assert!(serialized.contains("\"key\":{\"id\":null}"), "{serialized}");
}

#[tokio::test]
async fn looks_up_labels_details_and_escaped_search() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let schema = common::schema(&pool, "lookup").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.people (id int PRIMARY KEY, full_name text, email text);\
             INSERT INTO {}.people VALUES (1, 'Ann Lee', 'ann@example.com'),\
                                           (2, '100% Real', 'real@example.com'),\
                                           (3, '100X Fake', 'fake@example.com')",
            quote_ident(&schema),
            quote_ident(&schema)
        ),
    )
    .await;

    let found = lookup_references(&pool, &schema, "people", "id", "ann", 10)
        .await
        .expect("lookup");
    assert_eq!(found.label_column.as_deref(), Some("full_name"));
    assert_eq!(found.detail_column.as_deref(), Some("email"));
    assert_eq!(found.items.len(), 1);
    assert_eq!(found.items[0].value.as_deref(), Some("1"));
    assert_eq!(found.items[0].label.as_deref(), Some("Ann Lee"));
    assert_eq!(found.items[0].detail.as_deref(), Some("ann@example.com"));

    let escaped = lookup_references(&pool, &schema, "people", "id", "100%", 10)
        .await
        .expect("lookup");
    assert_eq!(escaped.items.len(), 1);
    assert_eq!(escaped.items[0].value.as_deref(), Some("2"));

    let all = lookup_references(&pool, &schema, "people", "id", "  ", 2)
        .await
        .expect("lookup");
    assert_eq!(all.items.len(), 2);

    let labels = reference_labels(
        &pool,
        &schema,
        "people",
        "id",
        &["1".to_owned(), "3".to_owned()],
    )
    .await
    .expect("labels");
    assert_eq!(labels.items.len(), 2);
    let mut pairs: Vec<(Option<String>, Option<String>)> = labels
        .items
        .iter()
        .map(|item| (item.value.clone(), item.label.clone()))
        .collect();
    pairs.sort();
    assert_eq!(
        pairs,
        [
            (Some("1".to_owned()), Some("Ann Lee".to_owned())),
            (Some("3".to_owned()), Some("100X Fake".to_owned()))
        ]
    );

    let empty = reference_labels(&pool, &schema, "people", "id", &[])
        .await
        .expect("labels");
    assert!(empty.items.is_empty());
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn a_table_without_a_text_column_has_no_label() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let schema = common::schema(&pool, "lookup_nolabel").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.codes (code int PRIMARY KEY, created date);\
             INSERT INTO {}.codes VALUES (7, '2024-01-01')",
            quote_ident(&schema),
            quote_ident(&schema)
        ),
    )
    .await;
    let found = lookup_references(&pool, &schema, "codes", "code", "", 10)
        .await
        .expect("lookup");
    assert!(found.label_column.is_none());
    assert!(found.detail_column.is_none());
    assert_eq!(found.items[0].label, None);
    let labels = reference_labels(&pool, &schema, "codes", "code", &["7".to_owned()])
        .await
        .expect("labels");
    assert!(labels.items.is_empty());

    let error = lookup_references(&pool, &schema, "codes", "missing", "", 10)
        .await
        .expect_err("missing column");
    assert_eq!(
        error.to_string(),
        format!("Column \"missing\" not found in \"{schema}\".\"codes\"")
    );
    common::drop_schema(&pool, &schema).await;
}

fn import_request(mapping: &[(&str, usize)], header: bool, null_empty: bool) -> ImportRequest {
    ImportRequest {
        header,
        null_empty,
        delimiter: None,
        mapping: mapping
            .iter()
            .map(|(column, source)| ImportMapping {
                column: (*column).to_owned(),
                source: *source,
            })
            .collect(),
    }
}

#[tokio::test]
async fn imports_csv_with_headers_quotes_and_null_empty() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let schema = common::schema(&pool, "import").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.people (id int PRIMARY KEY, name text NOT NULL, note text, active boolean DEFAULT true)",
            quote_ident(&schema)
        ),
    )
    .await;
    let target = ImportTarget {
        schema: schema.clone(),
        table: "people".to_owned(),
    };
    let request = import_request(&[("id", 0), ("name", 1), ("note", 2)], true, true);
    let body = b"id,name,note\r\n1,Ann,hello\r\n2,\"Bo, Jr\",\r\n3,\"multi\nline\",x\r\n";
    let inserted = import_csv(&pool, &target, &request, body, 200.0)
        .await
        .expect("import");
    assert_eq!(inserted, 3);
    let rows = sqlx::query_as::<_, (i32, String, Option<String>)>(AssertSqlSafe(format!(
        "SELECT id, name, note FROM {}.people ORDER BY id",
        quote_ident(&schema)
    )))
    .fetch_all(&pool)
    .await
    .expect("query");
    assert_eq!(
        rows,
        [
            (1, "Ann".to_owned(), Some("hello".to_owned())),
            (2, "Bo, Jr".to_owned(), None),
            (3, "multi\nline".to_owned(), Some("x".to_owned()))
        ]
    );
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn imports_large_files_in_batches_of_500_rows() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let schema = common::schema(&pool, "import_batches").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.items (id int PRIMARY KEY, name text NOT NULL)",
            quote_ident(&schema)
        ),
    )
    .await;
    let target = ImportTarget {
        schema: schema.clone(),
        table: "items".to_owned(),
    };
    let request = import_request(&[("id", 0), ("name", 1)], false, false);
    let mut body = String::new();
    for id in 1..=1200 {
        body.push_str(&format!("{id},name{id}\n"));
    }
    let inserted = import_csv(&pool, &target, &request, body.as_bytes(), 200.0)
        .await
        .expect("import");
    assert_eq!(inserted, 1200);
    assert_eq!(common::count(&pool, &schema, "items").await, 1200);
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn import_errors_match_the_reference() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let schema = common::schema(&pool, "import_errors").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.t (id int PRIMARY KEY, name text NOT NULL);\
             CREATE VIEW {}.v AS SELECT * FROM {}.t;\
             CREATE TABLE {}.gen (id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, name text)",
            quote_ident(&schema),
            quote_ident(&schema),
            quote_ident(&schema),
            quote_ident(&schema)
        ),
    )
    .await;
    let target = ImportTarget {
        schema: schema.clone(),
        table: "t".to_owned(),
    };

    let duplicate = import_csv(
        &pool,
        &target,
        &import_request(&[("id", 0), ("name", 1)], true, false),
        b"id,name\n1,A\n2,B\n1,C\n",
        200.0,
    )
    .await
    .expect_err("duplicate key");
    assert_eq!(duplicate.status, 422);
    assert_eq!(duplicate.code, "import_failed");
    assert!(
        duplicate.message.starts_with("Lines 2-4: "),
        "{}",
        duplicate.message
    );
    assert!(duplicate.message.contains("duplicate key"));

    let generated = import_csv(
        &pool,
        &ImportTarget {
            schema: schema.clone(),
            table: "gen".to_owned(),
        },
        &import_request(&[("id", 0)], false, false),
        b"1\n",
        200.0,
    )
    .await
    .expect_err("generated");
    assert_eq!(
        generated.message,
        "\"id\" is generated by the database and cannot be imported."
    );

    let required = import_csv(
        &pool,
        &target,
        &import_request(&[("name", 0)], false, false),
        b"A\n",
        200.0,
    )
    .await
    .expect_err("required");
    assert_eq!(required.message, "id is required and has no default.");

    let unknown = import_csv(
        &pool,
        &target,
        &import_request(&[("nope", 0)], false, false),
        b"A\n",
        200.0,
    )
    .await
    .expect_err("unknown");
    assert_eq!(unknown.message, "Unknown column \"nope\".");

    let view = import_csv(
        &pool,
        &ImportTarget {
            schema: schema.clone(),
            table: "v".to_owned(),
        },
        &import_request(&[("id", 0)], false, false),
        b"1\n",
        200.0,
    )
    .await
    .expect_err("view");
    assert_eq!(
        view.message,
        "Rows can only be imported into a table, not a view."
    );

    let missing = import_csv(
        &pool,
        &ImportTarget {
            schema: schema.clone(),
            table: "missing".to_owned(),
        },
        &import_request(&[("id", 0)], false, false),
        b"1\n",
        200.0,
    )
    .await
    .expect_err("missing");
    assert_eq!(missing.status, 404);
    assert_eq!(
        missing.message,
        "Table not found. It may have been renamed or dropped."
    );

    let empty = import_csv(
        &pool,
        &target,
        &import_request(&[("id", 0), ("name", 1)], false, false),
        b"",
        200.0,
    )
    .await
    .expect_err("empty");
    assert_eq!(empty.message, "The file has no data rows.");

    let header_only = import_csv(
        &pool,
        &target,
        &import_request(&[("id", 0), ("name", 1)], true, false),
        b"id,name\n",
        200.0,
    )
    .await
    .expect_err("header only");
    assert_eq!(header_only.message, "The file has no data rows.");

    let too_large = import_csv(
        &pool,
        &target,
        &import_request(&[("id", 0), ("name", 1)], false, false),
        b"1,name\n",
        0.000001,
    )
    .await
    .expect_err("too large");
    assert_eq!(too_large.status, 413);
    assert_eq!(
        too_large.message,
        "The file is larger than 0.000001 MB. Set POWVIEW_MAX_IMPORT_MB to allow more."
    );
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn import_detects_the_delimiter_and_keeps_empty_strings_when_asked() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let schema = common::schema(&pool, "import_delimiter").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.t (id int PRIMARY KEY, note text)",
            quote_ident(&schema)
        ),
    )
    .await;
    let target = ImportTarget {
        schema: schema.clone(),
        table: "t".to_owned(),
    };
    let inserted = import_csv(
        &pool,
        &target,
        &import_request(&[("id", 0), ("note", 1)], true, false),
        b"id;note\n1;first\n2;\n",
        200.0,
    )
    .await
    .expect("import");
    assert_eq!(inserted, 2);
    let notes: Vec<Option<String>> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT note FROM {}.t ORDER BY id",
        quote_ident(&schema)
    )))
    .fetch_all(&pool)
    .await
    .expect("query");
    assert_eq!(notes, [Some("first".to_owned()), Some(String::new())]);
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn import_uses_a_dollar_quoted_literal_for_awkward_values() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let schema = common::schema(&pool, "import_awkward").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.t (id int PRIMARY KEY, note text)",
            quote_ident(&schema)
        ),
    )
    .await;
    let target = ImportTarget {
        schema: schema.clone(),
        table: "t".to_owned(),
    };
    let value = "it's $pv$ \\ $$ ; -- ok";
    let body = format!("1,{value}\n");
    let inserted = import_csv(
        &pool,
        &target,
        &import_request(&[("id", 0), ("note", 1)], false, false),
        body.as_bytes(),
        200.0,
    )
    .await
    .expect("import");
    assert_eq!(inserted, 1);
    let note: String = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT note FROM {}.t",
        quote_ident(&schema)
    )))
    .fetch_one(&pool)
    .await
    .expect("query");
    assert_eq!(note, value);
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn import_builds_quoted_identifiers() {
    let Some(pool) = common::pool().await else {
        return;
    };
    let schema = common::schema(&pool, "import_ident").await;
    let table = "weird\"name";
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.{} (id int PRIMARY KEY, \"column name\" text)",
            quote_ident(&schema),
            quote_ident(table)
        ),
    )
    .await;
    let target = ImportTarget {
        schema: schema.clone(),
        table: table.to_owned(),
    };
    let inserted = import_csv(
        &pool,
        &target,
        &import_request(&[("id", 0), ("column name", 1)], false, false),
        b"1,x\n",
        200.0,
    )
    .await
    .expect("import");
    assert_eq!(inserted, 1);
    common::drop_schema(&pool, &schema).await;
}
