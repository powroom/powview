//! Integration tests for the profile of a table. They need `POWVIEW_TEST_DATABASE_URL` (see `common`).

mod common;

use powview_core::admin::error::AdminError;
use powview_core::admin::introspect::RelationKind;
use powview_core::admin::lookup::require_relation;
use powview_core::admin::profile::{
    ColumnProfile, Distinct, TableProfile, profile_exact, profile_from_statistics,
};
use powview_core::postgres::Connection;
use powview_core::query::steps::{Skipped, Steps};

/// The table of most types. 200 rows, so that ANALYZE reads all of them.
const FACTS: &[&str] = &[
    "CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy')",
    "CREATE DOMAIN positive_int AS integer CHECK (VALUE > 0)",
    "CREATE TABLE facts (id integer PRIMARY KEY, amount numeric(14,2), flag boolean, mood mood,
        ident uuid, doc jsonb, raw json, tags text[], only_null text, coupon text, dup integer,
        grade positive_int, at_time timestamptz)",
    "INSERT INTO facts SELECT g,
        CASE WHEN g <= 150 THEN g ELSE 999999.99 END,
        g % 3 = 0,
        CASE WHEN g % 2 = 0 THEN 'happy' WHEN g % 4 = 1 THEN 'ok' ELSE 'sad' END::mood,
        md5(g::text)::uuid,
        jsonb_build_object('n', g % 3),
        CASE WHEN g % 2 = 0 THEN NULL ELSE json_build_object('n', g) END,
        ARRAY['x'],
        NULL,
        CASE WHEN g % 5 = 0 THEN 'SAVE10' END,
        g % 50,
        g % 4 + 1,
        timestamptz '2026-01-01 00:00:00+00' + g * interval '1 hour'
     FROM generate_series(1, 200) g",
    "ANALYZE facts",
];

/// The profile of a table from `pg_stats`, by the name in SQL.
async fn from_statistics(connection: &mut Connection, name: &str) -> TableProfile {
    let relation = require_relation(connection, name)
        .await
        .expect("the table exists");
    profile_from_statistics(connection, &relation)
        .await
        .expect("the profile is read")
}

/// The profile of a table from a count, by the name in SQL.
async fn count_all(connection: &mut Connection, name: &str) -> TableProfile {
    let relation = require_relation(connection, name)
        .await
        .expect("the table exists");
    let mut steps = Steps::new(connection);
    profile_exact(&mut steps, &relation)
        .await
        .expect("the profile is counted")
}

/// The column of a profile.
fn column<'a>(profile: &'a TableProfile, name: &str) -> &'a ColumnProfile {
    profile
        .columns
        .iter()
        .find(|column| column.name == name)
        .unwrap_or_else(|| panic!("no column {name}"))
}

/// The values of a column with their shares, as text pairs that can be compared.
fn listed(column: &ColumnProfile) -> Vec<(String, f64)> {
    column.common.clone()
}

/// Whether two shares are the same within the precision of the statistics.
fn same_share(found: f64, expected: f64) -> bool {
    (found - expected).abs() < 1e-6
}

