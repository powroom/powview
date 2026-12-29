//! PostgreSQL integration tests for `check_data`.
//!
//! Set `POWVIEW_TEST_DATABASE_URL` to a superuser connection on a disposable server. Every test
//! creates a database of its own. Without the variable every test returns early.

mod common;

use powview_core::admin::data_checks::{
    Check, DataReport, Detail, Finding, Reason, Scope, Skip, check_data,
};
use powview_core::admin::error::AdminError;
use powview_core::postgres::Connection;
use powview_core::query::steps::Steps;

/// Runs the check on the database of `connection`, in the scope.
async fn check(connection: &mut Connection, scope: Scope<'_>) -> Result<DataReport, AdminError> {
    let mut steps = Steps::new(connection);
    check_data(&mut steps, scope).await
}

/// The problems of a report as (check, table, column), in the order of the report.
fn found(report: &DataReport) -> Vec<(Check, String, String)> {
    report
        .findings
        .iter()
        .map(|finding| {
            (
                finding.check,
                format!("{}.{}", finding.schema, finding.table),
                finding.column.clone(),
            )
        })
        .collect()
}

/// The finding of a check on a column.
fn finding<'r>(report: &'r DataReport, check: Check, column: &str) -> &'r Finding {
    report
        .findings
        .iter()
        .find(|finding| finding.check == check && finding.column == column)
        .unwrap_or_else(|| panic!("no {column} finding of {check:?}: {report:?}"))
}

/// The shop with its planted problems, and two tables with no problems: a quiet table of 2 to 10
/// rows a day, closed on Sunday, and an events table with a launch that multiplies its rows. The
/// quiet table cycles through its counts, so that no chance run of counts looks unusual.
const SHOP: &[&str] = &[
    "SET timezone = 'UTC'",
    "SELECT setseed(0.42)",
    "CREATE TABLE customers (id bigint PRIMARY KEY, email text UNIQUE, city text)",
    "INSERT INTO customers SELECT g, 'customer' || g || '@example.com', 'city' || (g % 5) FROM generate_series(1, 300) g",
    // The same mail address with other case and spaces: a duplicate of customer 17.
    "INSERT INTO customers VALUES (5001, 'Customer17@Example.com', 'city1'), (5002, ' customer17@example.com ', 'city2')",
    "CREATE TABLE roles (id int PRIMARY KEY, name text)",
    "INSERT INTO roles SELECT g, 'role' || g FROM generate_series(1, 50) g",
    "CREATE TABLE staff_users (id int PRIMARY KEY, role_id int)",
    "INSERT INTO staff_users SELECT g, 1 + (g % 50) FROM generate_series(1, 100) g",
    "UPDATE staff_users SET role_id = 1000 WHERE id IN (39, 40)",
    "CREATE TABLE orders (id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, customer_id bigint, status text, total numeric(14,2), created_at timestamptz)",
    // Weekdays have 60 orders, weekends 21, and the amounts are skewed. 17 June has none.
    "INSERT INTO orders (customer_id, status, total, created_at)
     SELECT 1 + (random() * 299)::int, 'paid', round(exp(11.5 + z)::numeric, 2), created
       FROM (
         SELECT d.day + random() * interval '1 day' AS created,
                random() + random() + random() + random() + random() + random()
              + random() + random() + random() + random() + random() + random() - 6 AS z
           FROM (SELECT g AS day, CASE WHEN extract(isodow FROM g) >= 6 THEN 21 ELSE 60 END AS n
                   FROM generate_series(timestamptz '2026-06-01', timestamptz '2026-07-30', interval '1 day') g
                  WHERE g <> timestamptz '2026-06-17') d
          CROSS JOIN LATERAL generate_series(1, d.n)) x",
    "UPDATE orders SET total = 9999999999 WHERE id = 777",
    "CREATE TABLE shipments (id int PRIMARY KEY, state text)",
    "INSERT INTO shipments SELECT g, CASE WHEN random() < 0.7 THEN 'shipped' WHEN random() < 0.9 THEN 'returned' ELSE 'awaiting pickup' END FROM generate_series(1, 4000) g",
    "UPDATE shipments SET state = 'shiped' WHERE id IN (5, 6)",
    "UPDATE shipments SET state = 'awaiting  pickup' WHERE id = 7",
    "CREATE TABLE ledger (id int PRIMARY KEY, amount numeric(12,2), balance_delta numeric(12,2))",
    "INSERT INTO ledger SELECT g, round((100 + random() * 900)::numeric, 2), round((random() * 200 - 100)::numeric, 2) FROM generate_series(1, 2000) g",
    "UPDATE ledger SET amount = -5.00 WHERE id = 9",
    "CREATE TABLE visits (id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, created_at timestamptz)",
    "INSERT INTO visits (created_at)
     SELECT day + random() * interval '1 day'
       FROM generate_series(timestamptz '2026-03-01', timestamptz '2026-10-31', interval '1 day') day,
            LATERAL generate_series(1, CASE WHEN extract(isodow FROM day) = 7 THEN 0 ELSE 2 + (extract(doy FROM day)::int % 9) END)",
    "CREATE TABLE events (id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, created_at timestamp, duration_ms int)",
    "INSERT INTO events (created_at, duration_ms)
     SELECT day + random() * interval '1 day', 100 + (random() * 200)::int
       FROM generate_series(timestamp '2026-06-01', timestamp '2026-09-30', interval '1 day') day,
            LATERAL generate_series(1, CASE WHEN day >= timestamp '2026-08-01' THEN 100 ELSE 40 END)",
    "ANALYZE",
];

