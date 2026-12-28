//! Encryption for saved connection passwords (AES-256-GCM).
//!
//! The key comes from `POWVIEW_SECRET` when it is set, otherwise from `encryption.key` in the data
//! folder (created on first use). The stored form is `enc:v1:<base64 iv, 12 bytes>:<base64
//! ciphertext followed by the 16-byte tag>`.
//!
//! `POWVIEW_SECRET` is validated once at startup, by `DataSettings::from_env`, so the key functions
//! use it as given. The functions take the secret and data folder as arguments internally so tests
//! never have to touch the process environment; the public wrappers read the settings they are
//! given on each call.
//!
//! `POWVIEW_SECRET` should be a long random text, such as the output of `openssl rand -base64 32`.
//! The key is derived with one SHA-256 pass, which is fast, so anyone who has `connections.json`
//! can test guesses quickly. A short or guessable word gives them the key.

use std::path::Path;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use sha2::{Digest, Sha256};

use crate::config::DataSettings;
use crate::json_file::{create_new_file, without_byte_order_mark};

/// The prefix of every encrypted value.
pub const PREFIX: &str = "enc:v1:";
/// The key file inside the data directory.
pub(crate) const KEY_FILE: &str = "encryption.key";
/// The domain string mixed into a key derived from `POWVIEW_SECRET`.
pub(crate) const KEY_DOMAIN: &str = "powview:connection-passwords:v1";
/// Length of the AES-GCM nonce in bytes.
pub(crate) const IV_BYTES: usize = 12;
/// Length of the AES-GCM authentication tag in bytes.
pub(crate) const TAG_BYTES: usize = 16;

/// The message shown when a stored value cannot be decrypted.
pub(crate) const UNREADABLE: &str = "This saved password cannot be decrypted. If POWVIEW_SECRET changed, set it back or enter the password again.";

/// Encrypting or decrypting a saved secret failed.
#[derive(Debug)]
pub enum SecretError {
    /// The key file exists but does not hold exactly 32 decoded bytes.
    DamagedKeyFile {
        /// The full path of the damaged file.
        file: String,
    },
    /// The stored value does not start with [`PREFIX`].
    NotEncrypted,
    /// The stored value cannot be read with the active key.
    Unreadable,
    /// A part of the stored value is not standard base64.
    Encoding(base64::DecodeError),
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
            Self::DamagedKeyFile { file } => write!(
                formatter,
                "The encryption key in {file} is damaged. Restore it from a backup, or set POWVIEW_SECRET."
            ),
            Self::NotEncrypted => {
                formatter.write_str("A stored secret is not encrypted. Save it again.")
            }
            Self::Unreadable => formatter.write_str(UNREADABLE),
            Self::Encoding(error) => write!(
                formatter,
                "This saved password is not valid base64 ({error}). Save it again."
            ),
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
            Self::Encoding(error) => Some(error),
            Self::Crypto(error) => Some(error),
            Self::Random(error) => Some(error),
            Self::DamagedKeyFile { .. } | Self::NotEncrypted | Self::Unreadable => None,
        }
    }
}

/// Whether `value` is an `enc:v1:` value.
pub(crate) fn is_encrypted(value: &str) -> bool {
    value.starts_with(PREFIX)
}

/// The key derived from `POWVIEW_SECRET`: SHA-256 over the fixed domain string,
/// a single NUL byte, and the secret.
pub(crate) fn derive_key_from_secret(secret: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(KEY_DOMAIN.as_bytes());
    hasher.update([0]);
    hasher.update(secret.as_bytes());
    hasher.finalize().into()
}

/// Encrypts a password for storage with the key from `POWVIEW_SECRET` or the
/// data folder's `encryption.key`.
pub fn encrypt_secret(settings: &DataSettings, plain: &str) -> Result<String, SecretError> {
    encrypt_secret_with(plain, settings.secret(), settings.data_dir())
}

