//! Schema and database privileges of a role: how they are applied, how they read back, and what the
//! read, write and custom levels mean in the catalog.

use postgres_types::Type;

use powview_core::admin::error::AdminError;
use powview_core::admin::privileges::{
    DatabasePrivilegesDraft, OWN_PRIVILEGES_MESSAGE, RolePrivilegesDraft, SUPERUSER_MESSAGE,
    SchemaAccessLevel, SchemaLevel, SchemaPrivileges, SchemaPrivilegesDraft, apply_role_privileges,
    privileges_refusal, read_role_privileges,
};
use powview_core::admin::roles::create_role;
use powview_core::admin::statements::Run;
use powview_core::postgres::Connection;
use powview_core::query::literal::quote_ident;

use super::{draft, remove_schema};
use crate::common;

/// Every right that `role` holds in `schema`, one line each, sorted: on the schema, on every relation
/// of it (partitions included), on a column, and in the default privileges for the schema. Reads the catalog only.
async fn rights_in(check: &mut Connection, role: &str, schema: &str) -> Vec<String> {
    let rows = check
        .query(
            r#"SELECT 'schema ' || a.privilege_type AS line
                 FROM pg_namespace n
                CROSS JOIN LATERAL aclexplode(n.nspacl) a
                WHERE n.nspname = $2 AND a.grantee = (SELECT oid FROM pg_roles WHERE rolname = $1)
               UNION ALL
               SELECT 'relation ' || c.relkind::text || ' ' || c.relname || ' ' || a.privilege_type
                 FROM pg_class c
                CROSS JOIN LATERAL aclexplode(c.relacl) a
                WHERE c.relnamespace = (SELECT oid FROM pg_namespace WHERE nspname = $2)
                  AND a.grantee = (SELECT oid FROM pg_roles WHERE rolname = $1)
               UNION ALL
               SELECT 'column ' || c.relname || '.' || att.attname || ' ' || a.privilege_type
                 FROM pg_attribute att
                 JOIN pg_class c ON c.oid = att.attrelid
                CROSS JOIN LATERAL aclexplode(att.attacl) a
                WHERE c.relnamespace = (SELECT oid FROM pg_namespace WHERE nspname = $2)
                  AND att.attnum > 0 AND NOT att.attisdropped
                  AND a.grantee = (SELECT oid FROM pg_roles WHERE rolname = $1)
               UNION ALL
               SELECT 'default ' || d.defaclobjtype::text || ' ' || a.privilege_type
                 FROM pg_default_acl d
                CROSS JOIN LATERAL aclexplode(d.defaclacl) a
                WHERE d.defaclnamespace = (SELECT oid FROM pg_namespace WHERE nspname = $2)
                  AND a.grantee = (SELECT oid FROM pg_roles WHERE rolname = $1)"#,
            &[(&role, Type::TEXT), (&schema, Type::TEXT)],
        )
        .await
        .expect("reads the rights");
    let mut lines: Vec<String> = rows
        .iter()
        .map(|row| row.get("line").expect("a line"))
        .collect();
    lines.sort();
    lines
}

/// The privileges of `role` on `schema`, as the page reads them.
async fn schema_access(check: &mut Connection, role: &str, schema: &str) -> SchemaPrivileges {
    read_role_privileges(check, role)
        .await
        .expect("reads privileges")
        .schemas
        .into_iter()
        .find(|privileges| privileges.name == schema)
        .expect("the schema is listed")
}

/// The draft that gives `role` one level on `schema` and nothing else.
fn level_draft(schema: &str, level: SchemaLevel) -> RolePrivilegesDraft {
    RolePrivilegesDraft {
        databases: Vec::new(),
        schemas: vec![SchemaPrivilegesDraft {
            name: schema.to_owned(),
            level,
        }],
    }
}

/// A schema with a table that has a column `body`, a partitioned table with one partition, a view,
/// a table with an identity column and a sequence of its own.
async fn make_schema(check: &mut Connection, schema: &str) {
    let s = quote_ident(schema);
    common::execute(check, &format!("CREATE SCHEMA {s}")).await;
    common::execute(
        check,
        &format!("CREATE TABLE {s}.t (id integer, body text)"),
    )
    .await;
    common::execute(
        check,
        &format!("CREATE TABLE {s}.pt (id integer, body text) PARTITION BY RANGE (id)"),
    )
    .await;
    common::execute(
        check,
        &format!("CREATE TABLE {s}.pt_1 PARTITION OF {s}.pt FOR VALUES FROM (0) TO (10)"),
    )
    .await;
    common::execute(check, &format!("CREATE VIEW {s}.v AS SELECT id FROM {s}.t")).await;
    common::execute(
        check,
        &format!("CREATE TABLE {s}.idt (id integer GENERATED ALWAYS AS IDENTITY, body text)"),
    )
    .await;
    common::execute(check, &format!("CREATE SEQUENCE {s}.seq")).await;
}

