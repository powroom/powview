//! The database request bodies: their wire shape and the value rules serde cannot
//! express.
//!
//! A field the client always sends but may set to `null` is an `Option` read with
//! [`required_nullable`]: serde refuses an omitted key, and `null` is `None`.

use powview_core::admin::databases::{
    DatabaseCreateDraft, DatabaseDraft, DatabaseStrategy, LocaleProvider,
};
use powview_core::admin::introspect::DatabaseSetting;
use powview_core::json_fields::{empty_text_as_none, required_nullable};
use serde::Deserialize;

use crate::http::error::ApiError;
use crate::http::extract::nullable_text;
use crate::http::values::{Identifier, Reference};
use crate::routes::data_common::check_settings;

/// The longest encoding name, in characters.
const ENCODING_MAX_CHARS: usize = 200;

/// The longest locale and collation text.
const LOCALE_MAX_CHARS: usize = 1000;

/// The longest comment.
const COMMENT_MAX_CHARS: usize = 10_000;

/// The most settings a new database may carry.
const CREATE_SETTINGS_MAX: usize = 100;

/// The most settings an existing database may carry.
const ALTER_SETTINGS_MAX: usize = 500;

/// The `POST /api/databases` body.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateDatabaseBody {
    /// The saved connection to create the database on.
    pub(crate) connection_id: Reference,
    /// The wanted options.
    pub(crate) draft: CreateDraftBody,
    /// Whether to return the statements only, without running them.
    #[serde(default)]
    pub(crate) dry_run: bool,
}

/// The wanted options of a new database. Every key is required; the nullable
/// ones take `null` for the server default.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateDraftBody {
    /// The database name.
    pub(crate) name: Identifier,
    /// The owner role.
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) owner: Option<Identifier>,
    /// The template database.
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) template: Option<Identifier>,
    /// The encoding.
    #[serde(deserialize_with = "empty_text_as_none")]
    pub(crate) encoding: Option<String>,
    /// The locale provider.
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) locale_provider: Option<LocaleProvider>,
    /// The `LOCALE` setting.
    #[serde(deserialize_with = "empty_text_as_none")]
    pub(crate) locale: Option<String>,
    /// The `LC_COLLATE` setting.
    #[serde(deserialize_with = "empty_text_as_none")]
    pub(crate) lc_collate: Option<String>,
    /// The `LC_CTYPE` setting.
    #[serde(deserialize_with = "empty_text_as_none")]
    pub(crate) lc_ctype: Option<String>,
    /// The ICU locale.
    #[serde(deserialize_with = "empty_text_as_none")]
    pub(crate) icu_locale: Option<String>,
    /// The ICU rules.
    #[serde(deserialize_with = "empty_text_as_none")]
    pub(crate) icu_rules: Option<String>,
    /// The builtin locale.
    #[serde(deserialize_with = "empty_text_as_none")]
    pub(crate) builtin_locale: Option<String>,
    /// The collation version.
    #[serde(deserialize_with = "empty_text_as_none")]
    pub(crate) collation_version: Option<String>,
    /// The tablespace.
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) tablespace: Option<Identifier>,
    /// The copy strategy.
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) strategy: Option<DatabaseStrategy>,
    /// Whether connections are allowed.
    pub(crate) allow_connections: bool,
    /// The connection limit: 0 or more, or `null` for no limit.
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) connection_limit: Option<i32>,
    /// Whether the database is a template.
    pub(crate) is_template: bool,
    /// The object id to give the database.
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) oid: Option<i64>,
    /// The comment.
    #[serde(deserialize_with = "empty_text_as_none")]
    pub(crate) comment: Option<String>,
    /// The settings to apply.
    pub(crate) settings: Vec<DatabaseSetting>,
}

