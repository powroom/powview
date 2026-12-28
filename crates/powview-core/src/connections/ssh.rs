//! The SSH settings of a connection: what an update changes and what a client may see.

use crate::config::{self, SettingError};
use crate::connections::types::{SshAuth, SshInfo, SshInputUpdate, SshSettings};

/// Merging SSH settings failed.
#[derive(Debug)]
pub enum MergeError<E> {
    /// A password login was requested without a stored or new password.
    PasswordRequired,
    /// A key login was requested without a stored or new private key.
    KeyRequired,
    /// Encrypting a new secret failed.
    Seal(E),
}

impl<E: std::fmt::Display> std::fmt::Display for MergeError<E> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PasswordRequired => formatter.write_str("Enter the SSH password."),
            Self::KeyRequired => {
                formatter.write_str("Paste a private key, or load it from a file.")
            }
            Self::Seal(error) => error.fmt(formatter),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for MergeError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::PasswordRequired | Self::KeyRequired => None,
            Self::Seal(error) => Some(error),
        }
    }
}

/// The SSH settings as saved, merged with what the user sent.
///
/// Rules:
/// - [`SshInputUpdate::Keep`]: keep the tunnel as it is
/// - [`SshInputUpdate::Remove`]: remove the tunnel
/// - an absent secret keeps the stored one when the login method is the same (an empty
///   secret is read as absent, see [`crate::json_fields::empty_text_as_none`])
/// - a new private key replaces the stored one and its passphrase
/// - the pinned host key is kept only while host and port stay the same
///
/// `seal` encrypts a new secret (`encrypt_secret` in the server, a fake in tests). Its error is
/// returned unchanged through [`MergeError::Seal`], so callers keep the encryption message.
pub fn merge_ssh_input<E>(
    prev: Option<&SshSettings>,
    input: &SshInputUpdate,
    seal: impl Fn(&str) -> Result<String, E>,
) -> Result<Option<SshSettings>, MergeError<E>> {
    let input = match input {
        SshInputUpdate::Keep => return Ok(prev.cloned()),
        SshInputUpdate::Remove => return Ok(None),
        SshInputUpdate::Set(input) => input,
    };

    let host = input.host.clone();
    let user = input.user.clone();
    let same_server = prev.is_some_and(|prev| prev.host == host && prev.port == input.port);
    let same_method = prev.is_some_and(|prev| prev.auth == input.auth);
    let host_key = if same_server {
        prev.and_then(|prev| {
            prev.host_key
                .as_deref()
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        })
    } else {
        None
    };

    if input.auth == SshAuth::Password {
        let password = match input.password.as_deref() {
            Some(plain) => Some(seal(plain).map_err(MergeError::Seal)?),
            None if same_method && !input.clear_password => {
                prev.and_then(|prev| prev.password.clone())
            }
            None => None,
        };
        let Some(password) = password else {
            return Err(MergeError::PasswordRequired);
        };
        return Ok(Some(SshSettings {
            host,
            port: input.port,
            user,
            auth: input.auth,
            password: Some(password),
            private_key: None,
            passphrase: None,
            host_key,
            password_env: None,
            private_key_env: None,
            private_key_file: None,
            passphrase_env: None,
        }));
    }

    let keep_key = same_method && !input.clear_key;
    let key_replaced = input.private_key.is_some();
    let private_key = match input.private_key.as_deref() {
        Some(plain) => Some(seal(plain).map_err(MergeError::Seal)?),
        None if keep_key => prev.and_then(|prev| prev.private_key.clone()),
        None => None,
    };
    let Some(private_key) = private_key else {
        return Err(MergeError::KeyRequired);
    };
    let passphrase = match input.passphrase.as_deref() {
        Some(plain) => Some(seal(plain).map_err(MergeError::Seal)?),
        None if !key_replaced && keep_key => prev.and_then(|prev| prev.passphrase.clone()),
        None => None,
    };

    Ok(Some(SshSettings {
        host,
        port: input.port,
        user,
        auth: input.auth,
        password: None,
        private_key: Some(private_key),
        passphrase,
        host_key,
        password_env: None,
        private_key_env: None,
        private_key_file: None,
        passphrase_env: None,
    }))
}

