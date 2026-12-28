//! API tokens: creating, listing, verifying and revoking them, and the local key.
//!
//! Tokens are `powview_` + 32 base62 characters, stored only as the lowercase hex SHA-256 of the
//! complete token. Who a request is and what it may do is in [`crate::auth::principal`].

use std::collections::HashSet;
use std::fmt::Write as _;

use chrono::{DateTime, Datelike, TimeDelta, Utc};
use sha2::{Digest, Sha256};

use crate::auth::file::{ApiTokenInfo, AuthFile, StoredToken, TokenConnections, TokenScope};
use crate::auth::password::safe_equal;
use crate::time::Timestamp;

/// Prefix of every API token.
pub(crate) const TOKEN_PREFIX: &str = "powview_";

/// Number of base62 characters after the prefix.
pub(crate) const TOKEN_LENGTH: usize = 32;

/// The base62 alphabet: uppercase, lowercase, then digits.
pub(crate) const BASE62: &[u8; 62] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

/// Bytes at or above this value are rejected, so `% 62` stays uniform.
pub(crate) const BASE62_LIMIT: u8 = 248;

/// Default API token lifetime in days.
pub(crate) const DEFAULT_TOKEN_DAYS: u32 = 90;

/// `lastUsedAt` is written at most once per this interval.
pub(crate) const LAST_USED_INTERVAL: TimeDelta = TimeDelta::minutes(1);

/// Maximum token label length, counted in characters.
pub(crate) const NAME_MAX_LENGTH: usize = 80;

/// Number of base62 characters in a token id. Base62 has no `-` or `_`, so `powview token revoke`
/// never reads an id as an option.
const TOKEN_ID_LENGTH: usize = 8;

/// The lifetime requested for a new token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TokenExpiry {
    /// Omitted by the caller: [`DEFAULT_TOKEN_DAYS`].
    #[default]
    Default,
    /// Explicit `null`: the token never expires.
    Never,
    /// A positive whole number of days.
    Days(u32),
}

/// Inputs for [`create_token`]. [`CreateTokenOptions::new`] fills in the
/// defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateTokenOptions {
    /// The label, used as it is given; required, 1-80 characters. The caller trims it.
    pub name: String,
    /// The scope, default `read`.
    pub scope: TokenScope,
    /// `all` or at least one non-empty connection id.
    pub connections: TokenConnections,
    /// Expiry, default 90 days.
    pub expires_in_days: TokenExpiry,
}

impl CreateTokenOptions {
    /// Options for a token with the given name and the defaults: `read` scope,
    /// all connections, default expiry.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            scope: TokenScope::Read,
            connections: TokenConnections::All,
            expires_in_days: TokenExpiry::Default,
        }
    }
}

/// The value returned once when a token is created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedToken {
    /// The full token; shown to the admin once and never stored.
    pub token: String,
    /// The public metadata that is stored and listed.
    pub info: ApiTokenInfo,
}

/// An API token operation failed.
#[derive(Debug)]
pub enum TokenError {
    /// The label is empty or longer than [`NAME_MAX_LENGTH`].
    InvalidName,
    /// The connection list is empty, or holds an empty id.
    InvalidConnections,
    /// The expiry is neither `null` nor a positive whole number of days, or it lies
    /// after the year 9999, the last year that a stored time can hold.
    InvalidExpiry,
    /// No stored token has this id.
    NotFound,
    /// The system random source failed.
    Random(getrandom::Error),
}

impl std::fmt::Display for TokenError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidName => write!(
                formatter,
                "Token name must be 1-{NAME_MAX_LENGTH} characters."
            ),
            Self::InvalidConnections => {
                formatter.write_str("Choose at least one connection, or allow all.")
            }
            Self::InvalidExpiry => {
                formatter.write_str("Expiry must be a whole number of days, or never.")
            }
            Self::NotFound => formatter.write_str("Token not found."),
            Self::Random(error) => write!(formatter, "could not generate token data: {error}"),
        }
    }
}