/// Gives `role` every right that the read level takes away in `schema`: the schema, every table and
/// sequence, a column right and the default privileges of the connected user.
async fn give_every_right(check: &mut Connection, role: &str, schema: &str) {
    let r = quote_ident(role);
    let s = quote_ident(schema);
    common::execute(check, &format!("GRANT ALL ON SCHEMA {s} TO {r}")).await;
    common::execute(
        check,
        &format!("GRANT ALL ON ALL TABLES IN SCHEMA {s} TO {r}"),
    )
    .await;
    common::execute(
        check,
        &format!("GRANT ALL ON ALL SEQUENCES IN SCHEMA {s} TO {r}"),
    )
    .await;
    common::execute(check, &format!("GRANT UPDATE (body) ON {s}.t TO {r}")).await;
    common::execute(
        check,
        &format!("ALTER DEFAULT PRIVILEGES IN SCHEMA {s} GRANT ALL ON TABLES TO {r}"),
    )
    .await;
    common::execute(
        check,
        &format!("ALTER DEFAULT PRIVILEGES IN SCHEMA {s} GRANT ALL ON SEQUENCES TO {r}"),
    )
    .await;
}

#[tokio::test]
async fn role_privileges_apply_and_read_back() {
    let folder = common::folder::Folder::new("roles-privileges");
    let Some(conn) = common::connection(&folder.settings()) else {
        return;
    };
    let registry = folder.registry();
    let Some(mut check) = common::connect().await else {
        return;
    };
    let role = common::unique_name("priv");
    let schema = common::unique_name("priv_schema");
    let superuser = common::unique_name("superuser");
    common::with_cleanup(
        async {
            assert!(
                create_role(&registry, &conn, &draft(&role), Run::Execute)
                    .await
                    .expect("creates")
                    .ok
            );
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

            // The new role starts with no explicit grants.
            let current = read_role_privileges(&mut check, &role)
                .await
                .expect("reads privileges");
            assert_eq!(current.role, role);
            assert!(!current.superuser);
            assert_eq!(current.current_user, "demo");
            let shop = current
                .databases
                .iter()
                .find(|database| database.name == "shop")
                .expect("shop is listed");
            assert!(!shop.connect);
            assert!(!shop.create);
            assert!(!shop.temporary);
            assert!(shop.public_connect);
            assert!(shop.public_temporary);
            let privileges = current
                .schemas
                .iter()
                .find(|privileges| privileges.name == schema)
                .expect("the schema is listed");
            assert_eq!(privileges.level, SchemaAccessLevel::None);
            assert!(!privileges.counts.usage);
            assert_eq!(privileges.counts.tables, 1);
            assert_eq!(privileges.counts.can_read, 0);
            assert_eq!(privileges.counts.can_write, 0);
            assert_eq!(privileges.counts.any_write, 0);
            assert!(!privileges.counts.future_read);
            assert!(!privileges.counts.future_write);
            assert!(!privileges.counts.future_any_write);
            assert!(!privileges.counts.beyond_read);

            let read_draft = RolePrivilegesDraft {
                databases: vec![DatabasePrivilegesDraft {
                    name: "shop".to_owned(),
                    connect: true,
                    create: false,
                    temporary: false,
                }],
                schemas: vec![SchemaPrivilegesDraft {
                    name: schema.clone(),
                    level: SchemaLevel::Read,
                }],
            };
            let applied =
                apply_role_privileges(&registry, &conn, "shop", &role, &read_draft, Run::Execute)
                    .await
                    .expect("applies");
            assert!(applied.ok, "{applied:?}");
            // One database switch, then the ten statements of the read level.
            assert_eq!(applied.ran, 11);
            assert_eq!(applied.statements.len(), 11);
            assert_eq!(
                applied.statements[0],
                format!(
                    "GRANT CONNECT ON DATABASE \"shop\" TO {}",
                    quote_ident(&role)
                )
            );

            let current = read_role_privileges(&mut check, &role)
                .await
                .expect("reads privileges");
            assert!(
                current
                    .databases
                    .iter()
                    .find(|database| database.name == "shop")
                    .expect("shop")
                    .connect
            );
            let privileges = current
                .schemas
                .iter()
                .find(|privileges| privileges.name == schema)
                .expect("the schema");
            assert_eq!(privileges.level, SchemaAccessLevel::Read);
            assert!(privileges.counts.usage);
            assert_eq!(privileges.counts.can_read, 1);
            assert_eq!(privileges.counts.can_write, 0);
            assert_eq!(privileges.counts.any_write, 0);
            assert!(privileges.counts.future_read);
            assert!(!privileges.counts.future_write);
            assert!(!privileges.counts.future_any_write);
            assert!(!privileges.counts.beyond_read);

            let write_draft = RolePrivilegesDraft {
                databases: Vec::new(),
                schemas: vec![SchemaPrivilegesDraft {
                    name: schema.clone(),
                    level: SchemaLevel::Write,
                }],
            };
            let applied =
                apply_role_privileges(&registry, &conn, "shop", &role, &write_draft, Run::Execute)
                    .await
                    .expect("applies");
            assert!(applied.ok, "{applied:?}");
            assert_eq!(applied.ran, 5);

            let current = read_role_privileges(&mut check, &role)
                .await
                .expect("reads privileges");
            let privileges = current
                .schemas
                .iter()
                .find(|privileges| privileges.name == schema)
                .expect("the schema");
            assert_eq!(privileges.level, SchemaAccessLevel::Write);
            assert_eq!(privileges.counts.can_write, 1);
            assert_eq!(privileges.counts.any_write, 1);
            assert!(privileges.counts.future_write);
            assert!(privileges.counts.future_any_write);

            let none_draft = RolePrivilegesDraft {
                databases: Vec::new(),
                schemas: vec![SchemaPrivilegesDraft {
                    name: schema.clone(),
                    level: SchemaLevel::None,
                }],
            };
            let applied =
                apply_role_privileges(&registry, &conn, "shop", &role, &none_draft, Run::Execute)
                    .await
                    .expect("applies");
            assert!(applied.ok, "{applied:?}");
            assert_eq!(applied.ran, 5);
            let current = read_role_privileges(&mut check, &role)
                .await
                .expect("reads privileges");
            assert_eq!(
                current
                    .schemas
                    .iter()
                    .find(|privileges| privileges.name == schema)
                    .expect("the schema")
                    .level,
                SchemaAccessLevel::None
            );

            // Nothing to change: no transaction, `ran` 0.
            let applied = apply_role_privileges(
                &registry,
                &conn,
                "shop",
                &role,
                &RolePrivilegesDraft {
                    databases: Vec::new(),
                    schemas: Vec::new(),
                },
                Run::Execute,
            )
            .await
            .expect("applies");
            assert!(applied.ok);
            assert!(applied.statements.is_empty());
            assert_eq!(applied.ran, 0);

            // Refusals and unknown objects have fixed messages.
            let error =
                apply_role_privileges(&registry, &conn, "shop", "demo", &none_draft, Run::Execute)
                    .await
                    .expect_err("own user is refused");
            assert_eq!(error.to_string(), OWN_PRIVILEGES_MESSAGE);
            let mut superuser_draft = draft(&superuser);
            superuser_draft.superuser = true;
            assert!(
                create_role(&registry, &conn, &superuser_draft, Run::Execute)
                    .await
                    .expect("creates")
                    .ok
            );
            let error = apply_role_privileges(
                &registry,
                &conn,
                "shop",
                &superuser,
                &none_draft,
                Run::Execute,
            )
            .await
            .expect_err("superusers are refused");
            assert_eq!(error.to_string(), SUPERUSER_MESSAGE);
            assert_eq!(
                privileges_refusal("demo", "demo", true).as_deref(),
                Some(OWN_PRIVILEGES_MESSAGE)
            );
            let mut read_only = conn.clone();
            read_only.read_only = true;
            let error = apply_role_privileges(
                &registry,
                &read_only,
                "shop",
                &role,
                &none_draft,
                Run::Execute,
            )
            .await
            .expect_err("read-only");
            assert_eq!(error.to_string(), "This connection is read-only.");

            let error = read_role_privileges(&mut check, &common::unique_name("absent"))
                .await
                .expect_err("unknown role");
            assert!(matches!(error, AdminError::NotFound(_)), "{error:?}");
            assert!(error.to_string().starts_with("Role \""));
            assert!(error.to_string().ends_with("\" was not found."));

            let error = apply_role_privileges(
                &registry,
                &conn,
                "shop",
                &role,
                &RolePrivilegesDraft {
                    databases: vec![DatabasePrivilegesDraft {
                        name: common::unique_name("no_db"),
                        connect: true,
                        create: false,
                        temporary: false,
                    }],
                    schemas: Vec::new(),
                },
                Run::Execute,
            )
            .await
            .expect_err("unknown database");
            assert!(error.to_string().ends_with("\" was not found."));
            assert!(error.to_string().starts_with("Database \""));
            let error = apply_role_privileges(
                &registry,
                &conn,
                "shop",
                &role,
                &RolePrivilegesDraft {
                    databases: Vec::new(),
                    schemas: vec![SchemaPrivilegesDraft {
                        name: common::unique_name("no_schema"),
                        level: SchemaLevel::Read,
                    }],
                },
                Run::Execute,
            )
            .await
            .expect_err("unknown schema");
            assert!(error.to_string().starts_with("Schema \""));
            assert!(error.to_string().ends_with("\" was not found."));
        },
        async {
            remove_schema(&schema).await;
            common::drop_role(&superuser).await;
            common::drop_role(&role).await;
        },
    )
    .await;
}

