//! The attributes of a role: what the draft writes, what the catalog reads back, and what settles.

use powview_core::admin::roles::{
    DropRoleOptions, PASSWORD_MASK, alter_role, create_role, drop_role,
};
use powview_core::admin::statements::Run;
use powview_core::query::literal::quote_ident;

use super::{as_draft, connect_as, draft, role_details};
use crate::common;

#[tokio::test]
async fn role_crud_reads_and_writes_role_drafts() {
    let folder = common::folder::Folder::new("roles-crud");
    let Some(conn) = common::connection(&folder.settings()) else {
        return;
    };
    let registry = folder.registry();
    let Some(mut check) = common::connect().await else {
        return;
    };
    let group = common::unique_name("group");
    let name = common::unique_name("crud");
    let renamed = common::unique_name("renamed");
    common::with_cleanup(
        async {
            let mut group_draft = draft(&group);
            group_draft.can_login = false;
            assert!(
                create_role(&registry, &conn, &group_draft, Run::Execute)
                    .await
                    .expect("creates the group")
                    .ok
            );

            let mut wanted = draft(&name);
            wanted.can_login = true;
            wanted.superuser = false;
            wanted.create_db = true;
            wanted.create_role = false;
            wanted.inherit = false;
            wanted.replication = false;
            wanted.bypass_rls = true;
            wanted.connection_limit = Some(7);
            wanted.valid_until = Some("2030-06-01".to_owned());
            wanted.member_of = vec![group.clone()];
            wanted.comment = Some("App's role".to_owned());
            wanted.settings = vec![common::setting("work_mem", "64MB")];
            wanted.password = Some("initial password".to_owned());

            let result = create_role(&registry, &conn, &wanted, Run::Execute)
                .await
                .expect("creates");
            assert!(result.ok, "{result:?}");
            assert_eq!(result.ran, result.statements.len());
            for statement in &result.statements {
                assert!(!statement.contains("SCRAM-SHA-256$"), "{statement}");
            }
            let masked: Vec<&String> = result
                .statements
                .iter()
                .filter(|statement| statement.contains(PASSWORD_MASK))
                .collect();
            assert_eq!(masked.len(), 1, "{result:?}");

            let role = role_details(&mut check, &name).await;
            assert!(role.can_login);
            assert!(!role.superuser);
            assert!(role.create_db);
            assert!(!role.create_role);
            assert!(!role.inherit);
            assert!(!role.replication);
            assert!(role.bypass_rls);
            assert_eq!(role.connection_limit, Some(7));
            // A date is midnight in the time zone of the session.
            let valid_until = role.valid_until.as_deref().expect("an expiry");
            assert!(
                valid_until.starts_with("2030-06-01T00:00:00.000000"),
                "{valid_until}"
            );
            assert_eq!(role.member_of, std::slice::from_ref(&group));
            assert_eq!(role.comment.as_deref(), Some("App's role"));
            assert_eq!(role.settings, [common::setting("work_mem", "64MB")]);
            assert_eq!(role.has_password, Some(true));
            assert!(!role.is_current_user);
            assert_eq!(role.sessions, 0);

            // The same draft changes nothing.
            let unchanged = alter_role(&registry, &conn, &name, &as_draft(&role), Run::Execute)
                .await
                .expect("no-op alter");
            assert!(unchanged.ok, "{unchanged:?}");
            assert!(unchanged.statements.is_empty());
            assert_eq!(unchanged.ran, 0);
            assert_eq!(unchanged.failed_statement, None);
            assert_eq!(unchanged.error, None);

            // A password-only change is masked, and the new password works.
            let mut password_change = as_draft(&role);
            password_change.password = Some("second password".to_owned());
            let changed = alter_role(&registry, &conn, &name, &password_change, Run::Execute)
                .await
                .expect("sets a password");
            assert!(changed.ok, "{changed:?}");
            assert_eq!(
                changed.statements,
                [format!(
                    "ALTER ROLE {} WITH PASSWORD {}",
                    quote_ident(&name),
                    PASSWORD_MASK
                )]
            );
            let authenticated = connect_as(&name, "second password")
                .await
                .expect("the new password authenticates");
            authenticated.close().await;

            // Everything at once: attributes, membership, comment, settings, then the
            // rename last so the earlier statements still use the current name.
            let mut after = as_draft(&role);
            after.name = renamed.clone();
            after.can_login = false;
            after.create_db = false;
            after.inherit = true;
            after.bypass_rls = false;
            after.connection_limit = None;
            after.valid_until = None;
            after.member_of = Vec::new();
            after.comment = None;
            after.settings = vec![common::setting("search_path", "public")];
            let changed = alter_role(&registry, &conn, &name, &after, Run::Execute)
                .await
                .expect("alters");
            assert!(changed.ok, "{changed:?}");
            assert_eq!(
                changed.statements,
                [
                    format!(
                        "ALTER ROLE {} WITH NOLOGIN NOCREATEDB INHERIT NOBYPASSRLS CONNECTION LIMIT -1 VALID UNTIL 'infinity'",
                        quote_ident(&name)
                    ),
                    format!("REVOKE {} FROM {}", quote_ident(&group), quote_ident(&name)),
                    format!("COMMENT ON ROLE {} IS NULL", quote_ident(&name)),
                    format!(
                        "ALTER ROLE {} SET search_path = 'public'",
                        quote_ident(&name)
                    ),
                    format!("ALTER ROLE {} RESET work_mem", quote_ident(&name)),
                    format!(
                        "ALTER ROLE {} RENAME TO {}",
                        quote_ident(&name),
                        quote_ident(&renamed)
                    ),
                ]
            );

            let role = role_details(&mut check, &renamed).await;
            assert_eq!(role.name, renamed);
            assert!(!role.can_login);
            assert_eq!(role.connection_limit, None);
            assert_eq!(role.valid_until, None);
            assert!(role.member_of.is_empty());
            assert_eq!(role.comment, None);
            assert_eq!(role.settings, [common::setting("search_path", "public")]);

            // A draft that names a taken role is refused before any SQL runs.
            let mut taken = as_draft(&role);
            taken.name = group.clone();
            let error = alter_role(&registry, &conn, &renamed, &taken, Run::Execute)
                .await
                .expect_err("taken name");
            assert_eq!(error.to_string(), "The name is already used.");

            let dropped = drop_role(
                &registry,
                &conn,
                &renamed,
                &DropRoleOptions::default(),
                Run::Execute,
            )
            .await
            .expect("drops");
            assert!(dropped.ok, "{dropped:?}");
            assert_eq!(
                dropped.statements,
                [format!("DROP ROLE {}", quote_ident(&renamed))]
            );
        },
        async {
            common::drop_role(&renamed).await;
            common::drop_role(&name).await;
            common::drop_role(&group).await;
        },
    )
    .await;
}

