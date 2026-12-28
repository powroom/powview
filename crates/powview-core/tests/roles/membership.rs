//! Memberships that one role has through two grantors.

use postgres_types::Type;

use powview_core::admin::roles::create_role;
use powview_core::admin::statements::Run;
use powview_core::query::literal::quote_ident;

use super::{connect_as, draft, role_details};
use crate::common;

#[tokio::test]
async fn a_membership_granted_by_two_grantors_is_listed_once() {
    let folder = common::folder::Folder::new("roles-two-grantors");
    let Some(conn) = common::connection(&folder.settings()) else {
        return;
    };
    let registry = folder.registry();
    let Some(mut check) = common::connect().await else {
        return;
    };
    // Since PostgreSQL 16 each grant is its own row in pg_auth_members, one per grantor.
    if check.server_version() < 160_000 {
        return;
    }
    let group = common::unique_name("member_group");
    let granter = common::unique_name("granter");
    let member = common::unique_name("member");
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
            let mut granter_draft = draft(&granter);
            granter_draft.password = Some("granter password".to_owned());
            assert!(
                create_role(&registry, &conn, &granter_draft, Run::Execute)
                    .await
                    .expect("creates the granter")
                    .ok
            );
            assert!(
                create_role(&registry, &conn, &draft(&member), Run::Execute)
                    .await
                    .expect("creates the member")
                    .ok
            );

            // The granter may pass the group on; the superuser grants it too.
            common::execute(
                &mut check,
                &format!(
                    "GRANT {} TO {} WITH ADMIN OPTION",
                    quote_ident(&group),
                    quote_ident(&granter)
                ),
            )
            .await;
            let mut as_granter = connect_as(&granter, "granter password")
                .await
                .expect("logs in");
            common::execute(
                &mut as_granter,
                &format!("GRANT {} TO {}", quote_ident(&group), quote_ident(&member)),
            )
            .await;
            as_granter.close().await;
            common::execute(
                &mut check,
                &format!("GRANT {} TO {}", quote_ident(&group), quote_ident(&member)),
            )
            .await;

            let grants: i64 = check
                .query_one(
                    r#"SELECT count(*)::int8 AS n
                         FROM pg_auth_members m
                         JOIN pg_roles g ON g.oid = m.roleid
                         JOIN pg_roles u ON u.oid = m.member
                        WHERE g.rolname = $1 AND u.rolname = $2"#,
                    &[(&group, Type::TEXT), (&member, Type::TEXT)],
                )
                .await
                .expect("pg_auth_members is readable")
                .get("n")
                .expect("a count");
            assert_eq!(grants, 2);

            let details = role_details(&mut check, &member).await;
            assert_eq!(details.member_of, std::slice::from_ref(&group));
        },
        async {
            common::drop_role(&member).await;
            common::drop_role(&granter).await;
            common::drop_role(&group).await;
        },
    )
    .await;
}
