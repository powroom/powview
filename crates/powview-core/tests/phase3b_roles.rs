//! PostgreSQL integration tests for Phase 3 B (roles, privileges, SCRAM).
//!
//! Set `POWVIEW_TEST_DATABASE_URL` (the container from the task brief listens on
//! `127.0.0.1:55444`: `postgres://demo:demo@127.0.0.1:55444/shop`). The tests
//! need `demo` to be a superuser; they create uniquely named roles, schemas and
//! tables and drop what they create. Without the variable every test returns
//! early, so the default `cargo test` gate does not require Docker.
//!
//! The SCRAM test proves the verifier end to end: it sets a role's password
//! through [`create_role`], then opens a new PostgreSQL connection with the
//! plain-text password.

use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use powview_core::db_admin::DbAdminError;
use powview_core::introspect::DatabaseSetting;
use powview_core::literal::quote_ident;
use powview_core::role_admin::{
    DEPENDENT_OBJECTS_MESSAGE, DropRoleOptions, OWN_USER_MESSAGE, PASSWORD_MASK, RoleDraft,
    RoleInfo, alter_role, create_role, drop_role, list_role_details,
};
use powview_core::role_privileges::{
    DatabasePrivilegesDraft, OWN_USER_MESSAGE as OWN_PRIVILEGES_MESSAGE, RolePrivilegesDraft,
    SUPERUSER_MESSAGE, SchemaAccessLevel, SchemaLevel, SchemaPrivilegesDraft,
    apply_role_privileges, privileges_refusal, read_role_privileges,
};
use powview_core::types::{AiAccess, ConnectionColor, ConnectionConfig, SslMode};
use sqlx::AssertSqlSafe;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};

static NEXT_NAME: AtomicU64 = AtomicU64::new(0);

fn database_url() -> Option<String> {
    match std::env::var("POWVIEW_TEST_DATABASE_URL") {
        Ok(url) if !url.is_empty() => Some(url),
        _ => {
            eprintln!(
                "skipping: set POWVIEW_TEST_DATABASE_URL to run the PostgreSQL integration tests"
            );
            None
        }
    }
}

async fn connect(url: &str) -> PgPool {
    PgPoolOptions::new()
        .max_connections(4)
        .connect(url)
        .await
        .expect("connects to POWVIEW_TEST_DATABASE_URL")
}

/// A name unique to this process and test, at most 63 bytes.
fn unique(tag: &str) -> String {
    let next = NEXT_NAME.fetch_add(1, Ordering::SeqCst);
    format!("p3b_{tag}_{}_{next}", std::process::id())
}

async fn run(pool: &PgPool, sql: &str) {
    sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap_or_else(|error| panic!("{sql}\n{error}"));
}

/// The draft that matches a role exactly: editing it changes nothing.
fn as_draft(role: &RoleInfo) -> RoleDraft {
    RoleDraft {
        name: role.name.clone(),
        can_login: role.can_login,
        password: None,
        superuser: role.superuser,
        create_db: role.create_db,
        create_role: role.create_role,
        inherit: role.inherit,
        replication: role.replication,
        bypass_rls: role.bypass_rls,
        connection_limit: role.connection_limit,
        valid_until: role.valid_until.clone(),
        member_of: role.member_of.clone(),
        comment: role.comment.clone(),
        settings: role.settings.clone(),
    }
}

fn draft(name: &str) -> RoleDraft {
    RoleDraft {
        name: name.to_owned(),
        can_login: true,
        password: None,
        superuser: false,
        create_db: false,
        create_role: false,
        inherit: true,
        replication: false,
        bypass_rls: false,
        connection_limit: None,
        valid_until: None,
        member_of: Vec::new(),
        comment: None,
        settings: Vec::new(),
    }
}

fn setting(name: &str, value: &str) -> DatabaseSetting {
    DatabaseSetting {
        name: name.to_owned(),
        value: value.to_owned(),
    }
}

async fn role_details(pool: &PgPool, name: &str) -> RoleInfo {
    list_role_details(pool)
        .await
        .expect("role details")
        .into_iter()
        .find(|role| role.name == name)
        .unwrap_or_else(|| panic!("role {name} is listed"))
}