#[tokio::test]
async fn the_planted_problems_are_found_and_nothing_else() {
    let Some(name) = common::database("data_checks_shop").await else {
        return;
    };
    let mut connection = common::connect_to(&name).await.expect("the new database");
    common::with_cleanup(
        async {
            common::run_all(&mut connection, SHOP).await;
            let report = check(&mut connection, Scope::Database)
                .await
                .expect("the report");

            assert_eq!(report.tables, 8, "{report:?}");
            assert_eq!(
                found(&report),
                [
                    (
                        Check::Duplicates,
                        "public.customers".to_owned(),
                        "email".to_owned()
                    ),
                    (
                        Check::NegativeAmounts,
                        "public.ledger".to_owned(),
                        "amount".to_owned()
                    ),
                    (
                        Check::OddValues,
                        "public.orders".to_owned(),
                        "total".to_owned()
                    ),
                    (
                        Check::UnusualDays,
                        "public.orders".to_owned(),
                        "created_at".to_owned()
                    ),
                    (
                        Check::MisspelledValues,
                        "public.shipments".to_owned(),
                        "state".to_owned()
                    ),
                    (
                        Check::OrphanedRows,
                        "public.staff_users".to_owned(),
                        "role_id".to_owned()
                    ),
                ],
                "{report:?}"
            );
            assert!(report.skipped.is_empty(), "{:?}", report.skipped);
            assert!(report.clean.is_empty(), "{:?}", report.clean);

            let duplicates = finding(&report, Check::Duplicates, "email");
            assert_eq!(duplicates.key.as_deref(), Some("id"));
            assert_eq!(
                duplicates.detail,
                Detail::Duplicates {
                    groups: 1,
                    samples: vec![powview_core::admin::data_checks::Sample {
                        value: Some("customer17@example.com".to_owned()),
                        key: Some("17, 5001, 5002".to_owned()),
                    }],
                }
            );

            let Detail::Orphans {
                rows,
                target_schema,
                target_name,
                samples,
            } = &finding(&report, Check::OrphanedRows, "role_id").detail
            else {
                panic!("an orphan finding: {report:?}")
            };
            assert_eq!(
                (*rows, target_schema.as_str(), target_name.as_str()),
                (2, "public", "roles")
            );
            let mut keys: Vec<_> = samples
                .iter()
                .filter_map(|sample| sample.key.clone())
                .collect();
            keys.sort();
            assert_eq!(keys, ["39", "40"]);

            let Detail::FarOutside {
                values,
                above,
                high,
                samples,
                ..
            } = &finding(&report, Check::OddValues, "total").detail
            else {
                panic!("a far finding: {report:?}")
            };
            assert_eq!((*values, *above), (1, 1));
            // The amounts have a median of about 100,000.
            assert!((5_000_000.0..20_000_000.0).contains(high), "{high}");
            assert_eq!(samples.len(), 1);
            assert_eq!(samples[0].value.as_deref(), Some("9999999999.00"));
            assert_eq!(samples[0].key.as_deref(), Some("777"));

            let Detail::Negative { values, filled, .. } =
                &finding(&report, Check::NegativeAmounts, "amount").detail
            else {
                panic!("a negative finding: {report:?}")
            };
            assert_eq!((*values, *filled), (1, 2000));

            let Detail::UnusualDays { days } =
                &finding(&report, Check::UnusualDays, "created_at").detail
            else {
                panic!("a day finding: {report:?}")
            };
            assert_eq!(days.len(), 1, "{days:?}");
            assert_eq!(days[0].day.to_string(), "2026-06-17");
            assert_eq!(days[0].rows, 0);
            assert_eq!(days[0].usual, 60.0);

            let Detail::Misspelled { values, samples } =
                &finding(&report, Check::MisspelledValues, "state").detail
            else {
                panic!("a misspelling finding: {report:?}")
            };
            assert_eq!(*values, 2);
            let mut pairs: Vec<_> = samples
                .iter()
                .map(|found| (found.value.as_str(), found.usual.as_str()))
                .collect();
            pairs.sort();
            assert_eq!(
                pairs,
                [
                    ("awaiting  pickup", "awaiting pickup"),
                    ("shiped", "shipped")
                ]
            );
        },
        common::drop_database(&name),
    )
    .await;
}