#[tokio::test]
async fn read_takes_away_every_right_and_reads_back_as_read() {
    let folder = common::folder::Folder::new("roles-read-level");
    let Some(conn) = common::connection(&folder.settings()) else {
        return;
    };
    let registry = folder.registry();
    let Some(mut check) = common::connect().await else {
        return;
    };
    let role = common::unique_name("read");
    let schema = common::unique_name("read_schema");
    common::with_cleanup(
        async {
            assert!(
                create_role(&registry, &conn, &draft(&role), Run::Execute)
                    .await
                    .expect("creates")
                    .ok
            );
            make_schema(&mut check, &schema).await;
            give_every_right(&mut check, &role, &schema).await;

            // Write promises a minimum, so every right still reads as write, and the flag shows the rest.
            let before = schema_access(&mut check, &role, &schema).await;
            assert_eq!(before.level, SchemaAccessLevel::Write);
            assert!(before.counts.beyond_read);

            let applied = apply_role_privileges(
                &registry,
                &conn,
                "shop",
                &role,
                &level_draft(&schema, SchemaLevel::Read),
                Run::Execute,
            )
            .await
            .expect("applies");
            assert!(applied.ok, "{applied:?}");
            assert_eq!(applied.ran, 10);
            // Exactly what reading needs: USAGE on the schema, SELECT on tables and sequences, and SELECT in
            // the defaults. The partition, the view and the identity sequence are included, and the column
            // right and every write right are gone.
            let mut expected = vec![
                "schema USAGE",
                "relation r t SELECT",
                "relation p pt SELECT",
                "relation r pt_1 SELECT",
                "relation v v SELECT",
                "relation r idt SELECT",
                "relation S seq SELECT",
                "relation S idt_id_seq SELECT",
                "default r SELECT",
                "default S SELECT",
            ];
            expected.sort();
            assert_eq!(rights_in(&mut check, &role, &schema).await, expected);

            let after = schema_access(&mut check, &role, &schema).await;
            assert_eq!(after.level, SchemaAccessLevel::Read);
            assert!(!after.counts.beyond_read);
            assert!(after.counts.usage);
            assert_eq!(after.counts.tables, 4);
            assert_eq!(after.counts.can_read, 4);
            assert_eq!(after.counts.any_write, 0);
            assert!(after.counts.future_read);

            // Read again: nothing to change.
            let applied = apply_role_privileges(
                &registry,
                &conn,
                "shop",
                &role,
                &level_draft(&schema, SchemaLevel::Read),
                Run::Execute,
            )
            .await
            .expect("applies");
            assert!(applied.ok, "{applied:?}");
            assert_eq!(applied.ran, 0);

            // None takes away the rest, so nothing is left at all.
            give_every_right(&mut check, &role, &schema).await;
            let applied = apply_role_privileges(
                &registry,
                &conn,
                "shop",
                &role,
                &level_draft(&schema, SchemaLevel::None),
                Run::Execute,
            )
            .await
            .expect("applies");
            assert!(applied.ok, "{applied:?}");
            assert_eq!(applied.ran, 5);
            assert!(rights_in(&mut check, &role, &schema).await.is_empty());
            let none = schema_access(&mut check, &role, &schema).await;
            assert_eq!(none.level, SchemaAccessLevel::None);
            assert!(!none.counts.beyond_read);
        },
        async {
            remove_schema(&schema).await;
            common::drop_role(&role).await;
        },
    )
    .await;
}

