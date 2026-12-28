//! What a role sees of the other roles when it lists them: the password flags depend on its rights.

use powview_core::admin::error::AdminError;
use powview_core::admin::privileges::read_role_privileges;
use powview_core::admin::roles::{create_role, list_role_details};
use powview_core::admin::statements::Run;

use super::{connect_as, draft};
use crate::common;

#[tokio::test]
async fn a_role_that_reads_all_data_sees_whether_passwords_are_set() {
    let folder = common::folder::Folder::new("roles-read-all");
    let Some(conn) = common::connection(&folder.settings()) else {
        return;
    };
    let registry = folder.registry();
    let reader = common::unique_name("reader");
    common::with_cleanup(
        async {
            let mut wanted = draft(&reader);
            wanted.password = Some("reader password".to_owned());
            wanted.member_of = vec!["pg_read_all_data".to_owned()];
            assert!(
                create_role(&registry, &conn, &wanted, Run::Execute)
                    .await
                    .expect("creates")
                    .ok
            );

            let mut session = connect_as(&reader, "reader password")
                .await
                .expect("logs in");
            let details = list_role_details(&mut session)
                .await
                .expect("lists roles as a reader");
            let own = details
                .iter()
                .find(|details| details.name == reader)
                .expect("the role is listed");
            assert_eq!(own.has_password, Some(true));
            session.close().await;
        },
        async {
            common::drop_role(&reader).await;
        },
    )
    .await;
}

#[tokio::test]
async fn a_non_superuser_sees_an_unknown_password() {
    let folder = common::folder::Folder::new("roles-plain");
    let Some(conn) = common::connection(&folder.settings()) else {
        return;
    };
    let registry = folder.registry();
    let role = common::unique_name("plain");
    common::with_cleanup(
        async {
            let mut wanted = draft(&role);
            wanted.password = Some("plain password".to_owned());
            assert!(
                create_role(&registry, &conn, &wanted, Run::Execute)
                    .await
                    .expect("creates")
                    .ok
            );

            let mut session = connect_as(&role, "plain password").await.expect("logs in");
            let details = list_role_details(&mut session)
                .await
                .expect("lists roles as a non-superuser");
            let own = details
                .iter()
                .find(|details| details.name == role)
                .expect("the role is listed");
            assert_eq!(own.has_password, None);
            assert!(own.is_current_user);
            assert!(!details.iter().any(|details| details.has_password.is_some()));

            // Reading a role that does not exist is an explicit error.
            let error = read_role_privileges(&mut session, &common::unique_name("absent"))
                .await
                .expect_err("unknown role");
            assert!(matches!(error, AdminError::NotFound(_)), "{error:?}");
            session.close().await;
        },
        async {
            common::drop_role(&role).await;
        },
    )
    .await;
}
