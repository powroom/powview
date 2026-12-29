//! Integration tests for `compare_data`: the rows of a table between two databases of the test
//! server. They need `POWVIEW_TEST_DATABASE_URL` (see `common`), and skip when it is not set.
//!
//! Each test creates two databases, and drops them at the end.

mod common;

use powview_core::admin::error::AdminError;
use powview_core::postgres::Connection;
use powview_core::query::compare_data::{CompareError, Side, TableComparison, compare_tables};
use powview_core::query::literal::quote_ident;

/// Runs `test` with two databases, where `left_setup` and `right_setup` make the data. The
/// databases are dropped at the end, also when the test fails.
async fn with_databases(
    tag: &str,
    left_setup: &str,
    right_setup: &str,
    test: impl AsyncFnOnce(String, String),
) {
    let Some(left) = common::database(&format!("{tag}_left")).await else {
        return;
    };
    let right = common::database(&format!("{tag}_right"))
        .await
        .expect("the test database is configured");
    let (own_left, own_right) = (left.clone(), right.clone());
    let cleanup = async {
        common::drop_database(&left).await;
        common::drop_database(&right).await;
    };
    common::with_cleanup(
        async move {
            for (database, setup) in [(&own_left, left_setup), (&own_right, right_setup)] {
                if setup.trim().is_empty() {
                    continue;
                }
                let pool = common::pool_for(database).expect("the test database is configured");
                common::run(&pool, setup).await;
            }
            test(own_left, own_right).await;
        },
        cleanup,
    )
    .await;
}

/// Compares a table of two databases, with the condition of the agent when there is one.
async fn compare(
    left: &str,
    right: &str,
    table: &str,
    condition: Option<&str>,
) -> Result<TableComparison, CompareError> {
    let mut left: Connection = common::connect_to(left)
        .await
        .expect("the test database is configured");
    let mut right: Connection = common::connect_to(right)
        .await
        .expect("the test database is configured");
    compare_tables(&mut left, &mut right, table, condition).await
}

/// The comparison of a table that must work.
async fn comparison(left: &str, right: &str, table: &str) -> TableComparison {
    compare(left, right, table, None)
        .await
        .unwrap_or_else(|error| panic!("the comparison failed: {error:?}"))
}

/// The side and the error of a failure of one side.
fn side_failure(error: CompareError) -> (Side, AdminError) {
    match error {
        CompareError::Side(side, error) => (side, *error),
        other => panic!("{other:?}"),
    }
}