/// A saved connection for the test server. Only `user` and `read_only` matter:
/// the tests connect their own pools directly.
fn connection(user: &str, read_only: bool) -> ConnectionConfig {
    ConnectionConfig {
        id: "p3b-test".to_owned(),
        name: "Phase 3 B".to_owned(),
        color: ConnectionColor::Blue,
        host: "127.0.0.1".to_owned(),
        port: 5432,
        database: "shop".to_owned(),
        user: user.to_owned(),
        password: None,
        password_env: None,
        ssl: SslMode::Disable,
        read_only,
        production: false,
        ai_access: AiAccess::Read,
        ssh: None,
        managed: None,
        created_at: String::new(),
        last_used_at: None,
    }
}

/// Drops a role and everything it owns; used for cleanup after assertions.
async fn cleanup_role(pool: &PgPool, conn: &ConnectionConfig, name: &str) {
    let options = DropRoleOptions {
        reassign_to: Some("demo".to_owned()),
        drop_owned: true,
    };
    let _ = drop_role(pool, conn, name, &options).await;
}

async fn connect_as(url: &str, user: &str, password: &str) -> Result<PgPool, sqlx::Error> {
    let options = PgConnectOptions::from_str(url)
        .expect("database URL parses")
        .username(user)
        .password(password);
    PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
}

#[tokio::test]
async fn scram_verifier_authenticates_a_real_connection() {
    let Some(url) = database_url() else {
        return;
    };
    let pool = connect(&url).await;
    let conn = connection("demo", false);
    let name = unique("scram");
    // Full-width letters and digits: NFKC maps them to ASCII. Connecting with
    // the ASCII form proves the verifier was built from the normalized text.
    let password = "\u{ff21}\u{ff22}\u{ff23}\u{ff11}\u{ff12}\u{ff13}";
    let mut wanted = draft(&name);
    wanted.password = Some(password.to_owned());

    let result = create_role(&pool, &conn, &wanted).await.expect("creates");
    assert!(result.ok, "{result:?}");
    assert_eq!(result.ran, 1);
    assert_eq!(result.statements.len(), 1);
    // The verifier never leaves the server.
    assert!(result.statements[0].contains(PASSWORD_MASK), "{result:?}");
    assert!(
        !result.statements[0].contains("SCRAM-SHA-256$"),
        "{result:?}"
    );

    let verifier: Option<String> =
        sqlx::query_scalar("SELECT rolpassword FROM pg_authid WHERE rolname = $1")
            .bind(&name)
            .fetch_one(&pool)
            .await
            .expect("reads the verifier");
    let verifier = verifier.expect("the role has a verifier");
    assert!(verifier.starts_with("SCRAM-SHA-256$4096:"), "{verifier}");
    assert_eq!(verifier.matches('$').count(), 2, "{verifier}");

    let authenticated = connect_as(&url, &name, "ABC123")
        .await
        .expect("the normalized password authenticates");
    let who: String = sqlx::query_scalar("SELECT current_user::text")
        .fetch_one(&authenticated)
        .await
        .expect("queries as the role");
    assert_eq!(who, name);
    authenticated.close().await;

    assert!(
        connect_as(&url, &name, "abc123").await.is_err(),
        "a wrong password must not authenticate"
    );

    // A decomposed password and its composed form hash to the same verifier
    // (NFKC), so a client may send either one.
    let composed = unique("scram_composed");
    let mut wanted = draft(&composed);
    wanted.password = Some("e\u{301}".to_owned());
    let result = create_role(&pool, &conn, &wanted).await.expect("creates");
    assert!(result.ok, "{result:?}");
    let authenticated = connect_as(&url, &composed, "\u{e9}")
        .await
        .expect("the composed password authenticates");
    authenticated.close().await;

    cleanup_role(&pool, &conn, &composed).await;
    cleanup_role(&pool, &conn, &name).await;
}

