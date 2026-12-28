//! Integration tests for staged grid edits. They need `POWVIEW_TEST_DATABASE_URL` (see `common`).

mod common;

use std::collections::BTreeMap;

use common::text;
use common::wait::wait_until;
use powview_core::postgres::{Cell, Pool};
use powview_core::query::apply::{
    ChangeKind, DeleteChange, InsertChange, RowChanges, UpdateChange, apply_changes,
};
use powview_core::query::data::{RowAddress, RowsRequest, fetch_rows};
use powview_core::query::literal::quote_ident;
use powview_core::query::view::TableView;

fn map(entries: &[(&str, Cell)]) -> BTreeMap<String, Cell> {
    entries
        .iter()
        .map(|(column, value)| ((*column).to_owned(), value.clone()))
        .collect()
}

fn changes(schema: &str, table: &str) -> RowChanges {
    RowChanges {
        schema: schema.to_owned(),
        table: table.to_owned(),
        updates: Vec::new(),
        inserts: Vec::new(),
        deletes: Vec::new(),
    }
}

#[tokio::test]
async fn applies_updates_inserts_and_deletes_in_one_transaction() {
    let Some(pool) = common::pool() else {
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

    let request = RowChanges {
        updates: vec![UpdateChange {
            key: map(&[("id", text("1"))]),
            values: map(&[("name", text("Ann2")), ("note", Cell::Null)]),
        }],
        // A column that is left out of an insert takes its default value.
        inserts: vec![InsertChange {
            values: map(&[("id", text("3")), ("name", text("Cy"))]),
        }],
        deletes: vec![DeleteChange {
            key: map(&[("id", text("2"))]),
        }],
        ..changes(&schema, "orders")
    };
    let result = apply_changes(&pool, &request).await.expect("apply starts");
    assert!(result.ok, "{:?}", result.error);
    assert_eq!((result.updated, result.inserted, result.deleted), (1, 1, 1));

    let rows = common::rows(
        &pool,
        &format!(
            "SELECT id, name, note FROM {}.orders ORDER BY id",
            quote_ident(&schema)
        ),
    )
    .await;
    assert_eq!(
        rows,
        [
            [text("1"), text("Ann2"), Cell::Null],
            [text("3"), text("Cy"), Cell::Null]
        ]
    );
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn a_failed_apply_rolls_every_change_back_and_names_the_failed_change() {
    let Some(pool) = common::pool() else {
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

    let request = RowChanges {
        updates: vec![
            UpdateChange {
                key: map(&[("id", text("1"))]),
                values: map(&[("name", text("changed"))]),
            },
            UpdateChange {
                key: map(&[("id", text("2"))]),
                values: map(&[("name", Cell::Null)]),
            },
        ],
        ..changes(&schema, "t")
    };
    let result = apply_changes(&pool, &request).await.expect("apply starts");
    assert!(!result.ok);
    assert_eq!((result.updated, result.inserted, result.deleted), (0, 0, 0));
    let error = result.error.expect("error");
    assert_eq!(error.info.code.as_deref(), Some("23502"));
    let failed = error.failed.expect("failed change");
    assert_eq!(failed.kind, ChangeKind::Update);
    assert_eq!(failed.index, 1);
    let rows = common::rows(
        &pool,
        &format!(
            "SELECT id, name FROM {}.t ORDER BY id",
            quote_ident(&schema)
        ),
    )
    .await;
    assert_eq!(rows, [[text("1"), text("one")], [text("2"), text("two")]]);
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn a_failure_at_commit_has_no_failed_change() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "apply_commit").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {s}.parent (id int PRIMARY KEY);\
             CREATE TABLE {s}.child (id int PRIMARY KEY,\
                 parent_id int REFERENCES {s}.parent (id) DEFERRABLE INITIALLY DEFERRED);\
             INSERT INTO {s}.parent VALUES (1);\
             INSERT INTO {s}.child VALUES (1, 1)",
            s = quote_ident(&schema)
        ),
    )
    .await;

    let request = RowChanges {
        updates: vec![UpdateChange {
            key: map(&[("id", text("1"))]),
            values: map(&[("parent_id", text("2"))]),
        }],
        ..changes(&schema, "child")
    };
    let result = apply_changes(&pool, &request).await.expect("apply starts");
    assert!(!result.ok);
    let error = result.error.expect("error");
    assert_eq!(error.info.code.as_deref(), Some("23503"));
    assert!(error.failed.is_none(), "{:?}", error.failed);
    let parent_id = common::rows(
        &pool,
        &format!("SELECT parent_id FROM {}.child", quote_ident(&schema)),
    )
    .await;
    assert_eq!(parent_id, [[text("1")]]);
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn an_update_that_reaches_an_inheriting_child_is_refused_as_not_unique() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "apply_inherit").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {s}.parent (id int PRIMARY KEY, name text);\
             CREATE TABLE {s}.child () INHERITS ({s}.parent);\
             INSERT INTO {s}.parent VALUES (1, 'parent');\
             INSERT INTO {s}.child VALUES (1, 'child')",
            s = quote_ident(&schema)
        ),
    )
    .await;

    let request = RowChanges {
        updates: vec![UpdateChange {
            key: map(&[("id", text("1"))]),
            values: map(&[("name", text("changed"))]),
        }],
        ..changes(&schema, "parent")
    };
    let result = apply_changes(&pool, &request).await.expect("apply starts");
    assert!(!result.ok);
    let error = result.error.expect("error");
    assert_eq!(
        error.info.message,
        "Refusing to update 2 rows at once: the row key is not unique."
    );
    let failed = error.failed.expect("failed change");
    assert_eq!((failed.kind, failed.index), (ChangeKind::Update, 0));
    let names = common::rows(
        &pool,
        &format!(
            "SELECT name FROM {}.parent ORDER BY name",
            quote_ident(&schema)
        ),
    )
    .await;
    assert_eq!(names, [[text("child")], [text("parent")]]);
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn values_of_every_type_are_sent_as_text_and_stored() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "apply_types").await;
    common::run(
        &pool,
        &format!(
            "CREATE TYPE {s}.level AS ENUM ('low', 'high');\
             CREATE TABLE {s}.t (id int PRIMARY KEY, doc json, tags text[], blob bytea,\
                 at timestamptz, lvl {s}.level, code varchar(3))",
            s = quote_ident(&schema)
        ),
    )
    .await;

    let request = RowChanges {
        inserts: vec![InsertChange {
            values: map(&[
                ("id", text("1")),
                ("doc", text(r#"{"a": 1}"#)),
                ("tags", text(r#"{a,"b c"}"#)),
                ("blob", text(r"\x0102")),
                ("at", text("2024-01-02 03:04:05+00")),
                ("lvl", text("high")),
                ("code", text("abc")),
            ]),
        }],
        ..changes(&schema, "t")
    };
    let result = apply_changes(&pool, &request).await.expect("apply starts");
    assert!(result.ok, "{:?}", result.error);

    // A value longer than varchar(3) is refused by PostgreSQL, and the insert is not kept.
    let too_long = RowChanges {
        inserts: vec![InsertChange {
            values: map(&[("id", text("2")), ("code", text("abcd"))]),
        }],
        ..changes(&schema, "t")
    };
    let result = apply_changes(&pool, &too_long).await.expect("apply starts");
    assert!(!result.ok);
    let error = result.error.expect("error");
    assert_eq!(error.info.code.as_deref(), Some("22001"));
    assert_eq!(common::count(&pool, &schema, "t").await, 1);

    let row = common::rows(
        &pool,
        &format!(
            "SELECT doc::text, tags::text, encode(blob, 'hex'),
                    at = '2024-01-02 03:04:05+00'::timestamptz, lvl::text, code
               FROM {}.t",
            quote_ident(&schema)
        ),
    )
    .await;
    assert_eq!(
        row,
        [[
            text(r#"{"a": 1}"#),
            text(r#"{a,"b c"}"#),
            text("0102"),
            Cell::Bool(true),
            text("high"),
            text("abc"),
        ]]
    );
    common::drop_schema(&pool, &schema).await;
}

/// The key that edits a row of a table without a primary key: its row address.
fn address_key(address: &RowAddress) -> BTreeMap<String, Cell> {
    map(&[
        ("tableoid", text(&address.tableoid)),
        ("ctid", text(&address.ctid)),
        ("xmin", text(&address.xmin)),
    ])
}

/// The rows of a table as one page shows them: the first column, which is the name, and the address
/// of the row.
async fn page_of(pool: &Pool, schema: &str, table: &str) -> Vec<(String, RowAddress)> {
    let request = RowsRequest {
        schema: schema.to_owned(),
        table: table.to_owned(),
        page: 1,
        page_size: 100,
        view: TableView::default(),
    };
    let page = fetch_rows(pool, &request).await.expect("page reads");
    let addresses = page
        .row_keys
        .expect("a table without a key has row addresses");
    page.rows
        .iter()
        .zip(addresses)
        .map(|(row, address)| {
            let Cell::Text(name) = &row[0] else {
                panic!("the name is text: {row:?}");
            };
            (name.clone(), address)
        })
        .collect()
}

/// The address of the row named `name` on a page.
fn address_of(page: &[(String, RowAddress)], name: &str) -> RowAddress {
    page.iter()
        .find(|(row, _)| row == name)
        .unwrap_or_else(|| panic!("no row {name} on the page"))
        .1
        .clone()
}

/// The names of a table, in order.
async fn names_of(pool: &Pool, from: &str) -> Vec<Vec<Cell>> {
    common::rows(pool, &format!("SELECT name FROM {from} ORDER BY name")).await
}

/// A table without a key with the rows `a` and `b`, read as a page. Another session then deletes
/// `a`, VACUUM frees its place, and a new row `x` takes that place. Returns the address of `a`.
///
/// VACUUM frees a dead row only when no transaction that started before the delete is still open,
/// anywhere on the server. The other tests run at the same time on the same server, so the place
/// can stay taken for a moment. The function tries again until the new row takes the place, and
/// fails when that does not happen within the wait limit.
async fn reused_place(pool: &Pool, schema: &str) -> RowAddress {
    let heap = quote_ident(schema);
    common::run(
        pool,
        &format!(
            "CREATE TABLE {heap}.heap (name text); INSERT INTO {heap}.heap VALUES ('a'), ('b')"
        ),
    )
    .await;
    let old = address_of(&page_of(pool, schema, "heap").await, "a");
    common::run(pool, &format!("DELETE FROM {heap}.heap WHERE name = 'a'")).await;
    wait_until("the new row takes the place of the old one", async || {
        common::run(pool, &format!("VACUUM {heap}.heap")).await;
        common::run(pool, &format!("INSERT INTO {heap}.heap VALUES ('x')")).await;
        let taken = common::rows(
            pool,
            &format!("SELECT ctid::text FROM {heap}.heap WHERE name = 'x'"),
        )
        .await;
        if taken == [[text(&old.ctid)]] {
            return true;
        }
        // Remove the row again, so that the next try has the place free.
        common::run(pool, &format!("DELETE FROM {heap}.heap WHERE name = 'x'")).await;
        false
    })
    .await;
    old
}

const NOT_FOUND: &str = "Could not update a row: it was not found. Someone else may have changed or deleted it. Refresh and try again.";

#[tokio::test]
async fn an_update_with_the_address_of_a_reused_place_is_refused() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "apply_reused_update").await;
    let old = reused_place(&pool, &schema).await;
    let request = RowChanges {
        updates: vec![UpdateChange {
            key: address_key(&old),
            values: map(&[("name", text("changed"))]),
        }],
        ..changes(&schema, "heap")
    };
    let result = apply_changes(&pool, &request).await.expect("apply starts");
    assert!(!result.ok);
    assert_eq!(result.updated, 0);
    assert_eq!(result.error.expect("error").info.message, NOT_FOUND);
    let quoted = quote_ident(&schema);
    assert_eq!(
        names_of(&pool, &format!("{quoted}.heap")).await,
        [[text("b")], [text("x")]]
    );
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn a_delete_with_the_address_of_a_reused_place_is_refused() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "apply_reused_delete").await;
    let old = reused_place(&pool, &schema).await;
    let request = RowChanges {
        deletes: vec![DeleteChange {
            key: address_key(&old),
        }],
        ..changes(&schema, "heap")
    };
    let result = apply_changes(&pool, &request).await.expect("apply starts");
    assert!(!result.ok);
    assert_eq!(result.deleted, 0);
    let error = result.error.expect("error");
    assert_eq!(
        error.info.message,
        "Could not delete a row: it was not found. Someone else may have changed or deleted it. Refresh and try again."
    );
    let quoted = quote_ident(&schema);
    assert_eq!(
        names_of(&pool, &format!("{quoted}.heap")).await,
        [[text("b")], [text("x")]]
    );
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn an_address_of_an_unchanged_row_still_edits_after_vacuum() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "apply_vacuum").await;
    let heap = quote_ident(&schema);
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {heap}.heap (name text); INSERT INTO {heap}.heap VALUES ('a'), ('b')"
        ),
    )
    .await;
    let page = page_of(&pool, &schema, "heap").await;
    common::run(&pool, &format!("VACUUM (FREEZE) {heap}.heap")).await;
    let request = RowChanges {
        updates: vec![UpdateChange {
            key: address_key(&address_of(&page, "a")),
            values: map(&[("name", text("changed"))]),
        }],
        ..changes(&schema, "heap")
    };
    let result = apply_changes(&pool, &request).await.expect("apply starts");
    assert!(result.ok, "{:?}", result.error);
    assert_eq!(result.updated, 1);
    assert_eq!(
        names_of(&pool, &format!("{heap}.heap")).await,
        [[text("b")], [text("changed")]]
    );
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn an_edit_of_a_row_that_another_session_changed_is_refused() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "apply_changed").await;
    let heap = quote_ident(&schema);
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {heap}.heap (name text, note text); INSERT INTO {heap}.heap VALUES ('a', NULL)"
        ),
    )
    .await;
    let old = address_of(&page_of(&pool, &schema, "heap").await, "a");
    // Another column changes. The row is a new version with another address, and an address cannot
    // tell that it is still the same row, so the edit is refused.
    common::run(&pool, &format!("UPDATE {heap}.heap SET note = 'noted'")).await;
    let request = RowChanges {
        updates: vec![UpdateChange {
            key: address_key(&old),
            values: map(&[("name", text("changed"))]),
        }],
        ..changes(&schema, "heap")
    };
    let result = apply_changes(&pool, &request).await.expect("apply starts");
    assert!(!result.ok);
    assert_eq!(result.error.expect("error").info.message, NOT_FOUND);
    assert_eq!(
        names_of(&pool, &format!("{heap}.heap")).await,
        [[text("a")]]
    );
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn a_ctid_alone_is_refused_and_changes_nothing() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "apply_ctid_only").await;
    let heap = quote_ident(&schema);
    common::run(
        &pool,
        &format!("CREATE TABLE {heap}.nokey (name text); INSERT INTO {heap}.nokey VALUES ('a')"),
    )
    .await;
    let address = address_of(&page_of(&pool, &schema, "nokey").await, "a");
    let request = RowChanges {
        deletes: vec![DeleteChange {
            key: map(&[("ctid", text(&address.ctid))]),
        }],
        ..changes(&schema, "nokey")
    };
    let result = apply_changes(&pool, &request).await.expect("apply starts");
    assert!(!result.ok);
    assert_eq!(
        result.error.expect("error").info.message,
        "Missing tableoid for row"
    );
    assert_eq!(
        names_of(&pool, &format!("{heap}.nokey")).await,
        [[text("a")]]
    );
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn a_parent_and_its_child_without_a_key_are_told_apart_by_their_tableoid() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "apply_inherit_ctid").await;
    let heap = quote_ident(&schema);
    // Both rows are written in one transaction, so both are the first row of their table: they have
    // the same ctid and the same xmin, and only the table tells them apart.
    common::run(
        &pool,
        &format!(
            "BEGIN;\
             CREATE TABLE {heap}.parent (name text);\
             CREATE TABLE {heap}.child () INHERITS ({heap}.parent);\
             INSERT INTO {heap}.parent VALUES ('parent');\
             INSERT INTO {heap}.child VALUES ('child');\
             COMMIT"
        ),
    )
    .await;
    let page = page_of(&pool, &schema, "parent").await;
    let parent = address_of(&page, "parent");
    let child = address_of(&page, "child");
    assert_eq!((&parent.ctid, &parent.xmin), (&child.ctid, &child.xmin));
    assert_ne!(parent.tableoid, child.tableoid);

    // The row shown as the parent is deleted, and the row shown as the child is edited, through the
    // page of the parent. Each change touches exactly the row that was shown.
    let request = RowChanges {
        updates: vec![UpdateChange {
            key: address_key(&child),
            values: map(&[("name", text("child edited"))]),
        }],
        deletes: vec![DeleteChange {
            key: address_key(&parent),
        }],
        ..changes(&schema, "parent")
    };
    let result = apply_changes(&pool, &request).await.expect("apply starts");
    assert!(result.ok, "{:?}", result.error);
    assert_eq!((result.updated, result.deleted), (1, 1));
    assert_eq!(
        common::rows(&pool, &format!("SELECT name FROM ONLY {heap}.parent")).await,
        Vec::<Vec<Cell>>::new()
    );
    assert_eq!(
        common::rows(&pool, &format!("SELECT name FROM {heap}.child")).await,
        [[text("child edited")]]
    );
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn edits_a_table_without_a_primary_key_by_its_row_address() {
    let Some(pool) = common::pool() else {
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
    let page = page_of(&pool, &schema, "nokey").await;
    let request = RowChanges {
        updates: vec![UpdateChange {
            key: address_key(&address_of(&page, "first")),
            values: map(&[("name", text("first updated"))]),
        }],
        deletes: vec![DeleteChange {
            key: address_key(&address_of(&page, "second")),
        }],
        ..changes(&schema, "nokey")
    };
    let result = apply_changes(&pool, &request).await.expect("apply starts");
    assert!(result.ok, "{:?}", result.error);
    let names = common::rows(
        &pool,
        &format!(
            "SELECT name FROM {}.nokey ORDER BY name",
            quote_ident(&schema)
        ),
    )
    .await;
    assert_eq!(names, [[text("first updated")]]);
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn an_insert_without_values_uses_default_values() {
    let Some(pool) = common::pool() else {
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
        inserts: vec![InsertChange {
            values: BTreeMap::new(),
        }],
        ..changes(&schema, "t")
    };
    let result = apply_changes(&pool, &request).await.expect("apply starts");
    assert!(result.ok, "{:?}", result.error);
    assert_eq!(result.inserted, 1);
    let note = common::rows(
        &pool,
        &format!("SELECT note FROM {}.t", quote_ident(&schema)),
    )
    .await;
    assert_eq!(note, [[text("x")]]);
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn an_insert_that_a_trigger_skips_is_not_counted() {
    let Some(pool) = common::pool() else {
        return;
    };
    let schema = common::schema(&pool, "apply_trigger").await;
    common::run(
        &pool,
        &format!(
            "CREATE TABLE {s}.t (id int PRIMARY KEY);\
             CREATE FUNCTION {s}.skip() RETURNS trigger LANGUAGE plpgsql \
                 AS 'BEGIN RETURN NULL; END';\
             CREATE TRIGGER skip BEFORE INSERT ON {s}.t FOR EACH ROW \
                 WHEN (NEW.id > 1) EXECUTE FUNCTION {s}.skip()",
            s = quote_ident(&schema)
        ),
    )
    .await;
    let insert = |id| InsertChange {
        values: map(&[("id", text(id))]),
    };
    let request = RowChanges {
        inserts: vec![insert("1"), insert("2")],
        ..changes(&schema, "t")
    };
    let result = apply_changes(&pool, &request).await.expect("apply starts");
    assert!(result.ok, "{:?}", result.error);
    assert_eq!(result.inserted, 1);
    assert_eq!(common::count(&pool, &schema, "t").await, 1);
    common::drop_schema(&pool, &schema).await;
}

#[tokio::test]
async fn the_pool_keeps_its_connection_after_a_failed_apply() {
    let (Some(setup), Some(options)) = (common::pool(), common::options()) else {
        return;
    };
    let (pool, tasks) = common::tracked_pool(options);
    let schema = common::schema(&setup, "apply_pool").await;
    common::run(
        &setup,
        &format!(
            "CREATE TABLE {}.t (id int PRIMARY KEY, name text NOT NULL);\
             INSERT INTO {}.t VALUES (1, 'one')",
            quote_ident(&schema),
            quote_ident(&schema)
        ),
    )
    .await;
    let failing = RowChanges {
        updates: vec![UpdateChange {
            key: map(&[("id", text("1"))]),
            values: map(&[("name", Cell::Null)]),
        }],
        ..changes(&schema, "t")
    };
    let result = apply_changes(&pool, &failing).await.expect("apply starts");
    assert!(!result.ok);
    common::settle(&tasks).await;
    assert_eq!(pool.size(), 1);

    let working = RowChanges {
        updates: vec![UpdateChange {
            key: map(&[("id", text("1"))]),
            values: map(&[("name", text("two"))]),
        }],
        ..changes(&schema, "t")
    };
    let result = apply_changes(&pool, &working).await.expect("apply starts");
    assert!(result.ok, "{:?}", result.error);
    assert_eq!(pool.size(), 1);
    common::drop_schema(&setup, &schema).await;
}

#[tokio::test]
async fn apply_validation_messages_are_fixed() {
    let Some(pool) = common::pool() else {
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
    let unknown = RowChanges {
        updates: vec![UpdateChange {
            key: map(&[("id", text("1"))]),
            values: map(&[("nope", Cell::Null)]),
        }],
        ..changes(&schema, "t")
    };
    let result = apply_changes(&pool, &unknown).await.expect("apply starts");
    assert_eq!(
        result.error.expect("error").info.message,
        "Unknown column \"nope\""
    );

    let missing = changes(&schema, "missing");
    let result = apply_changes(&pool, &missing).await.expect("apply starts");
    assert_eq!(
        result.error.expect("error").info.message,
        format!("Relation {schema}.missing does not exist")
    );

    let missing_key = RowChanges {
        deletes: vec![DeleteChange {
            key: map(&[("name", text("x"))]),
        }],
        ..changes(&schema, "t")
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

#[test]
fn deserializes_the_grid_request_shape() {
    let json = r#"{
        "schema": "public",
        "table": "t",
        "updates": [{"key": {"id": "1"}, "values": {"name": "Ann", "note": null}}],
        "inserts": [{"values": {"name": "Bo", "active": true}}],
        "deletes": [{"key": {"id": null}}]
    }"#;
    let request: RowChanges = serde_json::from_str(json).expect("request shape");
    assert_eq!(
        request.updates[0].values.keys().next().map(String::as_str),
        Some("name")
    );
    assert_eq!(
        request.inserts[0].values.get("active"),
        Some(&Cell::Bool(true))
    );
    assert_eq!(request.deletes[0].key.get("id"), Some(&Cell::Null));
}