impl std::error::Error for TokenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Random(error) => Some(error),
            Self::InvalidName | Self::InvalidConnections | Self::InvalidExpiry | Self::NotFound => {
                None
            }
        }
    }
}

/// Generates a complete token: `powview_` plus 32 base62 characters.
pub(crate) fn generate_token() -> Result<String, TokenError> {
    Ok(format!("{TOKEN_PREFIX}{}", random_base62(TOKEN_LENGTH)?))
}

/// Generates a token id: [`TOKEN_ID_LENGTH`] base62 characters.
pub(crate) fn generate_token_id() -> Result<String, TokenError> {
    random_base62(TOKEN_ID_LENGTH)
}

/// SHA-256 of the complete token (prefix included), lowercase hex.
pub(crate) fn hash_token(token: &str) -> String {
    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(token.as_bytes()) {
        // Writing to a String cannot fail.
        write!(hex, "{byte:02x}").expect("writing to a String does not fail");
    }
    hex
}

/// Creates a token in `data`, in memory.
///
/// The token value itself is returned once; only [`hash_token`] is pushed into
/// the file. Persist with [`crate::auth::file::save`] afterwards.
///
/// # Errors
/// A bad label, empty connection list, non-positive expiry, an expiry beyond the
/// dates that can be held, or a random failure.
pub fn create_token(
    data: &mut AuthFile,
    options: CreateTokenOptions,
    now: DateTime<Utc>,
) -> Result<CreatedToken, TokenError> {
    let name = options.name.as_str();
    if name.is_empty() || name.chars().count() > NAME_MAX_LENGTH {
        return Err(TokenError::InvalidName);
    }
    let connections = normalise_connections(options.connections)?;
    let expires_at = match options.expires_in_days {
        TokenExpiry::Default => Some(expiry_after(now, DEFAULT_TOKEN_DAYS)?),
        TokenExpiry::Never => None,
        TokenExpiry::Days(days) => {
            if days == 0 {
                return Err(TokenError::InvalidExpiry);
            }
            Some(expiry_after(now, days)?)
        }
    };

    let token = generate_token()?;
    let prefix = token.chars().take(12).collect();
    let info = ApiTokenInfo {
        id: generate_token_id()?,
        name: name.to_owned(),
        prefix,
        scope: options.scope,
        connections,
        created_at: Timestamp::from(now),
        expires_at: expires_at.map(Timestamp::from),
        last_used_at: None,
    };
    data.tokens.push(StoredToken {
        info: info.clone(),
        hash: hash_token(&token),
    });
    Ok(CreatedToken { token, info })
}

/// Lists the tokens newest first, without hashes.
pub fn list_tokens(data: &AuthFile) -> Vec<ApiTokenInfo> {
    let mut tokens: Vec<ApiTokenInfo> = data.tokens.iter().map(StoredToken::public_info).collect();
    tokens.sort_by_key(|token| std::cmp::Reverse(token.created_at));
    tokens
}

/// Removes a token by id.
///
/// # Errors
/// [`TokenError::NotFound`] when no token has this id.
pub fn revoke_token(data: &mut AuthFile, id: &str) -> Result<(), TokenError> {
    let index = data
        .tokens
        .iter()
        .position(|token| token.info.id == id)
        .ok_or(TokenError::NotFound)?;
    data.tokens.remove(index);
    Ok(())
}

/// Whether a stored token's `lastUsedAt` is old enough to be written again. A token that has never
/// been used is due.
fn last_used_is_due(stored: &StoredToken, now: DateTime<Utc>) -> bool {
    stored.info.last_used_at.is_none_or(|last_used| {
        now.signed_duration_since(last_used.as_datetime()) >= LAST_USED_INTERVAL
    })
}

/// The result of a successful [`verify_api_token`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedToken {
    /// The public token info, as stored.
    pub info: ApiTokenInfo,
    /// Whether `lastUsedAt` is due. Pass the token id to [`mark_used`] to write it.
    pub last_used_due: bool,
}

