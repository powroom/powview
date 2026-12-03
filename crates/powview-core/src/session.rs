//! Browser session tokens.
//!
//! Port of `issueSession` and `verifySession` in `src/server/auth.server.ts`.
//! A token is four dot-separated parts:
//!
//! ```text
//! <expiresMs>.<sessionVersion>.<nonce>.<signature>
//! ```
//!
//! * `expiresMs` is decimal ASCII (`Date.now() + maxAgeSec * 1000` as a
//!   JavaScript string);
//! * `sessionVersion` is the admin's `sessionVersion` as a decimal string;
//! * `nonce` is 16 random bytes, base64url without padding;
//! * `signature` is HMAC-SHA256 over `expiresMs.sessionVersion.nonce`, keyed
//!   with the auth file's `secret` (standard base64), encoded base64url without
//!   padding.
//!
//! The format and the HMAC were checked against Bun 1.4.4 (see the tests); a
//! token therefore stays valid across a restart and across the TypeScript and
//! Rust servers.

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use crate::auth::safe_equal;
use crate::auth_file::AuthFile;
use crate::config;

/// The browser cookie that carries a session token.
pub const SESSION_COOKIE: &str = "powview_session";

/// Environment variable that overrides the session lifetime.
pub const SESSION_DAYS_ENV: &str = "POWVIEW_SESSION_DAYS";

/// Seconds in one day; sessions use this on top of the day count.
pub const SECONDS_PER_DAY: f64 = 86_400.0;

type HmacSha256 = Hmac<Sha256>;

/// A newly issued session.
#[derive(Debug, Clone, PartialEq)]
pub struct IssuedSession {
    /// The cookie value.
    pub token: String,
    /// The cookie `Max-Age` in seconds, like the reference's `maxAgeSec`.
    pub max_age_sec: f64,
}

/// A session could not be issued.
#[derive(Debug)]
pub enum SessionError {
    /// There is no admin account yet.
    NoAdmin,
    /// The stored `secret` is not valid standard base64.
    Secret(base64::DecodeError),
    /// HMAC rejected the key length (HMAC accepts any length, so this is an
    /// internal invariant).
    Key(hmac::digest::InvalidLength),
    /// The system random source failed while generating the nonce.
    Random(getrandom::Error),
    /// `now` or the lifetime is not a finite number.
    InvalidTime,
    /// `now + maxAgeSec * 1000` is not a finite, non-negative epoch.
    ExpiryOutOfRange,
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoAdmin => formatter.write_str("No admin account yet."),
            Self::Secret(error) => write!(formatter, "auth secret is not valid base64: {error}"),
            Self::Key(error) => write!(
                formatter,
                "could not initialize the session signer: {error}"
            ),
            Self::Random(error) => write!(formatter, "could not generate a session nonce: {error}"),
            Self::InvalidTime => formatter.write_str("session time is not finite"),
            Self::ExpiryOutOfRange => formatter.write_str("session expiry is out of range"),
        }
    }
}

impl std::error::Error for SessionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Secret(error) => Some(error),
            Self::Key(error) => Some(error),
            Self::Random(error) => Some(error),
            Self::NoAdmin | Self::InvalidTime | Self::ExpiryOutOfRange => None,
        }
    }
}

/// The session lifetime from `POWVIEW_SESSION_DAYS`.
///
/// A missing, non-numeric, non-finite, zero or negative value means 30 days,
/// like `sessionDays()`. The value may be fractional; the reference passes it
/// through unchanged.
pub fn session_days_from_env() -> f64 {
    config::session_days(std::env::var(SESSION_DAYS_ENV).ok().as_deref())
}

/// The default cookie lifetime in seconds, `sessionDays() * 86400`.
pub fn default_max_age_sec() -> f64 {
    session_days_from_env() * SECONDS_PER_DAY
}

/// Issues a session for the current admin.
///
/// `now_ms` is `Date.now()` in milliseconds. The token's expiry is
/// `now_ms + max_age_sec * 1000`, formatted with the same digits JavaScript
/// prints for that number.
///
/// # Errors
/// [`SessionError::NoAdmin`] before setup, a malformed auth secret, random
/// failure, or a non-finite/overflowing time.
pub fn issue_session(
    data: &AuthFile,
    max_age_sec: f64,
    now_ms: f64,
) -> Result<IssuedSession, SessionError> {
    let admin = data.admin.as_ref().ok_or(SessionError::NoAdmin)?;
    if !max_age_sec.is_finite() || !now_ms.is_finite() {
        return Err(SessionError::InvalidTime);
    }
    let expires = now_ms + max_age_sec * 1_000.0;
    if !expires.is_finite() || expires < 0.0 {
        return Err(SessionError::ExpiryOutOfRange);
    }
    // JavaScript's String(number): integer-valued doubles print without a
    // decimal point. A fractional lifetime therefore produces a token that
    // fails verification, exactly like the reference.
    let expires = format!("{expires}");
    let version = admin.session_version.to_string();
    let mut nonce = [0_u8; 16];
    getrandom::fill(&mut nonce).map_err(SessionError::Random)?;
    let nonce = URL_SAFE_NO_PAD.encode(nonce);
    let signature = sign(&data.secret, &[&expires, &version, &nonce])?;
    Ok(IssuedSession {
        token: format!("{expires}.{version}.{nonce}.{signature}"),
        max_age_sec,
    })
}