/// The keys of a difference as text, one row of key values for each key.
fn keys(values: &[&[&str]]) -> Vec<Vec<String>> {
    values
        .iter()
        .map(|key| key.iter().map(|value| (*value).to_owned()).collect())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn equal_rows_in_another_physical_order_are_the_same() {
    let setup = "CREATE TABLE items (id int PRIMARY KEY, note text, qty int);";
    let fill = "INSERT INTO items SELECT g, 'n' || g, g % 7 FROM generate_series(1, 500) g;";
    let reversed =
        "INSERT INTO items SELECT g, 'n' || g, g % 7 FROM generate_series(500, 1, -1) g;";
    let left_setup = format!("{setup} {fill}");
    let right_setup = format!("{setup} {reversed}");
    with_databases(
        "cmp_order",
        &left_setup,
        &right_setup,
        async |left, right| {
            let found = comparison(&left, &right, "items").await;
            assert_eq!(found.differ.count, 0);
            assert_eq!(found.only_left.count, 0);
            assert_eq!(found.only_right.count, 0);
            assert!(!found.differ.at_least);
            assert_eq!((found.left_rows, found.right_rows), (500, 500));
            assert_eq!(found.compared_columns, ["id", "note", "qty"]);
            assert_eq!(found.key, ["id"]);
            assert_eq!(found.table, "public.items");
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn changed_missing_and_extra_rows_are_listed_by_key() {
    let setup = "CREATE TABLE items (id int PRIMARY KEY, note text, qty int);
        INSERT INTO items SELECT g, 'n' || g, g FROM generate_series(1, 10) g;";
    let right_setup = "CREATE TABLE items (id int PRIMARY KEY, note text, qty int);
        INSERT INTO items SELECT g, CASE WHEN g = 3 THEN 'x' ELSE 'n' || g END, CASE WHEN g = 5 THEN 0 ELSE g END
          FROM generate_series(1, 10) g WHERE g <> 4;
        INSERT INTO items VALUES (11, 'extra', 1);";
    with_databases("cmp_changed", setup, right_setup, async |left, right| {
        let found = comparison(&left, &right, "items").await;
        assert_eq!(found.differ.count, 2);
        assert_eq!(found.differ.samples, keys(&[&["3"], &["5"]]));
        assert_eq!(found.only_left.count, 1);
        assert_eq!(found.only_left.samples, keys(&[&["4"]]));
        assert_eq!(found.only_right.count, 1);
        assert_eq!(found.only_right.samples, keys(&[&["11"]]));
        assert_eq!((found.left_rows, found.right_rows), (10, 10));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn keys_are_in_the_order_of_their_type() {
    let left = "CREATE TABLE t (a int, b int, v text, PRIMARY KEY (a, b));
        INSERT INTO t VALUES (10, 1, 'x'), (9, 10, 'x'), (9, 9, 'x')";
    let right = "CREATE TABLE t (a int, b int, v text, PRIMARY KEY (a, b));
        INSERT INTO t VALUES (10, 1, 'y'), (9, 10, 'y'), (9, 9, 'y')";
    with_databases("cmp_order", left, right, async |left, right| {
        let found = comparison(&left, &right, "t").await;
        let expected = keys(&[&["9", "9"], &["9", "10"], &["10", "1"]]);
        assert_eq!(found.differ.samples, expected);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn null_and_an_empty_text_are_different() {
    let setup = "CREATE TABLE notes (id int PRIMARY KEY, body text);
        INSERT INTO notes VALUES (1, NULL), (2, 'a');";
    let right = "CREATE TABLE notes (id int PRIMARY KEY, body text);
        INSERT INTO notes VALUES (1, ''), (2, 'a');";
    with_databases("cmp_null", setup, right, async |left, right| {
        let found = comparison(&left, &right, "notes").await;
        assert_eq!(found.differ.samples, keys(&[&["1"]]));
        assert_eq!(found.differ.count, 1);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_composite_key_names_every_column() {
    let table =
        "CREATE TABLE lines (order_id int, line int, qty int, PRIMARY KEY (order_id, line));";
    let left = format!("{table} INSERT INTO lines VALUES (17, 1, 1), (17, 2, 2), (18, 1, 1);");
    let right = format!("{table} INSERT INTO lines VALUES (17, 1, 1), (17, 2, 5), (18, 2, 1);");
    with_databases("cmp_composite", &left, &right, async |left, right| {
        let found = comparison(&left, &right, "lines").await;
        assert_eq!(found.key, ["order_id", "line"]);
        assert_eq!(found.differ.samples, keys(&[&["17", "2"]]));
        assert_eq!(found.only_left.samples, keys(&[&["18", "1"]]));
        assert_eq!(found.only_right.samples, keys(&[&["18", "2"]]));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_text_key_with_a_tab_and_a_line_break_is_kept_as_it_is() {
    let table = "CREATE TABLE codes (code text PRIMARY KEY, qty int);";
    let left = format!(r"{table} INSERT INTO codes VALUES (E'a\tb\nc', 1), ('plain', 2);");
    let right = format!(r"{table} INSERT INTO codes VALUES (E'a\tb\nc', 9), ('plain', 2);");
    with_databases("cmp_text_key", &left, &right, async |left, right| {
        let found = comparison(&left, &right, "codes").await;
        assert_eq!(found.differ.count, 1);
        assert_eq!(found.differ.samples, keys(&[&["a\tb\nc"]]));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_table_without_a_usable_key_is_refused_on_its_side() {
    let without_key = "CREATE TABLE loose (a int, b int); INSERT INTO loose VALUES (1, 2);";
    let nullable = "CREATE TABLE loose (a int, b int); INSERT INTO loose VALUES (1, 2);
        CREATE UNIQUE INDEX loose_a ON loose (a);";
    let keyed = "CREATE TABLE loose (a int PRIMARY KEY, b int); INSERT INTO loose VALUES (1, 2);";
    let message =
        "compare_data needs a primary key or a unique index without NULL on public.loose.";
    with_databases("cmp_no_key", without_key, keyed, async |left, right| {
        let error = compare(&left, &right, "loose", None).await.unwrap_err();
        let (Side::Left, AdminError::Refused(found)) = side_failure(error) else {
            panic!("not a refusal of that side");
        };
        assert_eq!(found, message);
    })
    .await;
    with_databases("cmp_null_key", nullable, keyed, async |left, right| {
        let error = compare(&left, &right, "loose", None).await.unwrap_err();
        let (Side::Left, AdminError::Refused(found)) = side_failure(error) else {
            panic!("not a refusal of that side");
        };
        assert_eq!(found, message);
    })
    .await;
    with_databases(
        "cmp_right_no_key",
        keyed,
        without_key,
        async |left, right| {
            let error = compare(&left, &right, "loose", None).await.unwrap_err();
            let (Side::Right, AdminError::Refused(found)) = side_failure(error) else {
                panic!("not a refusal of that side");
            };
            assert_eq!(found, message);
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_unique_index_without_null_is_the_key() {
    let setup = "CREATE TABLE tags (code text NOT NULL, qty int);
        CREATE UNIQUE INDEX tags_code ON tags (code);
        INSERT INTO tags VALUES ('a', 1), ('b', 2);";
    let right = "CREATE TABLE tags (code text NOT NULL, qty int);
        CREATE UNIQUE INDEX tags_code ON tags (code);
        INSERT INTO tags VALUES ('b', 2), ('a', 3);";
    with_databases("cmp_unique", setup, right, async |left, right| {
        let found = comparison(&left, &right, "tags").await;
        assert_eq!(found.key, ["code"]);
        assert_eq!(found.differ.samples, keys(&[&["a"]]));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_keys_must_be_the_same_on_both_sides() {
    let left = "CREATE TABLE keys_of (id int PRIMARY KEY, v int);";
    let right = "CREATE TABLE keys_of (code text PRIMARY KEY, id int);";
    with_databases("cmp_keys", left, right, async |left, right| {
        let error = compare(&left, &right, "keys_of", None).await.unwrap_err();
        let CompareError::Refused(message) = error else {
            panic!("{error:?}");
        };
        assert_eq!(
            message,
            "compare_data needs the same key on both sides: left has (id), right has (code)."
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_view_is_refused() {
    let view = "CREATE TABLE base (id int PRIMARY KEY); CREATE VIEW shown AS SELECT id FROM base;";
    let table = "CREATE TABLE shown (id int PRIMARY KEY);";
    with_databases("cmp_view", view, table, async |left, right| {
        let error = compare(&left, &right, "shown", None).await.unwrap_err();
        let (Side::Left, AdminError::Refused(message)) = side_failure(error) else {
            panic!("not a refusal of that side");
        };
        assert_eq!(
            message,
            "compare_data compares tables, and public.shown is a view."
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_table_that_one_side_lacks_is_not_found_there() {
    let setup = "CREATE TABLE only_here (id int PRIMARY KEY);";
    with_databases("cmp_missing", setup, "", async |left, right| {
        let error = compare(&left, &right, "only_here", None).await.unwrap_err();
        assert!(matches!(
            side_failure(error),
            (Side::Right, AdminError::NotFound(_))
        ));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn columns_are_compared_by_name_in_the_order_of_the_left_side() {
    let left = "CREATE TABLE cols (id int PRIMARY KEY, a text, b int);
        INSERT INTO cols VALUES (1, 'x', 10), (2, 'y', 20);";
    let right = "CREATE TABLE cols (b int, a text, id int PRIMARY KEY);
        INSERT INTO cols VALUES (10, 'x', 1), (99, 'y', 2);";
    with_databases("cmp_order_cols", left, right, async |left, right| {
        let found = comparison(&left, &right, "cols").await;
        assert_eq!(found.compared_columns, ["id", "a", "b"]);
        assert_eq!(found.differ.samples, keys(&[&["2"]]));
        assert_eq!(found.differ.count, 1);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_column_that_one_side_has_is_reported_and_not_compared() {
    let left = "CREATE TABLE wide (id int PRIMARY KEY, v int); INSERT INTO wide VALUES (1, 1);";
    let right = "CREATE TABLE wide (id int PRIMARY KEY, v int, extra text);
        INSERT INTO wide VALUES (1, 1, 'only here');";
    with_databases("cmp_extra", left, right, async |left, right| {
        let found = comparison(&left, &right, "wide").await;
        assert_eq!(found.compared_columns, ["id", "v"]);
        assert!(found.only_left_columns.is_empty());
        assert_eq!(found.only_right_columns, ["extra"]);
        assert_eq!(found.differ.count, 0);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_condition_selects_the_rows_on_both_sides() {
    let setup = "CREATE TABLE picks (id int PRIMARY KEY, v int);
        INSERT INTO picks SELECT g, g FROM generate_series(1, 10) g;";
    let right = "CREATE TABLE picks (id int PRIMARY KEY, v int);
        INSERT INTO picks SELECT g, CASE WHEN g IN (2, 8) THEN -g ELSE g END FROM generate_series(1, 10) g;";
    with_databases("cmp_where", setup, right, async |left, right| {
        let found = compare(&left, &right, "picks", Some("id > 5"))
            .await
            .expect("the comparison works");
        assert_eq!(found.differ.samples, keys(&[&["8"]]));
        assert_eq!(found.differ.count, 1);
        assert_eq!((found.left_rows, found.right_rows), (5, 5));

        let error = compare(&left, &right, "picks", Some("no_such_column > 1"))
            .await
            .unwrap_err();
        assert!(
            matches!(side_failure(error), (_, AdminError::Postgres(e)) if e.code() == Some("42703"))
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hidden_commit_in_the_condition_is_refused_and_nothing_is_created() {
    let setup = "CREATE TABLE guarded (id int PRIMARY KEY);";
    with_databases("cmp_smuggled", setup, setup, async |left, right| {
        let error = compare(&left, &right, "guarded", Some(common::SMUGGLED))
            .await
            .unwrap_err();
        assert!(
            matches!(side_failure(error), (_, AdminError::Postgres(e)) if e.code() == Some("42601"))
        );
        for database in [&left, &right] {
            let pool = common::pool_for(database).expect("the test database is configured");
            assert!(!common::table_exists(&pool, common::SMUGGLED_TABLE).await);
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn timestamps_and_dates_are_compared_in_utc_and_iso_on_both_sides() {
    let setup = "CREATE TABLE events (id int PRIMARY KEY, at timestamptz, day date);
        INSERT INTO events VALUES (1, '2026-01-01 10:00:00+00', '2026-01-01');";
    with_databases("cmp_time", setup, setup, async |left, right| {
        // The sessions of the left database show the values in another time zone and date style.
        let pool = common::pool_for(&left).expect("the test database is configured");
        common::run(
            &pool,
            &format!(
                "ALTER DATABASE {name} SET TimeZone = 'Asia/Tokyo';
                 ALTER DATABASE {name} SET DateStyle = 'German';",
                name = quote_ident(&left)
            ),
        )
        .await;
        // A new session of the left database starts with the other settings, so the test shows them.
        let zone = common::rows(
            &common::pool_for(&left).expect("the test database is configured"),
            "SHOW TimeZone",
        )
        .await;
        assert_eq!(zone, vec![vec![common::text("Asia/Tokyo")]]);
        let found = comparison(&left, &right, "events").await;
        assert_eq!(found.differ.count, 0);
        assert_eq!(found.only_left.count, 0);
        assert_eq!(found.only_right.count, 0);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn numeric_values_compare_by_their_text() {
    let left = "CREATE TABLE prices (id int PRIMARY KEY, amount numeric);
        INSERT INTO prices VALUES (1, 1.0), (2, 2.5);";
    let right = "CREATE TABLE prices (id int PRIMARY KEY, amount numeric);
        INSERT INTO prices VALUES (1, 1.00), (2, 2.50);";
    with_databases("cmp_numeric", left, right, async |left, right| {
        // 1.0 and 1.00 are equal numbers, but their texts differ, and the comparison reports it.
        let found = comparison(&left, &right, "prices").await;
        assert_eq!(found.differ.samples, keys(&[&["1"], &["2"]]));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn jsonb_compares_by_its_normal_form_and_floats_by_their_value() {
    let left = "CREATE TABLE docs (id int PRIMARY KEY, body jsonb, ratio float8);
        INSERT INTO docs VALUES (1, '{\"a\": 1, \"b\": [1, 2]}', 2.5), (2, '{}', 0.1);";
    let right = "CREATE TABLE docs (id int PRIMARY KEY, body jsonb, ratio float8);
        INSERT INTO docs VALUES (1, '{\"b\":[1,2],\"a\":1}', 2.5), (2, '{}', 0.1000000000000001);";
    with_databases("cmp_jsonb", left, right, async |left, right| {
        let found = comparison(&left, &right, "docs").await;
        assert_eq!(found.differ.samples, keys(&[&["2"]]));
        assert_eq!(found.differ.count, 1);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn twenty_thousand_rows_with_one_change_show_that_change() {
    let setup = "CREATE TABLE big (id int PRIMARY KEY, note text);
        INSERT INTO big SELECT g, 'n' || g FROM generate_series(1, 20000) g;";
    let right = "CREATE TABLE big (id int PRIMARY KEY, note text);
        INSERT INTO big SELECT g, CASE WHEN g = 12345 THEN 'changed' ELSE 'n' || g END FROM generate_series(1, 20000) g;";
    with_databases("cmp_big", setup, right, async |left, right| {
        let found = comparison(&left, &right, "big").await;
        assert_eq!((found.left_rows, found.right_rows), (20_000, 20_000));
        assert_eq!(found.differ.count, 1);
        assert_eq!(found.differ.samples, keys(&[&["12345"]]));
        assert!(!found.differ.at_least);
    })
    .await;
}

/// A sort of these rows does not fit in `work_mem`, and it fails here because it may not write a
/// file.
#[tokio::test(flavor = "multi_thread")]
async fn a_large_table_is_compared_without_a_sort_on_disk() {
    let setup = "CREATE TABLE big (id int PRIMARY KEY, note text);
        INSERT INTO big SELECT g, 'n' || g FROM generate_series(1, 200000) g;
        ANALYZE big;";
    with_databases("cmp_memory", setup, setup, async |left, right| {
        let mut left = common::connect_to(&left).await.expect("connects");
        let mut right = common::connect_to(&right).await.expect("connects");
        for connection in [&mut left, &mut right] {
            common::execute(connection, "SET temp_file_limit = 0").await;
        }
        let found = compare_tables(&mut left, &mut right, "big", None)
            .await
            .expect("the comparison needs no files");
        assert_eq!((found.left_rows, found.right_rows), (200_000, 200_000));
        assert_eq!(found.differ.count, 0);
    })
    .await;
}

/// The condition makes the time limit of the next statement short, because a test does not wait for
/// the 15 seconds.
#[tokio::test(flavor = "multi_thread")]
async fn a_comparison_that_takes_too_long_says_how_to_read_less() {
    let left = "CREATE TABLE t (id int PRIMARY KEY, note text); INSERT INTO t VALUES (1, 'a')";
    let right = "CREATE TABLE t (id int PRIMARY KEY, note text); INSERT INTO t VALUES (1, 'b')";
    with_databases("cmp_slow", left, right, async |left, right| {
        let slow =
            "set_config('statement_timeout', '50', true) <> '' AND pg_sleep(0.2) IS NOT NULL";
        let error = compare(&left, &right, "t", Some(slow))
            .await
            .expect_err("the second statement is too slow");
        assert_eq!(
            side_failure(error).1.to_string(),
            "The comparison takes longer than 15 seconds. Compare a part of the rows with `where`."
        );
    })
    .await;
}
