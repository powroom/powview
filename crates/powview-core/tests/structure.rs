//! PostgreSQL integration tests for the structure problems: foreign keys without an index,
//! duplicate indexes, tables without a primary key and sequences that are almost used up.
//!
//! Set `POWVIEW_TEST_DATABASE_URL` to a superuser connection on a disposable server. Every test
//! creates a database of its own. Without the variable every test returns early.

mod common;

use powview_core::admin::structure::{
    DuplicateIndexes, ForeignKeyWithoutIndex, SequenceOwner, StructureReport, TableName,
    structure_report,
};
use powview_core::postgres::Connection;

/// The tables of the foreign keys without an index, in the order of the report.
fn tables(keys: &[ForeignKeyWithoutIndex]) -> Vec<&str> {
    keys.iter().map(|key| key.table.as_str()).collect()
}

#[tokio::test]
async fn a_foreign_key_needs_an_index_that_starts_with_all_its_columns() {
    let Some(name) = common::database("structure_fk_index").await else {
        return;
    };
    let mut connection = common::connect_to(&name).await.expect("the new database");
    common::run_all(
        &mut connection,
        &[
            "CREATE TABLE parents (id integer PRIMARY KEY)",
            "CREATE TABLE covered (id integer PRIMARY KEY, parent_id integer REFERENCES parents (id))",
            "CREATE INDEX covered_parent_idx ON covered (parent_id)",
            "CREATE TABLE partial (id integer PRIMARY KEY, parent_id integer REFERENCES parents (id))",
            "CREATE INDEX partial_parent_idx ON partial (parent_id) WHERE id > 0",
            "CREATE TABLE pair_targets (x integer, y integer, PRIMARY KEY (x, y))",
            "CREATE TABLE pairs (id integer PRIMARY KEY, a integer, b integer, FOREIGN KEY (a, b) REFERENCES pair_targets (x, y))",
            "CREATE INDEX pairs_idx ON pairs (b, a)",
            "CREATE TABLE short (id integer PRIMARY KEY, a integer, b integer, FOREIGN KEY (a, b) REFERENCES pair_targets (x, y))",
            "CREATE INDEX short_idx ON short (a)",
            "CREATE TABLE covered_with_more (id integer PRIMARY KEY, parent_id integer REFERENCES parents (id))",
            "CREATE INDEX covered_with_more_idx ON covered_with_more (parent_id, id)",
        ],
    )
    .await;

    let report = report(&mut connection).await;
    let keys = report.foreign_keys_without_index;
    assert_eq!(tables(&keys), ["partial", "short"], "{keys:?}");
    assert_eq!(keys[0].schema, "public");
    assert_eq!(keys[0].columns, ["parent_id"]);
    assert_eq!(keys[0].referenced_schema, "public");
    assert_eq!(keys[0].referenced_table, "parents");
    assert_eq!(keys[1].columns, ["a", "b"]);
    assert_eq!(keys[1].referenced_table, "pair_targets");
    assert_eq!(keys[1].estimated_rows, None, "never analyzed");

    connection.close().await;
    common::drop_database(&name).await;
}