/// Verifies a presented token. Does not change `data`.
///
/// Expired tokens return `None` but stay listed until revoked. `lastUsedAt` is written at most
/// once per [`LAST_USED_INTERVAL`]: when [`VerifiedToken::last_used_due`] is true, the caller
/// may call [`mark_used`] with the token id.
pub fn verify_api_token(data: &AuthFile, token: &str, now: DateTime<Utc>) -> Option<VerifiedToken> {
    if !token.starts_with(TOKEN_PREFIX) {
        return None;
    }
    let hash = hash_token(token);
    let stored = data
        .tokens
        .iter()
        .find(|stored| safe_equal(&stored.hash, &hash))?;

    if stored
        .info
        .expires_at
        .is_some_and(|expires| expires.as_datetime() <= now)
    {
        return None;
    }

    Some(VerifiedToken {
        info: stored.public_info(),
        last_used_due: last_used_is_due(stored, now),
    })
}

/// Sets the `lastUsedAt` of a token to `now`, when it is still due and the token still exists.
///
/// Returns whether `data` changed; the caller saves the file only then. A token that was revoked
/// in the meantime changes nothing.
pub fn mark_used(data: &mut AuthFile, token_id: &str, now: DateTime<Utc>) -> bool {
    let Some(stored) = data
        .tokens
        .iter_mut()
        .find(|stored| stored.info.id == token_id)
    else {
        return false;
    };
    if !last_used_is_due(stored, now) {
        return false;
    }
    stored.info.last_used_at = Some(Timestamp::from(now));
    true
}

/// Whether `candidate` is the auth file's local key, compared in constant time.
pub fn is_local_key(data: &AuthFile, candidate: &str) -> bool {
    safe_equal(candidate, &data.local_key)
}

/// Refuses an empty id and an empty list. A repeated id is dropped, and the first-seen order is
/// kept.
fn normalise_connections(connections: TokenConnections) -> Result<TokenConnections, TokenError> {
    let TokenConnections::Ids(ids) = connections else {
        return Ok(TokenConnections::All);
    };
    let mut seen = HashSet::new();
    let mut normalised = Vec::new();
    for id in ids {
        if id.is_empty() {
            return Err(TokenError::InvalidConnections);
        }
        if seen.insert(id.clone()) {
            normalised.push(id);
        }
    }
    if normalised.is_empty() {
        return Err(TokenError::InvalidConnections);
    }
    Ok(TokenConnections::Ids(normalised))
}

/// The time `days` after `now`.
///
/// [`TokenError::InvalidExpiry`] when the date is after the year 9999: a stored time is RFC 3339
/// text with a four-digit year, so such a token could not be read back. `u32` days are at most
/// about 3.7 * 10^14 seconds, so [`TimeDelta::days`] cannot panic.
fn expiry_after(now: DateTime<Utc>, days: u32) -> Result<DateTime<Utc>, TokenError> {
    let expires = now
        .checked_add_signed(TimeDelta::days(i64::from(days)))
        .ok_or(TokenError::InvalidExpiry)?;
    if expires.year() > 9999 {
        return Err(TokenError::InvalidExpiry);
    }
    Ok(expires)
}

