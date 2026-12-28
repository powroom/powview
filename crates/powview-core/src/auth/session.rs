//! Browser session tokens.
//!
//! A token is four dot-separated parts:
//!
//! ```text
//! <expiresMs>.<sessionVersion>.<nonce>.<signature>
//! ```
//!
//! * `expiresMs` is a decimal `i64` in ASCII: milliseconds since the Unix epoch, equal to
//!   the issue time plus `lifetime_days` whole days;
//! * `sessionVersion` is the admin's `sessionVersion` as a decimal string;
//! * `nonce` is 16 random bytes, base64url without padding;
//! * `signature` is HMAC-SHA256 over `expiresMs.sessionVersion.nonce`, keyed
//!   with the auth file's `secret` (standard base64), encoded base64url without padding.
//!
//! The tests pin the format and the HMAC with a fixed known-answer token: issued tokens depend on
//! them, and a token stays valid across a restart.

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use crate::auth::file::{AdminAccount, AuthFile};

/// The browser cookie that carries a session token.
pub const SESSION_COOKIE: &str = "powview_session";

type HmacSha256 = Hmac<Sha256>;

/// Milliseconds in a day.
const DAY_MS: i64 = 86_400_000;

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
        }
    }
}

impl std::error::Error for SessionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Secret(error) => Some(error),
            Self::Key(error) => Some(error),
            Self::Random(error) => Some(error),
            Self::NoAdmin => None,
        }
    }
}

/// Issues a session for the current admin and returns the cookie value.
///
/// The token's expiry is `now` plus `lifetime_days` whole days, written as a decimal number of
/// milliseconds since the Unix epoch.
///
/// # Errors
/// [`SessionError::NoAdmin`] before setup, a malformed auth secret, or a random failure.
pub fn issue_session(
    data: &AuthFile,
    lifetime_days: u32,
    now: DateTime<Utc>,
) -> Result<String, SessionError> {
    let admin = data.admin.as_ref().ok_or(SessionError::NoAdmin)?;
    let expires = expiry_ms(now, lifetime_days).to_string();
    let version = admin.session_version.to_string();
    let mut nonce = [0_u8; 16];
    getrandom::fill(&mut nonce).map_err(SessionError::Random)?;
    let nonce = URL_SAFE_NO_PAD.encode(nonce);
    let signature = sign(&data.secret, &[&expires, &version, &nonce])?;
    Ok(format!("{expires}.{version}.{nonce}.{signature}"))
}

/// Verifies a session token and returns the admin it belongs to.
///
/// A missing/empty token, wrong part count, missing admin, non-digit or
/// expired timestamp, stale `sessionVersion`, bad signature or malformed secret
/// all return `None`.
pub fn verify_session<'a>(
    data: &'a AuthFile,
    token: Option<&str>,
    now: DateTime<Utc>,
) -> Option<&'a AdminAccount> {
    let token = token.filter(|token| !token.is_empty())?;
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 4 {
        return None;
    }
    let admin = data.admin.as_ref()?;
    let expires = parts[0];
    if expires.is_empty() || !expires.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if !expiry_is_future(expires, now) {
        return None;
    }
    if parts[1] != admin.session_version.to_string() {
        return None;
    }
    signature_matches(&data.secret, &[parts[0], parts[1], parts[2]], parts[3]).then_some(admin)
}

/// `now` plus `lifetime_days` whole days, in milliseconds since the Unix epoch.
///
/// `u32::MAX` days is about 3.7 * 10^17 ms. The dates that chrono holds lie within about 8.3 * 10^15
/// ms of the epoch, so the sum cannot overflow `i64`.
fn expiry_ms(now: DateTime<Utc>, lifetime_days: u32) -> i64 {
    now.timestamp_millis() + i64::from(lifetime_days) * DAY_MS
}

/// Whether the expiry part is later than `now`. The caller has already
/// checked that every byte is an ASCII digit; a value too large for `i64`
/// does not parse and counts as not in the future.
fn expiry_is_future(expires: &str, now: DateTime<Utc>) -> bool {
    expires
        .parse::<i64>()
        .is_ok_and(|expires| expires > now.timestamp_millis())
}

