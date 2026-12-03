//! End-to-end auth file flow: setup data, sessions, tokens and a restart.
//!
//! The password hash is Bun 1.4.4's, so the file is the same shape the
//! TypeScript server reads and writes. This test proves the Rust modules keep
//! sessions and API tokens valid across a save/load cycle.

use std::path::PathBuf;

use powview_core::auth::change_password;
use powview_core::auth_file::{self, AdminAccount, AuthFile, TokenConnections, TokenScope};
use powview_core::session::{issue_session, verify_session};
use powview_core::token::{
    CreateTokenOptions, TokenExpiry, create_token, list_tokens, revoke_token, verify_api_token,
};

/// Bun 1.4.4:
/// `Bun.password.hash("correct horse battery staple", { algorithm: "argon2id" })`
const BUN_HASH: &str = "$argon2id$v=19$m=65536,t=2,p=1$t3GfHUANar+gUnlFoqKedgcBrDSzUR4Rb8peKg+t2Mo$kwdjfiJflbp1SwY/B77emhXaPezryOtMOcFzc2rVdDE";
const NOW: i64 = 1_796_187_039_000;

fn scratch() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("powview-auth-flow-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[test]
fn sessions_and_tokens_survive_a_restart_and_password_change() {
    let dir = scratch();
    std::fs::create_dir_all(&dir).expect("mkdir works");
    let path = dir.join("auth.json");

    let (mut data, was_created) = auth_file::load_or_create(&path).expect("creates");
    assert!(was_created);
    data.secret = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=".to_owned();
    data.local_key = "local-key".to_owned();
    data.admin = Some(AdminAccount {
        username: "admin".to_owned(),
        password_hash: BUN_HASH.to_owned(),
        session_version: 1,
    });
    auth_file::save(&path, &data).expect("saves");

    let session = issue_session(&data, 30.0 * 86_400.0, NOW as f64).expect("issues");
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
    auth_file::save(&path, &data).expect("saves the token");

    // A second process would load exactly this file.
    let mut loaded = auth_file::load(&path).expect("loads");
    assert!(verify_session(
        &loaded,
        Some(&session.token),
        (NOW + 60_000) as f64
    ));
    let verified = verify_api_token(&mut loaded, &created.token, NOW + 60_000).expect("verifies");
    assert_eq!(verified.info.name, "ci bot");
    assert_eq!(verified.info.scope, TokenScope::Write);
    assert_eq!(
        verified.info.connections,
        TokenConnections::Ids(vec!["prod".to_owned()])
    );
    assert!(verified.last_used_changed);
    assert_eq!(list_tokens(&loaded).len(), 1);

    // A password change bumps sessionVersion and invalidates the old cookie.
    change_password(
        &mut loaded,
        "correct horse battery staple",
        "another long password",
    )
    .expect("changes");
    auth_file::save(&path, &loaded).expect("saves the change");
    let mut reloaded = auth_file::load(&path).expect("reloads");
    assert_eq!(reloaded.admin.as_ref().expect("admin").session_version, 2);
    assert!(!verify_session(
        &reloaded,
        Some(&session.token),
        (NOW + 120_000) as f64
    ));
    let replacement =
        issue_session(&reloaded, 30.0 * 86_400.0, (NOW + 120_000) as f64).expect("issues");
    assert!(verify_session(
        &reloaded,
        Some(&replacement.token),
        (NOW + 180_000) as f64
    ));
    // The token is independent of the password and still verifies.
    assert!(verify_api_token(&mut reloaded, &created.token, NOW + 120_000).is_some());

    revoke_token(&mut reloaded, &created.info.id).expect("revokes");
    auth_file::save(&path, &reloaded).expect("saves the revoke");
    let final_data: AuthFile = auth_file::load(&path).expect("loads");
    assert!(final_data.tokens.is_empty());
    assert!(verify_api_token(&mut reloaded, &created.token, NOW).is_none());

    std::fs::remove_dir_all(&dir).expect("cleanup works");
}