/// Verifies a session token exactly like `verifySession`.
///
/// A missing/empty token, wrong part count, missing admin, non-digit or
/// expired timestamp, stale `sessionVersion`, bad signature or malformed secret
/// all return `false`.
pub fn verify_session(data: &AuthFile, token: Option<&str>, now_ms: f64) -> bool {
    let Some(token) = token else {
        return false;
    };
    if token.is_empty() {
        return false;
    }
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 4 {
        return false;
    }
    let Some(admin) = data.admin.as_ref() else {
        return false;
    };
    let expires = parts[0];
    if expires.is_empty() || !expires.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    if !expiry_is_future(expires, now_ms) {
        return false;
    }
    if parts[1] != admin.session_version.to_string() {
        return false;
    }
    match sign(&data.secret, &[parts[0], parts[1], parts[2]]) {
        Ok(signature) => safe_equal(parts[3], &signature),
        Err(_) => false,
    }
}

/// `Number(expires) > now`. The reference rejects `expires <= now`, so the
/// comparison is strict. An all-digit value too large for `u128` is JavaScript
/// `Infinity` and therefore future.
fn expiry_is_future(expires: &str, now_ms: f64) -> bool {
    // JavaScript comparisons are false for NaN, so an expiry is "not expired"
    // there; +Infinity is past every finite expiry; -Infinity is before all.
    if now_ms.is_nan() {
        return true;
    }
    if now_ms == f64::INFINITY {
        return false;
    }
    if now_ms < 0.0 {
        return true;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let now = now_ms as u128;
    match expires.parse::<u128>() {
        Ok(value) => value > now,
        Err(_) => true,
    }
}

/// HMAC-SHA256 over `parts.join(".")`, base64url without padding.
fn sign(secret_base64: &str, parts: &[&str]) -> Result<String, SessionError> {
    let key = STANDARD
        .decode(secret_base64)
        .map_err(SessionError::Secret)?;
    let mut mac = HmacSha256::new_from_slice(&key).map_err(SessionError::Key)?;
    mac.update(parts.join(".").as_bytes());
    Ok(URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth_file::{AdminAccount, AuthFile};

    /// `Array.from({length: 32}, (_, i) => i)` as standard base64.
    const SECRET: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

    /// Bun 1.4.4:
    /// `createHmac("sha256", Buffer.from(SECRET, "base64"))
    ///    .update("1767250000000.3.AAAAAAAAAAAAAAAAAAAAAA")
    ///    .digest("base64url")`
    const BUN_SIGNATURE: &str = "VvPBI__LuPg5x-xzrCw0p4AyGZeZ4G8b_Ou3K7yAtlw";
    const BUN_TOKEN: &str =
        "1767250000000.3.AAAAAAAAAAAAAAAAAAAAAA.VvPBI__LuPg5x-xzrCw0p4AyGZeZ4G8b_Ou3K7yAtlw";

    fn file(version: u64) -> AuthFile {
        let mut file = AuthFile::fresh().expect("random works");
        file.secret = SECRET.to_owned();
        file.admin = Some(AdminAccount {
            username: "admin".to_owned(),
            password_hash: "$argon2id$v=19$m=65536,t=2,p=1$c2FsdA$aGFzaA".to_owned(),
            session_version: version,
        });
        file
    }

    #[test]
    fn signing_matches_the_bun_oracle() {
        let signature =
            sign(SECRET, &["1767250000000", "3", "AAAAAAAAAAAAAAAAAAAAAA"]).expect("signs");
        assert_eq!(signature, BUN_SIGNATURE);
    }

    #[test]
    fn a_bun_token_verifies_and_expires() {
        let data = file(3);
        assert!(verify_session(&data, Some(BUN_TOKEN), 1_767_249_999_000.0));
        // The reference rejects expires <= now.
        assert!(!verify_session(&data, Some(BUN_TOKEN), 1_767_250_000_000.0));
        assert!(!verify_session(&data, Some(BUN_TOKEN), 1_767_250_000_001.0));
    }

    #[test]
    fn tampered_malformed_and_wrong_version_tokens_fail() {
        let data = file(3);
        assert!(!verify_session(&data, None, 1_767_249_999_000.0));
        assert!(!verify_session(&data, Some(""), 1_767_249_999_000.0));

        let mut flipped = BUN_TOKEN.to_owned();
        flipped.pop();
        flipped.push('A');
        assert!(!verify_session(&data, Some(&flipped), 1_767_249_999_000.0));
        assert!(!verify_session(
            &data,
            Some(&format!("{BUN_TOKEN}x")),
            1_767_249_999_000.0
        ));
        assert!(!verify_session(
            &data,
            Some("1767250000000.3.AAAAAAAAAAAAAAAAAAAAAA"),
            1_767_249_999_000.0
        ));
        assert!(!verify_session(
            &data,
            Some("1767250000000.3.AAAAAAAAAAAAAAAAAAAAAA.signature.extra"),
            1_767_249_999_000.0
        ));

        let no_admin = AuthFile {
            secret: SECRET.to_owned(),
            ..AuthFile::fresh().expect("random works")
        };
        assert!(!verify_session(
            &no_admin,
            Some(BUN_TOKEN),
            1_767_249_999_000.0
        ));
        assert!(!verify_session(
            &file(2),
            Some(BUN_TOKEN),
            1_767_249_999_000.0
        ));

        let plus = sign(SECRET, &["+1767250000000", "3", "AAAAAAAAAAAAAAAAAAAAAA"]).expect("signs");
        let token = format!("+1767250000000.3.AAAAAAAAAAAAAAAAAAAAAA.{plus}");
        assert!(!verify_session(&data, Some(&token), 1_767_249_999_000.0));
        let spaced =
            sign(SECRET, &[" 1767250000000", "3", "AAAAAAAAAAAAAAAAAAAAAA"]).expect("signs");
        let token = format!(" 1767250000000.3.AAAAAAAAAAAAAAAAAAAAAA.{spaced}");
        assert!(!verify_session(&data, Some(&token), 1_767_249_999_000.0));
    }

    #[test]
    fn leading_zero_expiries_are_numbers_like_the_reference() {
        let data = file(3);
        let expires = "0001767250000000";
        let signature = sign(SECRET, &[expires, "3", "AAAAAAAAAAAAAAAAAAAAAA"]).expect("signs");
        let token = format!("{expires}.3.AAAAAAAAAAAAAAAAAAAAAA.{signature}");
        assert!(verify_session(&data, Some(&token), 1_767_249_999_000.0));
    }

    #[test]
    fn issuing_round_trips_with_the_documented_shape() {
        let data = file(1);
        let issued =
            issue_session(&data, 30.0 * SECONDS_PER_DAY, 1_767_250_000_000.0).expect("issues");
        assert_eq!(issued.max_age_sec, 30.0 * SECONDS_PER_DAY);
        let parts: Vec<&str> = issued.token.split('.').collect();
        assert_eq!(parts.len(), 4, "{}", issued.token);
        assert_eq!(parts[0], "1769842000000");
        assert_eq!(parts[1], "1");
        assert_eq!(parts[2].len(), 22);
        assert_eq!(parts[3].len(), 43);
        assert!(
            parts[2]
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'),
            "{}",
            parts[2]
        );
        assert!(verify_session(
            &data,
            Some(&issued.token),
            1_767_250_000_000.0
        ));
        assert!(!verify_session(
            &data,
            Some(&issued.token),
            1_769_842_000_000.0
        ));

        let mut no_admin = AuthFile::fresh().expect("random works");
        no_admin.admin = None;
        let error = issue_session(&no_admin, 30.0 * SECONDS_PER_DAY, 0.0).expect_err("no admin");
        assert!(matches!(error, SessionError::NoAdmin));
        assert_eq!(error.to_string(), "No admin account yet.");
    }

    #[test]
    fn session_days_env_is_read_like_the_reference() {
        struct Restore(Option<String>);
        impl Drop for Restore {
            fn drop(&mut self) {
                // SAFETY: this is the only test in this binary that touches
                // POWVIEW_SESSION_DAYS.
                unsafe {
                    match &self.0 {
                        Some(value) => std::env::set_var(SESSION_DAYS_ENV, value),
                        None => std::env::remove_var(SESSION_DAYS_ENV),
                    }
                }
            }
        }
        let _restore = Restore(std::env::var(SESSION_DAYS_ENV).ok());
        // SAFETY: see `Restore`.
        unsafe {
            std::env::remove_var(SESSION_DAYS_ENV);
            assert_eq!(default_max_age_sec(), 30.0 * SECONDS_PER_DAY);
            std::env::set_var(SESSION_DAYS_ENV, "7");
            assert_eq!(session_days_from_env(), 7.0);
            assert_eq!(default_max_age_sec(), 7.0 * SECONDS_PER_DAY);
            std::env::set_var(SESSION_DAYS_ENV, "nope");
            assert_eq!(session_days_from_env(), 30.0);
        }
    }
}