/// Uniform base62 generation: bytes at or above [`BASE62_LIMIT`] are rejected.
fn random_base62(length: usize) -> Result<String, TokenError> {
    let mut output = String::with_capacity(length);
    while output.len() < length {
        let mut bytes = vec![0_u8; length];
        getrandom::fill(&mut bytes).map_err(TokenError::Random)?;
        for byte in bytes {
            if byte < BASE62_LIMIT && output.len() < length {
                output.push(BASE62[usize::from(byte % 62)] as char);
            }
        }
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::file::AdminAccount;

    const NOW: DateTime<Utc> = match DateTime::<Utc>::from_timestamp_millis(1_767_250_000_000) {
        Some(time) => time,
        None => panic!("the test time is in range"),
    };

    fn admin() -> AdminAccount {
        AdminAccount {
            username: "admin".to_owned(),
            password_hash: "$argon2id$v=19$m=65536,t=2,p=1$c2FsdA$aGFzaA".to_owned(),
            session_version: 1,
        }
    }

    fn file() -> AuthFile {
        let mut file = AuthFile::fresh().expect("random works");
        file.admin = Some(admin());
        file.local_key = "local-key".to_owned();
        file
    }

    fn create(file: &mut AuthFile, name: &str, now: DateTime<Utc>) -> CreatedToken {
        create_token(file, CreateTokenOptions::new(name), now).expect("creates")
    }

    #[test]
    fn token_shape_and_hash_match_a_known_hash() {
        let token = "powview_0123456789abcdefghijklmnopqrstuv";
        assert_eq!(
            hash_token(token),
            "c0475cb30df4d5b083a20d975ed55a841f9aa2cb547e131e79d29dd46b05ee6e"
        );
        assert_eq!(hash_token("other").len(), 64);
        assert_eq!(
            hash_token("other")
                .chars()
                .filter(|c| c.is_ascii_hexdigit())
                .count(),
            64
        );

        for _ in 0..32 {
            let generated = generate_token().expect("random works");
            let suffix = generated.strip_prefix(TOKEN_PREFIX).expect("prefix");
            assert_eq!(suffix.len(), TOKEN_LENGTH, "{generated}");
            assert!(
                suffix.bytes().all(|byte| BASE62.contains(&byte)),
                "{generated}"
            );
        }
        // Many ids are drawn, so a character outside the base62 alphabet would show up.
        for _ in 0..1000 {
            let id = generate_token_id().expect("random works");
            assert_eq!(id.len(), TOKEN_ID_LENGTH, "{id}");
            assert!(id.bytes().all(|byte| BASE62.contains(&byte)), "{id}");
        }
    }

    #[test]
    fn create_normalizes_and_stores_only_the_hash() {
        let mut data = file();
        let options = CreateTokenOptions {
            name: "ci bot".to_owned(),
            scope: TokenScope::Write,
            connections: TokenConnections::Ids(vec![
                "prod".to_owned(),
                "prod".to_owned(),
                "staging".to_owned(),
            ]),
            expires_in_days: TokenExpiry::Default,
        };
        let created = create_token(&mut data, options, NOW).expect("creates");
        assert_eq!(created.info.name, "ci bot");
        assert_eq!(created.info.scope, TokenScope::Write);
        assert_eq!(
            created.info.connections,
            TokenConnections::Ids(vec!["prod".to_owned(), "staging".to_owned()])
        );
        assert_eq!(created.info.prefix, &created.token[..12]);
        assert_eq!(created.info.id.len(), 8);
        assert_eq!(created.info.created_at, Timestamp::from(NOW));
        assert_eq!(
            created.info.expires_at.expect("expires").as_datetime(),
            NOW + TimeDelta::days(90)
        );

        assert_eq!(data.tokens.len(), 1);
        assert_eq!(data.tokens[0].hash, hash_token(&created.token));
        let raw = serde_json::to_string(&data).expect("serializes");
        assert!(
            !raw.contains(&created.token),
            "the token value is not stored"
        );
        assert!(raw.contains(&hash_token(&created.token)), "{raw}");

        let verified = verify_api_token(&data, &created.token, NOW).expect("verifies");
        assert_eq!(verified.info.name, "ci bot");
        assert_eq!(verified.info.id, created.info.id);
        assert!(verified.last_used_due);

        let mut flipped = created.token.clone();
        let last = flipped.pop().expect("tokens are never empty");
        flipped.push(if last == 'A' { 'B' } else { 'A' });
        assert!(verify_api_token(&data, &flipped, NOW).is_none());
        assert!(verify_api_token(&data, "not-a-powview-token", NOW).is_none());
        assert!(verify_api_token(&data, &format!("{}x", created.token), NOW).is_none());
    }

    #[test]
    fn name_connection_and_expiry_validation_uses_the_wire_messages() {
        let mut data = file();
        let error =
            create_token(&mut data, CreateTokenOptions::new(""), NOW).expect_err("empty name");
        assert!(matches!(error, TokenError::InvalidName));
        assert_eq!(error.to_string(), "Token name must be 1-80 characters.");
        // 81 emoji are 81 characters, one more than the limit.
        let too_long = "😀".repeat(81);
        assert!(matches!(
            create_token(&mut data, CreateTokenOptions::new(too_long), NOW),
            Err(TokenError::InvalidName)
        ));
        let allowed = "😀".repeat(40);
        assert!(create_token(&mut data, CreateTokenOptions::new(allowed), NOW).is_ok());

        let empty = CreateTokenOptions {
            connections: TokenConnections::Ids(vec![" ".to_owned(), String::new()]),
            ..CreateTokenOptions::new("x")
        };
        let error = create_token(&mut data, empty, NOW).expect_err("no connections");
        assert!(matches!(error, TokenError::InvalidConnections));
        assert_eq!(
            error.to_string(),
            "Choose at least one connection, or allow all."
        );

        let no_days = CreateTokenOptions {
            expires_in_days: TokenExpiry::Days(0),
            ..CreateTokenOptions::new("x")
        };
        let error = create_token(&mut data, no_days, NOW).expect_err("zero days");
        assert!(matches!(error, TokenError::InvalidExpiry));
        assert_eq!(
            error.to_string(),
            "Expiry must be a whole number of days, or never."
        );
    }

    #[test]
    fn an_expiry_beyond_the_dates_chrono_holds_is_refused() {
        let mut data = file();
        // u32::MAX days is about 11.8 million years, past the last date chrono holds.
        let too_far = CreateTokenOptions {
            expires_in_days: TokenExpiry::Days(u32::MAX),
            ..CreateTokenOptions::new("far")
        };
        let error = create_token(&mut data, too_far, NOW).expect_err("no such date");
        assert!(matches!(error, TokenError::InvalidExpiry));
        assert!(data.tokens.is_empty(), "nothing is stored");
    }

    #[test]
    fn an_expiry_after_the_year_9999_is_refused() {
        let mut data = file();
        // Years after 9999: RFC 3339 text cannot hold such a year.
        let too_late = CreateTokenOptions {
            expires_in_days: TokenExpiry::Days(3_000_000),
            ..CreateTokenOptions::new("late")
        };
        let error = create_token(&mut data, too_late, NOW).expect_err("year 10239");
        assert!(matches!(error, TokenError::InvalidExpiry));
        assert!(data.tokens.is_empty(), "nothing is stored");

        // 2,900,000 days after 2026-01-01 is in the year 9965, which still has four digits.
        let in_range = CreateTokenOptions {
            expires_in_days: TokenExpiry::Days(2_900_000),
            ..CreateTokenOptions::new("in range")
        };
        let created = create_token(&mut data, in_range, NOW).expect("year 9965 is stored");
        let expires = created.info.expires_at.expect("expires").to_string();
        assert!(expires.starts_with("9965-"), "{expires}");
    }

    #[test]
    fn explicit_and_never_expiries_are_stored_as_iso_or_null() {
        let mut data = file();
        let thirty = create_token(
            &mut data,
            CreateTokenOptions {
                expires_in_days: TokenExpiry::Days(30),
                ..CreateTokenOptions::new("thirty")
            },
            NOW,
        )
        .expect("creates");
        assert_eq!(
            thirty.info.expires_at.expect("expires").as_datetime(),
            NOW + TimeDelta::days(30)
        );

        let never = create_token(
            &mut data,
            CreateTokenOptions {
                expires_in_days: TokenExpiry::Never,
                ..CreateTokenOptions::new("forever")
            },
            NOW,
        )
        .expect("creates");
        assert_eq!(never.info.expires_at, None);
        assert!(
            verify_api_token(&data, &never.token, NOW + TimeDelta::days(10 * 365)).is_some(),
            "a null expiry never expires"
        );
    }

    #[test]
    fn last_used_is_written_at_most_once_a_minute() {
        let mut data = file();
        let created = create(&mut data, "ci", NOW);
        let id = created.info.id.clone();
        let first = verify_api_token(&data, &created.token, NOW).expect("verifies");
        assert!(first.last_used_due);
        assert_eq!(first.info.last_used_at, None, "verifying does not write");
        assert!(mark_used(&mut data, &id, NOW));
        assert_eq!(data.tokens[0].info.last_used_at, Some(Timestamp::from(NOW)));

        let second = verify_api_token(&data, &created.token, NOW + TimeDelta::milliseconds(59_999))
            .expect("verifies");
        assert!(!second.last_used_due);
        assert!(!mark_used(
            &mut data,
            &id,
            NOW + TimeDelta::milliseconds(59_999)
        ));
        assert_eq!(data.tokens[0].info.last_used_at, Some(Timestamp::from(NOW)));

        let third = verify_api_token(&data, &created.token, NOW + TimeDelta::milliseconds(60_000))
            .expect("verifies");
        assert!(third.last_used_due);
        assert!(mark_used(
            &mut data,
            &id,
            NOW + TimeDelta::milliseconds(60_000)
        ));
        assert_eq!(
            data.tokens[0].info.last_used_at,
            Some(Timestamp::from(NOW + TimeDelta::milliseconds(60_000)))
        );
    }

    #[test]
    fn marking_a_revoked_token_changes_nothing() {
        let mut data = file();
        let created = create(&mut data, "ci", NOW);
        revoke_token(&mut data, &created.info.id).expect("revokes");
        assert!(!mark_used(&mut data, &created.info.id, NOW));
        assert!(data.tokens.is_empty(), "the revoked token stays revoked");
    }

    #[test]
    fn an_expiry_is_compared_with_now() {
        let mut data = file();
        let created = create_token(
            &mut data,
            CreateTokenOptions {
                expires_in_days: TokenExpiry::Days(1),
                ..CreateTokenOptions::new("day")
            },
            NOW,
        )
        .expect("creates");
        assert!(verify_api_token(&data, &created.token, NOW).is_some());
        // A missing expiry is the explicit "never expires" value.
        data.tokens[0].info.expires_at = None;
        assert!(verify_api_token(&data, &created.token, NOW + TimeDelta::days(10)).is_some());
    }

    #[test]
    fn expired_tokens_fail_but_stay_listed_until_revoked() {
        let mut data = file();
        let created = create_token(
            &mut data,
            CreateTokenOptions {
                expires_in_days: TokenExpiry::Days(1),
                ..CreateTokenOptions::new("short lived")
            },
            NOW,
        )
        .expect("creates");
        let expires = NOW + TimeDelta::days(1);
        assert!(
            verify_api_token(&data, &created.token, expires - TimeDelta::milliseconds(1)).is_some()
        );
        // The token ends at its expiry, not after it.
        assert!(verify_api_token(&data, &created.token, expires).is_none());
        assert!(
            verify_api_token(&data, &created.token, expires + TimeDelta::milliseconds(1)).is_none()
        );
        assert_eq!(list_tokens(&data).len(), 1);
        revoke_token(&mut data, &created.info.id).expect("revokes");
        assert!(list_tokens(&data).is_empty());
        let error = revoke_token(&mut data, &created.info.id).expect_err("gone");
        assert!(matches!(error, TokenError::NotFound));
        assert_eq!(error.to_string(), "Token not found.");
    }

    #[test]
    fn listing_is_newest_first_and_never_contains_hashes() {
        let mut data = file();
        let one = create(&mut data, "one", NOW);
        let two = create(&mut data, "two", NOW + TimeDelta::milliseconds(1_000));
        let three = create(&mut data, "three", NOW + TimeDelta::milliseconds(2_000));
        let listed = list_tokens(&data);
        let ids: Vec<&str> = listed.iter().map(|info| info.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                three.info.id.as_str(),
                two.info.id.as_str(),
                one.info.id.as_str()
            ]
        );
        let json = serde_json::to_string(&listed).expect("serializes");
        assert!(!json.contains("\"hash\""), "{json}");
        assert!(!json.contains(&one.token), "{json}");
    }

    #[test]
    fn local_key_comparison_is_exact() {
        let data = file();
        assert!(is_local_key(&data, "local-key"));
        assert!(!is_local_key(&data, "nope"));
        assert!(!is_local_key(&data, "local-key "));
        assert!(!is_local_key(&data, ""));
    }
}
