//! API tokens, the local key and what a credential may do.
//!
//! Port of the token half of `src/server/auth.server.ts` and the pure decision
//! code of `src/server/access.server.ts`. Tokens are
//! `powview_` + 32 base62 characters, stored only as the lowercase hex SHA-256
//! of the complete token. The HTTP layer (headers, cookies, status codes) is a
//! later phase; this module takes the already-extracted values and returns the
//! same principal the reference would build.

use std::collections::HashSet;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::auth::safe_equal;
use crate::auth_file::{ApiTokenInfo, AuthFile, StoredToken, TokenConnections, TokenScope};
use crate::session::verify_session;
use crate::text::{javascript_length, javascript_trim};
use crate::types::AiAccess;

/// Prefix of every API token.
pub const TOKEN_PREFIX: &str = "powview_";

/// Number of base62 characters after the prefix.
pub const TOKEN_LENGTH: usize = 32;

/// The base62 alphabet, in the reference's order.
pub const BASE62: &[u8; 62] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

/// Bytes at or above this value are rejected, so `% 62` stays uniform.
pub const BASE62_LIMIT: u8 = 248;

/// Default API token lifetime in days.
pub const DEFAULT_TOKEN_DAYS: u32 = 90;

/// Milliseconds in a day.
pub const DAY_MS: i64 = 86_400_000;

/// `lastUsedAt` is written at most once per this interval.
pub const LAST_USED_INTERVAL_MS: i64 = 60_000;

/// Maximum token label length, counted like JavaScript's `String.length`.
pub const NAME_MAX_LENGTH: usize = 80;

const TOKEN_ID_BYTES: usize = 6;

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

/// Inputs for [`create_token`]. The defaults match the reference's
/// destructuring defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateTokenOptions {
    /// The label; trimmed and required, 1-80 JavaScript characters.
    pub name: String,
    /// The scope, default `read`.
    pub scope: TokenScope,
    /// `all` or at least one non-empty connection id after trimming.
    pub connections: TokenConnections,
    /// Expiry, default 90 days.
    pub expires_in_days: TokenExpiry,
}

impl CreateTokenOptions {
    /// Options for a token with the given name and the reference defaults.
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
    /// A scope string is not `read`, `write` or `admin`.
    InvalidScope,
    /// The connection list is empty after trimming and deduplicating.
    InvalidConnections,
    /// The expiry is not a positive whole number of days, or `null`.
    InvalidExpiry,
    /// No stored token has this id.
    NotFound,
    /// The system random source failed.
    Random(getrandom::Error),
    /// A timestamp cannot be represented as an ISO 8601 millisecond string.
    InvalidTime,
}

impl std::fmt::Display for TokenError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidName => write!(
                formatter,
                "Token name must be 1-{NAME_MAX_LENGTH} characters."
            ),
            Self::InvalidScope => formatter.write_str("Unknown token scope."),
            Self::InvalidConnections => {
                formatter.write_str("Choose at least one connection, or allow all.")
            }
            Self::InvalidExpiry => {
                formatter.write_str("Expiry must be a whole number of days, or never.")
            }
            Self::NotFound => formatter.write_str("Token not found."),
            Self::Random(error) => write!(formatter, "could not generate token data: {error}"),
            Self::InvalidTime => formatter.write_str("Token time is out of range."),
        }
    }
}

impl std::error::Error for TokenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Random(error) => Some(error),
            Self::InvalidName
            | Self::InvalidScope
            | Self::InvalidConnections
            | Self::InvalidExpiry
            | Self::NotFound
            | Self::InvalidTime => None,
        }
    }
}

/// Parses a token scope from its wire value.
///
/// # Errors
/// [`TokenError::InvalidScope`] for anything else.
pub fn parse_scope(value: &str) -> Result<TokenScope, TokenError> {
    TokenScope::parse(value).ok_or(TokenError::InvalidScope)
}

/// Generates a complete token: `powview_` plus 32 base62 characters.
pub fn generate_token() -> Result<String, TokenError> {
    Ok(format!("{TOKEN_PREFIX}{}", random_base62(TOKEN_LENGTH)?))
}