#[tokio::test]
async fn a_schema_with_nothing_wrong_has_no_problems() {
    let Some(name) = common::database("data_checks_clean").await else {
        return;
    };
    let mut connection = common::connect_to(&name).await.expect("the new database");
    common::with_cleanup(
        async {
            common::run_all(
                &mut connection,
                &[
                    "CREATE SCHEMA clean",
                    "CREATE TABLE clean.items (id int PRIMARY KEY, code text UNIQUE, price numeric(12,2))",
                    "INSERT INTO clean.items SELECT g, 'item' || g, round((100 + random() * 900)::numeric, 2) FROM generate_series(1, 2000) g",
                    "ANALYZE clean.items",
                    "CREATE SCHEMA empty",
                ],
            )
            .await;
            let report = check(&mut connection, Scope::Schema("clean")).await.expect("the report");
            assert!(report.findings.is_empty(), "{report:?}");
            assert!(report.skipped.is_empty(), "{report:?}");
            assert_eq!(report.tables, 1);
            assert_eq!(
                report.clean,
                [Check::Duplicates, Check::OddValues, Check::NegativeAmounts]
            );

            let report = check(&mut connection, Scope::Schema("empty")).await.expect("the report");
            assert_eq!(report.tables, 0);
            assert!(report.findings.is_empty() && report.clean.is_empty() && report.skipped.is_empty());

            let missing = check(&mut connection, Scope::Schema("nowhere")).await;
            assert!(matches!(missing, Err(AdminError::NotFound(_))), "{missing:?}");
        },
        common::drop_database(&name),
    )
    .await;
}

