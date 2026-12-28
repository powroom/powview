//! The server, its databases and their create options, the database overview and the times that the
//! catalog reads.

use postgres_types::Type;

use powview_core::admin::databases::LocaleProvider;
use powview_core::admin::introspect::{
    database_create_options, database_overview, list_databases, list_roles, relation_details,
    server_info,
};
use powview_core::query::literal::quote_ident;

use super::run_statements;
use crate::common;

#[tokio::test]
async fn server_info_reads_the_server_and_its_roles() {
    let Some(mut connection) = common::transaction().await else {
        return;
    };
    let version = connection.server_version();

    let server = server_info(&mut connection).await.expect("server info");
    // The short version is the major and minor of the number the server reports, whatever
    // the major version is.
    assert!(
        server.version.contains(&server.version_short),
        "{}",
        server.version
    );
    assert_eq!(
        server.version_short.split('.').next(),
        Some((version / 10_000).to_string().as_str()),
        "{}",
        server.version_short
    );
    assert_eq!(server.user, "demo");
    assert_eq!(server.database, "shop");
    assert_eq!(server.encoding, "UTF8");
    assert!(!server.timezone.is_empty());
    assert!(
        common::is_iso_utc(&server.started_at),
        "{}",
        server.started_at
    );
    assert!(server.database_size > 0);
    assert!(server.is_superuser);
    assert!(server.can_create_database);
    assert!(!server.read_only);

    let roles = list_roles(&mut connection).await.expect("roles");
    assert!(roles.iter().any(|role| role == "demo"));
    assert!(!roles.iter().any(|role| role.starts_with("pg_")));
}

#[tokio::test]
async fn database_lists_settings_and_create_options_are_read() {
    // database_overview sums the size of every table of its database, and it takes locks that a
    // DROP SCHEMA in the same database waits for. The test has a database of its own for that reason.
    let Some(database) = common::database("settings").await else {
        return;
    };
    let Some(mut connection) = common::connect_to(&database).await else {
        return;
    };
    common::with_cleanup(
        async {
            let version = connection.server_version();

            // A database setting exercises pg_db_role_setting and parse_settings.
            connection
                .execute(
                    format!(
                        "ALTER DATABASE {} SET TimeZone = 'UTC'",
                        quote_ident(&database)
                    )
                    .as_str(),
                )
                .await
                .expect("setting");
            let default_databases = list_databases(&mut connection, false)
                .await
                .expect("databases");
            let own = default_databases
                .iter()
                .find(|entry| entry.name == database)
                .expect("the test database is listed");
            assert_eq!(own.owner, "demo");
            assert!(own.is_current);
            assert_eq!(own.encoding, "UTF8");
            assert_eq!(own.tablespace, "pg_default");
            assert!(own.size.unwrap_or_default() > 0);
            assert!(own.allow_connections);
            assert!(!own.is_template);
            assert!(own.can_manage);
            assert!(
                own.settings
                    .iter()
                    .any(|setting| setting.name.eq_ignore_ascii_case("timezone")
                        && setting.value == "UTC"),
                "{:?}",
                own.settings
            );
            assert!(
                !default_databases
                    .iter()
                    .any(|entry| entry.name == "template1")
            );

            let all_databases = list_databases(&mut connection, true)
                .await
                .expect("all databases");
            assert!(all_databases.iter().any(|entry| entry.name == "template1"));
            assert!(!all_databases.iter().any(|entry| entry.name == "template0"));

            let options = database_create_options(&mut connection)
                .await
                .expect("create options");
            assert!(options.tablespaces.iter().any(|name| name == "pg_default"));
            // CREATE DATABASE looks each encoding name up on the server; a name it does not know is
            // refused there, so the dialog would offer an encoding that cannot be used.
            let unknown: i64 = connection
                .query_one(
                    "SELECT count(*)::int8 AS n FROM unnest($1::text[]) AS name
                      WHERE pg_char_to_encoding(name) < 0",
                    &[(&options.encodings, Type::TEXT_ARRAY)],
                )
                .await
                .expect("the server looks up the encodings")
                .get("n")
                .expect("a count");
            assert_eq!(unknown, 0, "{:?}", options.encodings);
            assert_eq!(options.encodings[0], "UTF8");
            assert!(options.libc_locales.iter().any(|locale| locale == "C"));
            assert!(options.libc_locales.iter().any(|locale| locale == "POSIX"));
            let mut libc = options.libc_locales.clone();
            libc.sort();
            assert_eq!(libc, options.libc_locales);
            let mut icu = options.icu_locales.clone();
            icu.sort();
            assert_eq!(icu, options.icu_locales);
            assert_eq!(options.template_defaults.encoding, "UTF8");
            assert!(
                ["libc", "icu", "builtin"]
                    .contains(&options.template_defaults.locale_provider.as_str())
            );

            // What the dialog may offer follows this server's version: the lists hold only what it takes.
            let supports = &options.supports;
            let mut providers = vec![LocaleProvider::Libc];
            if version >= 150_000 && !options.icu_locales.is_empty() {
                providers.push(LocaleProvider::Icu);
            }
            if version >= 170_000 {
                providers.push(LocaleProvider::Builtin);
            }
            assert_eq!(supports.locale_providers, providers);
            let builtin: &[&str] = if version >= 180_000 {
                &["C", "C.UTF-8", "PG_UNICODE_FAST"]
            } else if version >= 170_000 {
                &["C", "C.UTF-8"]
            } else {
                &[]
            };
            assert_eq!(supports.builtin_locales, builtin);
            assert_eq!(supports.icu_rules, version >= 160_000);
            assert_eq!(supports.collation_version, version >= 150_000);
            assert_eq!(supports.strategy, version >= 150_000);
            assert_eq!(supports.oid, version >= 150_000);

            let overview = database_overview(&mut connection).await.expect("overview");
            assert!(overview.counts.schemas >= 1);
            assert!(
                overview
                    .extensions
                    .iter()
                    .any(|extension| extension.name == "plpgsql")
            );
            if let Some(ratio) = overview.cache_hit_ratio {
                assert!((0.0..=100.0).contains(&ratio), "{ratio}");
            }
        },
        async {
            common::drop_database(&database).await;
        },
    )
    .await;
}