/// Generates a token id: 6 random bytes as base64url without padding, which is
/// always 8 characters.
pub fn generate_token_id() -> Result<String, TokenError> {
    let mut bytes = [0_u8; TOKEN_ID_BYTES];
    getrandom::fill(&mut bytes).map_err(TokenError::Random)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// SHA-256 of the complete token (prefix included), lowercase hex.
pub fn hash_token(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    let mut hash = String::with_capacity(digest.len() * 2);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in digest {
        hash.push(HEX[usize::from(byte >> 4)] as char);
        hash.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    hash
}

/// Creates a token in `data`, in memory.
///
/// The token value itself is returned once; only [`hash_token`] is pushed into
/// the file. Persist with [`crate::auth_file::save`] afterwards.
///
/// # Errors
/// A bad label, empty connection list, non-positive expiry, random failure or
/// out-of-range timestamp.
pub fn create_token(
    data: &mut AuthFile,
    options: CreateTokenOptions,
    now_ms: i64,
) -> Result<CreatedToken, TokenError> {
    let name = javascript_trim(&options.name);
    if name.is_empty() || javascript_length(name) > NAME_MAX_LENGTH {
        return Err(TokenError::InvalidName);
    }
    let connections = normalise_connections(options.connections)?;
    let expires_at = match options.expires_in_days {
        TokenExpiry::Default => Some(add_days(now_ms, i64::from(DEFAULT_TOKEN_DAYS))?),
        TokenExpiry::Never => None,
        TokenExpiry::Days(days) => {
            if days == 0 {
                return Err(TokenError::InvalidExpiry);
            }
            Some(add_days(now_ms, i64::from(days))?)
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
        created_at: format_iso_ms(now_ms)?,
        expires_at: expires_at.map(format_iso_ms).transpose()?,
        last_used_at: None,
    };
    data.tokens.push(StoredToken {
        info: info.clone(),
        hash: hash_token(&token),
    });
    Ok(CreatedToken { token, info })
}

/// Lists the tokens newest first, without hashes, like `listApiTokens`.
pub fn list_tokens(data: &AuthFile) -> Vec<ApiTokenInfo> {
    let mut tokens: Vec<ApiTokenInfo> = data.tokens.iter().map(StoredToken::public_info).collect();
    // Array.prototype.sort is stable; ISO timestamps compare like the reference's
    // localeCompare for same-shaped strings.
    tokens.sort_by(|a, b| b.created_at.cmp(&a.created_at));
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

/// The result of a successful [`verify_api_token`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedToken {
    /// The public token info, including the new `lastUsedAt` when it was due.
    pub info: ApiTokenInfo,
    /// Whether `lastUsedAt` changed and the caller has to persist the file.
    pub last_used_changed: bool,
}

/// Verifies a presented token, updating `lastUsedAt` in memory when due.
///
/// Expired tokens return `None` but stay listed until revoked. The write is at
/// most once per [`LAST_USED_INTERVAL_MS`]; the caller persists `data` when
/// [`VerifiedToken::last_used_changed`] is true (the reference persists without
/// blocking the request).
pub fn verify_api_token(data: &mut AuthFile, token: &str, now_ms: i64) -> Option<VerifiedToken> {
    if !token.starts_with(TOKEN_PREFIX) {
        return None;
    }
    let hash = hash_token(token);
    let index = data
        .tokens
        .iter()
        .position(|stored| safe_equal(&stored.hash, &hash))?;

    let stored = &data.tokens[index];
    if let Some(expires_at) = stored.info.expires_at.as_deref()
        && parse_date_ms(expires_at).is_some_and(|expires| expires <= now_ms)
    {
        return None;
    }

    let last_used_due = match stored.info.last_used_at.as_deref() {
        None | Some("") => true,
        Some(last_used) => parse_date_ms(last_used)
            .is_some_and(|last_used| now_ms.saturating_sub(last_used) >= LAST_USED_INTERVAL_MS),
    };
    let mut last_used_changed = false;
    if last_used_due && let Some(now) = format_iso_ms(now_ms).ok() {
        data.tokens[index].info.last_used_at = Some(now);
        last_used_changed = true;
    }
    Some(VerifiedToken {
        info: data.tokens[index].public_info(),
        last_used_changed,
    })
}

/// Whether `candidate` is the auth file's local key, compared in constant time.
pub fn is_local_key(data: &AuthFile, candidate: &str) -> bool {
    safe_equal(candidate, &data.local_key)
}

/// What a principal may do with one connection. Serializes as
/// `none`/`read`/`write`, like the reference's `Access`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Access {
    /// No access.
    None,
    /// Read-only.
    Read,
    /// Read and write.
    Write,
}

/// Who is calling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Principal {
    /// The signed-in admin, or the local CLI key on a non-MCP request.
    User {
        /// What to show in audit entries.
        label: String,
    },
    /// An API token, or the local key on an MCP request.
    Agent {
        /// What to show in audit entries.
        label: String,
        /// The token scope, or `read`/`write` for the MCP local-key bridge.
        scope: TokenScope,
        /// All connections, or the ids the token is limited to.
        connections: TokenConnections,
        /// The token id, when this came from an API token.
        token_id: Option<String>,
    },
}

impl Principal {
    /// The audit label.
    pub fn label(&self) -> &str {
        match self {
            Self::User { label } | Self::Agent { label, .. } => label,
        }
    }

    /// What this principal may do with one connection.
    ///
    /// Users ignore `aiAccess`; agents take the lowest of their scope, the
    /// connection's `aiAccess` and its `readOnly` flag, after the connection
    /// allow-list and `aiAccess: off` checks.
    pub fn effective_access(
        &self,
        connection_id: &str,
        read_only: bool,
        ai_access: AiAccess,
    ) -> Access {
        match self {
            Self::User { .. } => {
                if read_only {
                    Access::Read
                } else {
                    Access::Write
                }
            }
            Self::Agent {
                scope, connections, ..
            } => {
                if ai_access == AiAccess::Off {
                    return Access::None;
                }
                if let TokenConnections::Ids(ids) = connections
                    && !ids.iter().any(|id| id == connection_id)
                {
                    return Access::None;
                }
                let by_scope = if *scope == TokenScope::Read {
                    Access::Read
                } else {
                    Access::Write
                };
                let by_ai = if ai_access == AiAccess::Read {
                    Access::Read
                } else {
                    Access::Write
                };
                let by_read_only = if read_only {
                    Access::Read
                } else {
                    Access::Write
                };
                std::cmp::min(by_scope, std::cmp::min(by_ai, by_read_only))
            }
        }
    }

    /// Connections can be managed by users and `admin`-scope agents.
    pub fn can_manage_connections(&self) -> bool {
        match self {
            Self::User { .. } => true,
            Self::Agent { scope, .. } => *scope == TokenScope::Admin,
        }
    }

    /// Tokens and audit are for users (the signed-in admin, or the local key
    /// on a non-MCP request); API-token agents never get them.
    pub fn can_manage_tokens(&self) -> bool {
        matches!(self, Self::User { .. })
    }
}

/// The credential headers/values after HTTP extraction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CredentialValues<'a> {
    /// The `Authorization` header value.
    pub authorization: Option<&'a str>,
    /// The `X-PowView-Local-Key` header value; `Some("")` still counts as present.
    pub local_key: Option<&'a str>,
    /// The session cookie value, if the cookie exists.
    pub session: Option<&'a str>,
}