#[tokio::test]
async fn nan_an_enum_and_a_table_without_key_or_statistics_are_handled() {
    let Some(name) = common::database("data_checks_edges").await else {
        return;
    };
    let mut connection = common::connect_to(&name).await.expect("the new database");
    common::with_cleanup(
        async {
            common::run_all(
                &mut connection,
                &[
                    "CREATE TYPE mood AS ENUM ('calm', 'busy')",
                    "CREATE TABLE measures (id int PRIMARY KEY, reading numeric, mood mood, ratio float8)",
                    "INSERT INTO measures SELECT g, round((100 + random() * 900)::numeric, 2), 'calm', 0.5 + random() / 2 FROM generate_series(1, 500) g",
                    "UPDATE measures SET reading = 'NaN' WHERE id = 7",
                    "ANALYZE measures",
                    // No primary key. The duplicates have no key to show.
                    "CREATE TABLE notes_nokey (code text UNIQUE, body text)",
                    "INSERT INTO notes_nokey VALUES ('A1', 'x'), (' a1', 'y'), ('B2', 'z')",
                    "ANALYZE notes_nokey",
                    // No statistics: the table is never analyzed and autovacuum stays out of it.
                    "CREATE TABLE fresh (id int PRIMARY KEY, price numeric, state text)",
                    "ALTER TABLE fresh SET (autovacuum_enabled = false)",
                    "INSERT INTO fresh SELECT g, g, 'open' FROM generate_series(1, 300) g",
                    // A name with quotes, and a value with a line break in it.
                    "CREATE TABLE \"odd \"\"name\"\"\" (id int PRIMARY KEY, \"e-mail\" text UNIQUE)",
                    "INSERT INTO \"odd \"\"name\"\"\" VALUES (1, 'ann' || chr(10) || '@example.com'), (2, 'ANN' || chr(10) || '@example.com ')",
                    "ANALYZE \"odd \"\"name\"\"\"",
                ],
            )
            .await;
            let report = check(&mut connection, Scope::Database).await.expect("the report");

            // NaN is not a far value and not a negative one, and the enum is not a number.
            assert!(
                !report.findings.iter().any(|finding| finding.table == "measures"),
                "{report:?}"
            );

            let duplicates = report
                .findings
                .iter()
                .find(|finding| finding.table == "notes_nokey")
                .unwrap_or_else(|| panic!("the duplicates without a key: {report:?}"));
            assert_eq!(duplicates.key, None);
            let Detail::Duplicates { groups, samples } = &duplicates.detail else {
                panic!("a duplicates finding: {report:?}")
            };
            assert_eq!(*groups, 1);
            assert_eq!(samples[0].key, None);
            // Most values are in upper case, so that is how the value is shown.
            assert_eq!(samples[0].value.as_deref(), Some("A1"));

            let no_statistics = report
                .skipped
                .iter()
                .find(|skip| skip.table == "fresh")
                .unwrap_or_else(|| panic!("the table without statistics: {report:?}"));
            assert_eq!(no_statistics.reason, Reason::NoStatistics);
            assert_eq!(no_statistics.checks, [Check::OddValues, Check::MisspelledValues]);

            let quoted = report
                .findings
                .iter()
                .find(|finding| finding.table == "odd \"name\"")
                .unwrap_or_else(|| panic!("the table with quotes in its name: {report:?}"));
            assert_eq!(quoted.column, "e-mail");
            assert_eq!(quoted.key.as_deref(), Some("id"));
            let Detail::Duplicates { samples, .. } = &quoted.detail else {
                panic!("a duplicates finding: {report:?}")
            };
            assert_eq!(samples[0].value.as_deref(), Some("ann\n@example.com"));
            assert_eq!(samples[0].key.as_deref(), Some("1, 2"));

            let single = check(
                &mut connection,
                Scope::Table {
                    schema: None,
                    name: "\"odd \"\"name\"\"\"",
                },
            )
            .await
            .expect("the report of one table");
            assert_eq!(single.tables, 1);
            assert_eq!(single.findings.len(), 1, "{single:?}");
        },
        common::drop_database(&name),
    )
    .await;
}

