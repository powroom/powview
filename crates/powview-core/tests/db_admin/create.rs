//! CREATE DATABASE: the options it builds, the drafts it refuses and the copies of a template.

use powview_core::admin::databases::{DatabaseCreateDraft, LocaleProvider, create_database};
use powview_core::admin::error::AdminError;
use powview_core::admin::statements::Run;
use powview_core::connections::types::ConnectionConfig;
use powview_core::query::literal::quote_ident;

use super::{assert_ok, create_draft, database_row, database_settings};
use crate::common;

#[tokio::test]
async fn create_database_works_after_a_session_of_template1_was_dropped() {
    let folder = common::folder::Folder::new("db-admin-template1");
    let Some(conn) = common::connection(&folder.settings()) else {
        return;
    };
    let registry = folder.registry();
    let Some(mut check) = common::connect().await else {
        return;
    };
    let created = common::unique_name("template1");
    common::with_cleanup(
        async {
            // A session of template1 that goes back to the pool stays open there. It would block every
            // copy of template1 unless the pool of the source closes first.
            let session = registry
                .session(&conn, Some("template1"))
                .await
                .expect("template1 connects");
            drop(session);

            let draft = create_draft(&created);
            let result = create_database(&registry, &conn, &draft, Run::Execute)
                .await
                .expect("create starts");
            assert_ok(&result);
            assert!(common::database_exists(&mut check, &created).await);

            registry.close_database_pool(&conn.id, &created).await;
        },
        async {
            common::drop_database(&created).await;
        },
    )
    .await;
}

#[tokio::test]
async fn create_database_builds_the_options_and_rejects_invalid_drafts() {
    let folder = common::folder::Folder::new("db-admin-create");
    let Some(conn) = common::connection(&folder.settings()) else {
        return;
    };
    let registry = folder.registry();
    let Some(mut check) = common::connect().await else {
        return;
    };
    let created = common::unique_name("create");
    let draft = DatabaseCreateDraft {
        connection_limit: Some(3),
        comment: Some("Created by the db admin test".to_owned()),
        settings: vec![
            common::setting("work_mem", "32MB"),
            common::setting("search_path", "public"),
        ],
        ..create_draft(&created)
    };
    common::with_cleanup(
        async {
            let result = create_database(&registry, &conn, &draft, Run::Execute)
                .await
                .expect("create starts");
            assert_ok(&result);
            assert_eq!(
                result.statements,
                [
                    format!(
                        "CREATE DATABASE {} WITH OWNER = \"demo\" CONNECTION LIMIT = 3",
                        quote_ident(&created)
                    ),
                    format!(
                        "COMMENT ON DATABASE {} IS 'Created by the db admin test'",
                        quote_ident(&created)
                    ),
                    format!(
                        "ALTER DATABASE {} SET work_mem = '32MB'",
                        quote_ident(&created)
                    ),
                    format!(
                        "ALTER DATABASE {} SET search_path = 'public'",
                        quote_ident(&created)
                    ),
                ]
            );
            assert!(common::database_exists(&mut check, &created).await);
            let row = database_row(&mut check, &created)
                .await
                .expect("the created database exists");
            assert_eq!(row.connection_limit, Some(3));
            assert!(row.allow_connections);
            assert_eq!(row.comment.as_deref(), Some("Created by the db admin test"));
            let settings = database_settings(&mut check, &created).await;
            assert!(
                settings.contains(&"work_mem=32MB".to_owned()),
                "{settings:?}"
            );
            assert!(
                settings.contains(&"search_path=public".to_owned()),
                "{settings:?}"
            );

            // The name check uses the server's database list.
            let duplicate = create_database(&registry, &conn, &draft, Run::Execute)
                .await
                .expect_err("the name is already used");
            assert!(matches!(duplicate, AdminError::Refused(_)), "{duplicate:?}");
            assert_eq!(duplicate.to_string(), "The name is already used.");

            let blank = DatabaseCreateDraft {
                name: String::new(),
                ..draft.clone()
            };
            let refusal = create_database(&registry, &conn, &blank, Run::Execute)
                .await
                .expect_err("the name is required");
            assert_eq!(refusal.to_string(), "The name is required.");

            let negative_limit = DatabaseCreateDraft {
                name: common::unique_name("limit"),
                connection_limit: Some(-1),
                ..draft.clone()
            };
            let refusal = create_database(&registry, &conn, &negative_limit, Run::Execute)
                .await
                .expect_err("the limit is invalid");
            assert_eq!(
                refusal.to_string(),
                "Connection limit must be a whole number, 0 or more. Leave it empty for no limit."
            );

            let invalid_setting = DatabaseCreateDraft {
                name: common::unique_name("setting"),
                settings: vec![common::setting("bad name", "x")],
                ..draft.clone()
            };
            let refusal = create_database(&registry, &conn, &invalid_setting, Run::Execute)
                .await
                .expect_err("the setting name is invalid");
            assert_eq!(
                refusal.to_string(),
                "Setting \"bad name\": Use letters, digits, underscores and dots, starting with a letter or underscore."
            );

            let read_only = ConnectionConfig {
                read_only: true,
                ..conn.clone()
            };
            let refusal = create_database(&registry, &read_only, &draft, Run::Execute)
                .await
                .expect_err("a read-only connection is refused");
            assert_eq!(refusal.to_string(), "This connection is read-only.");

            registry.close_database_pool(&conn.id, &created).await;
        },
        async {
            common::drop_database(&created).await;
        },
    )
    .await;
}