/// The one credential the reference actually tries, in priority order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentedCredential<'a> {
    /// A `Bearer` token.
    Bearer(&'a str),
    /// The local key header.
    LocalKey(&'a str),
    /// The session cookie, when neither auth header was present.
    Session(Option<&'a str>),
    /// No credential at all.
    None,
}

/// Applies the credential priority from `authenticate`.
///
/// A `Bearer` prefix wins over the local key and the cookie, even when the
/// token is empty or invalid; the local key wins over the cookie, even when
/// empty or invalid. Nothing else is tried once either auth header is present.
pub fn presented_credential(values: CredentialValues<'_>) -> PresentedCredential<'_> {
    if let Some(authorization) = values.authorization
        && authorization
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("bearer "))
    {
        return PresentedCredential::Bearer(javascript_trim(&authorization[7..]));
    }
    if let Some(local_key) = values.local_key {
        return PresentedCredential::LocalKey(local_key);
    }
    PresentedCredential::Session(values.session)
}

/// Flags that change who a request is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthenticateOptions<'a> {
    /// Whether this is an MCP request; sessions and the auth-off default do not
    /// apply there.
    pub mcp: bool,
    /// Whether browser sign-in is enabled (`POWVIEW_AUTH != "off"`).
    pub auth_enabled: bool,
    /// `X-PowView-Agent-Scope`, used only for the local key on MCP.
    pub agent_scope: Option<&'a str>,
}

impl Default for AuthenticateOptions<'_> {
    fn default() -> Self {
        Self {
            mcp: false,
            auth_enabled: true,
            agent_scope: None,
        }
    }
}