#[tokio::test]
async fn a_partitioned_table_is_one_table_and_views_are_refused() {
    let Some(name) = common::database("data_checks_partitions").await else {
        return;
    };
    let mut connection = common::connect_to(&name).await.expect("the new database");
    common::with_cleanup(
        async {
            common::run_all(
                &mut connection,
                &[
                    "CREATE TABLE sales (id int NOT NULL, region text NOT NULL, code text NOT NULL, PRIMARY KEY (id, region)) PARTITION BY LIST (region)",
                    "CREATE TABLE sales_north PARTITION OF sales FOR VALUES IN ('north')",
                    "CREATE TABLE sales_south PARTITION OF sales FOR VALUES IN ('south')",
                    "INSERT INTO sales SELECT g, CASE WHEN g % 2 = 0 THEN 'north' ELSE 'south' END, 'c' || g FROM generate_series(1, 2000) g",
                    "ANALYZE sales",
                    "CREATE VIEW sales_codes AS SELECT code FROM sales",
                ],
            )
            .await;
            let report = check(&mut connection, Scope::Database).await.expect("the report");
            assert_eq!(report.tables, 1, "{report:?}");

            let partition = check(
                &mut connection,
                Scope::Table {
                    schema: None,
                    name: "sales_north",
                },
            )
            .await;
            assert!(matches!(partition, Err(AdminError::Refused(_))), "{partition:?}");

            let system = check(
                &mut connection,
                Scope::Table {
                    schema: Some("pg_catalog"),
                    name: "pg_class",
                },
            )
            .await;
            assert!(
                matches!(&system, Err(AdminError::Refused(message)) if message.contains("belongs to PostgreSQL")),
                "{system:?}"
            );

            let view = check(
                &mut connection,
                Scope::Table {
                    schema: Some("public"),
                    name: "sales_codes",
                },
            )
            .await;
            assert!(matches!(view, Err(AdminError::Refused(_))), "{view:?}");

            let missing = check(
                &mut connection,
                Scope::Table {
                    schema: Some("public"),
                    name: "nothing",
                },
            )
            .await;
            assert!(matches!(missing, Err(AdminError::NotFound(_))), "{missing:?}");
        },
        common::drop_database(&name),
    )
    .await;
}

#[tokio::test]
async fn a_column_with_too_many_values_is_left_out_and_named() {
    let Some(name) = common::database("data_checks_wide").await else {
        return;
    };
    let mut connection = common::connect_to(&name).await.expect("the new database");
    common::with_cleanup(
        async {
            common::run_all(
                &mut connection,
                &[
                    "CREATE TABLE wide (id int PRIMARY KEY, code text)",
                    "INSERT INTO wide SELECT g, 'code' || g FROM generate_series(1, 1500) g",
                    // The statistics say few values, so the column is looked at, but its counts do not fit.
                    "ALTER TABLE wide ALTER COLUMN code SET (n_distinct = 10)",
                    "ANALYZE wide",
                ],
            )
            .await;
            let report = check(&mut connection, Scope::Database)
                .await
                .expect("the report");
            assert!(report.findings.is_empty(), "{report:?}");
            assert!(report.clean.is_empty(), "{report:?}");
            assert_eq!(
                report.skipped,
                [Skip {
                    checks: vec![Check::MisspelledValues],
                    schema: "public".to_owned(),
                    table: "wide".to_owned(),
                    column: Some("code".to_owned()),
                    reason: Reason::TooManyValues,
                }],
                "{report:?}"
            );
        },
        common::drop_database(&name),
    )
    .await;
}

