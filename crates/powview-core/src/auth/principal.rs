//! Who a request is, and what that principal may do with the connections.
//!
//! [`authenticate`] takes the credential values of one request and returns the principal they
//! identify. The HTTP layer reads the headers and the cookie and passes the values here; the
//! stored data comes from [`crate::auth::token`] and [`crate::auth::session`].

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::auth::file::{AuthFile, TokenConnections, TokenScope};
use crate::auth::session::verify_session;
use crate::auth::token::{is_local_key, verify_api_token};
use crate::connections::types::AiAccess;

/// The header that carries the auth file's local key.
pub const LOCAL_KEY_HEADER: &str = "x-powview-local-key";
/// The header that carries the [`AgentScope`] of the local key on MCP: `write` for a writing
/// bridge. Any other value, or none, means read.
pub const AGENT_SCOPE_HEADER: &str = "x-powview-agent-scope";

/// Which surface a request comes in on. The credential rules differ between them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Surface {
    /// The REST API and the browser: sessions, the local key and the auth-off local user.
    #[default]
    Api,
    /// The MCP endpoint: no sessions and no auth-off user; the local key is an agent.
    Mcp,
}

/// The scope that the local key has on MCP, as `X-PowView-Agent-Scope` grants it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgentScope {
    /// Read only. Also the scope when the header is missing.
    #[default]
    Read,
    /// Read and write.
    Write,
}

impl AgentScope {
    /// The token scope that this agent scope stands for.
    fn token_scope(self) -> TokenScope {
        match self {
            Self::Read => TokenScope::Read,
            Self::Write => TokenScope::Write,
        }
    }
}

/// What a principal may do with one connection. Serializes as
/// `none`/`read`/`write`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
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

/// The one credential that is tried, chosen in priority order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentedCredential<'a> {
    /// A `Bearer` token.
    Bearer(&'a str),
    /// The local key header.
    LocalKey(&'a str),
    /// The session cookie, if there is one, when the request has no Bearer token and no local key.
    Session(Option<&'a str>),
}

/// Chooses the credential [`authenticate`] tries.
///
/// A `Bearer` prefix wins over the local key and the cookie, even when the
/// token is empty or invalid; the local key wins over the cookie, even when
/// empty or invalid. Nothing else is tried after the one that was chosen.
pub fn presented_credential(values: CredentialValues<'_>) -> PresentedCredential<'_> {
    if let Some(authorization) = values.authorization
        && authorization
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("bearer "))
    {
        return PresentedCredential::Bearer(authorization[7..].trim());
    }
    if let Some(local_key) = values.local_key {
        return PresentedCredential::LocalKey(local_key);
    }
    PresentedCredential::Session(values.session)
}

/// Flags that change who a request is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthenticateOptions {
    /// The surface of the request. Sessions and the auth-off default apply only to the API.
    pub surface: Surface,
    /// Whether browser sign-in is enabled (`POWVIEW_AUTH` is not `off`).
    pub auth_enabled: bool,
    /// The scope of the local key on MCP. It has no effect elsewhere.
    pub agent_scope: AgentScope,
}

impl Default for AuthenticateOptions {
    fn default() -> Self {
        Self {
            surface: Surface::Api,
            auth_enabled: true,
            agent_scope: AgentScope::Read,
        }
    }
}

/// The principal, if any, plus the token whose `lastUsedAt` is due.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Authentication {
    /// Who is calling, or `None` for an unauthenticated request.
    pub principal: Option<Principal>,
    /// The id of the token that was used and whose `lastUsedAt` is due. Save the use with
    /// [`mark_used`](crate::auth::token::mark_used).
    pub token_to_mark: Option<String>,
}

