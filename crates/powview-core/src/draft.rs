//! The connection draft used by "Test connection".
//!
//! Port of `src/server/draft-connection.ts`. A draft is built from the saved
//! connection (when editing) and the submitted input. Its secrets take the same
//! form as a saved connection (sealed, never plain text), so the password
//! resolver and the SSH tunnel read them unchanged. The draft is only tested,
//! never saved.

use crate::pool::{TestConnectionResult, client_config, test_connection};
use crate::ssh_settings::{MergeError, merge_ssh_input};
use crate::text::non_empty;
use crate::tunnel::TunnelManager;
use crate::types::{AiAccess, ConnectionConfig, ConnectionInput};

/// The connection to test before saving.
///
/// - a typed password is sealed with `seal`; it replaces any saved password or
///   `passwordEnv`
/// - without a typed password, a saved connection keeps its stored password and
///   `passwordEnv` as they are
/// - [`ConnectionInput::clear_password`] leaves the draft with no password
///
/// `seal` encrypts a new secret (`encrypt_secret` in the server, a fake in
/// tests). Its error is returned unchanged through [`MergeError::Seal`].
pub fn draft_connection<E>(
    saved: Option<&ConnectionConfig>,
    input: &ConnectionInput,
    seal: impl Fn(&str) -> Result<String, E>,
) -> Result<ConnectionConfig, MergeError<E>> {
    let mut password = None;
    let mut password_env = None;
    if let Some(plain) = non_empty(input.password.as_deref()) {
        password = Some(seal(plain).map_err(MergeError::Seal)?);
    } else if let Some(saved) = saved
        && !input.clear_password
    {
        password = saved.password.clone();
        password_env = non_empty(saved.password_env.as_deref()).map(str::to_owned);
    }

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
        managed: None,
        created_at: String::new(),
        last_used_at: None,
    })
}

/// The RPC "Test connection" flow: build the draft, start a temporary tunnel
/// when the draft has SSH settings, run one client query, and close the tunnel.
///
/// The caller reads the saved connection (if any) and passes it in, so this
/// module never touches the store. Failures are a result value, like the
/// reference.
pub async fn test_draft_connection<E>(
    tunnels: &TunnelManager,
    saved: Option<&ConnectionConfig>,
    input: &ConnectionInput,
    seal: impl Fn(&str) -> Result<String, E>,
) -> TestConnectionResult
where
    E: std::fmt::Display,
{
    let draft = match draft_connection(saved, input, seal) {
        Ok(draft) => draft,
        Err(error) => return TestConnectionResult::failure(error.to_string()),
    };
    let mut tunnel_guard = None;
    let mut host_key = None;
    let mut endpoint = None;
    if let Some(ssh) = draft.ssh.as_ref() {
        match tunnels
            .test_tunnel(ssh, &draft.host, draft.port, &draft.name)
            .await
        {
            Ok(tunnel) => {
                host_key = Some(tunnel.host_key.clone());
                endpoint = Some(tunnel.endpoint);
                tunnel_guard = Some(tunnel);
            }
            Err(error) => return TestConnectionResult::failure(error.to_string()),
        }
    }
    let config = match client_config(&draft, None, endpoint) {
        Ok(config) => config,
        Err(error) => return TestConnectionResult::failure(error.to_string()),
    };
    let result = test_connection(&config).await;
    drop(tunnel_guard);
    match result {
        Ok(result) => {
            TestConnectionResult::success(result.latency_ms, result.server_version, host_key)
        }
        Err(error) => TestConnectionResult::failure(error.message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AiAccess, ConnectionColor, ConnectionInput, SshAuth, SshSettings, SslMode};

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
            ssh: crate::types::SshInputUpdate::Keep,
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
            managed: None,
            created_at: "2026-01-01T00:00:00.000Z".to_owned(),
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
        let draft = draft_connection(None, &input(), |plain| seal.seal(plain)).expect("draft");
        assert_eq!(draft.id, "test");
        assert_eq!(draft.host, "db.internal");
        assert_eq!(draft.port, 5432);
        assert_eq!(draft.database, "app");
        assert_eq!(draft.user, "ann");
        assert!(!draft.production);
        assert_eq!(draft.ai_access, AiAccess::Read);
        assert_eq!(draft.created_at, "");
        assert_eq!(draft.ssh, None);
        assert_eq!(draft.managed, None);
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
                ssh: crate::types::SshInputUpdate::Set(crate::types::SshInput {
                    host: "bastion".to_owned(),
                    port: 22,
                    user: "jump".to_owned(),
                    auth: SshAuth::Password,
                    password: Some("hop".to_owned()),
                    private_key: None,
                    passphrase: None,
                    clear_password: false,
                    clear_key: false,
                }),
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
                ssh: crate::types::SshInputUpdate::Set(crate::types::SshInput {
                    host: "bastion".to_owned(),
                    port: 22,
                    user: "jump".to_owned(),
                    auth: SshAuth::Password,
                    password: None,
                    private_key: None,
                    passphrase: None,
                    clear_password: false,
                    clear_key: false,
                }),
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
                ssh: crate::types::SshInputUpdate::Remove,
                ..input()
            },
            |plain| seal.seal(plain),
        )
        .expect("draft");
        assert_eq!(draft.ssh, None);
    }
}