/// Decrypts a stored password with the key from `POWVIEW_SECRET` or the data
/// folder's `encryption.key`.
pub fn decrypt_secret(settings: &DataSettings, stored: &str) -> Result<String, SecretError> {
    decrypt_secret_with(stored, settings.secret(), settings.data_dir())
}

/// Encrypts with an explicit secret source and data directory.
pub(crate) fn encrypt_secret_with(
    plain: &str,
    secret: Option<&str>,
    data_dir: &Path,
) -> Result<String, SecretError> {
    let key = match secret {
        Some(secret) => derive_key_from_secret(secret),
        None => read_or_create_key(data_dir)?,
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
        STANDARD.encode(iv),
        STANDARD.encode(body)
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
    // The stored form has exactly two parts after the prefix. Base64 has no colon, so a third
    // part shows up in the body and is refused here.
    let Some((iv_text, body_text)) = stored[PREFIX.len()..].split_once(':') else {
        return Err(SecretError::Unreadable);
    };
    if body_text.contains(':') {
        return Err(SecretError::Unreadable);
    }
    let key = match secret {
        Some(secret) => derive_key_from_secret(secret),
        None => read_key(data_dir)?.ok_or(SecretError::Unreadable)?,
    };
    let iv = STANDARD.decode(iv_text).map_err(SecretError::Encoding)?;
    let body = STANDARD.decode(body_text).map_err(SecretError::Encoding)?;
    if iv.len() != IV_BYTES || body.len() < TAG_BYTES {
        return Err(SecretError::Unreadable);
    }
    let key = Key::<Aes256Gcm>::from(key);
    let cipher = Aes256Gcm::new(&key);
    let nonce = Nonce::from(<[u8; IV_BYTES]>::try_from(iv).map_err(|_| SecretError::Unreadable)?);
    let plain = cipher
        .decrypt(&nonce, body.as_slice())
        .map_err(|_| SecretError::Unreadable)?;
    String::from_utf8(plain).map_err(|_| SecretError::Unreadable)
}

/// The random key in `encryption.key`, or `None` when the file does not exist.
fn read_key(data_dir: &Path) -> Result<Option<[u8; 32]>, SecretError> {
    let file = data_dir.join(KEY_FILE);
    match std::fs::read(&file) {
        Ok(raw) => parse_key(&raw, &file).map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error(&file, error)),
    }
}

/// The random key in `encryption.key`, created with mode 0600 when the file does not exist.
///
/// A new key is written with [`create_new_file`], which never replaces a file. If another caller
/// created the file first, its key is read and used, so every value sealed with the kept key can be
/// opened again.
fn read_or_create_key(data_dir: &Path) -> Result<[u8; 32], SecretError> {
    if let Some(key) = read_key(data_dir)? {
        return Ok(key);
    }
    let file = data_dir.join(KEY_FILE);
    let mut key = [0_u8; 32];
    getrandom::fill(&mut key).map_err(SecretError::Random)?;
    let created = create_new_file(&file, STANDARD.encode(key).as_bytes())
        .map_err(|error| io_error(&file, error))?;
    if created {
        return Ok(key);
    }
    let raw = std::fs::read(&file).map_err(|error| io_error(&file, error))?;
    parse_key(&raw, &file)
}

/// Decodes the base64 text of a key file. A byte order mark at the start is skipped. The key is 32
/// bytes, and anything else is damaged.
fn parse_key(raw: &[u8], file: &Path) -> Result<[u8; 32], SecretError> {
    STANDARD
        .decode(without_byte_order_mark(raw).trim_ascii())
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| SecretError::DamagedKeyFile {
            file: file.to_string_lossy().into_owned(),
        })
}

