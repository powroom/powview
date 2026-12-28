//! The auth store under concurrent requests and dropped requests: `auth.json` and the memory
//! must agree, a revoked token must stay revoked, and the sign-in limit must hold for attempts
//! that run at the same time.

mod support;

use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;

use powview_core::auth::file;
use powview_core::auth::principal::{AgentScope, CredentialValues, Surface};
use powview_core::auth::token::CreateTokenOptions;
use powview_core::config::SecretValue;
use powview_server::http::auth_store::{AuthSettings, AuthStore, SignInError, TokenStoreError};
use support::*;

/// The sign-in settings, with `admin_password` as `POWVIEW_ADMIN_PASSWORD`.
fn settings(admin_password: Option<&str>) -> AuthSettings {
    AuthSettings {
        enabled: true,
        session_days: 30,
        admin_user: "admin".to_owned(),
        admin_password: admin_password.map(|password| SecretValue::new(password.to_owned())),
    }
}

/// Opens the auth store of `dir`, which holds an admin from `seed_admin`.
async fn open_store(dir: &TestDir) -> Arc<AuthStore> {
    Arc::new(
        AuthStore::open(dir.auth_path(), settings(None))
            .await
            .expect("the auth store opens"),
    )
}

/// The ids of the tokens in `auth.json`, read from disk.
fn tokens_on_disk(path: &Path) -> Vec<String> {
    file::load(path)
        .expect("auth.json loads")
        .tokens
        .into_iter()
        .map(|stored| stored.info.id)
        .collect()
}