#[tokio::test]
async fn statistics_describe_each_type() {
    let Some(name) = common::database("profile_types").await else {
        return;
    };
    common::with_cleanup(
        async {
            let mut connection = common::connect_to(&name).await.expect("the new database");
            common::run_all(&mut connection, FACTS).await;
            let profile = from_statistics(&mut connection, "facts").await;

            assert_eq!(profile.rows, Some(200));
            assert!(profile.analyzed && !profile.exact);
            assert_eq!(profile.kind, RelationKind::Table);

            let id = column(&profile, "id");
            assert!(id.unique);
            assert_eq!(id.distinct, Some(Distinct::Estimate(200)));
            assert_eq!(id.low.as_deref(), Some("1"));
            assert_eq!(id.high.as_deref(), Some("200"));

            let amount = column(&profile, "amount");
            assert_eq!(amount.null_share, Some(0.0));
            assert!(!amount.unique);
            assert_eq!(amount.type_name, "numeric(14,2)");

            let flag = column(&profile, "flag");
            let mut names: Vec<String> = listed(flag).into_iter().map(|(value, _)| value).collect();
            names.sort();
            assert_eq!(names, ["f", "t"]);

            let mood = listed(column(&profile, "mood"));
            let shares: Vec<(&str, f64)> = mood
                .iter()
                .map(|(value, share)| (value.as_str(), *share))
                .collect();
            assert_eq!(shares.len(), 3);
            assert_eq!(shares[0].0, "happy");
            assert!(same_share(shares[0].1, 0.5));
            assert!(same_share(shares[1].1 + shares[2].1, 0.5));

            let ident = column(&profile, "ident");
            assert!(ident.low.is_some() && ident.high.is_some());
            assert!(listed(ident).is_empty());

            let doc = listed(column(&profile, "doc"));
            assert_eq!(doc.len(), 3, "{doc:?}");

            let raw = column(&profile, "raw");
            assert!(raw.null_share.is_some_and(|share| same_share(share, 0.5)));
            assert_eq!(raw.distinct, None);
            assert!(raw.common.is_empty() && raw.low.is_none() && raw.high.is_none());

            let tags = listed(column(&profile, "tags"));
            assert_eq!(tags.len(), 1);
            assert_eq!(tags[0].0, "{x}");
            assert!(same_share(tags[0].1, 1.0));

            let only_null = column(&profile, "only_null");
            assert_eq!(only_null.null_share, Some(1.0));
            assert_eq!(only_null.distinct, None);

            let coupon = column(&profile, "coupon");
            assert!(
                coupon
                    .null_share
                    .is_some_and(|share| same_share(share, 0.8))
            );
            let coupon = listed(coupon);
            assert_eq!(coupon.len(), 1);
            assert_eq!(coupon[0].0, "SAVE10");
            assert!(same_share(coupon[0].1, 0.2));

            let dup = column(&profile, "dup");
            assert!(!dup.unique, "a column with duplicates is never unique");
            assert_eq!(dup.distinct, Some(Distinct::Estimate(50)));
            assert!(dup.common.is_empty());

            let at_time = column(&profile, "at_time");
            assert_eq!(at_time.type_name, "timestamp with time zone");
            assert!(
                at_time
                    .low
                    .as_deref()
                    .is_some_and(|low| low.starts_with("2026-01-01"))
            );
            assert!(at_time.high.is_some());

            let grade = column(&profile, "grade");
            assert_eq!(grade.type_name, "positive_int");
            let mut grades: Vec<String> =
                listed(grade).into_iter().map(|(value, _)| value).collect();
            grades.sort();
            assert_eq!(grades, ["1", "2", "3", "4"]);
        },
        common::drop_database(&name),
    )
    .await;
}

#[tokio::test]
async fn common_values_outside_the_histogram_widen_the_range() {
    let Some(name) = common::database("profile_range").await else {
        return;
    };
    common::with_cleanup(
        async {
            let mut connection = common::connect_to(&name).await.expect("the new database");
            common::run_all(&mut connection, FACTS).await;
            let profile = from_statistics(&mut connection, "facts").await;
            // The histogram stops at 150, and 999999.99 is a common value that the histogram leaves out.
            let amount = column(&profile, "amount");
            assert!(amount.common.is_empty());
            assert_eq!(amount.low.as_deref(), Some("1.00"));
            assert_eq!(amount.high.as_deref(), Some("999999.99"));
        },
        common::drop_database(&name),
    )
    .await;
}

#[tokio::test]
async fn exact_counts_every_column_and_types_without_order_count_nulls() {
    let Some(name) = common::database("profile_exact").await else {
        return;
    };
    common::with_cleanup(
        async {
            let mut connection = common::connect_to(&name).await.expect("the new database");
            common::run_all(&mut connection, FACTS).await;
            let profile = count_all(&mut connection, "facts").await;

            assert_eq!(profile.rows, Some(200));
            assert!(profile.exact);

            let id = column(&profile, "id");
            assert!(id.unique);
            assert_eq!(id.distinct, Some(Distinct::Count(200)));
            assert_eq!(id.low.as_deref(), Some("1"));
            assert_eq!(id.high.as_deref(), Some("200"));

            let amount = column(&profile, "amount");
            assert_eq!(amount.distinct, Some(Distinct::Count(151)));
            assert_eq!(amount.low.as_deref(), Some("1.00"));
            assert_eq!(amount.high.as_deref(), Some("999999.99"));
            assert!(amount.common.is_empty());

            let mood = listed(column(&profile, "mood"));
            assert_eq!(mood.len(), 3);
            assert_eq!(mood[0].0, "happy");
            assert!(same_share(mood[0].1, 0.5));

            let coupon = column(&profile, "coupon");
            assert!(
                coupon
                    .null_share
                    .is_some_and(|share| same_share(share, 0.8))
            );
            assert_eq!(listed(coupon), [("SAVE10".to_owned(), 0.2)].to_vec());

            let only_null = column(&profile, "only_null");
            assert_eq!(only_null.null_share, Some(1.0));
            assert_eq!(only_null.distinct, Some(Distinct::Count(0)));

            // json has no equality and no order: only the NULLs are counted.
            let raw = column(&profile, "raw");
            assert!(raw.null_share.is_some_and(|share| same_share(share, 0.5)));
            assert_eq!(raw.distinct, None);
            assert!(raw.low.is_none() && raw.not_read.is_none());

            let dup = column(&profile, "dup");
            assert!(!dup.unique, "a column with duplicates is never unique");
            assert_eq!(dup.distinct, Some(Distinct::Count(50)));
            assert!(dup.common.is_empty());

            let grade = listed(column(&profile, "grade"));
            assert_eq!(grade.len(), 4);
        },
        common::drop_database(&name),
    )
    .await;
}

