//! The connection draft used by "Test connection".
//!
//! A draft is built from the saved connection (when editing) and the submitted input. Its secrets
//! take the same form as a saved connection (sealed, never plain text), so the password resolver
//! and the SSH tunnel read them unchanged. The draft is only tested, never saved.

use std::sync::Arc;

use crate::config::DataSettings;
use crate::connections::pool::{TestConnectionResult, connect_options, test_connection};
use crate::connections::ssh::{MergeError, merge_ssh_input};
use crate::connections::store::merge_password;
use crate::connections::tunnel::Tunnel;
use crate::connections::types::{AiAccess, ConnectionConfig, ConnectionInput};
use crate::postgres::Passage;
use crate::time::Timestamp;

/// The connection to test before saving.
///
/// It gets the password and the tunnel that saving the input would give it, so a test shows what
/// the saved connection will do.
///
/// `seal` encrypts a new secret (`encrypt_secret` in the server, a fake in
/// tests). Its error is returned unchanged through [`MergeError::Seal`].
pub fn draft_connection<E>(
    saved: Option<&ConnectionConfig>,
    input: &ConnectionInput,
    seal: impl Fn(&str) -> Result<String, E>,
) -> Result<ConnectionConfig, MergeError<E>> {
    let (password, password_env) = merge_password(saved, input, &seal).map_err(MergeError::Seal)?;
    let ssh = merge_ssh_input(saved.and_then(|saved| saved.ssh.as_ref()), &input.ssh, seal)?;

    Ok(ConnectionConfig {
        id: saved.map_or_else(|| "test".to_owned(), |saved| saved.id.clone()),
        name: input.name.clone(),
        color: input.color,
        host: input.host.clone(),
        port: input.port,
        database: input.database.clone(),
        user: input.user.clone(),
        password,
        password_env,
        ssl: input.ssl,
        read_only: input.read_only,
        production: input.production == Some(true),
        ai_access: input.ai_access.unwrap_or(AiAccess::Read),
        ssh,
        managed: false,
        created_at: Timestamp::now(),
        last_used_at: None,
    })
}