/// Creates one API token and returns its id and its secret value.
async fn create(store: &AuthStore, name: &str) -> (String, String) {
    let created = store
        .create_api_token(CreateTokenOptions::new(name))
        .await
        .expect("the token is created");
    (created.info.id, created.token)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_token_that_is_revoked_while_its_use_is_saved_stays_revoked() {
    let dir = TestDir::new("auth-store-use-and-revoke");
    seed_admin(&dir).await;
    let store = open_store(&dir).await;

    let mut tokens = Vec::new();
    for index in 0..50 {
        tokens.push(create(&store, &format!("bot {index}")).await);
    }

    // Every token is used first, so each use is saved in the background from a copy taken before
    // any revoke. Then every token is revoked. A save that lands after the last revoke would bring
    // a revoked token back.
    let mut uses = Vec::new();
    for (_, secret) in &tokens {
        let use_store = Arc::clone(&store);
        let secret = secret.clone();
        uses.push(tokio::spawn(async move {
            let header = format!("Bearer {secret}");
            let principal = use_store.authenticate(
                CredentialValues {
                    authorization: Some(&header),
                    ..CredentialValues::default()
                },
                Surface::Api,
                AgentScope::Read,
            );
            assert!(principal.is_some(), "a fresh token authenticates");
        }));
    }
    for task in uses {
        task.await.expect("the task completes");
    }
    let mut revokes = Vec::new();
    for (id, _) in &tokens {
        let revoke_store = Arc::clone(&store);
        let id = id.clone();
        revokes.push(tokio::spawn(async move {
            revoke_store
                .revoke_api_token(&id)
                .await
                .expect("the token is revoked");
        }));
    }
    for task in revokes {
        task.await.expect("the task completes");
    }
    store.wait_for_token_saves().await;

    assert!(
        store.list_api_tokens().is_empty(),
        "no token is listed in memory"
    );
    assert!(
        tokens_on_disk(&dir.auth_path()).is_empty(),
        "no revoked token is in auth.json"
    );
    let reopened = open_store(&dir).await;
    assert!(
        reopened.list_api_tokens().is_empty(),
        "a store opened again knows no revoked token"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn token_use_is_saved_in_the_background() {
    let dir = TestDir::new("auth-store-token-use");
    seed_admin(&dir).await;
    let store = open_store(&dir).await;
    let (id, secret) = create(&store, "ci").await;
    assert_eq!(
        store.list_api_tokens()[0].last_used_at,
        None,
        "a new token has never been used"
    );

    let header = format!("Bearer {secret}");
    let principal = store.authenticate(
        CredentialValues {
            authorization: Some(&header),
            ..CredentialValues::default()
        },
        Surface::Api,
        AgentScope::Read,
    );
    assert!(principal.is_some(), "the token authenticates");
    store.wait_for_token_saves().await;

    let stored = file::load(&dir.auth_path())
        .expect("auth.json loads")
        .tokens;
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].info.id, id);
    assert!(
        stored[0].info.last_used_at.is_some(),
        "the use is in auth.json"
    );
    assert_eq!(
        store.list_api_tokens()[0].last_used_at,
        stored[0].info.last_used_at,
        "memory and auth.json agree"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn twenty_token_creations_at_once_are_all_saved() {
    let dir = TestDir::new("auth-store-concurrent-create");
    seed_admin(&dir).await;
    let store = open_store(&dir).await;

    let mut tasks = Vec::new();
    for index in 0..20 {
        let create_store = Arc::clone(&store);
        tasks.push(tokio::spawn(async move {
            create(&create_store, &format!("bot {index}")).await.0
        }));
    }
    let mut ids = Vec::new();
    for task in tasks {
        ids.push(task.await.expect("the task completes"));
    }

    let mut in_memory: Vec<String> = store
        .list_api_tokens()
        .into_iter()
        .map(|info| info.id)
        .collect();
    let mut on_disk = tokens_on_disk(&dir.auth_path());
    ids.sort();
    in_memory.sort();
    on_disk.sort();
    assert_eq!(in_memory, ids, "memory holds all 20 tokens");
    assert_eq!(on_disk, ids, "auth.json holds all 20 tokens");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_create_is_complete_in_memory_and_on_disk() {
    let dir = TestDir::new("auth-store-dropped-create");
    seed_admin(&dir).await;
    let store = open_store(&dir).await;

    // Poll the request once, so the change has started, and then drop it as hyper does when the
    // client has gone away.
    {
        let mut request = Box::pin(store.create_api_token(CreateTokenOptions::new("gone")));
        std::future::poll_fn(|cx| {
            let _ = request.as_mut().poll(cx);
            std::task::Poll::Ready(())
        })
        .await;
    }

    // The change runs to its end on its own. Wait until it shows, with a deadline.
    wait_until("the token in memory", async || {
        store.list_api_tokens().len() == 1
    })
    .await;
    let path = dir.auth_path();
    wait_until("the token in auth.json", async || {
        tokens_on_disk(&path).len() == 1
    })
    .await;
    let in_memory = store.list_api_tokens()[0].id.clone();
    assert_eq!(tokens_on_disk(&dir.auth_path()), vec![in_memory]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_save_leaves_the_memory_as_it_was() {
    let dir = TestDir::new("auth-store-failed-save");
    seed_admin(&dir).await;
    let store = open_store(&dir).await;
    let (id, _secret) = create(&store, "kept").await;

    // A directory in place of auth.json makes every save fail, for any user, root included.
    std::fs::remove_file(dir.auth_path()).expect("auth.json is removed");
    std::fs::create_dir(dir.auth_path()).expect("a directory takes its place");

    let error = store
        .create_api_token(CreateTokenOptions::new("refused"))
        .await
        .expect_err("the save fails");
    assert!(
        matches!(error, TokenStoreError::Store(_)),
        "the failure is a storage error: {error}"
    );
    let error = store
        .revoke_api_token(&id)
        .await
        .expect_err("the save fails");
    assert!(
        matches!(error, TokenStoreError::Store(_)),
        "the failure is a storage error: {error}"
    );

    let listed: Vec<String> = store
        .list_api_tokens()
        .into_iter()
        .map(|info| info.name)
        .collect();
    assert_eq!(listed, ["kept"], "memory did not change");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn thirty_wrong_sign_ins_at_once_pass_the_limit_only_ten_times() {
    let dir = TestDir::new("auth-store-sign-in-limit");
    seed_admin(&dir).await;
    let store = open_store(&dir).await;
    let address = IpAddr::from([198, 51, 100, 7]);

    let mut tasks = Vec::new();
    for _ in 0..30 {
        let attempt_store = Arc::clone(&store);
        tasks.push(tokio::spawn(async move {
            attempt_store
                .sign_in("admin", "not the password", address)
                .await
                .map(|_| ())
        }));
    }
    let mut wrong = 0;
    let mut limited = 0;
    for task in tasks {
        match task.await.expect("the task completes") {
            Err(SignInError::WrongCredentials) => wrong += 1,
            Err(SignInError::RateLimited(_)) => limited += 1,
            other => panic!("unexpected answer: {other:?}"),
        }
    }
    assert_eq!(wrong, 10, "exactly the limit is checked");
    assert_eq!(limited, 20, "the other attempts are refused");
}

#[tokio::test]
async fn a_short_admin_password_stops_the_start_only_when_an_admin_is_missing() {
    let dir = TestDir::new("auth-store-short-admin-password");
    let refused = AuthStore::open(dir.auth_path(), settings(Some("short")))
        .await
        .expect_err("nobody else may claim the setup page");
    assert_eq!(
        refused.to_string(),
        "could not create the admin from POWVIEW_ADMIN_PASSWORD: \
         Password must be at least 8 characters."
    );
    let saved = file::load(&dir.auth_path()).expect("auth.json loads");
    assert!(saved.admin.is_none());

    // An existing account is used, so the variable no longer matters.
    seed_admin(&dir).await;
    let store = AuthStore::open(dir.auth_path(), settings(Some("short")))
        .await
        .expect("the server starts with its admin");
    assert!(!store.state(None).setup_required);
}
