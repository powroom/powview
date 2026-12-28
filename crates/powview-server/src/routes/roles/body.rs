//! The role request bodies: their wire shape and the value rules serde cannot express.
//!
//! A field the client always sends but may set to `null` is an `Option` read with
//! [`required_nullable`]: serde refuses an omitted key, and `null` is `None`.

use powview_core::admin::introspect::DatabaseSetting;
use powview_core::admin::privileges::RolePrivilegesDraft;
use powview_core::admin::roles::{DropRoleOptions, RoleDraft};
use powview_core::json_fields::{empty_text_as_none, required_nullable};
use serde::Deserialize;

use crate::http::error::ApiError;
use crate::http::extract::nullable_text;
use crate::http::values::{Identifier, Reference};
use crate::routes::data_common::check_settings;

/// The longest password, in characters.
const PASSWORD_MAX_CHARS: usize = 1000;

/// The longest `validUntil` text.
const VALID_UNTIL_MAX_CHARS: usize = 64;

/// The longest comment, in characters.
const COMMENT_MAX_CHARS: usize = 10_000;

/// The most roles one role may be a member of.
const MEMBER_OF_MAX_ITEMS: usize = 500;

/// The most settings a role may carry.
const SETTINGS_MAX_ITEMS: usize = 500;

/// The most database switches one privilege draft may carry.
const PRIVILEGE_DATABASES_MAX_ITEMS: usize = 500;

/// The most schema levels one privilege draft may carry.
const PRIVILEGE_SCHEMAS_MAX_ITEMS: usize = 1000;

/// The `POST /api/roles` and `PUT /api/roles/{name}` body.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RoleBody {
    /// The saved connection to act on.
    pub(crate) connection_id: Reference,
    /// The wanted state of the role.
    pub(crate) draft: RoleDraftBody,
    /// Whether to return the statements only, without running them.
    #[serde(default)]
    pub(crate) dry_run: bool,
}

/// The wanted state of a role. Every key is required; the nullable ones take `null` for none.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RoleDraftBody {
    /// The role name, used as sent.
    pub(crate) name: Identifier,
    /// Whether the role may log in.
    pub(crate) can_login: bool,
    /// The password, or `null` to leave it as it is or set none.
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) password: Option<String>,
    /// Whether the role is a superuser.
    pub(crate) superuser: bool,
    /// Whether the role may create databases.
    pub(crate) create_db: bool,
    /// Whether the role may create roles.
    pub(crate) create_role: bool,
    /// Whether the role inherits the privileges of the roles it is a member of.
    pub(crate) inherit: bool,
    /// Whether the role may start replication connections.
    pub(crate) replication: bool,
    /// Whether the role bypasses row-level security.
    pub(crate) bypass_rls: bool,
    /// The connection limit, or `null` for no limit.
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) connection_limit: Option<i32>,
    /// The expiry date or date and time, or `null` for no expiry.
    #[serde(deserialize_with = "empty_text_as_none")]
    pub(crate) valid_until: Option<String>,
    /// The roles this role is a member of.
    pub(crate) member_of: Vec<Identifier>,
    /// The comment.
    #[serde(deserialize_with = "empty_text_as_none")]
    pub(crate) comment: Option<String>,
    /// The role-level settings, all of them.
    pub(crate) settings: Vec<DatabaseSetting>,
}

impl RoleDraftBody {
    /// Applies the value rules and builds the core draft.
    ///
    /// # Errors
    /// [`ApiError`] 400 `invalid_request` naming the first value that is too long or too many
    /// items. A name is checked when the body is read.
    pub(crate) fn validate(self) -> Result<RoleDraft, ApiError> {
        let password = nullable_text("password", self.password, PASSWORD_MAX_CHARS)?;
        let valid_until = nullable_text("validUntil", self.valid_until, VALID_UNTIL_MAX_CHARS)?;
        if self.member_of.len() > MEMBER_OF_MAX_ITEMS {
            return Err(ApiError::bad_request(format!(
                "`memberOf` can have at most {MEMBER_OF_MAX_ITEMS} items."
            )));
        }
        check_settings(&self.settings, SETTINGS_MAX_ITEMS)?;
        Ok(RoleDraft {
            name: self.name.into_inner(),
            can_login: self.can_login,
            password,
            superuser: self.superuser,
            create_db: self.create_db,
            create_role: self.create_role,
            inherit: self.inherit,
            replication: self.replication,
            bypass_rls: self.bypass_rls,
            connection_limit: self.connection_limit,
            valid_until,
            member_of: self
                .member_of
                .into_iter()
                .map(Identifier::into_inner)
                .collect(),
            comment: nullable_text("comment", self.comment, COMMENT_MAX_CHARS)?,
            settings: self.settings,
        })
    }
}

/// The `DELETE /api/roles/{name}` body.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DropRoleBody {
    /// The saved connection to act on.
    pub(crate) connection_id: Reference,
    /// The role that takes over the dropped role's objects, or `null` for none.
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) reassign_to: Option<Identifier>,
    /// Whether to drop the objects the role owns.
    pub(crate) drop_owned: bool,
    /// Whether to return the statements only, without running them.
    #[serde(default)]
    pub(crate) dry_run: bool,
}

impl DropRoleBody {
    /// Builds the core options.
    pub(crate) fn options(self) -> DropRoleOptions {
        DropRoleOptions {
            reassign_to: self.reassign_to.map(Identifier::into_inner),
            drop_owned: self.drop_owned,
        }
    }
}