#[tokio::test]
async fn one_right_beyond_read_makes_the_level_custom() {
    let folder = common::folder::Folder::new("roles-beyond-read");
    let Some(conn) = common::connection(&folder.settings()) else {
        return;
    };
    let registry = folder.registry();
    let Some(mut check) = common::connect().await else {
        return;
    };
    let role = common::unique_name("beyond");
    let schema = common::unique_name("beyond_schema");
    common::with_cleanup(
        async {
            assert!(
                create_role(&registry, &conn, &draft(&role), Run::Execute)
                    .await
                    .expect("creates")
                    .ok
            );
            make_schema(&mut check, &schema).await;
            let r = quote_ident(&role);
            let s = quote_ident(&schema);

            // One right of each kind that the read level does not keep, given alone to a role that reads.
            let mut cases = vec![
                (
                    "CREATE on the schema",
                    format!("GRANT CREATE ON SCHEMA {s} TO {r}"),
                ),
                (
                    "REFERENCES on a table",
                    format!("GRANT REFERENCES ON {s}.t TO {r}"),
                ),
                (
                    "TRIGGER on a table",
                    format!("GRANT TRIGGER ON {s}.t TO {r}"),
                ),
                (
                    "INSERT on a partition",
                    format!("GRANT INSERT ON {s}.pt_1 TO {r}"),
                ),
                (
                    "TRIGGER on a partition",
                    format!("GRANT TRIGGER ON {s}.pt_1 TO {r}"),
                ),
                (
                    "a right on a column",
                    format!("GRANT SELECT (body) ON {s}.t TO {r}"),
                ),
                (
                    "USAGE on a sequence",
                    format!("GRANT USAGE ON SEQUENCE {s}.seq TO {r}"),
                ),
                (
                    "UPDATE on an identity sequence",
                    format!("GRANT UPDATE ON SEQUENCE {s}.idt_id_seq TO {r}"),
                ),
                (
                    "REFERENCES in the defaults",
                    format!(
                        "ALTER DEFAULT PRIVILEGES IN SCHEMA {s} GRANT REFERENCES ON TABLES TO {r}"
                    ),
                ),
                (
                    "USAGE in the defaults for sequences",
                    format!(
                        "ALTER DEFAULT PRIVILEGES IN SCHEMA {s} GRANT USAGE ON SEQUENCES TO {r}"
                    ),
                ),
            ];
            // MAINTAIN exists from PostgreSQL 17 on.
            if check.server_version() >= 170_000 {
                cases.push((
                    "MAINTAIN on a table",
                    format!("GRANT MAINTAIN ON {s}.t TO {r}"),
                ));
            }

            for (case, grant) in cases {
                let applied = apply_role_privileges(
                    &registry,
                    &conn,
                    "shop",
                    &role,
                    &level_draft(&schema, SchemaLevel::Read),
                    Run::Execute,
                )
                .await
                .expect("applies");
                assert!(applied.ok, "{case}: {applied:?}");
                let read = schema_access(&mut check, &role, &schema).await;
                assert_eq!(
                    read.level,
                    SchemaAccessLevel::Read,
                    "{case}: before the grant"
                );

                common::execute(&mut check, &grant).await;
                let custom = schema_access(&mut check, &role, &schema).await;
                assert_eq!(custom.level, SchemaAccessLevel::Custom, "{case}");
                assert!(custom.counts.beyond_read, "{case}");
            }

            // Read takes the last grant away again, so the level reads back as read.
            let applied = apply_role_privileges(
                &registry,
                &conn,
                "shop",
                &role,
                &level_draft(&schema, SchemaLevel::Read),
                Run::Execute,
            )
            .await
            .expect("applies");
            assert!(applied.ok, "{applied:?}");
            let read = schema_access(&mut check, &role, &schema).await;
            assert_eq!(read.level, SchemaAccessLevel::Read);
            assert!(!read.counts.beyond_read);
        },
        async {
            remove_schema(&schema).await;
            common::drop_role(&role).await;
        },
    )
    .await;
}