#[tokio::test]
async fn create_database_explains_that_a_copied_source_has_sessions() {
    let folder = common::folder::Folder::new("db-admin-copy");
    let Some(conn) = common::connection(&folder.settings()) else {
        return;
    };
    let registry = folder.registry();
    let Some(mut check) = common::connect().await else {
        return;
    };
    let Some(source) = common::database("source").await else {
        return;
    };
    let copy = common::unique_name("copy");
    common::with_cleanup(
        async {
            let mut source_session = common::connect_to(&source)
                .await
                .expect("the test URL is set");
            source_session
                .execute("SELECT 1")
                .await
                .expect("the source session stays open");

            let draft = DatabaseCreateDraft {
                template: Some(source.clone()),
                ..create_draft(&copy)
            };
            let result = create_database(&registry, &conn, &draft, Run::Execute)
                .await
                .expect("create returns the SQL error");
            assert!(!result.ok, "{result:?}");
            assert_eq!(result.ran, 0);
            assert_eq!(result.failed_statement, Some(result.statements[0].clone()));
            let error = result.error.as_ref().expect("the create failed");
            assert_eq!(error.code.as_deref(), Some("55006"));
            assert_eq!(
                error.message,
                format!(
                    "Someone is connected to {source}, so it cannot be copied right now. Close those sessions and try again."
                )
            );
            assert!(!common::database_exists(&mut check, &copy).await);

            source_session.close().await;
            let result = create_database(&registry, &conn, &draft, Run::Execute)
                .await
                .expect("the copy starts");
            assert_ok(&result);
            assert!(common::database_exists(&mut check, &copy).await);
            registry.close_database_pool(&conn.id, &copy).await;
        },
        async {
            common::drop_database(&copy).await;
            common::drop_database(&source).await;
        },
    )
    .await;
}

#[tokio::test]
async fn a_libc_locale_on_a_template0_copy_builds_on_every_version() {
    let folder = common::folder::Folder::new("db-admin-libc");
    let Some(conn) = common::connection(&folder.settings()) else {
        return;
    };
    let registry = folder.registry();
    let Some(mut check) = common::connect().await else {
        return;
    };
    let created = common::unique_name("libc_locale");
    common::with_cleanup(
        async {
            let draft = DatabaseCreateDraft {
                template: Some("template0".to_owned()),
                locale_provider: Some(LocaleProvider::Libc),
                locale: Some("C".to_owned()),
                ..create_draft(&created)
            };
            let result = create_database(&registry, &conn, &draft, Run::Execute)
                .await
                .expect("the create starts");
            assert_ok(&result);
            assert!(common::database_exists(&mut check, &created).await);
            // Before PostgreSQL 15 the provider clause is not written, on 15 and later it is.
            let has_provider = result.statements[0].contains("LOCALE_PROVIDER = libc");
            assert_eq!(
                has_provider,
                check.server_version() >= 150_000,
                "{result:?}"
            );
        },
        async {
            common::drop_database(&created).await;
        },
    )
    .await;
}