/// The `POST /api/roles/{name}/privileges` body.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ApplyPrivilegesBody {
    /// The saved connection to act on.
    pub(crate) connection_id: Reference,
    /// The database the schema levels apply in.
    pub(crate) database: Identifier,
    /// The wanted privileges.
    pub(crate) draft: RolePrivilegesDraft,
    /// Whether to return the statements only, without running them.
    #[serde(default)]
    pub(crate) dry_run: bool,
}

impl ApplyPrivilegesBody {
    /// Checks the names of the privilege draft and the item counts. The core draft keeps its
    /// names as text, so each name is checked here with the same rule as a [`Identifier`].
    ///
    /// # Errors
    /// [`ApiError`] 400 `invalid_request` naming the first name that breaks a name rule, or the
    /// list that has too many items.
    pub(crate) fn validate(&self) -> Result<(), ApiError> {
        for (index, database) in self.draft.databases.iter().enumerate() {
            Identifier::parse(&format!("databases[{index}].name"), &database.name)?;
        }
        if self.draft.databases.len() > PRIVILEGE_DATABASES_MAX_ITEMS {
            return Err(ApiError::bad_request(format!(
                "`databases` can have at most {PRIVILEGE_DATABASES_MAX_ITEMS} items."
            )));
        }
        for (index, schema) in self.draft.schemas.iter().enumerate() {
            Identifier::parse(&format!("schemas[{index}].name"), &schema.name)?;
        }
        if self.draft.schemas.len() > PRIVILEGE_SCHEMAS_MAX_ITEMS {
            return Err(ApiError::bad_request(format!(
                "`schemas` can have at most {PRIVILEGE_SCHEMAS_MAX_ITEMS} items."
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn draft(extra: serde_json::Value) -> Result<RoleDraftBody, serde_json::Error> {
        let mut base = json!({
            "name": " r ", "canLogin": true, "password": null, "superuser": false,
            "createDb": false, "createRole": false, "inherit": true, "replication": false,
            "bypassRls": false, "connectionLimit": null, "validUntil": null,
            "memberOf": [], "comment": null, "settings": [],
        });
        base.as_object_mut()
            .expect("object")
            .extend(extra.as_object().expect("object").clone());
        serde_json::from_value(base)
    }

    #[test]
    fn role_name_is_kept_as_sent_and_nullable_keys_are_required() {
        let valid = draft(json!({ "name": "r" }))
            .expect("parses")
            .validate()
            .expect("valid");
        assert_eq!(valid.name, "r");
        assert_eq!(valid.password, None);

        let spaced = draft(json!({})).expect("parses").validate().expect("valid");
        assert_eq!(spaced.name, " r ");

        let error = serde_json::from_value::<RoleDraftBody>(json!({
            "name": "r", "canLogin": true, "superuser": false, "createDb": false,
            "createRole": false, "inherit": true, "replication": false, "bypassRls": false,
            "connectionLimit": null, "validUntil": null, "memberOf": [], "comment": null,
            "settings": [],
        }))
        .expect_err("password is required");
        assert!(
            error.to_string().contains("missing field `password`"),
            "{error}"
        );
    }

    #[test]
    fn an_empty_comment_and_expiry_are_not_set_but_an_empty_password_is_kept_for_the_refusal() {
        let parsed = draft(json!({ "comment": "", "validUntil": "", "password": "" }))
            .expect("parses")
            .validate()
            .expect("valid");
        assert_eq!(parsed.comment, None);
        assert_eq!(parsed.valid_until, None);
        // An empty password is a value that core refuses, not a password that is not set.
        assert_eq!(parsed.password.as_deref(), Some(""));
    }

    #[test]
    fn a_blank_role_name_is_refused_while_the_body_is_read() {
        let error = draft(json!({ "name": "" })).expect_err("an empty name");
        assert!(
            error.to_string().contains("a name must not be empty."),
            "{error}"
        );
    }

    #[test]
    fn member_and_setting_limits_are_checked() {
        let spaced_member = draft(json!({ "memberOf": [" g "] }))
            .expect("parses")
            .validate()
            .expect("valid");
        assert_eq!(spaced_member.member_of, [" g "]);

        let long_member = draft(json!({ "memberOf": ["g".repeat(64)] })).expect_err("too long");
        assert!(
            long_member
                .to_string()
                .contains("a name must be at most 63 bytes."),
            "{long_member}"
        );

        let many = draft(json!({ "memberOf": vec!["g"; 501] }))
            .expect("parses")
            .validate()
            .expect_err("too many");
        assert_eq!(many.to_string(), "`memberOf` can have at most 500 items.");
    }

    #[test]
    fn drop_reassign_target_is_optional_and_a_blank_one_is_refused() {
        let body = |reassign: serde_json::Value| {
            serde_json::from_value::<DropRoleBody>(json!({
                "connectionId": "c", "reassignTo": reassign, "dropOwned": false,
            }))
        };
        assert_eq!(
            body(json!(null)).expect("parses").options().reassign_to,
            None
        );
        assert_eq!(
            body(json!("app "))
                .expect("parses")
                .options()
                .reassign_to
                .as_deref(),
            Some("app ")
        );
        assert!(
            body(json!(""))
                .expect_err("an empty target")
                .to_string()
                .contains("a name must not be empty.")
        );
    }

    #[test]
    fn privilege_names_are_checked_per_item() {
        let body = |name: &str| {
            serde_json::from_value::<ApplyPrivilegesBody>(json!({
                "connectionId": "c", "database": "shop",
                "draft": {
                    "databases": [{ "name": name, "connect": true, "create": false, "temporary": false }],
                    "schemas": [],
                },
            }))
            .expect("parses")
        };
        assert!(body(" shop ").validate().is_ok());
        assert_eq!(
            body("").validate().expect_err("an empty name").to_string(),
            "`databases[0].name` must not be empty."
        );
    }
}
