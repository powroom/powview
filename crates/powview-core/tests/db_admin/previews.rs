//! Previews of database statements: they plan what a run does, change nothing and refuse what a run
//! refuses.

use powview_core::admin::databases::{
    DatabaseCreateDraft, DatabaseDraft, alter_database, create_database, drop_database,
};
use powview_core::admin::error::AdminError;
use powview_core::admin::statements::Run;
use powview_core::connections::types::ConnectionConfig;
use powview_core::query::literal::quote_ident;

use super::{assert_ok, create_draft, database_row};
use crate::common;

#[tokio::test]
async fn database_previews_plan_what_the_run_reports_and_change_nothing() {
    let folder = common::folder::Folder::new("db-admin-preview");
    let Some(conn) = common::connection(&folder.settings()) else {
        return;
    };
    let registry = folder.registry();
    let Some(mut check) = common::connect().await else {
        return;
    };

    let created = common::unique_name("preview_create");
    let renamed = format!("{created}_renamed");
    common::with_cleanup(
        async {
            // CREATE: the preview names the statements and creates nothing.
            let draft = DatabaseCreateDraft {
                comment: Some("Planned".to_owned()),
                connection_limit: Some(3),
                settings: vec![common::setting("work_mem", "64MB")],
                ..create_draft(&created)
            };
            let preview = create_database(&registry, &conn, &draft, Run::Preview)
                .await
                .expect("the preview plans the create");
            assert_ok(&preview);
            assert_eq!(preview.ran, 0);
            assert!(!preview.statements.is_empty(), "{preview:?}");
            assert!(
                !common::database_exists(&mut check, &created).await,
                "a preview creates nothing"
            );
            let run = create_database(&registry, &conn, &draft, Run::Execute)
                .await
                .expect("the create runs");
            assert_ok(&run);
            assert_eq!(preview.statements, run.statements);
            assert!(common::database_exists(&mut check, &created).await);

            // ALTER with a rename: the preview names every statement and renames nothing.
            let desired = DatabaseDraft {
                name: renamed.clone(),
                owner: "demo".to_owned(),
                comment: None,
                connection_limit: Some(7),
                allow_connections: true,
                settings: Some(vec![common::setting("work_mem", "8MB")]),
            };
            let preview = alter_database(&registry, &conn, &created, &desired, Run::Preview)
                .await
                .expect("the preview plans the alter");
            assert_ok(&preview);
            assert_eq!(preview.ran, 0);
            assert!(
                preview
                    .statements
                    .last()
                    .is_some_and(|sql| sql.contains("RENAME TO")),
                "{preview:?}"
            );
            assert!(common::database_exists(&mut check, &created).await);
            assert!(!common::database_exists(&mut check, &renamed).await);
            let row = database_row(&mut check, &created)
                .await
                .expect("the database is listed");
            assert_eq!(row.connection_limit, Some(3), "a preview changes no limit");
            let run = alter_database(&registry, &conn, &created, &desired, Run::Execute)
                .await
                .expect("the alter runs");
            assert_ok(&run);
            assert_eq!(preview.statements, run.statements);
            assert!(common::database_exists(&mut check, &renamed).await);

            // DROP: the preview names the statement and drops nothing.
            let preview = drop_database(&registry, &conn, &renamed, false, Run::Preview)
                .await
                .expect("the preview plans the drop");
            assert_ok(&preview);
            assert_eq!(preview.ran, 0);
            assert_eq!(
                preview.statements,
                [format!("DROP DATABASE {}", quote_ident(&renamed))]
            );
            assert!(common::database_exists(&mut check, &renamed).await);
            let run = drop_database(&registry, &conn, &renamed, false, Run::Execute)
                .await
                .expect("the drop runs");
            assert_ok(&run);
            assert_eq!(preview.statements, run.statements);
            assert!(!common::database_exists(&mut check, &renamed).await);
        },
        async {
            common::drop_database(&renamed).await;
            common::drop_database(&created).await;
        },
    )
    .await;
}

#[tokio::test]
async fn database_previews_refuse_what_a_run_refuses() {
    let folder = common::folder::Folder::new("db-admin-preview-refuse");
    let Some(conn) = common::connection(&folder.settings()) else {
        return;
    };
    let registry = folder.registry();
    let default = conn.database.clone();

    // The connection's own database cannot be dropped, in either mode, with the same message.
    let preview = drop_database(&registry, &conn, &default, false, Run::Preview)
        .await
        .expect_err("the preview refuses the default database");
    let run = drop_database(&registry, &conn, &default, false, Run::Execute)
        .await
        .expect_err("the run refuses the default database");
    assert_eq!(preview.to_string(), run.to_string());
    assert_eq!(
        preview.to_string(),
        "This is the connection's default database. Change the connection's database first."
    );

    // A create with options the draft cannot take: the same refusal in both modes.
    let invalid = DatabaseCreateDraft {
        connection_limit: Some(-1),
        oid: Some(0),
        ..create_draft(&common::unique_name("preview_invalid"))
    };
    let preview = create_database(&registry, &conn, &invalid, Run::Preview)
        .await
        .expect_err("the preview refuses the draft");
    let run = create_database(&registry, &conn, &invalid, Run::Execute)
        .await
        .expect_err("the run refuses the draft");
    assert!(matches!(preview, AdminError::Refused(_)), "{preview:?}");
    assert_eq!(preview.to_string(), run.to_string());

    // The name of any database is taken, also of one that the list of databases never shows.
    let taken = create_database(&registry, &conn, &create_draft("template0"), Run::Preview)
        .await
        .expect_err("the name is taken");
    assert!(matches!(taken, AdminError::Refused(_)), "{taken:?}");
    assert_eq!(taken.to_string(), "The name is already used.");

    // A read-only connection is refused in the preview too.
    let read_only = ConnectionConfig {
        read_only: true,
        ..conn.clone()
    };
    let preview = drop_database(
        &registry,
        &read_only,
        "powview_test_never_dropped",
        false,
        Run::Preview,
    )
    .await
    .expect_err("a read-only connection is refused");
    assert!(matches!(preview, AdminError::ReadOnly(_)), "{preview:?}");
}
