//! ALTER DATABASE: renames, settings, the attributes that change and the refusals.

use powview_core::admin::databases::{DatabaseDraft, alter_database, drop_database};
use powview_core::admin::error::AdminError;
use powview_core::admin::statements::Run;
use powview_core::connections::types::ConnectionConfig;
use powview_core::query::literal::quote_ident;

use super::{assert_ok, database_row, database_settings};
use crate::common;

#[tokio::test]
async fn alter_database_renames_and_updates_only_what_changed() {
    let folder = common::folder::Folder::new("db-admin-alter");
    let Some(conn) = common::connection(&folder.settings()) else {
        return;
    };
    let registry = folder.registry();
    let Some(mut check) = common::connect().await else {
        return;
    };
    let Some(original) = common::database("alter").await else {
        return;
    };
    let renamed = format!("{original}_renamed");
    common::with_cleanup(
        async {
            // An idle session of our own for the target: RENAME needs it closed first.
            let mut target = registry
                .session(&conn, Some(&original))
                .await
                .expect("the target database connects");
            target
                .execute("SELECT 1")
                .await
                .expect("the target session is usable");
            drop(target);

            let desired = DatabaseDraft {
                name: renamed.clone(),
                owner: "demo".to_owned(),
                comment: Some("A renamed shop".to_owned()),
                connection_limit: Some(7),
                allow_connections: true,
                settings: Some(vec![common::setting("work_mem", "64MB")]),
            };
            let result = alter_database(&registry, &conn, &original, &desired, Run::Execute)
                .await
                .expect("alter starts");
            assert_ok(&result);
            assert_eq!(
                result.statements,
                [
                    format!(
                        "ALTER DATABASE {} CONNECTION LIMIT 7",
                        quote_ident(&original)
                    ),
                    format!(
                        "COMMENT ON DATABASE {} IS 'A renamed shop'",
                        quote_ident(&original)
                    ),
                    format!(
                        "ALTER DATABASE {} SET work_mem = '64MB'",
                        quote_ident(&original)
                    ),
                    format!(
                        "ALTER DATABASE {} RENAME TO {}",
                        quote_ident(&original),
                        quote_ident(&renamed)
                    ),
                ]
            );
            assert_eq!(result.ran, 4);
            assert!(!common::database_exists(&mut check, &original).await);
            let row = database_row(&mut check, &renamed)
                .await
                .expect("the renamed database exists");
            assert_eq!(row.connection_limit, Some(7));
            assert!(row.allow_connections);
            assert_eq!(row.comment.as_deref(), Some("A renamed shop"));
            assert_eq!(
                database_settings(&mut check, &renamed).await,
                ["work_mem=64MB"]
            );

            // The same wanted state changes nothing.
            let unchanged = alter_database(&registry, &conn, &renamed, &desired, Run::Execute)
                .await
                .expect("alter starts");
            assert_ok(&unchanged);
            assert!(unchanged.statements.is_empty(), "{unchanged:?}");
            assert_eq!(unchanged.ran, 0);

            // A name that another database has, and a limit below 0, are refused before anything runs.
            let taken = DatabaseDraft {
                name: "template1".to_owned(),
                ..desired.clone()
            };
            let negative = DatabaseDraft {
                connection_limit: Some(-1),
                ..desired.clone()
            };
            for (draft, message) in [
                (taken, "The name is already used."),
                (
                    negative,
                    "Connection limit must be a whole number, 0 or more. Leave it empty for no limit.",
                ),
            ] {
                let refusal = alter_database(&registry, &conn, &renamed, &draft, Run::Execute)
                    .await
                    .expect_err("the draft is refused");
                assert!(matches!(refusal, AdminError::Refused(_)), "{refusal:?}");
                assert_eq!(refusal.to_string(), message);
            }

            // An unknown database is not found before any maintenance work.
            let missing = alter_database(
                &registry,
                &conn,
                "powview_test_missing_database",
                &desired,
                Run::Execute,
            )
            .await
            .expect_err("the database does not exist");
            assert!(matches!(missing, AdminError::NotFound(_)), "{missing:?}");
            assert_eq!(
                missing.to_string(),
                "Database \"powview_test_missing_database\" was not found, or it cannot be changed."
            );

            registry.close_database_pool(&conn.id, &renamed).await;
        },
        async {
            common::drop_database(&renamed).await;
            common::drop_database(&original).await;
        },
    )
    .await;
}