/// Resolves a presented credential to a principal. Does not change `data`.
///
/// A bad Bearer token or a present-but-wrong local key returns no principal and
/// does not fall back to the cookie or to auth-off. An invalid session cookie
/// does fall through to the auth-off local user.
pub fn authenticate(
    data: &AuthFile,
    presented: PresentedCredential<'_>,
    options: AuthenticateOptions,
    now: DateTime<Utc>,
) -> Authentication {
    match presented {
        PresentedCredential::Bearer(token) => {
            let Some(verified) = verify_api_token(data, token, now) else {
                return Authentication {
                    principal: None,
                    token_to_mark: None,
                };
            };
            let info = verified.info;
            let token_to_mark = verified.last_used_due.then(|| info.id.clone());
            let principal = Principal::Agent {
                label: info.name,
                scope: info.scope,
                connections: info.connections,
                token_id: Some(info.id),
            };
            return Authentication {
                principal: Some(principal),
                token_to_mark,
            };
        }
        PresentedCredential::LocalKey(candidate) => {
            if !is_local_key(data, candidate) {
                return Authentication {
                    principal: None,
                    token_to_mark: None,
                };
            }
            let principal = if options.surface == Surface::Mcp {
                Principal::Agent {
                    label: "local CLI".to_owned(),
                    scope: options.agent_scope.token_scope(),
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
                token_to_mark: None,
            };
        }
        PresentedCredential::Session(session) if options.surface == Surface::Api => {
            if let Some(admin) = verify_session(data, session, now) {
                return Authentication {
                    principal: Some(Principal::User {
                        label: admin.username.clone(),
                    }),
                    token_to_mark: None,
                };
            }
        }
        PresentedCredential::Session(_) => {}
    }

    let principal = if options.surface == Surface::Api && !options.auth_enabled {
        Some(Principal::User {
            label: "local".to_owned(),
        })
    } else {
        None
    };
    Authentication {
        principal,
        token_to_mark: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::file::AdminAccount;
    use crate::auth::token::{CreateTokenOptions, CreatedToken, create_token};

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
    fn credentials_are_presented_in_priority_order() {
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
            &data,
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
        assert_eq!(auth.token_to_mark, Some(created.info.id.clone()));

        let bad = CredentialValues {
            authorization: Some("Bearer not-a-token"),
            local_key: Some("local-key"),
            session: None,
        };
        let auth = authenticate(
            &data,
            presented_credential(bad),
            AuthenticateOptions {
                auth_enabled: false,
                ..AuthenticateOptions::default()
            },
            NOW,
        );
        assert_eq!(auth.principal, None);
        assert_eq!(auth.token_to_mark, None);

        let empty_bearer = CredentialValues {
            authorization: Some("Bearer "),
            local_key: Some("local-key"),
            ..CredentialValues::default()
        };
        assert_eq!(
            authenticate(
                &data,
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
                &data,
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
        let data = file();
        let values = CredentialValues {
            local_key: Some("local-key"),
            ..CredentialValues::default()
        };
        assert_eq!(
            authenticate(
                &data,
                presented_credential(values),
                AuthenticateOptions::default(),
                NOW
            )
            .principal,
            Some(Principal::User {
                label: "local CLI".to_owned()
            })
        );

        for (scope, expected) in [
            (AgentScope::Read, TokenScope::Read),
            (AgentScope::Write, TokenScope::Write),
        ] {
            let auth = authenticate(
                &data,
                presented_credential(values),
                AuthenticateOptions {
                    surface: Surface::Mcp,
                    agent_scope: scope,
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
    fn sessions_and_the_auth_off_default_apply_only_outside_mcp() {
        let data = file();
        let issued = crate::auth::session::issue_session(&data, 30, NOW).expect("issues");
        let session = CredentialValues {
            session: Some(&issued),
            ..CredentialValues::default()
        };
        assert_eq!(
            authenticate(
                &data,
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
                &data,
                presented_credential(session),
                AuthenticateOptions {
                    surface: Surface::Mcp,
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
                &data,
                presented_credential(session),
                AuthenticateOptions {
                    surface: Surface::Mcp,
                    auth_enabled: false,
                    agent_scope: AgentScope::Read,
                },
                NOW
            )
            .principal,
            None
        );

        let none = CredentialValues::default();
        assert_eq!(
            authenticate(
                &data,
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
                &data,
                presented_credential(none),
                AuthenticateOptions::default(),
                NOW
            )
            .principal,
            None
        );
        assert_eq!(
            authenticate(
                &data,
                presented_credential(none),
                AuthenticateOptions {
                    surface: Surface::Mcp,
                    auth_enabled: false,
                    agent_scope: AgentScope::Read,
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
                &data,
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

    fn user() -> Principal {
        Principal::User {
            label: "admin".to_owned(),
        }
    }

    fn agent(scope: TokenScope, connections: TokenConnections) -> Principal {
        Principal::Agent {
            label: "bot".to_owned(),
            scope,
            connections,
            token_id: Some("abcd1234".to_owned()),
        }
    }

    fn all(scope: TokenScope) -> Principal {
        agent(scope, TokenConnections::All)
    }

    #[test]
    fn header_names_are_the_wire_names() {
        assert_eq!(LOCAL_KEY_HEADER, "x-powview-local-key");
        assert_eq!(AGENT_SCOPE_HEADER, "x-powview-agent-scope");
    }

    #[test]
    fn access_serializes_as_the_wire_values() {
        assert_eq!(
            serde_json::to_string(&Access::None).expect("serializes"),
            "\"none\""
        );
        assert_eq!(
            serde_json::to_string(&Access::Read).expect("serializes"),
            "\"read\""
        );
        assert_eq!(
            serde_json::to_string(&Access::Write).expect("serializes"),
            "\"write\""
        );
    }

    #[test]
    fn users_follow_only_the_read_only_flag() {
        let user = user();
        assert_eq!(
            user.effective_access("c1", false, AiAccess::Write),
            Access::Write
        );
        assert_eq!(
            user.effective_access("c1", true, AiAccess::Write),
            Access::Read
        );
    }

    #[test]
    fn users_ignore_ai_access_including_off() {
        let user = user();
        assert_eq!(
            user.effective_access("c1", false, AiAccess::Off),
            Access::Write
        );
        assert_eq!(
            user.effective_access("c1", false, AiAccess::Read),
            Access::Write
        );
        assert_eq!(
            user.effective_access("c1", true, AiAccess::Off),
            Access::Read
        );
    }

    #[test]
    fn agents_with_ai_access_off_have_no_access_whatever_the_scope() {
        for scope in [TokenScope::Read, TokenScope::Write, TokenScope::Admin] {
            assert_eq!(
                all(scope).effective_access("c1", false, AiAccess::Off),
                Access::None
            );
            assert_eq!(
                all(scope).effective_access("c1", true, AiAccess::Off),
                Access::None
            );
        }
    }

    #[test]
    fn agents_with_ai_access_read_are_capped_at_read() {
        for scope in [TokenScope::Read, TokenScope::Write, TokenScope::Admin] {
            assert_eq!(
                all(scope).effective_access("c1", false, AiAccess::Read),
                Access::Read
            );
            assert_eq!(
                all(scope).effective_access("c1", true, AiAccess::Read),
                Access::Read
            );
        }
    }

    #[test]
    fn read_scope_is_read_only_even_when_ai_access_is_write() {
        assert_eq!(
            all(TokenScope::Read).effective_access("c1", false, AiAccess::Write),
            Access::Read
        );
    }

    #[test]
    fn write_and_admin_scopes_write_when_everything_allows_it() {
        for scope in [TokenScope::Write, TokenScope::Admin] {
            assert_eq!(
                all(scope).effective_access("c1", false, AiAccess::Write),
                Access::Write
            );
        }
    }

    #[test]
    fn the_read_only_flag_caps_agents_at_read() {
        for scope in [TokenScope::Read, TokenScope::Write, TokenScope::Admin] {
            assert_eq!(
                all(scope).effective_access("c1", true, AiAccess::Write),
                Access::Read
            );
        }
    }

    #[test]
    fn tokens_limited_to_other_connections_have_no_access() {
        let limited = agent(
            TokenScope::Admin,
            TokenConnections::Ids(vec!["c2".to_owned()]),
        );
        assert_eq!(
            limited.effective_access("c1", false, AiAccess::Write),
            Access::None
        );
        let listed = agent(
            TokenScope::Write,
            TokenConnections::Ids(vec!["c1".to_owned(), "c2".to_owned()]),
        );
        assert_eq!(
            listed.effective_access("c1", false, AiAccess::Write),
            Access::Write
        );
        let others = agent(
            TokenScope::Write,
            TokenConnections::Ids(vec!["c2".to_owned(), "c3".to_owned()]),
        );
        assert_eq!(
            others.effective_access("c1", false, AiAccess::Write),
            Access::None
        );
    }

    #[test]
    fn listed_connections_still_obey_ai_access() {
        let listed = agent(
            TokenScope::Write,
            TokenConnections::Ids(vec!["c1".to_owned()]),
        );
        assert_eq!(
            listed.effective_access("c1", false, AiAccess::Read),
            Access::Read
        );
        assert_eq!(
            listed.effective_access("c1", false, AiAccess::Off),
            Access::None
        );
    }

    #[test]
    fn connections_are_managed_by_users_and_admin_scope_agents() {
        assert!(user().can_manage_connections());
        assert!(all(TokenScope::Admin).can_manage_connections());
        assert!(!all(TokenScope::Write).can_manage_connections());
        assert!(!all(TokenScope::Read).can_manage_connections());
    }

    #[test]
    fn tokens_are_for_users_only() {
        assert!(user().can_manage_tokens());
        assert!(!all(TokenScope::Admin).can_manage_tokens());
        assert!(!all(TokenScope::Write).can_manage_tokens());
        assert!(!all(TokenScope::Read).can_manage_tokens());
    }
}