#[tokio::test]
async fn role_crud_reads_and_writes_the_reference_shape() {
    let Some(url) = database_url() else {
        return;
    };
    let pool = connect(&url).await;
    let conn = connection("demo", false);
    let group = unique("group");
    let name = unique("crud");
    let renamed = unique("renamed");

    let mut group_draft = draft(&group);
    group_draft.can_login = false;
    assert!(
        create_role(&pool, &conn, &group_draft)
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
    wanted.settings = vec![setting("work_mem", "64MB")];
    wanted.password = Some("initial password".to_owned());

    let result = create_role(&pool, &conn, &wanted).await.expect("creates");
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

    let role = role_details(&pool, &name).await;
    assert!(role.can_login);
    assert!(!role.superuser);
    assert!(role.create_db);
    assert!(!role.create_role);
    assert!(!role.inherit);
    assert!(!role.replication);
    assert!(role.bypass_rls);
    assert_eq!(role.connection_limit, Some(7));
    assert_eq!(
        role.valid_until.as_deref(),
        Some("2030-06-01T00:00:00.000000Z")
    );
    assert_eq!(role.member_of, std::slice::from_ref(&group));
    assert_eq!(role.comment.as_deref(), Some("App's role"));
    assert_eq!(role.settings, [setting("work_mem", "64MB")]);
    assert_eq!(role.has_password, Some(true));
    assert!(!role.is_current_user);
    assert_eq!(role.sessions, 0);

    // The same draft changes nothing.
    let unchanged = alter_role(&pool, &conn, &name, &as_draft(&role))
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
    let changed = alter_role(&pool, &conn, &name, &password_change)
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
    let authenticated = connect_as(&url, &name, "second password")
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
    after.settings = vec![setting("search_path", "public")];
    let changed = alter_role(&pool, &conn, &name, &after)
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

    let role = role_details(&pool, &renamed).await;
    assert_eq!(role.name, renamed);
    assert!(!role.can_login);
    assert_eq!(role.connection_limit, None);
    assert_eq!(role.valid_until, None);
    assert!(role.member_of.is_empty());
    assert_eq!(role.comment, None);
    assert_eq!(role.settings, [setting("search_path", "public")]);

    // A draft that names a taken role is refused before any SQL runs.
    let mut taken = as_draft(&role);
    taken.name = group.clone();
    let error = alter_role(&pool, &conn, &renamed, &taken)
        .await
        .expect_err("taken name");
    assert_eq!(error.to_string(), "Already used");

    let dropped = drop_role(&pool, &conn, &renamed, &DropRoleOptions::default())
        .await
        .expect("drops");
    assert!(dropped.ok, "{dropped:?}");
    assert_eq!(
        dropped.statements,
        [format!("DROP ROLE {}", quote_ident(&renamed))]
    );

    cleanup_role(&pool, &conn, &group).await;
}

#[tokio::test]
async fn role_messages_match_the_reference() {
    let Some(url) = database_url() else {
        return;
    };
    let pool = connect(&url).await;
    let conn = connection("demo", false);
    let missing = unique("missing");

    // Read-only first, before anything is read.
    let read_only = connection("demo", true);
    let error = create_role(&pool, &read_only, &draft(&unique("readonly")))
        .await
        .expect_err("read-only");
    assert_eq!(error.to_string(), "This connection is read-only.");

    let error = alter_role(&pool, &conn, &missing, &draft(&missing))
        .await
        .expect_err("unknown role");
    assert_eq!(
        error.to_string(),
        format!("Role \"{missing}\" was not found, or it cannot be changed.")
    );

    let error = drop_role(&pool, &conn, &missing, &DropRoleOptions::default())
        .await
        .expect_err("unknown role");
    assert_eq!(
        error.to_string(),
        format!("Role \"{missing}\" was not found, or it cannot be changed.")
    );

    let error = drop_role(&pool, &conn, "demo", &DropRoleOptions::default())
        .await
        .expect_err("own user");
    assert_eq!(error.to_string(), OWN_USER_MESSAGE);

    // pow/view's own user cannot be renamed or turned into a group.
    let operator = role_details(&pool, "demo").await;
    let mut rename = as_draft(&operator);
    rename.name = unique("other");
    let error = alter_role(&pool, &conn, "demo", &rename)
        .await
        .expect_err("own user");
    assert_eq!(error.to_string(), OWN_USER_MESSAGE);
    let mut group = as_draft(&operator);
    group.can_login = false;
    let error = alter_role(&pool, &conn, "demo", &group)
        .await
        .expect_err("own user");
    assert_eq!(error.to_string(), OWN_USER_MESSAGE);

    // A role with an open session cannot be dropped.
    let busy = unique("busy");
    let mut wanted = draft(&busy);
    wanted.password = Some("busy password".to_owned());
    assert!(
        create_role(&pool, &conn, &wanted)
            .await
            .expect("creates")
            .ok
    );
    let session = connect_as(&url, &busy, "busy password")
        .await
        .expect("logs in");
    let error = drop_role(&pool, &conn, &busy, &DropRoleOptions::default())
        .await
        .expect_err("sessions block the drop");
    assert_eq!(
        error.to_string(),
        "1 session is logged in as this role. End it first."
    );
    session.close().await;
    cleanup_role(&pool, &conn, &busy).await;

    // The reassignment target must be another existing role.
    let reassigned = unique("reassigned");
    assert!(
        create_role(&pool, &conn, &draft(&reassigned))
            .await
            .expect("creates")
            .ok
    );
    let error = drop_role(
        &pool,
        &conn,
        &reassigned,
        &DropRoleOptions {
            reassign_to: Some(reassigned.clone()),
            drop_owned: false,
        },
    )
    .await
    .expect_err("cannot reassign to itself");
    assert_eq!(
        error.to_string(),
        "Choose another existing role to take over its objects."
    );
    let error = drop_role(
        &pool,
        &conn,
        &reassigned,
        &DropRoleOptions {
            reassign_to: Some(unique("nobody")),
            drop_owned: false,
        },
    )
    .await
    .expect_err("must be an existing role");
    assert_eq!(
        error.to_string(),
        "Choose another existing role to take over its objects."
    );

    // An owned table blocks DROP ROLE; SQLSTATE 2BP01 gets the friendly message.
    let schema = unique("schema");
    run(&pool, &format!("CREATE SCHEMA {}", quote_ident(&schema))).await;
    run(
        &pool,
        &format!("CREATE TABLE {}.t (id integer)", quote_ident(&schema)),
    )
    .await;
    run(
        &pool,
        &format!(
            "ALTER TABLE {}.t OWNER TO {}",
            quote_ident(&schema),
            quote_ident(&reassigned)
        ),
    )
    .await;
    let blocked = drop_role(&pool, &conn, &reassigned, &DropRoleOptions::default())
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
        &pool,
        &conn,
        &reassigned,
        &DropRoleOptions {
            reassign_to: Some("demo".to_owned()),
            drop_owned: true,
        },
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
    run(
        &pool,
        &format!("DROP SCHEMA {} CASCADE", quote_ident(&schema)),
    )
    .await;
}

#[tokio::test]
async fn role_privileges_apply_and_read_back() {
    let Some(url) = database_url() else {
        return;
    };
    let pool = connect(&url).await;
    let conn = connection("demo", false);
    let role = unique("priv");
    let schema = unique("priv_schema");

    assert!(
        create_role(&pool, &conn, &draft(&role))
            .await
            .expect("creates")
            .ok
    );
    run(&pool, &format!("CREATE SCHEMA {}", quote_ident(&schema))).await;
    run(
        &pool,
        &format!("CREATE TABLE {}.t (id integer)", quote_ident(&schema)),
    )
    .await;

    // The new role starts with no explicit grants.
    let current = read_role_privileges(&pool, &role)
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
    let applied = apply_role_privileges(&pool, &conn, &role, &read_draft)
        .await
        .expect("applies");
    assert!(applied.ok, "{applied:?}");
    assert_eq!(applied.ran, 8);
    assert_eq!(applied.statements.len(), 8);
    assert_eq!(
        applied.statements[0],
        format!(
            "GRANT CONNECT ON DATABASE \"shop\" TO {}",
            quote_ident(&role)
        )
    );

    let current = read_role_privileges(&pool, &role)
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

    let write_draft = RolePrivilegesDraft {
        databases: Vec::new(),
        schemas: vec![SchemaPrivilegesDraft {
            name: schema.clone(),
            level: SchemaLevel::Write,
        }],
    };
    let applied = apply_role_privileges(&pool, &conn, &role, &write_draft)
        .await
        .expect("applies");
    assert!(applied.ok, "{applied:?}");
    assert_eq!(applied.ran, 5);

    let current = read_role_privileges(&pool, &role)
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
    let applied = apply_role_privileges(&pool, &conn, &role, &none_draft)
        .await
        .expect("applies");
    assert!(applied.ok, "{applied:?}");
    assert_eq!(applied.ran, 5);
    let current = read_role_privileges(&pool, &role)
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
        &pool,
        &conn,
        &role,
        &RolePrivilegesDraft {
            databases: Vec::new(),
            schemas: Vec::new(),
        },
    )
    .await
    .expect("applies");
    assert!(applied.ok);
    assert!(applied.statements.is_empty());
    assert_eq!(applied.ran, 0);

    // Refusals and unknown objects match the reference's messages.
    let other = connection("someone else", false);
    let error = apply_role_privileges(&pool, &other, "demo", &none_draft)
        .await
        .expect_err("superusers are refused");
    assert_eq!(error.to_string(), SUPERUSER_MESSAGE);
    let error = apply_role_privileges(&pool, &conn, "demo", &none_draft)
        .await
        .expect_err("own user is refused");
    assert_eq!(error.to_string(), OWN_PRIVILEGES_MESSAGE);
    assert_eq!(
        privileges_refusal("demo", "demo", true).as_deref(),
        Some(OWN_PRIVILEGES_MESSAGE)
    );
    let read_only = connection("demo", true);
    let error = apply_role_privileges(&pool, &read_only, &role, &none_draft)
        .await
        .expect_err("read-only");
    assert_eq!(error.to_string(), "This connection is read-only.");

    let error = read_role_privileges(&pool, &unique("absent"))
        .await
        .expect_err("unknown role");
    assert!(error.to_string().starts_with("Role \""));
    assert!(error.to_string().ends_with("\" was not found."));

    let error = apply_role_privileges(
        &pool,
        &conn,
        &role,
        &RolePrivilegesDraft {
            databases: vec![DatabasePrivilegesDraft {
                name: unique("no_db"),
                connect: true,
                create: false,
                temporary: false,
            }],
            schemas: Vec::new(),
        },
    )
    .await
    .expect_err("unknown database");
    assert!(error.to_string().ends_with("\" was not found."));
    assert!(error.to_string().starts_with("Database \""));
    let error = apply_role_privileges(
        &pool,
        &conn,
        &role,
        &RolePrivilegesDraft {
            databases: Vec::new(),
            schemas: vec![SchemaPrivilegesDraft {
                name: unique("no_schema"),
                level: SchemaLevel::Read,
            }],
        },
    )
    .await
    .expect_err("unknown schema");
    assert!(error.to_string().starts_with("Schema \""));
    assert!(error.to_string().ends_with("\" was not found."));

    run(
        &pool,
        &format!("DROP SCHEMA {} CASCADE", quote_ident(&schema)),
    )
    .await;
    cleanup_role(&pool, &conn, &role).await;
}

#[tokio::test]
async fn a_non_superuser_sees_an_unknown_password() {
    let Some(url) = database_url() else {
        return;
    };
    let pool = connect(&url).await;
    let conn = connection("demo", false);
    let role = unique("plain");
    let mut wanted = draft(&role);
    wanted.password = Some("plain password".to_owned());
    assert!(
        create_role(&pool, &conn, &wanted)
            .await
            .expect("creates")
            .ok
    );

    let session = connect_as(&url, &role, "plain password")
        .await
        .expect("logs in");
    let details = list_role_details(&session)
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
    let error = read_role_privileges(&session, &unique("absent"))
        .await
        .expect_err("unknown role");
    assert!(matches!(error, DbAdminError::Message(_)));
    session.close().await;

    cleanup_role(&pool, &conn, &role).await;
}
