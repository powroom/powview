//! Integration tests for foreign-key lookups. They need `POWVIEW_TEST_DATABASE_URL` (see `common`).

mod common;

use powview_core::query::literal::quote_ident;
use powview_core::query::lookup::{lookup_references, reference_labels};

#[tokio::test]
async fn looks_up_labels_details_and_escaped_search() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "lookup").await;
    let mut connection = common::connect().await.expect("connects");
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

    let found = lookup_references(&mut connection, &schema, "people", "id", "ann", 10)
        .await
        .expect("lookup");
    assert_eq!(found.label_column.as_deref(), Some("full_name"));
    assert_eq!(found.detail_column.as_deref(), Some("email"));
    assert_eq!(found.items.len(), 1);
    assert_eq!(found.items[0].value, "1");
    assert_eq!(found.items[0].label.as_deref(), Some("Ann Lee"));
    assert_eq!(found.items[0].detail.as_deref(), Some("ann@example.com"));

    let escaped = lookup_references(&mut connection, &schema, "people", "id", "100%", 10)
        .await
        .expect("lookup");
    assert_eq!(escaped.items.len(), 1);
    assert_eq!(escaped.items[0].value, "2");

    let all = lookup_references(&mut connection, &schema, "people", "id", "", 2)
        .await
        .expect("lookup");
    assert_eq!(all.items.len(), 2);

    let labels = reference_labels(
        &mut connection,
        &schema,
        "people",
        "id",
        &["1".to_owned(), "3".to_owned()],
    )
    .await
    .expect("labels");
    assert_eq!(labels.items.len(), 2);
    let mut pairs: Vec<(String, Option<String>)> = labels
        .items
        .iter()
        .map(|item| (item.value.clone(), item.label.clone()))
        .collect();
    pairs.sort();
    assert_eq!(
        pairs,
        [
            ("1".to_owned(), Some("Ann Lee".to_owned())),
            ("3".to_owned(), Some("100X Fake".to_owned()))
        ]
    );

    let empty = reference_labels(&mut connection, &schema, "people", "id", &[])
        .await
        .expect("labels");
    assert!(empty.items.is_empty());
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn a_table_without_a_text_column_has_no_label() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "lookup_nolabel").await;
    let mut connection = common::connect().await.expect("connects");
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {}.codes (code int UNIQUE, created date);\
             INSERT INTO {}.codes VALUES (7, '2024-01-01'), (NULL, '2024-01-02')",
            quote_ident(&schema),
            quote_ident(&schema)
        ),
    )
    .await;
    let found = lookup_references(&mut connection, &schema, "codes", "code", "", 10)
        .await
        .expect("lookup");
    assert!(found.label_column.is_none());
    assert!(found.detail_column.is_none());
    // The row without a key is no choice, because no row can refer to it.
    assert_eq!(found.items.len(), 1);
    assert_eq!(found.items[0].value, "7");
    assert_eq!(found.items[0].label, None);
    let labels = reference_labels(&mut connection, &schema, "codes", "code", &["7".to_owned()])
        .await
        .expect("labels");
    assert!(labels.items.is_empty());

    let error = lookup_references(&mut connection, &schema, "codes", "missing", "", 10)
        .await
        .expect_err("missing column");
    assert_eq!(
        error.to_string(),
        format!("Column \"missing\" not found in \"{schema}\".\"codes\"")
    );
    common::drop_schema(&pool, &schema).await;
}