/// The bounds of a tree in a table are often named `left` and `right`.
#[tokio::test]
async fn a_column_named_like_a_function_has_its_own_range() {
    let Some(name) = common::database("profile_left").await else {
        return;
    };
    common::with_cleanup(
        async {
            let mut connection = common::connect_to(&name).await.expect("the new database");
            common::execute(
                &mut connection,
                r#"CREATE TABLE tree AS SELECT g AS "left" FROM generate_series(9, 200) g"#,
            )
            .await;
            let profile = count_all(&mut connection, "tree").await;
            let left = column(&profile, "left");
            assert_eq!(left.low.as_deref(), Some("9"));
            assert_eq!(left.high.as_deref(), Some("200"));
        },
        common::drop_database(&name),
    )
    .await;
}

#[tokio::test]
async fn unique_needs_a_valid_index_on_this_column_alone() {
    let Some(name) = common::database("profile_unique").await else {
        return;
    };
    common::with_cleanup(
        async {
            let mut connection = common::connect_to(&name).await.expect("the new database");
            common::run_all(
                &mut connection,
                &[
                    "CREATE TABLE u (id int, a int, b int, c int)",
                    "CREATE UNIQUE INDEX u_a ON u (a)",
                    "CREATE UNIQUE INDEX u_bc ON u (b, c)",
                    "CREATE UNIQUE INDEX u_c_inc ON u (c) INCLUDE (a)",
                    "CREATE UNIQUE INDEX u_pred ON u (id) WHERE id > 0",
                    "CREATE UNIQUE INDEX u_expr ON u ((id + 1))",
                    "INSERT INTO u VALUES (1, 1, 1, 1), (2, 2, 2, 2)",
                    "ANALYZE u",
                ],
            )
            .await;
            let profile = from_statistics(&mut connection, "u").await;
            assert!(column(&profile, "a").unique);
            assert!(
                column(&profile, "c").unique,
                "INCLUDE does not change the key"
            );
            assert!(
                !column(&profile, "b").unique,
                "a composite index is not a proof"
            );
            assert!(
                !column(&profile, "id").unique,
                "a partial or expression index is not a proof"
            );
        },
        common::drop_database(&name),
    )
    .await;
}

#[tokio::test]
async fn a_table_that_was_never_analyzed_has_only_what_is_proven() {
    let Some(name) = common::database("profile_never").await else {
        return;
    };
    common::with_cleanup(
        async {
            let mut connection = common::connect_to(&name).await.expect("the new database");
            common::run_all(
                &mut connection,
                &[
                    "CREATE TABLE never (id int PRIMARY KEY, note text) WITH (autovacuum_enabled = false)",
                    "INSERT INTO never SELECT g, 'x' FROM generate_series(1, 5) g",
                ],
            )
            .await;
            let profile = from_statistics(&mut connection, "never").await;
            assert!(!profile.analyzed);
            assert_eq!(profile.rows, None);
            let id = column(&profile, "id");
            assert!(id.unique);
            assert_eq!(id.null_share, None);
            assert_eq!(id.distinct, None);
            let note = column(&profile, "note");
            assert_eq!(note.null_share, None);
            assert!(!note.unique && note.common.is_empty() && note.low.is_none());
            assert_eq!(note.not_read, None);

            // Counting does not need the statistics.
            let counted = count_all(&mut connection, "never").await;
            assert_eq!(counted.rows, Some(5));
            assert!(!counted.analyzed);
        },
        common::drop_database(&name),
    )
    .await;
}

#[tokio::test]
async fn an_analyzed_empty_table_has_zero_rows_and_no_values() {
    let Some(name) = common::database("profile_empty").await else {
        return;
    };
    common::with_cleanup(
        async {
            let mut connection = common::connect_to(&name).await.expect("the new database");
            common::run_all(
                &mut connection,
                &[
                    "CREATE TABLE empty_t (id int, note text)",
                    "ANALYZE empty_t",
                ],
            )
            .await;
            let profile = from_statistics(&mut connection, "empty_t").await;
            assert!(profile.analyzed);
            assert_eq!(profile.rows, Some(0));
            assert_eq!(column(&profile, "id").null_share, None);

            let counted = count_all(&mut connection, "empty_t").await;
            assert_eq!(counted.rows, Some(0));
            assert_eq!(column(&counted, "id").distinct, Some(Distinct::Count(0)));
            assert_eq!(column(&counted, "id").null_share, None);
        },
        common::drop_database(&name),
    )
    .await;
}

