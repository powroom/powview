//! The refusals of role statements and their fixed messages.

use powview_core::admin::error::AdminError;
use powview_core::admin::roles::{
    DEPENDENT_OBJECTS_MESSAGE, DropRoleOptions, OWN_USER_MESSAGE, alter_role, create_role,
    drop_role,
};
use powview_core::admin::statements::Run;
use powview_core::query::literal::quote_ident;

use super::{as_draft, connect_as, draft, remove_schema, role_details};
use crate::common;

#[tokio::test]
async fn role_errors_have_fixed_messages() {
    let folder = common::folder::Folder::new("roles-errors");
    let Some(conn) = common::connection(&folder.settings()) else {
        return;
    };
    let registry = folder.registry();
    let Some(mut check) = common::connect().await else {
        return;
    };
    let missing = common::unique_name("missing");
    let busy = common::unique_name("busy");
    let reassigned = common::unique_name("reassigned");
    let schema = common::unique_name("schema");
    common::with_cleanup(
        async {
            // Read-only first, before anything is read.
            let mut read_only = conn.clone();
            read_only.read_only = true;
            let error = create_role(
                &registry,
                &read_only,
                &draft(&common::unique_name("readonly")),
                Run::Execute,
            )
            .await
            .expect_err("read-only");
            assert_eq!(error.to_string(), "This connection is read-only.");

            let error = alter_role(&registry, &conn, &missing, &draft(&missing), Run::Execute)
                .await
                .expect_err("unknown role");
            assert!(matches!(error, AdminError::NotFound(_)), "{error:?}");
            assert_eq!(
                error.to_string(),
                format!("Role \"{missing}\" was not found, or it cannot be changed.")
            );

            let error = drop_role(
                &registry,
                &conn,
                &missing,
                &DropRoleOptions::default(),
                Run::Execute,
            )
            .await
            .expect_err("unknown role");
            assert!(matches!(error, AdminError::NotFound(_)), "{error:?}");
            assert_eq!(
                error.to_string(),
                format!("Role \"{missing}\" was not found, or it cannot be changed.")
            );

            let error = drop_role(
                &registry,
                &conn,
                "demo",
                &DropRoleOptions::default(),
                Run::Execute,
            )
            .await
            .expect_err("own user");
            assert_eq!(error.to_string(), OWN_USER_MESSAGE);

            // pow/view's own user cannot be renamed or turned into a group.
            let operator = role_details(&mut check, "demo").await;
            let mut rename = as_draft(&operator);
            rename.name = common::unique_name("other");
            let error = alter_role(&registry, &conn, "demo", &rename, Run::Execute)
                .await
                .expect_err("own user");
            assert_eq!(error.to_string(), OWN_USER_MESSAGE);
            let mut group = as_draft(&operator);
            group.can_login = false;
            let error = alter_role(&registry, &conn, "demo", &group, Run::Execute)
                .await
                .expect_err("own user");
            assert_eq!(error.to_string(), OWN_USER_MESSAGE);

            // A role with an open session cannot be dropped.
            let mut wanted = draft(&busy);
            wanted.password = Some("busy password".to_owned());
            assert!(
                create_role(&registry, &conn, &wanted, Run::Execute)
                    .await
                    .expect("creates")
                    .ok
            );
            let session = connect_as(&busy, "busy password").await.expect("logs in");
            let error = drop_role(
                &registry,
                &conn,
                &busy,
                &DropRoleOptions::default(),
                Run::Execute,
            )
            .await
            .expect_err("sessions block the drop");
            assert_eq!(
                error.to_string(),
                "1 session is logged in as this role. End it first."
            );
            session.close().await;

            // The reassignment target must be another existing role.
            assert!(
                create_role(&registry, &conn, &draft(&reassigned), Run::Execute)
                    .await
                    .expect("creates")
                    .ok
            );
            let error = drop_role(
                &registry,
                &conn,
                &reassigned,
                &DropRoleOptions {
                    reassign_to: Some(reassigned.clone()),
                    drop_owned: false,
                },
                Run::Execute,
            )
            .await
            .expect_err("cannot reassign to itself");
            assert_eq!(
                error.to_string(),
                "Choose another existing role to take over its objects."
            );
            let error = drop_role(
                &registry,
                &conn,
                &reassigned,
                &DropRoleOptions {
                    reassign_to: Some(common::unique_name("nobody")),
                    drop_owned: false,
                },
                Run::Execute,
            )
            .await
            .expect_err("must be an existing role");
            assert_eq!(
                error.to_string(),
                "Choose another existing role to take over its objects."
            );

            // An owned table blocks DROP ROLE; SQLSTATE 2BP01 gets the friendly message.
            common::execute(
                &mut check,
                &format!("CREATE SCHEMA {}", quote_ident(&schema)),
            )
            .await;
            common::execute(
                &mut check,
                &format!("CREATE TABLE {}.t (id integer)", quote_ident(&schema)),
            )
            .await;
            common::execute(
                &mut check,
                &format!(
                    "ALTER TABLE {}.t OWNER TO {}",
                    quote_ident(&schema),
                    quote_ident(&reassigned)
                ),
            )
            .await;
            let blocked = drop_role(
                &registry,
                &conn,
                &reassigned,
                &DropRoleOptions::default(),
                Run::Execute,
            )
            .await
            .expect("the SQL error comes back in the result");
            assert!(!blocked.ok);
            assert_eq!(blocked.ran, 0);
            assert_eq!(
                blocked.failed_statement,
                Some(format!("DROP ROLE {}", quote_ident(&reassigned)))
            );
            let error = blocked.error.expect("an error is reported");
            assert_eq!(error.code.as_deref(), Some("2BP01"));
            assert_eq!(error.message, DEPENDENT_OBJECTS_MESSAGE);

            // REASSIGN OWNED BY + DROP OWNED BY make it possible.
            let dropped = drop_role(
                &registry,
                &conn,
                &reassigned,
                &DropRoleOptions {
                    reassign_to: Some("demo".to_owned()),
                    drop_owned: true,
                },
                Run::Execute,
            )
            .await
            .expect("drops");
            assert!(dropped.ok, "{dropped:?}");
            assert_eq!(
                dropped.statements,
                [
                    format!(
                        "REASSIGN OWNED BY {} TO {}",
                        quote_ident(&reassigned),
                        quote_ident("demo")
                    ),
                    format!("DROP OWNED BY {}", quote_ident(&reassigned)),
                    format!("DROP ROLE {}", quote_ident(&reassigned)),
                ]
            );
        },
        async {
            remove_schema(&schema).await;
            common::drop_role(&reassigned).await;
            common::drop_role(&busy).await;
        },
    )
    .await;
}
