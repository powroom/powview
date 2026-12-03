//! Encryption for saved connection passwords (AES-256-GCM).
//!
//! Port of `src/server/secret.server.ts`. The key comes from `POWVIEW_SECRET`
//! when it is set, otherwise from `encryption.key` in the data folder (created
//! on first use). The stored form is
//! `enc:v1:<base64 iv, 12 bytes>:<base64 ciphertext followed by the 16-byte tag>`.
//!
//! The reference checks `POWVIEW_SECRET` and the key file on every encryption
//! and decryption, so these functions do too. They take the secret and data
//! folder as arguments internally so tests never have to touch the process
//! environment; the public wrappers read the same environment as the reference.

use std::io::Write;
use std::path::{Path, PathBuf};

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use base64::Engine;
use sha2::{Digest, Sha256};

use crate::dirs;
use crate::json_file::create_dir_0700;
use crate::text::javascript_trim;

/// The prefix of every encrypted value.
pub const PREFIX: &str = "enc:v1:";
/// The key file inside the data directory.
pub const KEY_FILE: &str = "encryption.key";
/// The domain string mixed into a key derived from `POWVIEW_SECRET`.
pub const KEY_DOMAIN: &str = "powview:connection-passwords:v1";
/// Length of the AES-GCM nonce in bytes.
pub const IV_BYTES: usize = 12;
/// Length of the AES-GCM authentication tag in bytes.
pub const TAG_BYTES: usize = 16;
/// Minimum length of `POWVIEW_SECRET`, counted like JavaScript `String.length`.
pub const MIN_SECRET_LENGTH: usize = 16;

/// The message shown when a stored value cannot be decrypted.
pub const UNREADABLE: &str = "This saved password cannot be decrypted. If POWVIEW_SECRET changed, set it back or enter the password again.";

/// Encrypting or decrypting a saved secret failed.
#[derive(Debug)]
pub enum SecretError {
    /// `POWVIEW_SECRET` is set but shorter than [`MIN_SECRET_LENGTH`].
    ShortSecret(String),
    /// The key file exists but does not hold exactly 32 decoded bytes.
    DamagedKeyFile {
        /// The full path of the damaged file.
        file: String,
    },
    /// No key is available although encryption needs one.
    NoKey,
    /// The stored value does not start with [`PREFIX`].
    NotEncrypted,
    /// The stored value cannot be read with the active key.
    Unreadable,
    /// Reading or writing the key file failed.
    Io {
        /// The file that was being accessed.
        file: String,
        /// The underlying OS error.
        error: std::io::Error,
    },
    /// AES-GCM rejected the data.
    Crypto(aes_gcm::Error),
    /// The operating system did not provide random bytes.
    Random(getrandom::Error),
}

impl std::fmt::Display for SecretError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ShortSecret(message) => formatter.write_str(message),
            Self::DamagedKeyFile { file } => write!(
                formatter,
                "The encryption key in {file} is damaged. Restore it from a backup, or set POWVIEW_SECRET."
            ),
            Self::NoKey => formatter.write_str("No encryption key is available."),
            Self::NotEncrypted => {
                formatter.write_str("A stored secret is not encrypted. Save it again.")
            }
            Self::Unreadable => formatter.write_str(UNREADABLE),
            Self::Io { file, error } => write!(formatter, "{file}: {error}"),
            Self::Crypto(error) => write!(formatter, "could not encrypt the secret: {error}"),
            Self::Random(error) => write!(formatter, "could not generate random bytes: {error}"),
        }
    }
}

impl std::error::Error for SecretError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { error, .. } => Some(error),
            Self::Crypto(error) => Some(error),
            Self::Random(error) => Some(error),
            Self::ShortSecret(_)
            | Self::DamagedKeyFile { .. }
            | Self::NoKey
            | Self::NotEncrypted
            | Self::Unreadable => None,
        }
    }
}

/// Whether `value` is an `enc:v1:` value.
pub fn is_encrypted(value: &str) -> bool {
    value.starts_with(PREFIX)
}