#[tokio::test]
async fn partitions_are_left_out_and_the_largest_tables_come_first() {
    let Some(name) = common::database("structure_fk_order").await else {
        return;
    };
    let mut connection = common::connect_to(&name).await.expect("the new database");
    common::run_all(
        &mut connection,
        &[
            "CREATE TABLE targets (id integer PRIMARY KEY)",
            "CREATE TABLE small (id integer PRIMARY KEY, target_id integer REFERENCES targets (id))",
            "CREATE TABLE big (id integer PRIMARY KEY, target_id integer REFERENCES targets (id))",
            "INSERT INTO small SELECT g, NULL FROM generate_series(1, 10) g",
            "INSERT INTO big SELECT g, NULL FROM generate_series(1, 1000) g",
            "ANALYZE small",
            "ANALYZE big",
            "CREATE TABLE measured (id integer, target_id integer REFERENCES targets (id)) PARTITION BY RANGE (id)",
            "CREATE TABLE measured_1 PARTITION OF measured FOR VALUES FROM (0) TO (100)",
        ],
    )
    .await;

    let report = report(&mut connection).await;
    let keys = report.foreign_keys_without_index;
    // The key of the partition is a copy of the key of its parent, so only the parent is listed.
    assert_eq!(tables(&keys), ["big", "small", "measured"], "{keys:?}");
    assert_eq!(keys[0].estimated_rows, Some(1000));
    assert_eq!(keys[1].estimated_rows, Some(10));
    assert_eq!(
        keys[2].estimated_rows, None,
        "a partitioned table is never analyzed"
    );

    connection.close().await;
    common::drop_database(&name).await;
}

#[tokio::test]
async fn indexes_that_do_the_same_thing_are_grouped_with_the_constraint_first() {
    let Some(name) = common::database("structure_duplicates").await else {
        return;
    };
    let mut connection = common::connect_to(&name).await.expect("the new database");
    common::run_all(
        &mut connection,
        &[
            "CREATE TABLE dup (id integer PRIMARY KEY, a integer UNIQUE, b integer)",
            "CREATE UNIQUE INDEX dup_a_again ON dup (a)",
            "CREATE INDEX dup_b_first ON dup (b)",
            "CREATE INDEX dup_b_second ON dup (b)",
            // Not the same: a predicate, an option, an access method.
            "CREATE INDEX dup_b_partial ON dup (b) WHERE id > 0",
            "CREATE INDEX dup_b_desc ON dup (b DESC)",
            "CREATE INDEX dup_b_hash ON dup USING hash (b)",
            // The same expression and predicate, with names of other lengths.
            "CREATE TABLE people (id integer PRIMARY KEY, email text, active boolean)",
            "CREATE INDEX people_a ON people (lower(email)) WHERE active",
            "CREATE INDEX people_email_in_lower_case ON people (lower(email)) WHERE active",
            "CREATE INDEX people_email_in_upper_case ON people (upper(email)) WHERE active",
            "CREATE INDEX people_email_of_all ON people (lower(email))",
            // A partitioned table whose index is attached to the partitions is not listed.
            "CREATE TABLE parted (id integer, b integer) PARTITION BY RANGE (id)",
            "CREATE TABLE parted_1 PARTITION OF parted FOR VALUES FROM (0) TO (10)",
            "CREATE INDEX parted_b ON parted (b)",
        ],
    )
    .await;

    let report = report(&mut connection).await;
    assert_eq!(
        report.duplicate_indexes,
        [
            DuplicateIndexes {
                schema: "public".to_owned(),
                table: "dup".to_owned(),
                columns: "a".to_owned(),
                indexes: vec!["dup_a_key".to_owned(), "dup_a_again".to_owned()],
            },
            DuplicateIndexes {
                schema: "public".to_owned(),
                table: "dup".to_owned(),
                columns: "b".to_owned(),
                indexes: vec!["dup_b_first".to_owned(), "dup_b_second".to_owned()],
            },
            DuplicateIndexes {
                schema: "public".to_owned(),
                table: "people".to_owned(),
                columns: "lower(email)".to_owned(),
                indexes: vec![
                    "people_a".to_owned(),
                    "people_email_in_lower_case".to_owned(),
                ],
            },
        ]
    );

    connection.close().await;
    common::drop_database(&name).await;
}