impl CreateDraftBody {
    /// Applies the value rules and builds the core draft. The object id is passed on as it is:
    /// core checks its range.
    ///
    /// # Errors
    /// [`ApiError`] 400 `invalid_request` naming the first value that is too long or too many
    /// settings.
    pub(crate) fn validate(self) -> Result<DatabaseCreateDraft, ApiError> {
        check_settings(&self.settings, CREATE_SETTINGS_MAX)?;
        Ok(DatabaseCreateDraft {
            name: self.name.into_inner(),
            owner: self.owner.map(Identifier::into_inner),
            template: self.template.map(Identifier::into_inner),
            encoding: nullable_text("encoding", self.encoding, ENCODING_MAX_CHARS)?,
            locale_provider: self.locale_provider,
            locale: nullable_text("locale", self.locale, LOCALE_MAX_CHARS)?,
            lc_collate: nullable_text("lcCollate", self.lc_collate, LOCALE_MAX_CHARS)?,
            lc_ctype: nullable_text("lcCtype", self.lc_ctype, LOCALE_MAX_CHARS)?,
            icu_locale: nullable_text("icuLocale", self.icu_locale, LOCALE_MAX_CHARS)?,
            icu_rules: nullable_text("icuRules", self.icu_rules, LOCALE_MAX_CHARS)?,
            builtin_locale: nullable_text("builtinLocale", self.builtin_locale, LOCALE_MAX_CHARS)?,
            collation_version: nullable_text(
                "collationVersion",
                self.collation_version,
                LOCALE_MAX_CHARS,
            )?,
            tablespace: self.tablespace.map(Identifier::into_inner),
            strategy: self.strategy,
            allow_connections: self.allow_connections,
            connection_limit: self.connection_limit,
            is_template: self.is_template,
            oid: self.oid,
            comment: nullable_text("comment", self.comment, COMMENT_MAX_CHARS)?,
            settings: self.settings,
        })
    }
}

/// The `PUT /api/databases/{name}` body.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AlterDatabaseBody {
    /// The saved connection that holds the database.
    pub(crate) connection_id: Reference,
    /// The wanted state of the database.
    pub(crate) desired: AlterDraftBody,
    /// Whether to return the statements only, without running them.
    #[serde(default)]
    pub(crate) dry_run: bool,
}

/// The wanted state of an existing database. Every key is required.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AlterDraftBody {
    /// The wanted name.
    pub(crate) name: Identifier,
    /// The wanted owner role.
    pub(crate) owner: Identifier,
    /// The wanted comment, or `null` to clear it.
    #[serde(deserialize_with = "empty_text_as_none")]
    pub(crate) comment: Option<String>,
    /// The wanted connection limit, or `null` for no limit.
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) connection_limit: Option<i32>,
    /// Whether connections are allowed.
    pub(crate) allow_connections: bool,
    /// The wanted settings, all of them.
    pub(crate) settings: Vec<DatabaseSetting>,
}

impl AlterDraftBody {
    /// Applies the value rules, then builds the core draft.
    ///
    /// # Errors
    /// [`ApiError`] 400 `invalid_request` for a comment or settings count that is out of range.
    pub(crate) fn validate(self) -> Result<DatabaseDraft, ApiError> {
        check_settings(&self.settings, ALTER_SETTINGS_MAX)?;
        Ok(DatabaseDraft {
            name: self.name.into_inner(),
            owner: self.owner.into_inner(),
            comment: nullable_text("comment", self.comment, COMMENT_MAX_CHARS)?,
            connection_limit: self.connection_limit,
            allow_connections: self.allow_connections,
            settings: Some(self.settings),
        })
    }
}