/// The key derived from `POWVIEW_SECRET`: SHA-256 over the fixed domain string,
/// a single NUL byte, and the secret.
pub fn derive_key_from_secret(secret: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(KEY_DOMAIN.as_bytes());
    hasher.update([0]);
    hasher.update(secret.as_bytes());
    hasher.finalize().into()
}

/// Encrypts a password for storage with the key from `POWVIEW_SECRET` or the
/// data folder.
pub fn encrypt_secret(plain: &str) -> Result<String, SecretError> {
    encrypt_secret_with(
        plain,
        std::env::var("POWVIEW_SECRET").ok().as_deref(),
        &dirs::data_dir(),
    )
}

/// Decrypts a stored password with the key from `POWVIEW_SECRET` or the data
/// folder.
pub fn decrypt_secret(stored: &str) -> Result<String, SecretError> {
    decrypt_secret_with(
        stored,
        std::env::var("POWVIEW_SECRET").ok().as_deref(),
        &dirs::data_dir(),
    )
}

/// Encrypts with an explicit secret source and data directory.
///
/// The store uses this so the same environment snapshot is used for a whole
/// operation; the public wrapper above reads `POWVIEW_SECRET` and the data
/// directory on every call like the reference.
pub(crate) fn encrypt_secret_with(
    plain: &str,
    secret: Option<&str>,
    data_dir: &Path,
) -> Result<String, SecretError> {
    let Some(key) = active_key(secret, data_dir, true)? else {
        return Err(SecretError::NoKey);
    };
    let mut iv = [0_u8; IV_BYTES];
    getrandom::fill(&mut iv).map_err(SecretError::Random)?;
    let key = Key::<Aes256Gcm>::from(key);
    let cipher = Aes256Gcm::new(&key);
    let nonce = Nonce::from(iv);
    let body = cipher
        .encrypt(&nonce, plain.as_bytes())
        .map_err(SecretError::Crypto)?;
    Ok(format!(
        "{PREFIX}{}:{}",
        base64::engine::general_purpose::STANDARD.encode(iv),
        base64::engine::general_purpose::STANDARD.encode(body)
    ))
}

/// Decrypts with an explicit secret source and data directory.
pub(crate) fn decrypt_secret_with(
    stored: &str,
    secret: Option<&str>,
    data_dir: &Path,
) -> Result<String, SecretError> {
    if !is_encrypted(stored) {
        return Err(SecretError::NotEncrypted);
    }
    let parts: Vec<&str> = stored[PREFIX.len()..].split(':').collect();
    let Some(key) = active_key(secret, data_dir, false)? else {
        return Err(SecretError::Unreadable);
    };
    if parts.len() != 2 {
        return Err(SecretError::Unreadable);
    }
    let iv = decode_base64(parts[0]);
    let body = decode_base64(parts[1]);
    if iv.len() != IV_BYTES || body.len() < TAG_BYTES {
        return Err(SecretError::Unreadable);
    }
    let key = Key::<Aes256Gcm>::from(key);
    let cipher = Aes256Gcm::new(&key);
    let nonce = Nonce::from(<[u8; IV_BYTES]>::try_from(iv).map_err(|_| SecretError::Unreadable)?);
    match cipher.decrypt(&nonce, body.as_slice()) {
        // The reference decodes with Node's UTF-8 decoder, which replaces
        // invalid sequences instead of failing.
        Ok(plain) => Ok(String::from_utf8_lossy(&plain).into_owned()),
        Err(_) => Err(SecretError::Unreadable),
    }
}

/// The active key, or `None` when there is none and `create` is false.
fn active_key(
    secret: Option<&str>,
    data_dir: &Path,
    create: bool,
) -> Result<Option<[u8; 32]>, SecretError> {
    if let Some(secret) = secret.filter(|secret| !secret.is_empty()) {
        // JavaScript measures String.length in UTF-16 code units.
        if secret.encode_utf16().count() < MIN_SECRET_LENGTH {
            let message = format!(
                "POWVIEW_SECRET must be at least {MIN_SECRET_LENGTH} characters. Passwords cannot be encrypted until it is."
            );
            tracing::warn!("[powview] {message}");
            return Err(SecretError::ShortSecret(message));
        }
        return Ok(Some(derive_key_from_secret(secret)));
    }
    file_key(data_dir, create)
}