/// The principal, if any, plus whether the token's `lastUsedAt` changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Authentication {
    /// Who is calling, or `None` for an unauthenticated request.
    pub principal: Option<Principal>,
    /// Persist the auth file when this is true.
    pub token_last_used_changed: bool,
}

/// Resolves a presented credential to a principal, like `authenticate`.
///
/// A bad Bearer token or a present-but-wrong local key returns no principal and
/// does not fall back to the cookie or to auth-off. An invalid session cookie
/// does fall through to the auth-off local user, exactly like the reference.
pub fn authenticate(
    data: &mut AuthFile,
    presented: PresentedCredential<'_>,
    options: AuthenticateOptions<'_>,
    now_ms: i64,
) -> Authentication {
    match presented {
        PresentedCredential::Bearer(token) => {
            let Some(verified) = verify_api_token(data, token, now_ms) else {
                return Authentication {
                    principal: None,
                    token_last_used_changed: false,
                };
            };
            let info = verified.info;
            let principal = Principal::Agent {
                label: info.name,
                scope: info.scope,
                connections: info.connections,
                token_id: Some(info.id),
            };
            return Authentication {
                principal: Some(principal),
                token_last_used_changed: verified.last_used_changed,
            };
        }
        PresentedCredential::LocalKey(candidate) => {
            if !is_local_key(data, candidate) {
                return Authentication {
                    principal: None,
                    token_last_used_changed: false,
                };
            }
            let principal = if options.mcp {
                Principal::Agent {
                    label: "local CLI".to_owned(),
                    scope: if options.agent_scope == Some("write") {
                        TokenScope::Write
                    } else {
                        TokenScope::Read
                    },
                    connections: TokenConnections::All,
                    token_id: None,
                }
            } else {
                Principal::User {
                    label: "local CLI".to_owned(),
                }
            };
            return Authentication {
                principal: Some(principal),
                token_last_used_changed: false,
            };
        }
        PresentedCredential::Session(session)
            if !options.mcp && verify_session(data, session, now_ms as f64) =>
        {
            // verify_session returned true, so the admin exists; this guard
            // keeps the invariant explicit instead of unwrapping.
            let Some(admin) = data.admin.as_ref() else {
                return Authentication {
                    principal: None,
                    token_last_used_changed: false,
                };
            };
            return Authentication {
                principal: Some(Principal::User {
                    label: admin.username.clone(),
                }),
                token_last_used_changed: false,
            };
        }
        PresentedCredential::Session(_) | PresentedCredential::None => {}
    }

    let principal = if !options.mcp && !options.auth_enabled {
        Some(Principal::User {
            label: "local".to_owned(),
        })
    } else {
        None
    };
    Authentication {
        principal,
        token_last_used_changed: false,
    }
}

/// Trim, drop empty entries, and deduplicate while keeping first-seen order.
fn normalise_connections(connections: TokenConnections) -> Result<TokenConnections, TokenError> {
    let TokenConnections::Ids(ids) = connections else {
        return Ok(TokenConnections::All);
    };
    let mut seen = HashSet::new();
    let mut normalised = Vec::new();
    for id in ids {
        let id = javascript_trim(&id);
        if !id.is_empty() && seen.insert(id.to_owned()) {
            normalised.push(id.to_owned());
        }
    }
    if normalised.is_empty() {
        return Err(TokenError::InvalidConnections);
    }
    Ok(TokenConnections::Ids(normalised))
}