#[tokio::test]
async fn tables_without_a_primary_key_are_listed_but_not_partitions_or_temporary_tables() {
    let Some(name) = common::database("structure_primary_key").await else {
        return;
    };
    let mut connection = common::connect_to(&name).await.expect("the new database");
    common::run_all(
        &mut connection,
        &[
            "CREATE TABLE with_key (id integer PRIMARY KEY)",
            "CREATE TABLE no_key (id integer)",
            "CREATE TABLE parted_no_key (id integer) PARTITION BY RANGE (id)",
            "CREATE TABLE parted_no_key_1 PARTITION OF parted_no_key FOR VALUES FROM (0) TO (10)",
            "CREATE TEMP TABLE temp_no_key (id integer)",
        ],
    )
    .await;

    let report = report(&mut connection).await;
    assert_eq!(
        report.without_primary_key,
        [
            TableName {
                schema: "public".to_owned(),
                table: "no_key".to_owned(),
            },
            TableName {
                schema: "public".to_owned(),
                table: "parted_no_key".to_owned(),
            },
        ]
    );

    connection.close().await;
    common::drop_database(&name).await;
}

#[tokio::test]
async fn sequences_that_are_mostly_used_are_listed() {
    let Some(name) = common::database("structure_sequences").await else {
        return;
    };
    let mut connection = common::connect_to(&name).await.expect("the new database");
    common::run_all(
        &mut connection,
        &[
            // Used to 80 of 100: 79 of the 99 steps from the start.
            "CREATE SEQUENCE up_small AS smallint MAXVALUE 100",
            "SELECT setval('up_small', 80)",
            // Half used: below the limit of the report.
            "CREATE SEQUENCE up_low MAXVALUE 100",
            "SELECT setval('up_low', 50)",
            // Cycling sequences never run out.
            "CREATE SEQUENCE up_cycle MAXVALUE 100 CYCLE",
            "SELECT setval('up_cycle', 99)",
            // Never used: last_value is NULL.
            "CREATE SEQUENCE up_unused MAXVALUE 10",
            // The sequence allows the bigint range, but the column is a smallint.
            "CREATE SEQUENCE owned_big",
            "CREATE TABLE owned_small (id smallint NOT NULL DEFAULT nextval('owned_big'))",
            "ALTER SEQUENCE owned_big OWNED BY owned_small.id",
            "SELECT setval('owned_big', 26000)",
            // Descending: it runs from -1 down to its minimum of -100.
            "CREATE SEQUENCE down_seq INCREMENT -1 START -1 MINVALUE -100 MAXVALUE -1",
            "SELECT setval('down_seq', -90)",
        ],
    )
    .await;

    let report = report(&mut connection).await;
    let names: Vec<&str> = report
        .sequences
        .iter()
        .map(|sequence| sequence.name.as_str())
        .collect();
    assert_eq!(
        names,
        ["down_seq", "up_small", "owned_big"],
        "{:?}",
        report.sequences
    );

    let [down, small, owned] = report.sequences.as_slice() else {
        unreachable!("three sequences were checked above");
    };
    assert_eq!(down.owner, None);
    assert_eq!(down.last_value, -90);
    assert_eq!(down.limit, -100);
    assert!((down.share - 89.0 / 99.0).abs() < 1e-9, "{down:?}");
    assert_eq!(small.owner, None);
    assert_eq!(small.last_value, 80);
    assert_eq!(small.limit, 100);
    assert!((small.share - 79.0 / 99.0).abs() < 1e-9, "{small:?}");
    assert_eq!(owned.last_value, 26_000);
    assert_eq!(
        owned.limit, 32_767,
        "the column type is smaller than the sequence"
    );
    assert!(
        (owned.share - 25_999.0 / 32_766.0).abs() < 1e-9,
        "{owned:?}"
    );
    assert_eq!(
        owned.owner,
        Some(SequenceOwner {
            schema: "public".to_owned(),
            table: "owned_small".to_owned(),
            column: "id".to_owned(),
            column_type: "smallint".to_owned(),
        })
    );

    connection.close().await;
    common::drop_database(&name).await;
}

/// The structure report of the connection's database.
async fn report(connection: &mut Connection) -> StructureReport {
    structure_report(connection).await.expect("the report")
}