/// An I/O error about `file`.
fn io_error(file: &Path, error: std::io::Error) -> SecretError {
    SecretError::Io {
        file: file.to_string_lossy().into_owned(),
        error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_file::BYTE_ORDER_MARK;
    use std::path::PathBuf;

    // Fixed known-answer vectors. Existing `connections.json` files hold values sealed this way,
    // so they must keep decrypting. The key is SHA-256 over the domain, a NUL byte and the secret;
    // the IV is fixed (12 bytes); the body is the AES-256-GCM ciphertext followed by the tag.
    const FIXED_SECRET: &str = "0123456789abcdef";
    const FIXED_SECRET_KEY_HEX: &str =
        "52c2d71d182f7196ed441f5cecd61af5fc9ea6ec31d0357ca2d35d1eb77e11bb";
    const FIXED_IV: &str = "AAECAwQFBgcICQoL";
    const KNOWN_VECTOR: &str =
        "enc:v1:AAECAwQFBgcICQoL:XXChCdZua6nkZYHx12kJNMSPWQNyL+HkrRK+MB+Z0ak=";
    const KNOWN_UNICODE_VECTOR: &str =
        "enc:v1:AAECAwQFBgcICQoL:QiqsHpN1JbwtrZvsxSYPJyhyp58XvCNJ974NBpfNajyJS2E5b24=";
    // The file key is bytes 0..=31, base64 encoded.
    const FIXED_FILE_KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
    const KNOWN_FILE_VECTOR: &str =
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
    fn known_vectors_decrypt_with_a_secret_key() {
        assert_eq!(
            derive_key_from_secret(FIXED_SECRET),
            <[u8; 32]>::try_from(
                (0..32)
                    .map(|index| {
                        u8::from_str_radix(&FIXED_SECRET_KEY_HEX[index * 2..index * 2 + 2], 16)
                            .expect("hex")
                    })
                    .collect::<Vec<_>>()
            )
            .expect("32 bytes")
        );
        let dir = scratch("known-secret");
        assert_eq!(
            decrypt_secret_with(KNOWN_VECTOR, Some(FIXED_SECRET), &dir).expect("decrypts"),
            "s3cret pässword"
        );
        assert_eq!(
            decrypt_secret_with(KNOWN_UNICODE_VECTOR, Some(FIXED_SECRET), &dir).expect("decrypts"),
            "line one\nline two 🙂"
        );
        cleanup(&dir);
    }

    #[test]
    fn known_vector_decrypts_with_the_file_key() {
        let dir = scratch("known-file");
        std::fs::write(dir.join(KEY_FILE), FIXED_FILE_KEY).expect("key file");
        assert_eq!(
            decrypt_secret_with(KNOWN_FILE_VECTOR, None, &dir).expect("decrypts"),
            "file key secret"
        );
        // The fixed IV is base64 for 12 bytes, the length that the wire format expects.
        assert_eq!(STANDARD.decode(FIXED_IV).expect("base64").len(), IV_BYTES);
        cleanup(&dir);
    }

    #[test]
    fn round_trip_uses_a_fresh_iv_and_never_stores_the_plain_text() {
        let dir = scratch("roundtrip");
        let first =
            encrypt_secret_with("s3cret pässword", Some(FIXED_SECRET), &dir).expect("encrypts");
        let second =
            encrypt_secret_with("s3cret pässword", Some(FIXED_SECRET), &dir).expect("encrypts");
        assert!(is_encrypted(&first));
        assert!(first.starts_with(PREFIX));
        assert!(!first.contains("s3cret"));
        assert_ne!(first, second, "a fresh IV every time");
        assert_eq!(
            decrypt_secret_with(&first, Some(FIXED_SECRET), &dir).expect("decrypts"),
            "s3cret pässword"
        );
        assert_eq!(
            decrypt_secret_with(&second, Some(FIXED_SECRET), &dir).expect("decrypts"),
            "s3cret pässword"
        );
        cleanup(&dir);
    }

    #[test]
    fn values_without_the_prefix_are_refused() {
        let dir = scratch("prefix");
        for stored in ["plain-password", "enc:v2:whatever", ""] {
            let error =
                decrypt_secret_with(stored, Some(FIXED_SECRET), &dir).expect_err("must be refused");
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
        let mut tampered = KNOWN_VECTOR.to_owned();
        let body_start = PREFIX.len() + FIXED_IV.len() + 1;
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
            let error =
                decrypt_secret_with(stored, Some(FIXED_SECRET), &dir).expect_err("must fail");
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
        assert_eq!(STANDARD.decode(key.trim()).expect("base64").len(), 32);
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
            encrypt_secret_with("kept outside", Some(FIXED_SECRET), &secret_dir).expect("encrypts");
        assert_eq!(
            decrypt_secret_with(&stored, Some(FIXED_SECRET), &secret_dir).expect("decrypts"),
            "kept outside"
        );
        let error = decrypt_secret_with(&stored, None, &file_dir).expect_err("wrong key");
        assert_eq!(error.to_string(), UNREADABLE);
        cleanup(&secret_dir);
        cleanup(&file_dir);
    }

    #[test]
    fn corrupt_base64_is_refused_with_a_clear_error() {
        let dir = scratch("corrupt-base64");
        let stored = encrypt_secret_with("kept", Some(FIXED_SECRET), &dir).expect("encrypts");
        let (iv, body) = stored[PREFIX.len()..].split_once(':').expect("two parts");
        for corrupt in [
            format!("{PREFIX}{iv}:{body}!!"),
            format!("{PREFIX}{iv}: {body}"),
            format!("{PREFIX}AAEC=AwQF:{body}"),
            format!("{PREFIX}{iv}:{}=", &body[..body.len() - 4]),
        ] {
            let error = decrypt_secret_with(&corrupt, Some(FIXED_SECRET), &dir)
                .expect_err("corrupt base64 must fail");
            assert!(
                matches!(error, SecretError::Encoding(_)),
                "{corrupt}: {error}"
            );
            assert!(
                error
                    .to_string()
                    .starts_with("This saved password is not valid base64")
            );
        }
        cleanup(&dir);
    }

    #[test]
    fn strict_base64_accepts_canonical_padded_values() {
        assert_eq!(
            STANDARD.decode("AAECAwQFBgcICQoL").expect("base64"),
            vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]
        );
        assert_eq!(STANDARD.decode("AAEC").expect("base64"), vec![0, 1, 2]);
        assert!(STANDARD.decode("AAEC AwQF").is_err(), "whitespace");
        assert!(
            STANDARD.decode("AAEC=AwQF").is_err(),
            "padding in the middle"
        );
        assert!(STANDARD.decode("AB==").is_err(), "non-zero trailing bits");
        assert!(STANDARD.decode("-_8=").is_err(), "url-safe alphabet");
    }

    #[test]
    fn first_use_by_many_callers_keeps_every_sealed_value_readable() {
        // Each round starts with no key file. Every thread seals one value while the
        // others may still be creating the key, and all the values must open with the
        // key that is finally kept.
        const THREADS: usize = 8;
        const ROUNDS: usize = 40;
        for round in 0..ROUNDS {
            let dir = scratch(&format!("race-{round}"));
            let start = std::sync::Arc::new(std::sync::Barrier::new(THREADS));
            let handles: Vec<_> = (0..THREADS)
                .map(|index| {
                    let dir = dir.clone();
                    let start = std::sync::Arc::clone(&start);
                    std::thread::spawn(move || {
                        let plain = format!("value {round}-{index}");
                        start.wait();
                        let sealed = encrypt_secret_with(&plain, None, &dir)
                            .map_err(|error| error.to_string())?;
                        Ok::<_, String>((plain, sealed))
                    })
                })
                .collect();
            let sealed: Vec<(String, String)> = handles
                .into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .expect("sealing does not panic")
                        .expect("every seal succeeds")
                })
                .collect();
            for (plain, stored) in sealed {
                assert_eq!(
                    decrypt_secret_with(&stored, None, &dir)
                        .expect("the stored value opens with the kept key"),
                    plain,
                    "round {round}"
                );
            }
            cleanup(&dir);
        }
    }

    #[test]
    fn a_key_file_that_is_not_base64_is_reported_as_damaged() {
        let dir = scratch("key-not-base64");
        std::fs::write(dir.join(KEY_FILE), "not base64 !!").expect("key file");
        let error = encrypt_secret_with("pw", None, &dir).expect_err("damaged");
        assert!(
            matches!(error, SecretError::DamagedKeyFile { .. }),
            "{error}"
        );
        cleanup(&dir);
    }

    #[test]
    fn a_key_file_of_the_wrong_length_is_reported_as_damaged() {
        let dir = scratch("key-wrong-length");
        // 33 bytes: valid base64, one byte too many for AES-256.
        std::fs::write(dir.join(KEY_FILE), STANDARD.encode([7_u8; 33])).expect("key file");
        let error = decrypt_secret_with(KNOWN_FILE_VECTOR, None, &dir).expect_err("damaged");
        assert!(
            matches!(error, SecretError::DamagedKeyFile { .. }),
            "{error}"
        );
        cleanup(&dir);
    }

    #[test]
    fn a_key_file_with_a_byte_order_mark_is_read() {
        let dir = scratch("key-bom");
        std::fs::write(
            dir.join(KEY_FILE),
            [BYTE_ORDER_MARK, FIXED_FILE_KEY.as_bytes()].concat(),
        )
        .expect("key file");
        assert_eq!(
            decrypt_secret_with(KNOWN_FILE_VECTOR, None, &dir).expect("decrypts"),
            "file key secret"
        );
        cleanup(&dir);
    }

    #[test]
    fn a_key_file_with_two_byte_order_marks_is_damaged() {
        let dir = scratch("key-two-bom");
        std::fs::write(
            dir.join(KEY_FILE),
            [BYTE_ORDER_MARK, BYTE_ORDER_MARK, FIXED_FILE_KEY.as_bytes()].concat(),
        )
        .expect("key file");
        let error = decrypt_secret_with(KNOWN_FILE_VECTOR, None, &dir).expect_err("damaged");
        assert!(
            matches!(error, SecretError::DamagedKeyFile { .. }),
            "{error}"
        );
        cleanup(&dir);
    }

    #[test]
    fn a_key_file_of_only_a_byte_order_mark_is_as_damaged_as_an_empty_one() {
        let dir = scratch("key-mark-only");
        std::fs::write(dir.join(KEY_FILE), b"").expect("key file");
        let empty = decrypt_secret_with(KNOWN_FILE_VECTOR, None, &dir).expect_err("empty");
        assert!(
            matches!(empty, SecretError::DamagedKeyFile { .. }),
            "{empty}"
        );
        std::fs::write(dir.join(KEY_FILE), BYTE_ORDER_MARK).expect("key file");
        let mark = decrypt_secret_with(KNOWN_FILE_VECTOR, None, &dir).expect_err("mark only");
        assert!(matches!(mark, SecretError::DamagedKeyFile { .. }), "{mark}");
        assert_eq!(mark.to_string(), empty.to_string());
        cleanup(&dir);
    }

    #[test]
    fn a_sealed_value_whose_content_is_not_utf8_is_unreadable() {
        let dir = scratch("not-utf8");
        let key = Key::<Aes256Gcm>::from(derive_key_from_secret(FIXED_SECRET));
        let cipher = Aes256Gcm::new(&key);
        let iv = [0_u8; IV_BYTES];
        let body = cipher
            .encrypt(&Nonce::from(iv), [0xff_u8, 0xfe].as_slice())
            .expect("encrypts");
        let stored = format!("{PREFIX}{}:{}", STANDARD.encode(iv), STANDARD.encode(body));
        let error = decrypt_secret_with(&stored, Some(FIXED_SECRET), &dir).expect_err("not UTF-8");
        assert_eq!(error.to_string(), UNREADABLE);
        cleanup(&dir);
    }
}
