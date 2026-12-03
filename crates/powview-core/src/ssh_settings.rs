//! Pure SSH tunnel helpers: no sockets, no files, no store.
//!
//! Port of `src/server/ssh-settings.ts`: the fingerprint format, the tunnel
//! cache key, merging saved settings with what a client sent, and the safe view
//! clients get. Reading environment variables is left to the caller, so every
//! function here stays deterministic and testable.

use base64::Engine;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::text::{javascript_trim, non_empty};
use crate::types::{SshAuth, SshInfo, SshInputUpdate, SshSettings};

/// What a tunnel connects with, after environment variables and files are read
/// and secrets are decrypted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSsh {
    /// Host name or address of the SSH server.
    pub host: String,
    /// Port of the SSH server.
    pub port: u16,
    /// User to sign in as.
    pub user: String,
    /// Login method.
    pub auth: SshAuth,
    /// Plain password, when `auth` is [`SshAuth::Password`].
    pub password: Option<String>,
    /// Plain private key text, when `auth` is [`SshAuth::Key`].
    pub private_key: Option<String>,
    /// Plain passphrase for [`Self::private_key`].
    pub passphrase: Option<String>,
    /// Pinned host key fingerprint.
    pub host_key: Option<String>,
}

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

/// The version of `ResolvedSsh` that identifies a tunnel: everything except
/// the pinned host key, so remembering a host key never restarts the tunnel.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TunnelSettings<'a> {
    host: &'a str,
    port: u16,
    user: &'a str,
    auth: SshAuth,
    #[serde(skip_serializing_if = "Option::is_none")]
    password: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    private_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    passphrase: Option<&'a str>,
}

/// Writing the tunnel key's JSON failed.
#[derive(Debug)]
pub struct TunnelKeyError(serde_json::Error);

impl std::fmt::Display for TunnelKeyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "could not build the tunnel key: {}", self.0)
    }
}

impl std::error::Error for TunnelKeyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

/// OpenSSH style host key fingerprint: `SHA256:` followed by the base64 digest
/// without padding.
///
/// Takes the hexadecimal digest that the SSH client computes, like
/// `formatHostKeyFingerprint` in the reference. A malformed digest is read the
/// way Node's `Buffer.from(hex, "hex")` reads it: pairs until the first
/// non-hex character, with a trailing half pair ignored.
pub fn format_host_key_fingerprint(hex_digest: &str) -> String {
    let bytes = hex_to_bytes(hex_digest);
    format!(
        "SHA256:{}",
        base64::engine::general_purpose::STANDARD_NO_PAD.encode(bytes)
    )
}