#[tokio::test]
async fn a_database_that_is_dropped_while_the_list_is_read_has_no_size() {
    let Some(database) = common::database("gone").await else {
        return;
    };
    let mut connection = common::connect().await.expect("a connection");
    // The snapshot of this transaction still has the database after the drop.
    connection
        .batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1 FROM pg_database")
        .await
        .expect("a snapshot");
    common::drop_database(&database).await;

    let databases = list_databases(&mut connection, true)
        .await
        .expect("databases");
    let gone = databases
        .iter()
        .find(|entry| entry.name == database)
        .expect("the snapshot has the database");
    assert_eq!(gone.size, None);
    assert_eq!(gone.sessions, 0);
}

#[tokio::test]
async fn times_are_iso_8601_whatever_the_date_style() {
    let Some(mut connection) = common::transaction().await else {
        return;
    };
    let schema = common::unique_name("times");
    run_statements(
        &mut connection,
        &format!(
            r#"
CREATE SCHEMA {schema};
CREATE TABLE {schema}.readings (id integer);
INSERT INTO {schema}.readings VALUES (1), (2);
ANALYZE {schema}.readings;
"#
        ),
    )
    .await;

    let server = server_info(&mut connection).await.expect("server info");
    assert!(
        common::is_iso_utc(&server.started_at),
        "{}",
        server.started_at
    );

    connection
        .batch("SET DateStyle = 'German'")
        .await
        .expect("date style");
    let server = server_info(&mut connection).await.expect("server info");
    assert!(
        common::is_iso_utc(&server.started_at),
        "{}",
        server.started_at
    );

    let details = relation_details(&mut connection, &schema, "readings")
        .await
        .expect("details");
    // A statistics time is only set after the statistics are written, which a transaction may not
    // have done yet, so it is checked only when present.
    if let Some(stats) = details.stats {
        for time in [
            stats.last_vacuum,
            stats.last_autovacuum,
            stats.last_analyze,
            stats.last_autoanalyze,
        ]
        .into_iter()
        .flatten()
        {
            assert!(common::is_iso_utc(&time), "{time}");
        }
    }
}

#[tokio::test]
async fn overview_rows_of_partitions_are_unknown_until_they_are_analyzed() {
    // Same reason as in the test above: the overview locks every table of its database, so the
    // test has a database of its own.
    let Some(database) = common::database("overview").await else {
        return;
    };
    let Some(mut connection) = common::connect_to(&database).await else {
        return;
    };
    common::with_cleanup(
        async {
            let schema = common::unique_name("overview");
            // The table is large enough to be one of the eight largest relations of the database.
            run_statements(
                &mut connection,
                &format!(
                    r#"
CREATE SCHEMA {schema};
CREATE TABLE {schema}.parts (id integer, at date) PARTITION BY RANGE (at);
CREATE TABLE {schema}.parts_2026 PARTITION OF {schema}.parts
  FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');
CREATE TABLE {schema}.parts_2027 PARTITION OF {schema}.parts
  FOR VALUES FROM ('2027-01-01') TO ('2028-01-01');
INSERT INTO {schema}.parts
  SELECT g, DATE '2026-01-01' + (g % 300) FROM generate_series(1, 60000) AS g;
"#
                ),
            )
            .await;

            let overview = database_overview(&mut connection).await.expect("overview");
            let parts = overview
                .largest
                .iter()
                .find(|relation| relation.schema == schema && relation.name == "parts")
                .expect("the partitioned table is among the largest");
            // No partition has been analyzed, so the row count is unknown, not zero.
            assert_eq!(parts.rows, None, "{parts:?}");

            run_statements(&mut connection, &format!("ANALYZE {schema}.parts_2026")).await;
            let overview = database_overview(&mut connection).await.expect("overview");
            let parts = overview
                .largest
                .iter()
                .find(|relation| relation.schema == schema && relation.name == "parts")
                .expect("the partitioned table is among the largest");
            assert!(parts.rows.is_some_and(|rows| rows > 0), "{parts:?}");
        },
        async {
            common::drop_database(&database).await;
        },
    )
    .await;
}