/// The safe view for clients: whether secrets exist, never their values or the
/// names of environment variables and files.
///
/// `env` supplies environment variables so this function stays free of I/O;
/// the store passes `config::env_value` and tests pass a map. A variable that
/// is set but not Unicode counts as set, as in [`config::env_is_set`].
pub(crate) fn ssh_info(
    ssh: &SshSettings,
    env: impl Fn(&str) -> Result<Option<String>, SettingError>,
) -> SshInfo {
    let env_set = |name: &str| config::env_is_set(&env(name));
    let has_password = ssh.auth == SshAuth::Password
        && match ssh.password_env.as_deref() {
            Some(name) => env_set(name),
            None => ssh.password.is_some(),
        };
    let has_key = ssh.auth == SshAuth::Key
        && (ssh.private_key.is_some()
            || ssh.private_key_env.as_deref().is_some_and(env_set)
            || ssh.private_key_file.is_some());

    SshInfo {
        host: ssh.host.clone(),
        port: ssh.port,
        user: ssh.user.clone(),
        auth: ssh.auth,
        has_password,
        has_key,
        host_key: ssh
            .host_key
            .as_deref()
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connections::types::{SshInput, SshSettings};

    const KEY_TEXT: &str =
        "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----\n";

    fn input(overrides: impl FnOnce(&mut SshInput)) -> SshInput {
        let mut value = SshInput {
            host: "bastion.example.com".to_owned(),
            port: 22,
            user: "deploy".to_owned(),
            auth: SshAuth::Password,
            password: None,
            private_key: None,
            passphrase: None,
            clear_password: false,
            clear_key: false,
        };
        overrides(&mut value);
        value
    }

    fn saved(overrides: impl FnOnce(&mut SshSettings)) -> SshSettings {
        let mut value = SshSettings {
            host: "bastion.example.com".to_owned(),
            port: 22,
            user: "deploy".to_owned(),
            auth: SshAuth::Password,
            password: Some("sealed:old".to_owned()),
            private_key: None,
            passphrase: None,
            host_key: None,
            password_env: None,
            private_key_env: None,
            private_key_file: None,
            passphrase_env: None,
        };
        overrides(&mut value);
        value
    }

    fn seal(plain: &str) -> Result<String, std::convert::Infallible> {
        Ok(format!("sealed:{plain}"))
    }

    #[test]
    fn keep_and_remove_tunnels() {
        let prev = saved(|_| {});
        assert_eq!(
            merge_ssh_input(Some(&prev), &SshInputUpdate::Keep, seal).expect("keep"),
            Some(prev.clone())
        );
        assert_eq!(
            merge_ssh_input::<std::convert::Infallible>(None, &SshInputUpdate::Keep, seal)
                .expect("keep"),
            None
        );
        assert_eq!(
            merge_ssh_input(Some(&prev), &SshInputUpdate::Remove, seal).expect("remove"),
            None
        );
    }

    #[test]
    fn new_password_tunnel_is_sealed_and_keeps_the_text_as_given() {
        let value = input(|input| {
            input.host = "bastion".to_owned();
            input.user = " deploy ".to_owned();
            input.password = Some("pw".to_owned());
        });
        let merged = merge_ssh_input(None, &SshInputUpdate::Set(value), seal)
            .expect("merge")
            .expect("tunnel");
        assert_eq!(merged.host, "bastion");
        assert_eq!(merged.user, " deploy ");
        assert_eq!(merged.password.as_deref(), Some("sealed:pw"));
        assert_eq!(merged.host_key, None);
    }

    #[test]
    fn missing_secrets_have_validation_messages() {
        let error = merge_ssh_input(None, &SshInputUpdate::Set(input(|_| {})), seal)
            .expect_err("password required");
        assert_eq!(error.to_string(), "Enter the SSH password.");

        let error = merge_ssh_input::<std::convert::Infallible>(
            None,
            &SshInputUpdate::Set(input(|input| {
                input.auth = SshAuth::Key;
            })),
            seal,
        )
        .expect_err("key required");
        assert_eq!(
            error.to_string(),
            "Paste a private key, or load it from a file."
        );
    }

    #[test]
    fn a_new_key_tunnel_stores_key_and_passphrase() {
        let value = input(|input| {
            input.auth = SshAuth::Key;
            input.private_key = Some(KEY_TEXT.to_owned());
            input.passphrase = Some("phr".to_owned());
        });
        let merged = merge_ssh_input(None, &SshInputUpdate::Set(value), seal)
            .expect("merge")
            .expect("tunnel");
        assert_eq!(
            merged.private_key.as_deref(),
            Some(&format!("sealed:{KEY_TEXT}")[..])
        );
        assert_eq!(merged.passphrase.as_deref(), Some("sealed:phr"));
        assert_eq!(merged.password, None);
    }

    #[test]
    fn updating_keeps_stored_secrets() {
        let prev = saved(|_| {});
        // An empty password is read as absent (see `empty_text_as_none`), so it keeps the stored one.
        let empty: SshInput = serde_json::from_value(serde_json::json!({
            "host": "bastion.example.com", "port": 22, "user": "deploy",
            "auth": "password", "password": ""
        }))
        .expect("input");
        let kept = merge_ssh_input(Some(&prev), &SshInputUpdate::Set(empty), seal)
            .expect("merge")
            .expect("tunnel");
        assert_eq!(kept.password.as_deref(), Some("sealed:old"));

        let error = merge_ssh_input(
            Some(&prev),
            &SshInputUpdate::Set(input(|input| input.clear_password = true)),
            seal,
        )
        .expect_err("cleared password");
        assert_eq!(error.to_string(), "Enter the SSH password.");

        let replaced = merge_ssh_input(
            Some(&prev),
            &SshInputUpdate::Set(input(|input| input.password = Some("fresh".to_owned()))),
            seal,
        )
        .expect("merge")
        .expect("tunnel");
        assert_eq!(replaced.password.as_deref(), Some("sealed:fresh"));
    }

    #[test]
    fn empty_stored_secrets_count_as_missing() {
        // A stored empty password is read as no password, so it cannot satisfy the requirement.
        let prev: SshSettings = serde_json::from_value(serde_json::json!({
            "host": "bastion.example.com", "port": 22, "user": "deploy",
            "auth": "password", "password": "", "hostKey": ""
        }))
        .expect("stored settings");
        assert_eq!(prev.password, None);
        let error = merge_ssh_input(Some(&prev), &SshInputUpdate::Set(input(|_| {})), seal)
            .expect_err("empty kept password");
        assert_eq!(error.to_string(), "Enter the SSH password.");
        let info = ssh_info(&prev, |_| Ok(None));
        assert_eq!(info.host_key, None);
        assert!(!info.has_password);
    }

    #[test]
    fn a_secret_of_spaces_is_kept_as_a_secret() {
        let prev = saved(|prev| prev.password = Some(" ".to_owned()));
        let kept = merge_ssh_input(Some(&prev), &SshInputUpdate::Set(input(|_| {})), seal)
            .expect("merge")
            .expect("tunnel");
        assert_eq!(kept.password.as_deref(), Some(" "));
        assert!(ssh_info(&prev, |_| Ok(None)).has_password);
    }

    #[test]
    fn changing_login_method_requires_the_new_secret() {
        let prev = saved(|prev| {
            prev.auth = SshAuth::Key;
            prev.password = None;
            prev.private_key = Some("sealed:key".to_owned());
        });
        let error = merge_ssh_input(
            Some(&prev),
            &SshInputUpdate::Set(input(|input| input.auth = SshAuth::Password)),
            seal,
        )
        .expect_err("password required");
        assert_eq!(error.to_string(), "Enter the SSH password.");
    }

    #[test]
    fn key_updates_keep_or_replace_key_and_passphrase() {
        let prev = saved(|prev| {
            prev.auth = SshAuth::Key;
            prev.password = None;
            prev.private_key = Some("sealed:key".to_owned());
            prev.passphrase = Some("sealed:phr".to_owned());
        });

        let kept = merge_ssh_input(
            Some(&prev),
            &SshInputUpdate::Set(input(|input| input.auth = SshAuth::Key)),
            seal,
        )
        .expect("merge")
        .expect("tunnel");
        assert_eq!(kept.private_key.as_deref(), Some("sealed:key"));
        assert_eq!(kept.passphrase.as_deref(), Some("sealed:phr"));

        let replaced = merge_ssh_input(
            Some(&prev),
            &SshInputUpdate::Set(input(|input| {
                input.auth = SshAuth::Key;
                input.private_key = Some(KEY_TEXT.to_owned());
            })),
            seal,
        )
        .expect("merge")
        .expect("tunnel");
        assert_eq!(
            replaced.private_key.as_deref(),
            Some(&format!("sealed:{KEY_TEXT}")[..])
        );
        assert_eq!(replaced.passphrase, None);

        let passphrase = merge_ssh_input(
            Some(&prev),
            &SshInputUpdate::Set(input(|input| {
                input.auth = SshAuth::Key;
                input.passphrase = Some("newphr".to_owned());
            })),
            seal,
        )
        .expect("merge")
        .expect("tunnel");
        assert_eq!(passphrase.private_key.as_deref(), Some("sealed:key"));
        assert_eq!(passphrase.passphrase.as_deref(), Some("sealed:newphr"));

        let error = merge_ssh_input(
            Some(&prev),
            &SshInputUpdate::Set(input(|input| {
                input.auth = SshAuth::Key;
                input.clear_key = true;
            })),
            seal,
        )
        .expect_err("cleared key");
        assert_eq!(
            error.to_string(),
            "Paste a private key, or load it from a file."
        );
    }

    #[test]
    fn pinned_host_key_survives_only_the_same_server() {
        let prev = saved(|prev| prev.host_key = Some("SHA256:pinned".to_owned()));
        let kept = merge_ssh_input(
            Some(&prev),
            &SshInputUpdate::Set(input(|input| input.password = Some("x".to_owned()))),
            seal,
        )
        .expect("merge")
        .expect("tunnel");
        assert_eq!(kept.host_key.as_deref(), Some("SHA256:pinned"));

        for changed in [
            input(|input| {
                input.host = "other.example.com".to_owned();
                input.password = Some("x".to_owned());
            }),
            input(|input| {
                input.port = 2222;
                input.password = Some("x".to_owned());
            }),
        ] {
            let merged = merge_ssh_input(Some(&prev), &SshInputUpdate::Set(changed), seal)
                .expect("merge")
                .expect("tunnel");
            assert_eq!(merged.host_key, None);
        }
    }

    #[test]
    fn seal_errors_are_returned_unchanged() {
        let error = merge_ssh_input(
            None,
            &SshInputUpdate::Set(input(|input| input.password = Some("pw".to_owned()))),
            |_| Err("encryption failed".to_owned()),
        )
        .expect_err("seal fails");
        assert_eq!(error.to_string(), "encryption failed");
    }

    #[test]
    fn ssh_info_reports_secrets_without_exposing_them() {
        let prev = saved(|prev| prev.host_key = Some("SHA256:abc".to_owned()));
        let info = ssh_info(&prev, |_| Ok(None));
        assert_eq!(
            info,
            SshInfo {
                host: "bastion.example.com".to_owned(),
                port: 22,
                user: "deploy".to_owned(),
                auth: SshAuth::Password,
                has_password: true,
                has_key: false,
                host_key: Some("SHA256:abc".to_owned()),
            }
        );
        let text = serde_json::to_string(&info).expect("serializes");
        assert!(!text.contains("sealed"));

        assert!(
            ssh_info(
                &SshSettings {
                    host: "h".to_owned(),
                    port: 22,
                    user: "u".to_owned(),
                    auth: SshAuth::Key,
                    password: None,
                    private_key: Some("x".to_owned()),
                    passphrase: None,
                    host_key: None,
                    password_env: None,
                    private_key_env: None,
                    private_key_file: None,
                    passphrase_env: None,
                },
                |_| Ok(None)
            )
            .has_key
        );

        let from_env = SshSettings {
            host: "h".to_owned(),
            port: 22,
            user: "u".to_owned(),
            auth: SshAuth::Key,
            password: None,
            private_key: None,
            passphrase: None,
            host_key: None,
            password_env: None,
            private_key_env: Some("KEY_VAR".to_owned()),
            private_key_file: None,
            passphrase_env: None,
        };
        assert!(
            ssh_info(&from_env, |name| Ok(
                (name == "KEY_VAR").then(|| "text".to_owned())
            ))
            .has_key
        );
        assert!(!ssh_info(&from_env, |_| Ok(None)).has_key);

        let file = SshSettings {
            private_key_env: None,
            private_key_file: Some("/run/keys/bastion".to_owned()),
            ..from_env.clone()
        };
        let info = ssh_info(&file, |_| Ok(None));
        assert!(info.has_key);
        assert!(
            !serde_json::to_string(&info)
                .expect("serializes")
                .contains("/run/keys")
        );

        let password_env = SshSettings {
            host: "h".to_owned(),
            port: 22,
            user: "u".to_owned(),
            auth: SshAuth::Password,
            password: None,
            private_key: None,
            passphrase: None,
            host_key: None,
            password_env: Some("SSH_PW".to_owned()),
            private_key_env: None,
            private_key_file: None,
            passphrase_env: None,
        };
        assert!(
            ssh_info(&password_env, |name| Ok(
                (name == "SSH_PW").then(|| "x".to_owned())
            ))
            .has_password
        );
        assert!(!ssh_info(&password_env, |_| Ok(None)).has_password);
    }
}