fn hex_to_bytes(value: &str) -> Vec<u8> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let mut index = 0;
    while index + 1 < bytes.len() {
        let (Some(high), Some(low)) = (hex_value(bytes[index]), hex_value(bytes[index + 1])) else {
            break;
        };
        out.push((high << 4) | low);
        index += 2;
    }
    out
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Identifies one tunnel: the SSH settings with their secrets, and the
/// database it reaches.
///
/// The pinned host key is left out on purpose: remembering it must not restart
/// the tunnel. The hash is SHA-256 over the same JSON array the reference
/// builds, so both implementations agree on the cache key.
pub fn tunnel_key(
    ssh: &ResolvedSsh,
    db_host: &str,
    db_port: u16,
) -> Result<String, TunnelKeyError> {
    let settings = TunnelSettings {
        host: &ssh.host,
        port: ssh.port,
        user: &ssh.user,
        auth: ssh.auth,
        password: ssh.password.as_deref(),
        private_key: ssh.private_key.as_deref(),
        passphrase: ssh.passphrase.as_deref(),
    };
    let encoded = serde_json::to_string(&(settings, db_host, db_port)).map_err(TunnelKeyError)?;
    let digest = Sha256::digest(encoded.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in digest {
        hex.push(HEX[usize::from(byte >> 4)] as char);
        hex.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    Ok(hex)
}

/// The SSH settings as saved, merged with what the user sent.
///
/// Rules, matching the reference:
/// - [`SshInputUpdate::Keep`]: keep the tunnel as it is
/// - [`SshInputUpdate::Remove`]: remove the tunnel
/// - an empty secret keeps the stored one when the login method is the same
/// - a new private key replaces the stored one and its passphrase
/// - the pinned host key is kept only while host and port stay the same
///
/// `seal` encrypts a new secret (`encrypt_secret` when saving, the identity
/// when testing a draft). Its error is returned unchanged through
/// [`MergeError::Seal`], so callers keep the encryption message.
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

    let host = javascript_trim(&input.host).to_owned();
    let user = javascript_trim(&input.user).to_owned();
    let same_server = prev.is_some_and(|prev| prev.host == host && prev.port == input.port);
    let same_method = prev.is_some_and(|prev| prev.auth == input.auth);
    let host_key = if same_server {
        prev.and_then(|prev| non_empty(prev.host_key.as_deref()).map(str::to_owned))
    } else {
        None
    };

    if input.auth == SshAuth::Password {
        let password = match non_empty(input.password.as_deref()) {
            Some(plain) => Some(seal(plain).map_err(MergeError::Seal)?),
            // An empty kept password counts as missing, like the reference's
            // falsiness check: a stored "" cannot satisfy the requirement.
            None if same_method && !input.clear_password => {
                prev.and_then(|prev| non_empty(prev.password.as_deref()).map(str::to_owned))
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
    let key_replaced = non_empty(input.private_key.as_deref()).is_some();
    let private_key = match non_empty(input.private_key.as_deref()) {
        Some(plain) => Some(seal(plain).map_err(MergeError::Seal)?),
        None if keep_key => {
            prev.and_then(|prev| non_empty(prev.private_key.as_deref()).map(str::to_owned))
        }
        None => None,
    };
    let Some(private_key) = private_key else {
        return Err(MergeError::KeyRequired);
    };
    let passphrase = match non_empty(input.passphrase.as_deref()) {
        Some(plain) => Some(seal(plain).map_err(MergeError::Seal)?),
        None if !key_replaced && keep_key => {
            prev.and_then(|prev| non_empty(prev.passphrase.as_deref()).map(str::to_owned))
        }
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
/// the store passes `std::env::var` and tests pass a map.
pub fn ssh_info(ssh: &SshSettings, env: impl Fn(&str) -> Option<String>) -> SshInfo {
    let env_set = |name: &str| env(name).is_some_and(|value| !value.is_empty());
    let has_password = ssh.auth == SshAuth::Password
        && match non_empty(ssh.password_env.as_deref()) {
            Some(name) => env_set(name),
            None => non_empty(ssh.password.as_deref()).is_some(),
        };
    let has_key = ssh.auth == SshAuth::Key
        && (non_empty(ssh.private_key.as_deref()).is_some()
            || non_empty(ssh.private_key_env.as_deref()).is_some_and(env_set)
            || non_empty(ssh.private_key_file.as_deref()).is_some());

    SshInfo {
        host: ssh.host.clone(),
        port: ssh.port,
        user: ssh.user.clone(),
        auth: ssh.auth,
        has_password,
        has_key,
        host_key: non_empty(ssh.host_key.as_deref()).map(str::to_owned),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{SshInput, SshSettings};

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
    fn fingerprints_match_the_reference() {
        // Oracles from the Bun implementation (see the Phase 0 spike pattern).
        assert_eq!(
            format_host_key_fingerprint(
                "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"
            ),
            "SHA256:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8"
        );
        assert_eq!(format_host_key_fingerprint("00"), "SHA256:AA");
        // Node's Buffer.from(hex) stops at the first invalid pair.
        assert_eq!(format_host_key_fingerprint("00zz11"), "SHA256:AA");
        assert_eq!(format_host_key_fingerprint("0"), "SHA256:");
    }

    #[test]
    fn tunnel_keys_match_the_reference_and_ignore_the_pinned_key() {
        let base = ResolvedSsh {
            host: "b".to_owned(),
            port: 22,
            user: "u".to_owned(),
            auth: SshAuth::Password,
            password: Some("p".to_owned()),
            private_key: None,
            passphrase: None,
            host_key: None,
        };
        // Oracles from the Bun implementation.
        assert_eq!(
            tunnel_key(&base, "db", 5432).expect("serializes"),
            "cbbb323af9b57017a3c873b48f63b3aa88890be26394ae6596b5a186bc8398e2"
        );
        let mut pinned = base.clone();
        pinned.host_key = Some("SHA256:abc".to_owned());
        assert_eq!(
            tunnel_key(&pinned, "db", 5432).expect("serializes"),
            tunnel_key(&base, "db", 5432).expect("serializes")
        );
        let key = ResolvedSsh {
            host: "bastion.example.com".to_owned(),
            port: 2222,
            user: "deploy".to_owned(),
            auth: SshAuth::Key,
            password: None,
            private_key: Some(KEY_TEXT.to_owned()),
            passphrase: Some("phr".to_owned()),
            host_key: Some("SHA256:x".to_owned()),
        };
        assert_eq!(
            tunnel_key(&key, "db.internal", 5433).expect("serializes"),
            "31b8e86dc7b94a06c92dc26bd029a27afcb831ff4093a6a829dd6b9adf78280d"
        );
        let escaped = ResolvedSsh {
            host: "h".to_owned(),
            port: 22,
            user: "u".to_owned(),
            auth: SshAuth::Password,
            password: Some("päss/word\"quote\\back".to_owned()),
            private_key: None,
            passphrase: None,
            host_key: None,
        };
        assert_eq!(
            tunnel_key(&escaped, "d", 1).expect("serializes"),
            "d2f8ab6e2a56efe1cd3062cf2a628bac1ca2b7406a0febd934b8836373cb0f74"
        );
    }

    #[test]
    fn changed_settings_change_the_tunnel_key() {
        let base = ResolvedSsh {
            host: "b".to_owned(),
            port: 22,
            user: "u".to_owned(),
            auth: SshAuth::Password,
            password: Some("p".to_owned()),
            private_key: None,
            passphrase: None,
            host_key: None,
        };
        let key = tunnel_key(&base, "db", 5432).expect("serializes");
        let variants = [
            ResolvedSsh {
                password: Some("q".to_owned()),
                ..base.clone()
            },
            ResolvedSsh {
                port: 2222,
                ..base.clone()
            },
            ResolvedSsh {
                user: "other".to_owned(),
                ..base.clone()
            },
        ];
        for variant in variants {
            assert_ne!(tunnel_key(&variant, "db", 5432).expect("serializes"), key);
        }
        assert_ne!(
            tunnel_key(&base, "other-db", 5432).expect("serializes"),
            key
        );
        assert_ne!(tunnel_key(&base, "db", 5433).expect("serializes"), key);
        assert!(!key.contains("p"));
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
    fn new_password_tunnel_is_sealed_and_trimmed() {
        let value = input(|input| {
            input.host = "  bastion  ".to_owned();
            input.user = " deploy ".to_owned();
            input.password = Some("pw".to_owned());
        });
        let merged = merge_ssh_input(None, &SshInputUpdate::Set(value), seal)
            .expect("merge")
            .expect("tunnel");
        assert_eq!(merged.host, "bastion");
        assert_eq!(merged.user, "deploy");
        assert_eq!(merged.password.as_deref(), Some("sealed:pw"));
        assert_eq!(merged.host_key, None);
    }

    #[test]
    fn validation_messages_match_the_reference() {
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
        let kept = merge_ssh_input(
            Some(&prev),
            &SshInputUpdate::Set(input(|input| input.password = Some(String::new()))),
            seal,
        )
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
    fn empty_kept_secrets_count_as_missing_like_the_reference() {
        let prev = saved(|prev| {
            prev.password = Some(String::new());
            prev.host_key = Some(String::new());
        });
        let error = merge_ssh_input(Some(&prev), &SshInputUpdate::Set(input(|_| {})), seal)
            .expect_err("empty kept password");
        assert_eq!(error.to_string(), "Enter the SSH password.");
        let info = ssh_info(&prev, |_| None);
        assert_eq!(info.host_key, None);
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
    fn key_updates_follow_the_reference_rules() {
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
        let info = ssh_info(&prev, |_| None);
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
                |_| None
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
            ssh_info(&from_env, |name| (name == "KEY_VAR")
                .then(|| "text".to_owned()))
            .has_key
        );
        assert!(!ssh_info(&from_env, |_| None).has_key);

        let file = SshSettings {
            private_key_env: None,
            private_key_file: Some("/run/keys/bastion".to_owned()),
            ..from_env.clone()
        };
        let info = ssh_info(&file, |_| None);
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
            ssh_info(&password_env, |name| (name == "SSH_PW")
                .then(|| "x".to_owned()))
            .has_password
        );
        assert!(!ssh_info(&password_env, |_| None).has_password);
    }
}