#[tokio::test]
async fn a_partitioned_table_uses_the_statistics_of_its_tree() {
    let Some(name) = common::database("profile_partitioned").await else {
        return;
    };
    common::with_cleanup(
        async {
            let mut connection = common::connect_to(&name).await.expect("the new database");
            common::run_all(
                &mut connection,
                &[
                    "CREATE TABLE pt (id int, k int) PARTITION BY RANGE (id)",
                    "CREATE TABLE pt1 PARTITION OF pt FOR VALUES FROM (0) TO (50)",
                    "CREATE TABLE pt2 PARTITION OF pt FOR VALUES FROM (50) TO (100)",
                    "INSERT INTO pt SELECT g, g % 3 FROM generate_series(1, 99) g",
                    "ANALYZE pt",
                ],
            )
            .await;
            let profile = from_statistics(&mut connection, "pt").await;
            assert_eq!(profile.kind, RelationKind::PartitionedTable);
            assert_eq!(profile.rows, Some(99));
            assert_eq!(column(&profile, "id").low.as_deref(), Some("1"));
            assert_eq!(column(&profile, "id").high.as_deref(), Some("99"));
            assert_eq!(listed(column(&profile, "k")).len(), 3);
        },
        common::drop_database(&name),
    )
    .await;
}

#[tokio::test]
async fn a_view_has_no_statistics_but_counts_with_exact() {
    let Some(name) = common::database("profile_view").await else {
        return;
    };
    common::with_cleanup(
        async {
            let mut connection = common::connect_to(&name).await.expect("the new database");
            common::run_all(
                &mut connection,
                &[
                    "CREATE TABLE base (id int PRIMARY KEY)",
                    "INSERT INTO base SELECT generate_series(1, 7)",
                    "CREATE VIEW shown AS SELECT id FROM base",
                ],
            )
            .await;
            let relation = require_relation(&mut connection, "shown")
                .await
                .expect("the view exists");
            let refusal = profile_from_statistics(&mut connection, &relation)
                .await
                .expect_err("a view has no statistics");
            let AdminError::Refused(message) = refusal else {
                panic!("a refusal was expected: {refusal}");
            };
            assert!(message.contains("exact"), "{message}");

            let profile = count_all(&mut connection, "shown").await;
            assert_eq!(profile.kind, RelationKind::View);
            assert_eq!(profile.rows, Some(7));
            let id = column(&profile, "id");
            assert!(id.unique);
            assert_eq!(id.distinct, Some(Distinct::Count(7)));
        },
        common::drop_database(&name),
    )
    .await;
}

#[tokio::test]
async fn a_column_the_role_may_not_read_is_named() {
    let Some(name) = common::database("profile_privilege").await else {
        return;
    };
    let role = common::unique_name("profile_role");
    common::with_cleanup(
        async {
            let mut connection = common::connect_to(&name).await.expect("the new database");
            common::run_all(
                &mut connection,
                &[
                    "CREATE TABLE guarded (id int PRIMARY KEY, salary int)",
                    "INSERT INTO guarded SELECT g, g * 1000 FROM generate_series(1, 20) g",
                    "ANALYZE guarded",
                    &format!("CREATE ROLE {role} NOLOGIN"),
                    &format!("GRANT SELECT (id) ON guarded TO {role}"),
                    &format!("SET ROLE {role}"),
                ],
            )
            .await;

            let profile = from_statistics(&mut connection, "guarded").await;
            let salary = column(&profile, "salary");
            assert_eq!(salary.not_read, Some(Skipped::NotAllowed));
            assert_eq!(salary.null_share, None);
            assert_eq!(column(&profile, "id").not_read, None);
            assert!(column(&profile, "id").unique);

            let counted = count_all(&mut connection, "guarded").await;
            assert_eq!(
                column(&counted, "salary").not_read,
                Some(Skipped::NotAllowed)
            );
            let id = column(&counted, "id");
            assert_eq!(id.not_read, None);
            assert_eq!(id.distinct, Some(Distinct::Count(20)));
        },
        async {
            common::drop_database(&name).await;
            common::drop_role(&role).await;
        },
    )
    .await;
}