/// The random key in `encryption.key`, created atomically with mode 0600 when
/// asked to.
fn file_key(data_dir: &Path, create: bool) -> Result<Option<[u8; 32]>, SecretError> {
    let file = data_dir.join(KEY_FILE);
    // `readFileSync(..., "utf8")` replaces invalid sequences instead of
    // failing, so a key file with bad bytes is "damaged", not an IO error.
    match std::fs::read(&file) {
        Ok(raw) => {
            let text = String::from_utf8_lossy(&raw);
            let key = decode_base64(javascript_trim(&text));
            if key.len() != 32 {
                return Err(SecretError::DamagedKeyFile {
                    file: file.to_string_lossy().into_owned(),
                });
            }
            let key: [u8; 32] = key.try_into().map_err(|_| SecretError::DamagedKeyFile {
                file: file.to_string_lossy().into_owned(),
            })?;
            Ok(Some(key))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if !create {
                return Ok(None);
            }
            let mut key = [0_u8; 32];
            getrandom::fill(&mut key).map_err(SecretError::Random)?;
            create_dir_0700(data_dir).map_err(|error| SecretError::Io {
                file: data_dir.to_string_lossy().into_owned(),
                error,
            })?;
            write_key_file(
                &file,
                base64::engine::general_purpose::STANDARD
                    .encode(key)
                    .as_bytes(),
            )?;
            Ok(Some(key))
        }
        Err(error) => Err(SecretError::Io {
            file: file.to_string_lossy().into_owned(),
            error,
        }),
    }
}

fn write_key_file(file: &Path, contents: &[u8]) -> Result<(), SecretError> {
    let mut tmp = file.as_os_str().to_owned();
    tmp.push(format!(".{}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let io_error = |path: &Path, error: std::io::Error| SecretError::Io {
        file: path.to_string_lossy().into_owned(),
        error,
    };

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut handle = options.open(&tmp).map_err(|error| io_error(&tmp, error))?;
    handle
        .write_all(contents)
        .map_err(|error| io_error(&tmp, error))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
            .map_err(|error| io_error(&tmp, error))?;
    }
    std::fs::rename(&tmp, file).map_err(|error| io_error(file, error))
}