/// `now_ms + days * DAY_MS`, checked like a finite JavaScript number.
fn add_days(now_ms: i64, days: i64) -> Result<i64, TokenError> {
    days.checked_mul(DAY_MS)
        .and_then(|millis| now_ms.checked_add(millis))
        .ok_or(TokenError::InvalidTime)
}

/// `new Date(now).toISOString()`.
fn format_iso_ms(now_ms: i64) -> Result<String, TokenError> {
    let time = DateTime::<Utc>::from_timestamp_millis(now_ms).ok_or(TokenError::InvalidTime)?;
    Ok(time.to_rfc3339_opts(SecondsFormat::Millis, true))
}

/// `Date.parse(value)`, for the ISO 8601 timestamps this service writes.
/// `None` is JavaScript `NaN`; callers treat it as "not expired".
fn parse_date_ms(value: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|time| time.timestamp_millis())
}

/// Uniform base62 generation with the reference's rejection sampling.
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
    use crate::auth_file::AdminAccount;

    const NOW: i64 = 1_767_250_000_000;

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

    fn create(file: &mut AuthFile, name: &str, now: i64) -> CreatedToken {
        create_token(file, CreateTokenOptions::new(name), now).expect("creates")
    }

    fn agent(scope: TokenScope, connections: TokenConnections) -> Principal {
        Principal::Agent {
            label: "bot".to_owned(),
            scope,
            connections,
            token_id: Some("abcd1234".to_owned()),
        }
    }

    #[test]
    fn token_shape_and_hash_match_the_bun_oracle() {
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
        for _ in 0..32 {
            let id = generate_token_id().expect("random works");
            assert_eq!(id.len(), 8, "{id}");
            assert!(
                id.bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'),
                "{id}"
            );
        }
    }

    #[test]
    fn create_normalizes_and_stores_only_the_hash() {
        let mut data = file();
        let options = CreateTokenOptions {
            name: "  ci bot  ".to_owned(),
            scope: TokenScope::Write,
            connections: TokenConnections::Ids(vec![
                "prod".to_owned(),
                "prod".to_owned(),
                " prod ".to_owned(),
                " ".to_owned(),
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
        assert_eq!(parse_date_ms(&created.info.created_at), Some(NOW));
        assert_eq!(
            parse_date_ms(created.info.expires_at.as_deref().expect("expires")),
            Some(NOW + 90 * DAY_MS)
        );

        assert_eq!(data.tokens.len(), 1);
        assert_eq!(data.tokens[0].hash, hash_token(&created.token));
        let raw = serde_json::to_string(&data).expect("serializes");
        assert!(
            !raw.contains(&created.token),
            "the token value is not stored"
        );
        assert!(raw.contains(&hash_token(&created.token)), "{raw}");

        let verified = verify_api_token(&mut data, &created.token, NOW).expect("verifies");
        assert_eq!(verified.info.name, "ci bot");
        assert_eq!(verified.info.id, created.info.id);
        assert!(verified.last_used_changed);

        let mut flipped = created.token.clone();
        let last = flipped.pop().expect("tokens are never empty");
        flipped.push(if last == 'A' { 'B' } else { 'A' });
        assert!(verify_api_token(&mut data, &flipped, NOW).is_none());
        assert!(verify_api_token(&mut data, "not-a-powview-token", NOW).is_none());
        assert!(verify_api_token(&mut data, &format!("{}x", created.token), NOW).is_none());
    }

    #[test]
    fn name_connection_and_expiry_validation_uses_the_reference_messages() {
        let mut data = file();
        for name in ["", "   "] {
            let error = create_token(&mut data, CreateTokenOptions::new(name), NOW)
                .expect_err("empty name");
            assert!(matches!(error, TokenError::InvalidName));
            assert_eq!(error.to_string(), "Token name must be 1-80 characters.");
        }
        // 41 emoji are 82 JavaScript characters, though only 41 scalars.
        let too_long = "😀".repeat(41);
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
        assert!(matches!(parse_scope("admin"), Ok(TokenScope::Admin)));
        assert!(matches!(
            parse_scope("owner"),
            Err(TokenError::InvalidScope)
        ));
        assert_eq!(
            parse_scope("owner").expect_err("bad scope").to_string(),
            "Unknown token scope."
        );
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
            parse_date_ms(thirty.info.expires_at.as_deref().expect("expires")),
            Some(NOW + 30 * DAY_MS)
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
            verify_api_token(&mut data, &never.token, NOW + 10 * 365 * DAY_MS).is_some(),
            "a null expiry never expires"
        );
    }

    #[test]
    fn last_used_is_written_at_most_once_a_minute() {
        let mut data = file();
        let created = create(&mut data, "ci", NOW);
        let first = verify_api_token(&mut data, &created.token, NOW).expect("verifies");
        assert!(first.last_used_changed);
        assert_eq!(
            first.info.last_used_at.as_deref(),
            Some("2026-01-01T06:46:40.000Z")
        );

        let second = verify_api_token(&mut data, &created.token, NOW + 59_999).expect("verifies");
        assert!(!second.last_used_changed);
        assert_eq!(second.info.last_used_at, first.info.last_used_at);

        let third = verify_api_token(&mut data, &created.token, NOW + 60_000).expect("verifies");
        assert!(third.last_used_changed);
        assert_eq!(
            parse_date_ms(third.info.last_used_at.as_deref().expect("used")),
            Some(NOW + 60_000)
        );
    }

    #[test]
    fn empty_last_used_is_due_and_invalid_last_used_is_not() {
        let mut data = file();
        let created = create(&mut data, "ci", NOW);
        data.tokens[0].info.last_used_at = Some(String::new());
        let verified = verify_api_token(&mut data, &created.token, NOW).expect("verifies");
        assert!(verified.last_used_changed);
        assert_eq!(
            parse_date_ms(verified.info.last_used_at.as_deref().expect("used")),
            Some(NOW)
        );

        data.tokens[0].info.last_used_at = Some("not a date".to_owned());
        let verified =
            verify_api_token(&mut data, &created.token, NOW + 120_000).expect("verifies");
        assert!(!verified.last_used_changed, "NaN comparisons are false");
        assert_eq!(verified.info.last_used_at.as_deref(), Some("not a date"));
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
        let expires = NOW + DAY_MS;
        assert!(verify_api_token(&mut data, &created.token, expires - 1).is_some());
        // lastUsedAt was written above; expiry is still checked first.
        assert!(verify_api_token(&mut data, &created.token, expires).is_none());
        assert!(verify_api_token(&mut data, &created.token, expires + 1).is_none());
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
        let two = create(&mut data, "two", NOW + 1_000);
        let three = create(&mut data, "three", NOW + 2_000);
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

    #[test]
    fn access_for_users_ignores_ai_access() {
        let user = Principal::User {
            label: "admin".to_owned(),
        };
        assert_eq!(
            user.effective_access("c1", false, AiAccess::Write),
            Access::Write
        );
        assert_eq!(
            user.effective_access("c1", true, AiAccess::Write),
            Access::Read
        );
        assert_eq!(
            user.effective_access("c1", false, AiAccess::Off),
            Access::Write
        );
        assert_eq!(
            user.effective_access("c1", true, AiAccess::Off),
            Access::Read
        );
        assert!(user.can_manage_connections());
        assert!(user.can_manage_tokens());
    }

    #[test]
    fn access_for_agents_takes_the_lowest_cap() {
        let all = TokenConnections::All;
        for scope in [TokenScope::Read, TokenScope::Write, TokenScope::Admin] {
            assert_eq!(
                agent(scope, all.clone()).effective_access("c1", false, AiAccess::Off),
                Access::None
            );
        }
        for scope in [TokenScope::Read, TokenScope::Write, TokenScope::Admin] {
            assert_eq!(
                agent(scope, all.clone()).effective_access("c1", false, AiAccess::Read),
                Access::Read
            );
        }
        assert_eq!(
            agent(TokenScope::Read, all.clone()).effective_access("c1", false, AiAccess::Write),
            Access::Read
        );
        for scope in [TokenScope::Write, TokenScope::Admin] {
            assert_eq!(
                agent(scope, all.clone()).effective_access("c1", false, AiAccess::Write),
                Access::Write
            );
            assert_eq!(
                agent(scope, all.clone()).effective_access("c1", true, AiAccess::Write),
                Access::Read
            );
        }

        let limited = agent(
            TokenScope::Admin,
            TokenConnections::Ids(vec!["c2".to_owned()]),
        );
        assert_eq!(
            limited.effective_access("c1", false, AiAccess::Write),
            Access::None
        );
        assert_eq!(
            agent(
                TokenScope::Write,
                TokenConnections::Ids(vec!["c1".to_owned(), "c2".to_owned()])
            )
            .effective_access("c1", false, AiAccess::Write),
            Access::Write
        );
        assert_eq!(
            agent(
                TokenScope::Write,
                TokenConnections::Ids(vec!["c2".to_owned(), "c3".to_owned()])
            )
            .effective_access("c1", false, AiAccess::Write),
            Access::None
        );
        assert_eq!(
            agent(
                TokenScope::Write,
                TokenConnections::Ids(vec!["c1".to_owned()])
            )
            .effective_access("c1", false, AiAccess::Read),
            Access::Read
        );
    }

    #[test]
    fn management_rights_match_the_reference() {
        let all = TokenConnections::All;
        assert!(agent(TokenScope::Admin, all.clone()).can_manage_connections());
        assert!(!agent(TokenScope::Write, all.clone()).can_manage_connections());
        assert!(!agent(TokenScope::Read, all.clone()).can_manage_connections());
        assert!(!agent(TokenScope::Admin, all).can_manage_tokens());
    }

    #[test]
    fn credentials_are_presented_in_the_reference_order() {
        let local = CredentialValues {
            authorization: Some("Bearer token"),
            local_key: Some("key"),
            session: Some("cookie"),
        };
        assert_eq!(
            presented_credential(local),
            PresentedCredential::Bearer("token")
        );

        let lower = CredentialValues {
            authorization: Some("bEaReR   spaced  "),
            ..CredentialValues::default()
        };
        assert_eq!(
            presented_credential(lower),
            PresentedCredential::Bearer("spaced")
        );

        let other_auth = CredentialValues {
            authorization: Some("Basic abc"),
            local_key: Some("key"),
            session: Some("cookie"),
        };
        assert_eq!(
            presented_credential(other_auth),
            PresentedCredential::LocalKey("key")
        );

        let empty_key = CredentialValues {
            local_key: Some(""),
            session: Some("cookie"),
            ..CredentialValues::default()
        };
        assert_eq!(
            presented_credential(empty_key),
            PresentedCredential::LocalKey("")
        );

        let cookie = CredentialValues {
            session: Some("cookie"),
            ..CredentialValues::default()
        };
        assert_eq!(
            presented_credential(cookie),
            PresentedCredential::Session(Some("cookie"))
        );
    }

    #[test]
    fn bearer_and_local_key_errors_do_not_fall_back() {
        let mut data = file();
        let created = create(&mut data, "bot", NOW);

        let good = CredentialValues {
            authorization: Some(&format!("Bearer  {}  ", created.token)),
            local_key: Some("local-key"),
            session: None,
        };
        let auth = authenticate(
            &mut data,
            presented_credential(good),
            AuthenticateOptions {
                auth_enabled: false,
                ..AuthenticateOptions::default()
            },
            NOW,
        );
        assert_eq!(
            auth.principal,
            Some(Principal::Agent {
                label: "bot".to_owned(),
                scope: TokenScope::Read,
                connections: TokenConnections::All,
                token_id: Some(created.info.id.clone()),
            })
        );
        assert!(auth.token_last_used_changed);

        let bad = CredentialValues {
            authorization: Some("Bearer not-a-token"),
            local_key: Some("local-key"),
            session: None,
        };
        let auth = authenticate(
            &mut data,
            presented_credential(bad),
            AuthenticateOptions {
                auth_enabled: false,
                ..AuthenticateOptions::default()
            },
            NOW,
        );
        assert_eq!(auth.principal, None);
        assert!(!auth.token_last_used_changed);

        let empty_bearer = CredentialValues {
            authorization: Some("Bearer "),
            local_key: Some("local-key"),
            ..CredentialValues::default()
        };
        assert_eq!(
            authenticate(
                &mut data,
                presented_credential(empty_bearer),
                AuthenticateOptions::default(),
                NOW
            )
            .principal,
            None
        );

        let bad_key = CredentialValues {
            local_key: Some("wrong"),
            ..CredentialValues::default()
        };
        assert_eq!(
            authenticate(
                &mut data,
                presented_credential(bad_key),
                AuthenticateOptions {
                    auth_enabled: false,
                    ..AuthenticateOptions::default()
                },
                NOW
            )
            .principal,
            None
        );
    }

    #[test]
    fn local_key_is_a_user_except_for_mcp() {
        let mut data = file();
        let values = CredentialValues {
            local_key: Some("local-key"),
            ..CredentialValues::default()
        };
        assert_eq!(
            authenticate(
                &mut data,
                presented_credential(values),
                AuthenticateOptions::default(),
                NOW
            )
            .principal,
            Some(Principal::User {
                label: "local CLI".to_owned()
            })
        );

        for (scope_header, expected) in [
            (None, TokenScope::Read),
            (Some("read"), TokenScope::Read),
            (Some("write"), TokenScope::Write),
            (Some("admin"), TokenScope::Read),
            (Some("Write"), TokenScope::Read),
        ] {
            let auth = authenticate(
                &mut data,
                presented_credential(values),
                AuthenticateOptions {
                    mcp: true,
                    agent_scope: scope_header,
                    ..AuthenticateOptions::default()
                },
                NOW,
            );
            assert_eq!(
                auth.principal,
                Some(Principal::Agent {
                    label: "local CLI".to_owned(),
                    scope: expected,
                    connections: TokenConnections::All,
                    token_id: None,
                })
            );
        }
    }

    #[test]
    fn sessions_and_the_auth_off_default_follow_the_reference() {
        let mut data = file();
        let issued =
            crate::session::issue_session(&data, 30.0 * 86_400.0, NOW as f64).expect("issues");
        let session = CredentialValues {
            session: Some(&issued.token),
            ..CredentialValues::default()
        };
        assert_eq!(
            authenticate(
                &mut data,
                presented_credential(session),
                AuthenticateOptions::default(),
                NOW
            )
            .principal,
            Some(Principal::User {
                label: "admin".to_owned()
            })
        );
        assert_eq!(
            authenticate(
                &mut data,
                presented_credential(session),
                AuthenticateOptions {
                    mcp: true,
                    ..AuthenticateOptions::default()
                },
                NOW
            )
            .principal,
            None
        );
        // A valid session on MCP is ignored even when sign-in is off.
        assert_eq!(
            authenticate(
                &mut data,
                presented_credential(session),
                AuthenticateOptions {
                    mcp: true,
                    auth_enabled: false,
                    agent_scope: None,
                },
                NOW
            )
            .principal,
            None
        );

        let none = CredentialValues::default();
        assert_eq!(
            authenticate(
                &mut data,
                presented_credential(none),
                AuthenticateOptions {
                    auth_enabled: false,
                    ..AuthenticateOptions::default()
                },
                NOW
            )
            .principal,
            Some(Principal::User {
                label: "local".to_owned()
            })
        );
        assert_eq!(
            authenticate(
                &mut data,
                presented_credential(none),
                AuthenticateOptions::default(),
                NOW
            )
            .principal,
            None
        );
        assert_eq!(
            authenticate(
                &mut data,
                presented_credential(none),
                AuthenticateOptions {
                    mcp: true,
                    auth_enabled: false,
                    agent_scope: None,
                },
                NOW
            )
            .principal,
            None
        );

        let invalid = CredentialValues {
            session: Some("1.1.nonce.sig"),
            ..CredentialValues::default()
        };
        assert_eq!(
            authenticate(
                &mut data,
                presented_credential(invalid),
                AuthenticateOptions {
                    auth_enabled: false,
                    ..AuthenticateOptions::default()
                },
                NOW
            )
            .principal,
            Some(Principal::User {
                label: "local".to_owned()
            })
        );
    }
}