/// Connects to the database of a draft once, through a tunnel of its own when it uses SSH. A failure
/// is part of the answer.
pub async fn test_draft_connection(
    settings: &DataSettings,
    draft: &ConnectionConfig,
) -> TestConnectionResult {
    // The tunnel is used only by this test, so it ends when the test does.
    let tunnel = match Tunnel::for_test(settings, draft).await {
        Ok(tunnel) => tunnel,
        Err(error) => return TestConnectionResult::failure(error.to_string()),
    };
    let host_key = tunnel
        .as_ref()
        .and_then(|tunnel| tunnel.host_key())
        .map(str::to_owned);
    let passage = tunnel.map(|tunnel| tunnel as Arc<dyn Passage>);
    match connect_options(settings, draft, None, passage) {
        Ok(options) => test_connection(options, host_key).await,
        Err(error) => TestConnectionResult::failure(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connections::types::{
        AiAccess, ConnectionColor, ConnectionInput, SshAuth, SshSettings, SslMode,
    };

    fn input() -> ConnectionInput {
        ConnectionInput {
            name: "Dev".to_owned(),
            color: ConnectionColor::Blue,
            host: "db.internal".to_owned(),
            port: 5432,
            database: "app".to_owned(),
            user: "ann".to_owned(),
            password: None,
            clear_password: false,
            ssl: SslMode::Disable,
            read_only: false,
            ai_access: None,
            production: None,
            ssh: crate::connections::types::SshInputUpdate::Keep,
        }
    }

    fn saved() -> ConnectionConfig {
        ConnectionConfig {
            id: "c1".to_owned(),
            name: "Dev".to_owned(),
            color: ConnectionColor::Blue,
            host: "db.internal".to_owned(),
            port: 5432,
            database: "app".to_owned(),
            user: "ann".to_owned(),
            password: Some("enc:v1:stored-iv:stored-body".to_owned()),
            password_env: None,
            ssl: SslMode::Disable,
            read_only: false,
            production: false,
            ai_access: AiAccess::Read,
            ssh: None,
            managed: false,
            created_at: "2026-01-01T00:00:00.000Z".parse().expect("a time"),
            last_used_at: None,
        }
    }

    struct FakeSeal {
        calls: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl FakeSeal {
        fn seal(&self, plain: &str) -> Result<String, String> {
            self.calls
                .lock()
                .expect("seal calls lock")
                .push(plain.to_owned());
            Ok(format!("SEALED({plain})"))
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().expect("seal calls lock").clone()
        }
    }

    fn fake_seal() -> FakeSeal {
        FakeSeal {
            calls: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    #[test]
    fn a_typed_password_is_sealed() {
        let seal = fake_seal();
        let draft = draft_connection(
            Some(&saved()),
            &ConnectionInput {
                password: Some("typed".to_owned()),
                ..input()
            },
            |plain| seal.seal(plain),
        )
        .expect("draft");
        assert_eq!(draft.password.as_deref(), Some("SEALED(typed)"));
        assert_eq!(seal.calls(), vec!["typed"]);
    }

    #[test]
    fn a_saved_password_is_kept_without_decrypting_it() {
        let seal = fake_seal();
        let draft =
            draft_connection(Some(&saved()), &input(), |plain| seal.seal(plain)).expect("draft");
        assert_eq!(
            draft.password.as_deref(),
            Some("enc:v1:stored-iv:stored-body")
        );
        assert!(seal.calls().is_empty());
    }

    #[test]
    fn an_empty_typed_password_keeps_the_saved_one() {
        let seal = fake_seal();
        // The empty text is read as no password when the request is read.
        let typed: ConnectionInput = serde_json::from_value(serde_json::json!({
            "name": "Dev", "color": "blue", "host": "db.internal", "port": 5432,
            "database": "app", "user": "ann", "ssl": "disable", "readOnly": false, "password": ""
        }))
        .expect("input");
        let draft =
            draft_connection(Some(&saved()), &typed, |plain| seal.seal(plain)).expect("draft");
        assert_eq!(
            draft.password.as_deref(),
            Some("enc:v1:stored-iv:stored-body")
        );
        assert!(seal.calls().is_empty());
    }

    #[test]
    fn a_typed_password_of_spaces_is_sealed() {
        let seal = fake_seal();
        let draft = draft_connection(
            Some(&saved()),
            &ConnectionInput {
                password: Some(" ".to_owned()),
                ..input()
            },
            |plain| seal.seal(plain),
        )
        .expect("draft");
        assert_eq!(draft.password.as_deref(), Some("SEALED( )"));
        assert_eq!(seal.calls(), vec![" "]);
    }

    #[test]
    fn a_typed_password_replaces_a_saved_password_env() {
        let seal = fake_seal();
        let managed = saved();
        let managed = ConnectionConfig {
            password: None,
            password_env: Some("DEV_PASSWORD".to_owned()),
            ..managed
        };
        let draft = draft_connection(
            Some(&managed),
            &ConnectionInput {
                password: Some("typed".to_owned()),
                ..input()
            },
            |plain| seal.seal(plain),
        )
        .expect("draft");
        assert_eq!(draft.password.as_deref(), Some("SEALED(typed)"));
        assert_eq!(draft.password_env, None);
    }

    #[test]
    fn a_saved_password_env_is_kept_for_a_managed_connection() {
        let seal = fake_seal();
        let managed = ConnectionConfig {
            password: None,
            password_env: Some("DEV_PASSWORD".to_owned()),
            ..saved()
        };
        let draft =
            draft_connection(Some(&managed), &input(), |plain| seal.seal(plain)).expect("draft");
        assert_eq!(draft.password, None);
        assert_eq!(draft.password_env.as_deref(), Some("DEV_PASSWORD"));
    }

    #[test]
    fn clear_password_removes_both_forms() {
        let seal = fake_seal();
        let managed = ConnectionConfig {
            password: None,
            password_env: Some("DEV_PASSWORD".to_owned()),
            ..saved()
        };
        let draft = draft_connection(
            Some(&managed),
            &ConnectionInput {
                clear_password: true,
                ..input()
            },
            |plain| seal.seal(plain),
        )
        .expect("draft");
        assert_eq!(draft.password, None);
        assert_eq!(draft.password_env, None);
    }

    #[test]
    fn plain_fields_take_the_draft_defaults() {
        let seal = fake_seal();
        let before = Timestamp::now();
        let draft = draft_connection(None, &input(), |plain| seal.seal(plain)).expect("draft");
        let after = Timestamp::now();
        assert_eq!(draft.id, "test");
        assert_eq!(draft.host, "db.internal");
        assert_eq!(draft.port, 5432);
        assert_eq!(draft.database, "app");
        assert_eq!(draft.user, "ann");
        assert!(!draft.production);
        assert_eq!(draft.ai_access, AiAccess::Read);
        assert!(
            (before..=after).contains(&draft.created_at),
            "a draft is made now"
        );
        assert_eq!(draft.ssh, None);
        assert!(!draft.managed);
    }

    #[test]
    fn production_and_ai_access_come_from_the_input() {
        let seal = fake_seal();
        let draft = draft_connection(
            None,
            &ConnectionInput {
                production: Some(true),
                ai_access: Some(AiAccess::Write),
                ..input()
            },
            |plain| seal.seal(plain),
        )
        .expect("draft");
        assert!(draft.production);
        assert_eq!(draft.ai_access, AiAccess::Write);
    }

    fn ssh_password() -> SshSettings {
        SshSettings {
            host: "bastion".to_owned(),
            port: 22,
            user: "jump".to_owned(),
            auth: SshAuth::Password,
            password: None,
            private_key: None,
            passphrase: None,
            host_key: None,
            password_env: None,
            private_key_env: None,
            private_key_file: None,
            passphrase_env: None,
        }
    }

    #[test]
    fn a_new_ssh_password_is_sealed_with_the_same_seal() {
        let seal = fake_seal();
        let draft = draft_connection(
            None,
            &ConnectionInput {
                ssh: crate::connections::types::SshInputUpdate::Set(
                    crate::connections::types::SshInput {
                        host: "bastion".to_owned(),
                        port: 22,
                        user: "jump".to_owned(),
                        auth: SshAuth::Password,
                        password: Some("hop".to_owned()),
                        private_key: None,
                        passphrase: None,
                        clear_password: false,
                        clear_key: false,
                    },
                ),
                ..input()
            },
            |plain| seal.seal(plain),
        )
        .expect("draft");
        assert_eq!(
            draft.ssh.as_ref().and_then(|ssh| ssh.password.as_deref()),
            Some("SEALED(hop)")
        );
        assert_eq!(seal.calls(), vec!["hop"]);
    }

    #[test]
    fn a_saved_ssh_password_is_kept_when_no_new_one_is_typed() {
        let seal = fake_seal();
        let stored = SshSettings {
            password: Some("enc:v1:ssh-stored".to_owned()),
            ..ssh_password()
        };
        let saved = ConnectionConfig {
            ssh: Some(stored),
            ..saved()
        };
        let draft = draft_connection(
            Some(&saved),
            &ConnectionInput {
                ssh: crate::connections::types::SshInputUpdate::Set(
                    crate::connections::types::SshInput {
                        host: "bastion".to_owned(),
                        port: 22,
                        user: "jump".to_owned(),
                        auth: SshAuth::Password,
                        password: None,
                        private_key: None,
                        passphrase: None,
                        clear_password: false,
                        clear_key: false,
                    },
                ),
                ..input()
            },
            |plain| seal.seal(plain),
        )
        .expect("draft");
        assert_eq!(
            draft.ssh.as_ref().and_then(|ssh| ssh.password.as_deref()),
            Some("enc:v1:ssh-stored")
        );
        assert!(seal.calls().is_empty());
    }

    #[test]
    fn ssh_null_removes_the_tunnel_from_the_draft() {
        let seal = fake_seal();
        let saved = ConnectionConfig {
            ssh: Some(SshSettings {
                password: Some("enc:v1:ssh-stored".to_owned()),
                ..ssh_password()
            }),
            ..saved()
        };
        let draft = draft_connection(
            Some(&saved),
            &ConnectionInput {
                ssh: crate::connections::types::SshInputUpdate::Remove,
                ..input()
            },
            |plain| seal.seal(plain),
        )
        .expect("draft");
        assert_eq!(draft.ssh, None);
    }
}