#[tokio::test]
async fn valid_until_is_read_back_in_the_session_time_zone() {
    let folder = common::folder::Folder::new("roles-valid-until");
    let Some(conn) = common::connection(&folder.settings()) else {
        return;
    };
    let registry = folder.registry();
    let Some(mut check) = common::connect().await else {
        return;
    };
    let name = common::unique_name("expiry");
    common::with_cleanup(
        async {
            let mut wanted = draft(&name);
            wanted.valid_until = Some("2030-06-01T00:00:00Z".to_owned());
            assert!(
                create_role(&registry, &conn, &wanted, Run::Execute)
                    .await
                    .expect("creates")
                    .ok
            );

            // One instant, written with the offset that each zone has on that day.
            for (zone, expected) in [
                ("Asia/Jakarta", "2030-06-01T07:00:00.000000+07:00"),
                ("America/New_York", "2030-05-31T20:00:00.000000-04:00"),
                ("UTC", "2030-06-01T00:00:00.000000+00:00"),
            ] {
                common::execute(&mut check, &format!("SET TimeZone = '{zone}'")).await;
                let role = role_details(&mut check, &name).await;
                assert_eq!(role.valid_until.as_deref(), Some(expected), "{zone}");
            }

            // The value as a new session reads it changes nothing.
            common::execute(&mut check, "RESET TimeZone").await;
            let role = role_details(&mut check, &name).await;
            let unchanged = alter_role(&registry, &conn, &name, &as_draft(&role), Run::Execute)
                .await
                .expect("no-op alter");
            assert!(unchanged.statements.is_empty(), "{unchanged:?}");

            // A date is midnight in the zone of the session.
            let mut dated = as_draft(&role);
            dated.valid_until = Some("2030-07-01".to_owned());
            let changed = alter_role(&registry, &conn, &name, &dated, Run::Execute)
                .await
                .expect("alters");
            assert!(changed.ok, "{changed:?}");
            assert_eq!(changed.ran, 1);
            let role = role_details(&mut check, &name).await;
            let valid_until = role.valid_until.as_deref().expect("an expiry");
            assert!(
                valid_until.starts_with("2030-07-01T00:00:00.000000"),
                "{valid_until}"
            );
        },
        async {
            common::drop_role(&name).await;
        },
    )
    .await;
}

#[tokio::test]
async fn a_list_setting_is_stored_as_names_and_settles() {
    let folder = common::folder::Folder::new("roles-list-setting");
    let Some(conn) = common::connection(&folder.settings()) else {
        return;
    };
    let registry = folder.registry();
    let Some(mut check) = common::connect().await else {
        return;
    };
    let name = common::unique_name("listed");
    common::with_cleanup(
        async {
            let mut wanted = draft(&name);
            wanted.settings = vec![common::setting("search_path", "app, public")];
            let created = create_role(&registry, &conn, &wanted, Run::Execute)
                .await
                .expect("creates");
            assert!(created.ok, "{created:?}");

            let role = role_details(&mut check, &name).await;
            assert_eq!(
                role.settings,
                [common::setting("search_path", "app, public")]
            );

            // The stored value is the list it was written as, so the same draft has nothing to do.
            let settled = alter_role(&registry, &conn, &name, &as_draft(&role), Run::Execute)
                .await
                .expect("no-op alter");
            assert!(settled.ok, "{settled:?}");
            assert!(settled.statements.is_empty(), "{settled:?}");
        },
        async {
            common::drop_role(&name).await;
        },
    )
    .await;
}