/// The `DELETE /api/databases/{name}` body.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DropDatabaseBody {
    /// The saved connection that holds the database.
    pub(crate) connection_id: Reference,
    /// Whether to end the database's other connections first.
    pub(crate) force: bool,
    /// Whether to return the statements only, without running them.
    #[serde(default)]
    pub(crate) dry_run: bool,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn create(extra: serde_json::Value) -> Result<CreateDraftBody, serde_json::Error> {
        let mut base = json!({
            "name": "shop", "owner": null, "template": null, "encoding": null,
            "localeProvider": null, "locale": null, "lcCollate": null, "lcCtype": null,
            "icuLocale": null, "icuRules": null, "builtinLocale": null,
            "collationVersion": null, "tablespace": null, "strategy": null,
            "allowConnections": true, "connectionLimit": null, "isTemplate": false,
            "oid": null, "comment": null, "settings": [],
        });
        base.as_object_mut()
            .expect("object")
            .extend(extra.as_object().expect("object").clone());
        serde_json::from_value(base)
    }

    #[test]
    fn nullable_keys_must_be_present_but_may_be_null() {
        let error = serde_json::from_value::<CreateDraftBody>(json!({
            "name": "shop", "allowConnections": true, "isTemplate": false, "settings": [],
        }))
        .expect_err("the nullable keys are required");
        assert!(
            error.to_string().contains("missing field `owner`"),
            "{error}"
        );

        let null = create(json!({ "owner": null })).expect("parses");
        assert_eq!(null.owner, None);
        let value = create(json!({ "owner": "demo" })).expect("parses");
        assert_eq!(value.owner.as_deref(), Some("demo"));
    }

    #[test]
    fn names_are_kept_as_sent() {
        let draft = create(json!({ "name": " shop ", "owner": "demo " }))
            .expect("parses")
            .validate()
            .expect("valid");
        assert_eq!(draft.name, " shop ");
        assert_eq!(draft.owner.as_deref(), Some("demo "));
    }

    #[test]
    fn a_blank_name_and_a_long_name_are_refused_while_the_body_is_read() {
        let empty = create(json!({ "name": "" })).expect_err("an empty name");
        assert!(
            empty.to_string().contains("a name must not be empty."),
            "{empty}"
        );

        let nul = create(json!({ "name": "sh\u{0}op" })).expect_err("a NUL character");
        assert!(
            nul.to_string()
                .contains("a name must not contain a NUL character."),
            "{nul}"
        );

        // 63 bytes is the longest name; 64 is refused.
        assert!(create(json!({ "name": "x".repeat(63) })).is_ok());
        let long = create(json!({ "name": "x".repeat(64) })).expect_err("too long");
        assert!(
            long.to_string()
                .contains("a name must be at most 63 bytes."),
            "{long}"
        );
    }

    #[test]
    fn create_validates_the_comment_and_the_limit_range() {
        let ok = create(json!({ "connectionLimit": 7 }))
            .expect("parses")
            .validate()
            .expect("valid");
        assert_eq!(ok.connection_limit, Some(7));

        let long_comment = create(json!({ "comment": "c".repeat(10_001) }))
            .expect("parses")
            .validate()
            .expect_err("too long");
        assert_eq!(
            long_comment.to_string(),
            "`comment` must be 10000 characters or fewer."
        );

        // The object id range is core's rule: the body passes the number on as sent.
        for oid in [0_i64, -1, 4_294_967_296] {
            let draft = create(json!({ "oid": oid }))
                .expect("parses")
                .validate()
                .expect("core checks the range");
            assert_eq!(draft.oid, Some(oid));
        }

        let limit = create(json!({ "connectionLimit": 2_147_483_648_i64 }))
            .expect_err("outside the i32 range is a serde error");
        assert!(limit.to_string().contains("expected i32"), "{limit}");
    }

    #[test]
    fn alter_keeps_the_names_as_they_are_sent() {
        let draft = |owner: &str| {
            serde_json::from_value::<AlterDraftBody>(json!({
                "name": " shop ", "owner": owner, "comment": null,
                "connectionLimit": 5, "allowConnections": true, "settings": [],
            }))
        };
        let valid = draft(" demo ").expect("parses").validate().expect("valid");
        assert_eq!(valid.name, " shop ");
        assert_eq!(valid.owner, " demo ");
        assert_eq!(valid.connection_limit, Some(5));

        assert!(
            draft("")
                .expect_err("an empty owner")
                .to_string()
                .contains("a name must not be empty.")
        );
    }

    #[test]
    fn an_empty_text_is_not_set_at_the_boundary() {
        let empty = create(json!({ "encoding": "", "comment": "", "icuRules": "" }))
            .expect("parses")
            .validate()
            .expect("valid");
        assert_eq!(empty.encoding, None);
        assert_eq!(empty.comment, None);
        assert_eq!(empty.icu_rules, None);
        let spaced = create(json!({ "comment": " " }))
            .expect("parses")
            .validate()
            .expect("valid");
        assert_eq!(spaced.comment.as_deref(), Some(" "));

        // On an alter, `null` and an empty text both clear the comment.
        let alter = |comment: serde_json::Value| {
            serde_json::from_value::<AlterDraftBody>(json!({
                "name": "shop", "owner": "demo", "comment": comment,
                "connectionLimit": null, "allowConnections": true, "settings": [],
            }))
            .expect("parses")
            .validate()
            .expect("valid")
        };
        assert_eq!(alter(json!("")).comment, None);
        assert_eq!(alter(json!(null)).comment, None);
        assert_eq!(alter(json!("kept")).comment.as_deref(), Some("kept"));
    }

    #[test]
    fn dry_run_is_false_unless_the_body_asks_for_it() {
        let plain: DropDatabaseBody =
            serde_json::from_value(json!({ "connectionId": "c", "force": false })).expect("parses");
        assert!(!plain.dry_run);
        let preview: DropDatabaseBody =
            serde_json::from_value(json!({ "connectionId": "c", "force": false, "dryRun": true }))
                .expect("parses");
        assert!(preview.dry_run);
    }

    #[test]
    fn drop_needs_the_connection_and_a_boolean_force() {
        let error = serde_json::from_value::<DropDatabaseBody>(json!({ "connectionId": "c" }))
            .expect_err("force is required");
        assert!(
            error.to_string().contains("missing field `force`"),
            "{error}"
        );
    }
}
