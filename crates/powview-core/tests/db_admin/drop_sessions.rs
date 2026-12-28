//! DROP DATABASE: open sessions block a plain drop, and a forced drop ends them.

use powview_core::admin::databases::drop_database;
use powview_core::admin::statements::Run;
use powview_core::query::literal::quote_ident;

use super::assert_ok;
use crate::common;

#[tokio::test]
async fn drop_database_reports_sessions_and_force_ends_them() {
    let folder = common::folder::Folder::new("db-admin-drop");
    let Some(conn) = common::connection(&folder.settings()) else {
        return;
    };
    let registry = folder.registry();
    let Some(mut check) = common::connect().await else {
        return;
    };
    let Some(target) = common::database("drop").await else {
        return;
    };
    common::with_cleanup(
        async {
            let mut session = common::connect_to(&target)
                .await
                .expect("the test URL is set");
            session
                .execute("SELECT 1")
                .await
                .expect("the target session stays open");

            let result = drop_database(&registry, &conn, &target, false, Run::Execute)
                .await
                .expect("drop returns the SQL error");
            assert!(!result.ok, "{result:?}");
            assert_eq!(
                result.statements,
                [format!("DROP DATABASE {}", quote_ident(&target))]
            );
            assert_eq!(result.ran, 0);
            assert_eq!(result.failed_statement, Some(result.statements[0].clone()));
            let error = result.error.as_ref().expect("the drop failed");
            assert_eq!(error.code.as_deref(), Some("55006"));
            assert_eq!(
                error.message,
                "Other sessions are connected to this database. Turn on \"Disconnect active sessions\" or close them first."
            );
            assert!(common::database_exists(&mut check, &target).await);

            let result = drop_database(&registry, &conn, &target, true, Run::Execute)
                .await
                .expect("the forced drop starts");
            assert_ok(&result);
            assert_eq!(result.ran, 1);
            assert!(!common::database_exists(&mut check, &target).await);
            session.close().await;

            // A missing database is a SQL error in the result, not a refusal.
            let result = drop_database(
                &registry,
                &conn,
                "powview_test_missing_database",
                false,
                Run::Execute,
            )
            .await
            .expect("drop returns the SQL error");
            assert!(!result.ok);
            assert_eq!(result.ran, 0);
            assert_eq!(
                result
                    .error
                    .as_ref()
                    .and_then(|error| error.code.as_deref()),
                Some("3D000")
            );
        },
        async {
            common::drop_database(&target).await;
        },
    )
    .await;
}
