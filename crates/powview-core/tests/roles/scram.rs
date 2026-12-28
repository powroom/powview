//! SCRAM-SHA-256 passwords: the verifier that a role gets, and the logins that it allows.

use postgres_types::Type;

use powview_core::admin::roles::{PASSWORD_MASK, create_role};
use powview_core::admin::statements::Run;

use super::{connect_as, draft};
use crate::common;

#[tokio::test]
async fn scram_verifier_authenticates_a_real_connection() {
    let folder = common::folder::Folder::new("roles-scram");
    let Some(conn) = common::connection(&folder.settings()) else {
        return;
    };
    let registry = folder.registry();
    let Some(mut check) = common::connect().await else {
        return;
    };
    let name = common::unique_name("scram");
    let composed = common::unique_name("scram_composed");
    common::with_cleanup(
        async {
            // Full-width letters and digits: SASLprep maps them to ASCII. Connecting with
            // the ASCII form proves the verifier was built from the prepared text.
            let password = "\u{ff21}\u{ff22}\u{ff23}\u{ff11}\u{ff12}\u{ff13}";
            let mut wanted = draft(&name);
            wanted.password = Some(password.to_owned());

            let result = create_role(&registry, &conn, &wanted, Run::Execute)
                .await
                .expect("creates");
            assert!(result.ok, "{result:?}");
            assert_eq!(result.ran, 1);
            assert_eq!(result.statements.len(), 1);
            // The verifier never leaves the server.
            assert!(result.statements[0].contains(PASSWORD_MASK), "{result:?}");
            assert!(
                !result.statements[0].contains("SCRAM-SHA-256$"),
                "{result:?}"
            );

            let verifier: Option<String> = check
                .query_one(
                    "SELECT rolpassword AS verifier FROM pg_authid WHERE rolname = $1",
                    &[(&name, Type::TEXT)],
                )
                .await
                .expect("reads the verifier")
                .get("verifier")
                .expect("text or null");
            let verifier = verifier.expect("the role has a verifier");
            assert!(verifier.starts_with("SCRAM-SHA-256$4096:"), "{verifier}");
            assert_eq!(verifier.matches('$').count(), 2, "{verifier}");

            let mut authenticated = connect_as(&name, "ABC123")
                .await
                .expect("the prepared password authenticates");
            let who: String = authenticated
                .query_one("SELECT current_user::text AS who", &[])
                .await
                .expect("queries as the role")
                .get("who")
                .expect("text");
            assert_eq!(who, name);
            authenticated.close().await;

            // PostgreSQL refuses a wrong password with SQLSTATE 28P01.
            let Err(refusal) = connect_as(&name, "abc123").await else {
                panic!("a wrong password must not authenticate");
            };
            assert_eq!(refusal.code(), Some("28P01"), "{refusal}");

            // A decomposed password and its composed form are the same after SASLprep,
            // so a client may send either one.
            let mut wanted = draft(&composed);
            wanted.password = Some("e\u{301}".to_owned());
            let result = create_role(&registry, &conn, &wanted, Run::Execute)
                .await
                .expect("creates");
            assert!(result.ok, "{result:?}");
            let authenticated = connect_as(&composed, "\u{e9}")
                .await
                .expect("the composed password authenticates");
            authenticated.close().await;
        },
        async {
            common::drop_role(&composed).await;
            common::drop_role(&name).await;
        },
    )
    .await;
}