/// Amounts of common shapes have no odd values, and a wrong amount next to them is found.
#[tokio::test]
async fn ordinary_amounts_of_any_shape_are_not_odd() {
    let Some(name) = common::database("data_checks_shapes").await else {
        return;
    };
    let mut connection = common::connect_to(&name).await.expect("the new database");
    common::with_cleanup(
        async {
            common::run_all(
                &mut connection,
                &[
                    // Spread evenly from 0, many small and few large, and a long tail.
                    "CREATE TABLE amounts (id int PRIMARY KEY, even numeric(14,2), waiting numeric(14,2), views numeric(14,2), price numeric(14,2))",
                    "INSERT INTO amounts
                     SELECT g, 500000 * part, -ln(1 - part) * 100000, 10 / (1 - part), 100 + 900 * part
                       FROM (SELECT g, (g - 0.5) / 20000 AS part FROM generate_series(1, 20000) g) x",
                    // A price in thousands.
                    "UPDATE amounts SET price = price / 1000 WHERE id = 10000",
                    "ANALYZE amounts",
                ],
            )
            .await;
            let report = check(&mut connection, Scope::Database)
                .await
                .expect("the report");
            assert_eq!(
                found(&report),
                [(
                    Check::OddValues,
                    "public.amounts".to_owned(),
                    "price".to_owned()
                )],
                "{report:?}"
            );
            let Detail::FarOutside {
                values,
                above,
                samples,
                ..
            } = &finding(&report, Check::OddValues, "price").detail
            else {
                panic!("a far finding: {report:?}")
            };
            assert_eq!((*values, *above), (1, 0));
            assert_eq!(samples[0].value.as_deref(), Some("0.55"));
        },
        common::drop_database(&name),
    )
    .await;
}

#[tokio::test]
async fn a_column_where_more_than_one_percent_is_far_out_does_not_fit_the_rule() {
    let Some(name) = common::database("data_checks_spiky").await else {
        return;
    };
    let mut connection = common::connect_to(&name).await.expect("the new database");
    common::with_cleanup(
        async {
            common::run_all(
                &mut connection,
                &[
                    "CREATE TABLE spiky (id int PRIMARY KEY, v numeric(14,2))",
                    // 1,000 ordinary amounts and 30 of 1,000,000,000: 3% far out, so the rule is left out.
                    "INSERT INTO spiky SELECT g, round((100 + random() * 900)::numeric, 2) FROM generate_series(1, 1000) g",
                    "INSERT INTO spiky SELECT g, 1000000000 FROM generate_series(1001, 1030) g",
                    "ANALYZE spiky",
                ],
            )
            .await;
            let report = check(&mut connection, Scope::Database).await.expect("the report");
            assert!(
                !report.findings.iter().any(|finding| finding.check == Check::OddValues),
                "{report:?}"
            );
            assert!(report.skipped.is_empty(), "{report:?}");
        },
        common::drop_database(&name),
    )
    .await;
}

#[tokio::test]
async fn a_date_far_away_does_not_hide_or_add_unusual_days() {
    let Some(name) = common::database("data_checks_far_dates").await else {
        return;
    };
    let mut connection = common::connect_to(&name).await.expect("the new database");
    common::with_cleanup(
        async {
            common::run_all(
                &mut connection,
                &[
                    "CREATE TABLE visits (id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, day date)",
                    // 40 rows on each day of 2026, and none on 1 July.
                    "INSERT INTO visits (day)
                       SELECT day::date
                         FROM generate_series(timestamp '2026-01-01', timestamp '2026-12-31', interval '1 day') day,
                              generate_series(1, 40)
                        WHERE day <> timestamp '2026-07-01'",
                    // The dates that programs write for no date, and the last one that PostgreSQL has.
                    "INSERT INTO visits (day) VALUES ('0001-01-01'), ('0001-01-01'), ('9999-12-31'),
                       ('5874897-12-31'), ('4713-01-01 BC'), ('infinity'), ('-infinity')",
                    "ANALYZE visits",
                ],
            )
            .await;
            let report = check(&mut connection, Scope::Database).await.expect("the report");
            assert!(report.skipped.is_empty(), "{report:?}");
            let Detail::UnusualDays { days } =
                &finding(&report, Check::UnusualDays, "day").detail
            else {
                panic!("no days: {report:?}");
            };
            let days: Vec<(String, i64, f64)> = days
                .iter()
                .map(|day| (day.day.to_string(), day.rows, day.usual))
                .collect();
            assert_eq!(days, [("2026-07-01".to_owned(), 0, 40.0)]);
        },
        common::drop_database(&name),
    )
    .await;
}