/// HMAC-SHA256 over `parts.join(".")`, base64url without padding.
fn sign(secret_base64: &str, parts: &[&str]) -> Result<String, SessionError> {
    Ok(URL_SAFE_NO_PAD.encode(signer(secret_base64, parts)?.finalize().into_bytes()))
}

/// Whether `signature` (base64url without padding) is the HMAC-SHA256 of `parts`. The MAC is
/// compared in constant time by `verify_slice`. A signature that is not canonical base64url, or a
/// malformed secret, does not match.
fn signature_matches(secret_base64: &str, parts: &[&str], signature: &str) -> bool {
    let Ok(signature) = URL_SAFE_NO_PAD.decode(signature) else {
        return false;
    };
    match signer(secret_base64, parts) {
        Ok(mac) => mac.verify_slice(&signature).is_ok(),
        Err(_) => false,
    }
}

/// The HMAC-SHA256 state keyed with the secret, over `parts.join(".")`.
fn signer(secret_base64: &str, parts: &[&str]) -> Result<HmacSha256, SessionError> {
    let key = STANDARD
        .decode(secret_base64)
        .map_err(SessionError::Secret)?;
    let mut mac = HmacSha256::new_from_slice(&key).map_err(SessionError::Key)?;
    mac.update(parts.join(".").as_bytes());
    Ok(mac)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bytes 0 to 31 as standard base64.
    const SECRET: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

    /// Fixed known-answer HMAC-SHA256 of `1767250000000.3.AAAAAAAAAAAAAAAAAAAAAA`
    /// keyed with [`SECRET`], base64url without padding. Issued tokens depend on it.
    const KNOWN_SIGNATURE: &str = "VvPBI__LuPg5x-xzrCw0p4AyGZeZ4G8b_Ou3K7yAtlw";
    const KNOWN_TOKEN: &str =
        "1767250000000.3.AAAAAAAAAAAAAAAAAAAAAA.VvPBI__LuPg5x-xzrCw0p4AyGZeZ4G8b_Ou3K7yAtlw";

    /// A time from milliseconds since the epoch. Panics when the time is out of range.
    const fn at(millis: i64) -> DateTime<Utc> {
        match DateTime::<Utc>::from_timestamp_millis(millis) {
            Some(time) => time,
            None => panic!("the test time is in range"),
        }
    }

    /// Whether the token verifies at `now`.
    fn verifies(data: &AuthFile, token: Option<&str>, now: DateTime<Utc>) -> bool {
        verify_session(data, token, now).is_some()
    }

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
    fn signing_matches_a_known_signature() {
        let signature =
            sign(SECRET, &["1767250000000", "3", "AAAAAAAAAAAAAAAAAAAAAA"]).expect("signs");
        assert_eq!(signature, KNOWN_SIGNATURE);
    }

    #[test]
    fn a_known_token_verifies_and_expires() {
        let data = file(3);
        assert!(verifies(&data, Some(KNOWN_TOKEN), at(1_767_249_999_000)));
        // A token is rejected when expires <= now.
        assert!(!verifies(&data, Some(KNOWN_TOKEN), at(1_767_250_000_000)));
        assert!(!verifies(&data, Some(KNOWN_TOKEN), at(1_767_250_000_001)));
    }

    #[test]
    fn a_signature_with_set_unused_bits_is_refused() {
        // The last character of the 43-character signature holds two bits that no byte uses. `w`
        // leaves them clear, and `x` sets one of them, so the text is not the canonical encoding
        // of the signature and does not match.
        assert!(KNOWN_TOKEN.ends_with('w'));
        let altered = format!("{}x", &KNOWN_TOKEN[..KNOWN_TOKEN.len() - 1]);
        assert!(!verifies(&file(3), Some(&altered), at(1_767_249_999_000)));
    }

    #[test]
    fn tampered_malformed_and_wrong_version_tokens_fail() {
        let data = file(3);
        assert!(!verifies(&data, None, at(1_767_249_999_000)));
        assert!(!verifies(&data, Some(""), at(1_767_249_999_000)));

        let mut flipped = KNOWN_TOKEN.to_owned();
        flipped.pop();
        flipped.push('A');
        assert!(!verifies(&data, Some(&flipped), at(1_767_249_999_000)));
        assert!(!verifies(
            &data,
            Some(&format!("{KNOWN_TOKEN}x")),
            at(1_767_249_999_000)
        ));
        assert!(!verifies(
            &data,
            Some("1767250000000.3.AAAAAAAAAAAAAAAAAAAAAA"),
            at(1_767_249_999_000)
        ));
        assert!(!verifies(
            &data,
            Some("1767250000000.3.AAAAAAAAAAAAAAAAAAAAAA.signature.extra"),
            at(1_767_249_999_000)
        ));

        let no_admin = AuthFile {
            secret: SECRET.to_owned(),
            ..AuthFile::fresh().expect("random works")
        };
        assert!(!verifies(
            &no_admin,
            Some(KNOWN_TOKEN),
            at(1_767_249_999_000)
        ));
        assert!(!verifies(
            &file(2),
            Some(KNOWN_TOKEN),
            at(1_767_249_999_000)
        ));

        let plus = sign(SECRET, &["+1767250000000", "3", "AAAAAAAAAAAAAAAAAAAAAA"]).expect("signs");
        let token = format!("+1767250000000.3.AAAAAAAAAAAAAAAAAAAAAA.{plus}");
        assert!(!verifies(&data, Some(&token), at(1_767_249_999_000)));
        let spaced =
            sign(SECRET, &[" 1767250000000", "3", "AAAAAAAAAAAAAAAAAAAAAA"]).expect("signs");
        let token = format!(" 1767250000000.3.AAAAAAAAAAAAAAAAAAAAAA.{spaced}");
        assert!(!verifies(&data, Some(&token), at(1_767_249_999_000)));
    }

    #[test]
    fn leading_zero_expiries_are_read_as_numbers() {
        let data = file(3);
        let expires = "0001767250000000";
        let signature = sign(SECRET, &[expires, "3", "AAAAAAAAAAAAAAAAAAAAAA"]).expect("signs");
        let token = format!("{expires}.3.AAAAAAAAAAAAAAAAAAAAAA.{signature}");
        assert!(verifies(&data, Some(&token), at(1_767_249_999_000)));
    }

    #[test]
    fn an_expiry_beyond_i64_fails_verification() {
        let data = file(3);
        // 20 digits: larger than i64::MAX (9_223_372_036_854_775_807), so it does not parse.
        let expires = "99999999999999999999";
        let signature = sign(SECRET, &[expires, "3", "AAAAAAAAAAAAAAAAAAAAAA"]).expect("signs");
        let token = format!("{expires}.3.AAAAAAAAAAAAAAAAAAAAAA.{signature}");
        assert!(!verifies(&data, Some(&token), at(0)));
    }

    #[test]
    fn issuing_round_trips_with_the_documented_shape() {
        let data = file(1);
        let token = issue_session(&data, 30, at(1_767_250_000_000)).expect("issues");
        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 4, "{token}");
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
        assert!(verifies(&data, Some(&token), at(1_767_250_000_000)));
        assert!(!verifies(&data, Some(&token), at(1_769_842_000_000)));

        let mut no_admin = AuthFile::fresh().expect("random works");
        no_admin.admin = None;
        let error = issue_session(&no_admin, 30, at(0)).expect_err("no admin");
        assert!(matches!(error, SessionError::NoAdmin));
        assert_eq!(error.to_string(), "No admin account yet.");
    }

    #[test]
    fn a_session_of_u32_max_days_is_issued_and_verified() {
        let data = file(1);
        let token = issue_session(&data, u32::MAX, at(1_767_250_000_000)).expect("issues");
        // 1_767_250_000_000 ms plus u32::MAX days of 86_400_000 ms each.
        assert!(token.starts_with("371086941538000000.1."), "{token}");
        assert!(verifies(&data, Some(&token), at(1_767_250_000_000)));
    }
}
