//! End-to-end auth file flow: setup data, sessions, tokens and a restart.
//!
//! The password hash is a fixed known-answer argon2id PHC string, the form
//! that `auth.json` stores. This test proves sessions and API tokens
//! stay valid across a save/load cycle.

mod common;

use chrono::{DateTime, TimeDelta, Utc};

use common::folder::Folder;
use powview_core::auth::file::{self, AdminAccount, AuthFile, TokenConnections, TokenScope};
use powview_core::auth::password::change_password;
use powview_core::auth::session::{issue_session, verify_session};
use powview_core::auth::token::{
    CreateTokenOptions, TokenExpiry, create_token, list_tokens, mark_used, revoke_token,
    verify_api_token,
};

/// The argon2id hash of "correct horse battery staple" (`m=65536,t=2,p=1`).
const KNOWN_HASH: &str = "$argon2id$v=19$m=65536,t=2,p=1$t3GfHUANar+gUnlFoqKedgcBrDSzUR4Rb8peKg+t2Mo$kwdjfiJflbp1SwY/B77emhXaPezryOtMOcFzc2rVdDE";

/// The test time, converted once from milliseconds since the epoch.
const NOW: DateTime<Utc> = match DateTime::<Utc>::from_timestamp_millis(1_796_187_039_000) {
    Some(time) => time,
    None => panic!("the test time is in range"),
};

#[test]
fn sessions_and_tokens_survive_a_restart_and_password_change() {
    let folder = Folder::new("auth-flow");
    let path = folder.path().join("auth.json");

    let (mut data, was_created) = file::load_or_create(&path).expect("creates");
    assert!(was_created);
    data.secret = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=".to_owned();
    data.local_key = "local-key".to_owned();
    data.admin = Some(AdminAccount {
        username: "admin".to_owned(),
        password_hash: KNOWN_HASH.to_owned(),
        session_version: 1,
    });
    file::save(&path, &data).expect("saves");

    let session = issue_session(&data, 30, NOW).expect("issues");
    let created = create_token(
        &mut data,
        CreateTokenOptions {
            name: "ci bot".to_owned(),
            scope: TokenScope::Write,
            connections: TokenConnections::Ids(vec!["prod".to_owned()]),
            expires_in_days: TokenExpiry::Days(90),
        },
        NOW,
    )
    .expect("creates a token");
    file::save(&path, &data).expect("saves the token");

    // A second process would load exactly this file.
    let mut loaded = file::load(&path).expect("loads");
    let minute = TimeDelta::minutes(1);
    assert!(verify_session(&loaded, Some(&session), NOW + minute).is_some());
    let verified = verify_api_token(&loaded, &created.token, NOW + minute).expect("verifies");
    assert_eq!(verified.info.name, "ci bot");
    assert_eq!(verified.info.scope, TokenScope::Write);
    assert_eq!(
        verified.info.connections,
        TokenConnections::Ids(vec!["prod".to_owned()])
    );
    assert!(verified.last_used_due);
    assert!(mark_used(&mut loaded, &verified.info.id, NOW + minute));
    assert_eq!(list_tokens(&loaded).len(), 1);

    // A password change bumps sessionVersion and invalidates the old cookie.
    change_password(
        &mut loaded,
        "correct horse battery staple",
        "another long password",
    )
    .expect("changes");
    file::save(&path, &loaded).expect("saves the change");
    let mut reloaded = file::load(&path).expect("reloads");
    assert_eq!(reloaded.admin.as_ref().expect("admin").session_version, 2);
    assert!(verify_session(&reloaded, Some(&session), NOW + TimeDelta::minutes(2)).is_none());
    let replacement = issue_session(&reloaded, 30, NOW + TimeDelta::minutes(2)).expect("issues");
    assert!(verify_session(&reloaded, Some(&replacement), NOW + TimeDelta::minutes(3)).is_some());
    // The token is independent of the password and still verifies.
    assert!(verify_api_token(&reloaded, &created.token, NOW + TimeDelta::minutes(2)).is_some());

    revoke_token(&mut reloaded, &created.info.id).expect("revokes");
    file::save(&path, &reloaded).expect("saves the revoke");
    let final_data: AuthFile = file::load(&path).expect("loads");
    assert!(final_data.tokens.is_empty());
    // The check reads the file, so it proves what is saved and not what is in memory.
    assert!(verify_api_token(&final_data, &created.token, NOW).is_none());
}