/// Node's `Buffer.from(value, "base64")`: base64 and base64url alphabets,
/// whitespace ignored, decoding stops at `=`, invalid characters skipped, and
/// trailing bits allowed. Anything that still cannot be decoded becomes empty,
/// which the callers report as an unreadable value.
fn decode_base64(value: &str) -> Vec<u8> {
    use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};

    let mut cleaned = String::with_capacity(value.len());
    for character in value.chars() {
        if character.is_ascii_whitespace() {
            continue;
        }
        if character == '=' {
            break;
        }
        let mapped = match character {
            '-' => '+',
            '_' => '/',
            character
                if character.is_ascii_alphanumeric() || character == '+' || character == '/' =>
            {
                character
            }
            _ => continue,
        };
        cleaned.push(mapped);
    }
    let engine = GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        GeneralPurposeConfig::new()
            .with_decode_padding_mode(DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    engine.decode(cleaned).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Generated with Bun 1.4.4 using `node:crypto`, the documented parameters
    // (SHA-256 over the domain and a NUL byte and the secret, a fixed 12-byte
    // IV) and the same AES-256-GCM construction:
    //
    //   const key = createHash("sha256")
    //     .update("powview:connection-passwords:v1").update("\0")
    //     .update("0123456789abcdef").digest()
    //   const cipher = createCipheriv("aes-256-gcm", key, iv)
    //   const body = Buffer.concat([cipher.update(plain, "utf8"), cipher.final(), cipher.getAuthTag()])
    const BUN_SECRET: &str = "0123456789abcdef";
    const BUN_SECRET_KEY_HEX: &str =
        "52c2d71d182f7196ed441f5cecd61af5fc9ea6ec31d0357ca2d35d1eb77e11bb";
    const BUN_IV: &str = "AAECAwQFBgcICQoL";
    const BUN_VECTOR: &str = "enc:v1:AAECAwQFBgcICQoL:XXChCdZua6nkZYHx12kJNMSPWQNyL+HkrRK+MB+Z0ak=";
    const BUN_UNICODE_VECTOR: &str =
        "enc:v1:AAECAwQFBgcICQoL:QiqsHpN1JbwtrZvsxSYPJyhyp58XvCNJ974NBpfNajyJS2E5b24=";
    // The file key is bytes 0..=31, base64 encoded.
    const BUN_FILE_KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
    const BUN_FILE_VECTOR: &str =
        "enc:v1:AAECAwQFBgcICQoL:IWu6fuWOp2KtMvLow4wMFnbPdcb+pnLzeXYYUwluHA==";

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("powview-secret-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    fn cleanup(dir: &Path) {
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn bun_vectors_decrypt_with_a_secret_key() {
        assert_eq!(
            derive_key_from_secret(BUN_SECRET),
            <[u8; 32]>::try_from(
                (0..32)
                    .map(|index| {
                        u8::from_str_radix(&BUN_SECRET_KEY_HEX[index * 2..index * 2 + 2], 16)
                            .expect("hex")
                    })
                    .collect::<Vec<_>>()
            )
            .expect("32 bytes")
        );
        let dir = scratch("bun-secret");
        assert_eq!(
            decrypt_secret_with(BUN_VECTOR, Some(BUN_SECRET), &dir).expect("decrypts"),
            "s3cret pässword"
        );
        assert_eq!(
            decrypt_secret_with(BUN_UNICODE_VECTOR, Some(BUN_SECRET), &dir).expect("decrypts"),
            "line one\nline two 🙂"
        );
        cleanup(&dir);
    }

    #[test]
    fn bun_vector_decrypts_with_the_file_key() {
        let dir = scratch("bun-file");
        std::fs::write(dir.join(KEY_FILE), BUN_FILE_KEY).expect("key file");
        assert_eq!(
            decrypt_secret_with(BUN_FILE_VECTOR, None, &dir).expect("decrypts"),
            "file key secret"
        );
        // The IV is base64, 12 bytes, and the wire format has exactly two parts.
        assert_eq!(BUN_IV, "AAECAwQFBgcICQoL");
        cleanup(&dir);
    }

    #[test]
    fn round_trip_uses_a_fresh_iv_and_never_stores_the_plain_text() {
        let dir = scratch("roundtrip");
        let first =
            encrypt_secret_with("s3cret pässword", Some(BUN_SECRET), &dir).expect("encrypts");
        let second =
            encrypt_secret_with("s3cret pässword", Some(BUN_SECRET), &dir).expect("encrypts");
        assert!(is_encrypted(&first));
        assert!(first.starts_with(PREFIX));
        assert!(!first.contains("s3cret"));
        assert_ne!(first, second, "a fresh IV every time");
        assert_eq!(
            decrypt_secret_with(&first, Some(BUN_SECRET), &dir).expect("decrypts"),
            "s3cret pässword"
        );
        assert_eq!(
            decrypt_secret_with(&second, Some(BUN_SECRET), &dir).expect("decrypts"),
            "s3cret pässword"
        );
        cleanup(&dir);
    }

    #[test]
    fn values_without_the_prefix_are_refused() {
        let dir = scratch("prefix");
        for stored in ["plain-password", "enc:v2:whatever", ""] {
            let error =
                decrypt_secret_with(stored, Some(BUN_SECRET), &dir).expect_err("must be refused");
            assert_eq!(
                error.to_string(),
                "A stored secret is not encrypted. Save it again."
            );
        }
        assert!(!is_encrypted("plain-password"));
        assert!(!is_encrypted("enc:v2:whatever"));
        assert!(is_encrypted("enc:v1:anything"));
        cleanup(&dir);
    }

    #[test]
    fn tampered_values_fail_with_the_unreadable_message() {
        let dir = scratch("tampered");
        let mut tampered = BUN_VECTOR.to_owned();
        let body_start = PREFIX.len() + BUN_IV.len() + 1;
        let replacement = if tampered.as_bytes()[body_start] == b'A' {
            'B'
        } else {
            'A'
        };
        tampered.replace_range(body_start..body_start + 1, &replacement.to_string());
        for stored in [
            tampered.as_str(),
            "enc:v1:bm90LWEtaXY=:Zm9v",
            "enc:v1:AAECAwQFBgcICQoL:",
            "enc:v1:AAECAwQFBgcICQoL:AAAA:BBBB",
        ] {
            let error = decrypt_secret_with(stored, Some(BUN_SECRET), &dir).expect_err("must fail");
            assert_eq!(error.to_string(), UNREADABLE);
        }
        cleanup(&dir);
    }

    #[test]
    fn key_file_is_created_once_with_mode_0600() {
        // The data directory does not exist yet, so `create_dir_0700` creates it.
        let dir = scratch("key-file").join("nested");
        let stored = encrypt_secret_with("one", None, &dir).expect("encrypts");
        let file = dir.join(KEY_FILE);
        let key = std::fs::read_to_string(&file).expect("key file");
        assert_eq!(decode_base64(javascript_trim(&key)).len(), 32);
        assert_eq!(
            decrypt_secret_with(&stored, None, &dir).expect("decrypts"),
            "one"
        );
        encrypt_secret_with("two", None, &dir).expect("encrypts");
        assert_eq!(std::fs::read_to_string(&file).expect("key file"), key);
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .expect("list")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from(KEY_FILE)]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).expect("stat").permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "key file mode");
            let dir_mode = std::fs::metadata(&dir).expect("stat").permissions().mode();
            assert_eq!(dir_mode & 0o777, 0o700, "data dir mode");
        }
        cleanup(&dir);
    }

    #[test]
    fn short_secrets_are_refused_with_the_reference_message() {
        let dir = scratch("short");
        let error = encrypt_secret_with("pw", Some("too-short"), &dir).expect_err("short");
        assert_eq!(
            error.to_string(),
            "POWVIEW_SECRET must be at least 16 characters. Passwords cannot be encrypted until it is."
        );
        // Empty behaves like unset, so it falls back to the file key.
        encrypt_secret_with("pw", Some(""), &dir).expect("file key");
        cleanup(&dir);
    }

    #[test]
    fn a_damaged_key_file_is_reported_with_its_path() {
        let dir = scratch("damaged");
        std::fs::write(dir.join(KEY_FILE), "c2hvcnQ=").expect("key file");
        let error = encrypt_secret_with("pw", None, &dir).expect_err("damaged");
        let file = dir.join(KEY_FILE).to_string_lossy().into_owned();
        assert_eq!(
            error.to_string(),
            format!(
                "The encryption key in {file} is damaged. Restore it from a backup, or set POWVIEW_SECRET."
            )
        );
        cleanup(&dir);
    }

    #[test]
    fn the_secret_key_and_the_file_key_are_different() {
        let secret_dir = scratch("secret-key");
        let file_dir = scratch("file-key");
        encrypt_secret_with("warm up", None, &file_dir).expect("file key");
        let stored =
            encrypt_secret_with("kept outside", Some(BUN_SECRET), &secret_dir).expect("encrypts");
        assert_eq!(
            decrypt_secret_with(&stored, Some(BUN_SECRET), &secret_dir).expect("decrypts"),
            "kept outside"
        );
        let error = decrypt_secret_with(&stored, None, &file_dir).expect_err("wrong key");
        assert_eq!(error.to_string(), UNREADABLE);
        cleanup(&secret_dir);
        cleanup(&file_dir);
    }

    #[test]
    fn node_style_base64_is_accepted() {
        assert_eq!(
            decode_base64("AAEC AwQF!!"),
            vec![0, 1, 2, 3, 4, 5],
            "whitespace and other characters are ignored"
        );
        assert_eq!(decode_base64("AAEC=AwQF"), vec![0, 1, 2]);
        assert_eq!(
            decode_base64("AAECAwQFBgcICQoL"),
            vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]
        );
    }
}
