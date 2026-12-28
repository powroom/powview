//! PostgreSQL integration tests for roles, privileges and SCRAM.
//!
//! Set `POWVIEW_TEST_DATABASE_URL` to a superuser connection (see `docs/development.md`). The tests
//! create uniquely named roles, schemas and tables, and drop what they create, also when a test
//! fails. Without the variable every test returns early.
//!
//! The SCRAM test proves the verifier end to end: it sets a role's password through `create_role`,
//! then opens a new PostgreSQL connection with the plain-text password.

#[path = "../common/mod.rs"]
mod common;

mod attributes;
mod errors;
mod membership;
mod previews;
mod privileges;
mod scram;
mod visibility;

use powview_core::admin::roles::{RoleDraft, RoleInfo, list_role_details};
use powview_core::postgres::{Connection, Connector, PgError};

/// A new connection that logs in as `user` with `password` to the test database.
async fn connect_as(user: &str, password: &str) -> Result<Connection, PgError> {
    let mut options = common::options().expect("the test database is configured");
    options.user = user.to_owned();
    options.password = Some(password.to_owned());
    Connector::new(options)?.connect().await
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

/// A login role with the defaults of the create dialog.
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

/// The listed attributes of one role, found by its exact name.
async fn role_details(connection: &mut Connection, name: &str) -> RoleInfo {
    list_role_details(connection)
        .await
        .expect("role details")
        .into_iter()
        .find(|role| role.name == name)
        .unwrap_or_else(|| panic!("role {name} is listed"))
}

/// Drops a schema of a test and everything in it.
async fn remove_schema(schema: &str) {
    let pool = common::pool().expect("the test database is configured");
    common::drop_schema(&pool, schema).await;
}