#[tokio::test]
async fn alter_database_stores_a_list_setting_as_one_name_per_literal() {
    let folder = common::folder::Folder::new("db-admin-list");
    let Some(conn) = common::connection(&folder.settings()) else {
        return;
    };
    let registry = folder.registry();
    let Some(mut check) = common::connect().await else {
        return;
    };
    let Some(target) = common::database("list").await else {
        return;
    };
    let conn = ConnectionConfig {
        database: target.clone(),
        ..conn
    };

    common::with_cleanup(
        async {
            let desired = DatabaseDraft {
                name: target.clone(),
                owner: "demo".to_owned(),
                comment: None,
                connection_limit: None,
                allow_connections: true,
                settings: Some(vec![common::setting("search_path", "app, public")]),
            };
            let result = alter_database(&registry, &conn, &target, &desired, Run::Execute)
                .await
                .expect("alter starts");
            assert_ok(&result);
            assert_eq!(
                result.statements,
                [format!(
                    "ALTER DATABASE {} SET search_path = 'app', 'public'",
                    quote_ident(&target)
                )]
            );
            // PostgreSQL reads the names back as the text that was written.
            assert_eq!(
                database_settings(&mut check, &target).await,
                ["search_path=app, public"]
            );

            // The value that was read back is the wanted state: nothing to change.
            let again = alter_database(&registry, &conn, &target, &desired, Run::Execute)
                .await
                .expect("alter starts");
            assert_ok(&again);
            assert!(again.statements.is_empty(), "{again:?}");

            registry.close_database_pool(&conn.id, &target).await;
        },
        async {
            common::drop_database(&target).await;
        },
    )
    .await;
}

#[tokio::test]
async fn alter_database_refuses_the_default_database_and_read_only_connections() {
    let folder = common::folder::Folder::new("db-admin-refuse");
    let Some(conn) = common::connection(&folder.settings()) else {
        return;
    };
    let registry = folder.registry();
    let default = conn.database.clone();
    let renamed = format!("{default}_powview_test_rename");
    let desired = DatabaseDraft {
        name: renamed,
        owner: "demo".to_owned(),
        comment: None,
        connection_limit: None,
        allow_connections: true,
        settings: None,
    };
    let refusal = alter_database(&registry, &conn, &default, &desired, Run::Execute)
        .await
        .expect_err("renaming the default database is refused");
    assert_eq!(
        refusal.to_string(),
        "This is the connection's default database. Change the connection's database first."
    );

    let closes = DatabaseDraft {
        name: default.clone(),
        owner: "demo".to_owned(),
        comment: None,
        connection_limit: None,
        allow_connections: false,
        settings: None,
    };
    let refusal = alter_database(&registry, &conn, &default, &closes, Run::Execute)
        .await
        .expect_err("closing the default database is refused");
    assert_eq!(
        refusal.to_string(),
        "This is the connection's default database. Change the connection's database first."
    );

    let read_only = ConnectionConfig {
        read_only: true,
        ..conn.clone()
    };
    let refusal = alter_database(&registry, &read_only, &default, &desired, Run::Execute)
        .await
        .expect_err("a read-only connection is refused");
    assert!(matches!(refusal, AdminError::ReadOnly(_)), "{refusal:?}");
    assert_eq!(refusal.to_string(), "This connection is read-only.");

    let refusal = drop_database(
        &registry,
        &read_only,
        "powview_test_never_dropped",
        false,
        Run::Execute,
    )
    .await
    .expect_err("a read-only connection is refused");
    assert_eq!(refusal.to_string(), "This connection is read-only.");
}

#[tokio::test]
async fn alter_database_uses_another_maintenance_database_when_the_target_is_the_default() {
    let folder = common::folder::Folder::new("db-admin-maint");
    let Some(conn) = common::connection(&folder.settings()) else {
        return;
    };
    let registry = folder.registry();
    let Some(mut check) = common::connect().await else {
        return;
    };
    let Some(target) = common::database("maint").await else {
        return;
    };

    let conn = ConnectionConfig {
        database: target.clone(),
        ..conn
    };
    common::with_cleanup(
        async {
            let session = registry
                .session(&conn, None)
                .await
                .expect("the target database connects");
            drop(session);

            let desired = DatabaseDraft {
                name: target.clone(),
                owner: "demo".to_owned(),
                comment: None,
                connection_limit: None,
                allow_connections: true,
                settings: Some(vec![common::setting("work_mem", "16MB")]),
            };
            let result = alter_database(&registry, &conn, &target, &desired, Run::Execute)
                .await
                .expect("alter starts");
            assert_ok(&result);
            assert_eq!(
                result.statements,
                [format!(
                    "ALTER DATABASE {} SET work_mem = '16MB'",
                    quote_ident(&target)
                )]
            );
            assert_eq!(result.ran, 1);
            assert_eq!(
                database_settings(&mut check, &target).await,
                ["work_mem=16MB"]
            );

            registry.close_database_pool(&conn.id, &target).await;
        },
        async {
            common::drop_database(&target).await;
        },
    )
    .await;
}
