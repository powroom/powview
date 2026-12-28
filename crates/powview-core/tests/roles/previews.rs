//! Previews of role statements: they plan what a run does, hide the password, change nothing and
//! refuse what a run refuses.

use powview_core::admin::error::AdminError;
use powview_core::admin::privileges::{
    RolePrivilegesDraft, SchemaLevel, SchemaPrivilegesDraft, apply_role_privileges,
};
use powview_core::admin::roles::{
    DropRoleOptions, PASSWORD_MASK, alter_role, create_role, drop_role,
};
use powview_core::admin::statements::Run;
use powview_core::connections::types::ConnectionConfig;
use powview_core::query::literal::quote_ident;

use super::{draft, remove_schema, role_details};
use crate::common;

#[tokio::test]
async fn role_previews_plan_what_the_run_reports_hide_the_password_and_change_nothing() {
    let folder = common::folder::Folder::new("roles-preview");
    let Some(conn) = common::connection(&folder.settings()) else {
        return;
    };
    let registry = folder.registry();
    let Some(mut check) = common::connect().await else {
        return;
    };
    let name = common::unique_name("preview");
    let renamed = format!("{name}_renamed");
    let schema = common::unique_name("preview_schema");
    common::with_cleanup(
        async {
            // CREATE: the preview hides the verifier and creates nothing.
            let mut wanted = draft(&name);
            wanted.password = Some("preview-secret".to_owned());
            wanted.comment = Some("Planned".to_owned());
            let preview = create_role(&registry, &conn, &wanted, Run::Preview)
                .await
                .expect("the preview plans the create");
            assert!(preview.ok, "{preview:?}");
            assert_eq!(preview.ran, 0);
            assert!(
                preview
                    .statements
                    .iter()
                    .any(|sql| sql.contains(PASSWORD_MASK)),
                "{preview:?}"
            );
            assert!(
                preview
                    .statements
                    .iter()
                    .all(|sql| !sql.contains("SCRAM-SHA-256$")),
                "{preview:?}"
            );
            assert!(
                !common::role_exists(&mut check, &name).await,
                "a preview creates nothing"
            );
            let created = create_role(&registry, &conn, &wanted, Run::Execute)
                .await
                .expect("the create runs");
            assert!(created.ok, "{created:?}");
            // The verifiers differ by salt, but both results show the same masked text.
            assert_eq!(preview.statements, created.statements);

            // ALTER with a rename and a connection limit: nothing changes in the preview.
            let mut changed = draft(&renamed);
            changed.comment = Some("Changed".to_owned());
            changed.connection_limit = Some(4);
            let preview = alter_role(&registry, &conn, &name, &changed, Run::Preview)
                .await
                .expect("the preview plans the alter");
            assert!(preview.ok, "{preview:?}");
            assert_eq!(preview.ran, 0);
            assert!(
                preview
                    .statements
                    .last()
                    .is_some_and(|sql| sql.contains("RENAME TO")),
                "{preview:?}"
            );
            assert!(common::role_exists(&mut check, &name).await);
            assert!(!common::role_exists(&mut check, &renamed).await);
            assert_eq!(role_details(&mut check, &name).await.connection_limit, None);
            let altered = alter_role(&registry, &conn, &name, &changed, Run::Execute)
                .await
                .expect("the alter runs");
            assert!(altered.ok, "{altered:?}");
            assert_eq!(preview.statements, altered.statements);
            assert!(common::role_exists(&mut check, &renamed).await);

            // Privileges of the renamed role on a schema of its own: the preview plans the grants and
            // leaves them out. Only a schema is changed, so no database-wide grant runs alongside other tests.
            let Some(mut in_database) = common::connect_to(&conn.database).await else {
                return;
            };
            common::execute(
                &mut in_database,
                &format!("CREATE SCHEMA {}", quote_ident(&schema)),
            )
            .await;
            let grant = RolePrivilegesDraft {
                databases: Vec::new(),
                schemas: vec![SchemaPrivilegesDraft {
                    name: schema.clone(),
                    level: SchemaLevel::Read,
                }],
            };
            let preview = apply_role_privileges(
                &registry,
                &conn,
                &conn.database,
                &renamed,
                &grant,
                Run::Preview,
            )
            .await
            .expect("the preview plans the privileges");
            assert!(preview.ok, "{preview:?}");
            assert_eq!(preview.ran, 0);
            assert!(!preview.statements.is_empty(), "{preview:?}");
            let run_result = apply_role_privileges(
                &registry,
                &conn,
                &conn.database,
                &renamed,
                &grant,
                Run::Execute,
            )
            .await
            .expect("the privileges are applied");
            assert!(run_result.ok, "{run_result:?}");
            assert_eq!(preview.statements, run_result.statements);

            // DROP: the preview names the statement and drops nothing.
            // The role still holds the grants on the schema, so the drop takes its objects and grants too.
            let options = DropRoleOptions {
                reassign_to: None,
                drop_owned: true,
            };
            let preview = drop_role(&registry, &conn, &renamed, &options, Run::Preview)
                .await
                .expect("the preview plans the drop");
            assert!(preview.ok, "{preview:?}");
            assert_eq!(preview.ran, 0);
            assert_eq!(
                preview.statements,
                [
                    format!("DROP OWNED BY {}", quote_ident(&renamed)),
                    format!("DROP ROLE {}", quote_ident(&renamed)),
                ]
            );
            assert!(common::role_exists(&mut check, &renamed).await);
            let dropped = drop_role(&registry, &conn, &renamed, &options, Run::Execute)
                .await
                .expect("the drop runs");
            assert!(dropped.ok, "{dropped:?}");
            assert_eq!(preview.statements, dropped.statements);
            assert!(!common::role_exists(&mut check, &renamed).await);
        },
        async {
            remove_schema(&schema).await;
            common::drop_role(&renamed).await;
            common::drop_role(&name).await;
        },
    )
    .await;
}

#[tokio::test]
async fn role_previews_refuse_what_a_run_refuses_and_a_read_only_connection_is_refused() {
    let folder = common::folder::Folder::new("roles-preview-refuse");
    let Some(conn) = common::connection(&folder.settings()) else {
        return;
    };
    let registry = folder.registry();
    let Some(mut check) = common::connect().await else {
        return;
    };
    let name = common::unique_name("preview_taken");
    common::with_cleanup(
        async {
            common::execute(
                &mut check,
                &format!("CREATE ROLE {} NOLOGIN", quote_ident(&name)),
            )
            .await;

            // A name already in use is refused in both modes with the same message.
            let taken = draft(&name);
            let preview = create_role(&registry, &conn, &taken, Run::Preview)
                .await
                .expect_err("the preview refuses the name");
            let run = create_role(&registry, &conn, &taken, Run::Execute)
                .await
                .expect_err("the run refuses the name");
            assert!(matches!(preview, AdminError::Refused(_)), "{preview:?}");
            assert_eq!(preview.to_string(), run.to_string());
            assert_eq!(preview.to_string(), "The name is already used.");

            // A read-only connection is refused in the preview.
            let read_only = ConnectionConfig {
                read_only: true,
                ..conn.clone()
            };
            let preview = create_role(
                &registry,
                &read_only,
                &draft(&common::unique_name("ro")),
                Run::Preview,
            )
            .await
            .expect_err("a read-only connection is refused");
            assert!(matches!(preview, AdminError::ReadOnly(_)), "{preview:?}");
        },
        async {
            common::drop_role(&name).await;
        },
    )
    .await;
}
