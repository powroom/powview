//! Who is calling, and what they may do with each connection.
//!
//! The `access.server.ts` surface. Users (the signed-in admin, or the local
//! CLI) are trusted with the connection's own `readOnly` flag; agents (API
//! tokens, MCP clients) are limited by scope, the connection's AI setting and
//! `readOnly`.
//!
//! The decision logic (principal, effective access, management rights and
//! credential resolution) already lives in [`crate::token`], ported by an
//! earlier phase; this module re-exports it instead of duplicating it. Only
//! the header names are new here. Credential extraction from a `Request`
//! stays with the HTTP phase.

pub use crate::token::{Access, Principal};

/// The local-key header, like `LOCAL_KEY_HEADER`.
pub const LOCAL_KEY_HEADER: &str = "x-powview-local-key";
/// The MCP agent-scope header: `write` for a writing bridge, anything else
/// (or absent) for read. Not exported by the reference, but the HTTP phase
/// needs the name to extract the value.
pub const AGENT_SCOPE_HEADER: &str = "x-powview-agent-scope";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth_file::{TokenConnections, TokenScope};
    use crate::types::AiAccess;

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
    fn header_names_match_the_reference() {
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
    fn tokens_and_audit_are_for_users_only() {
        assert!(user().can_manage_tokens());
        assert!(!all(TokenScope::Admin).can_manage_tokens());
        assert!(!all(TokenScope::Write).can_manage_tokens());
        assert!(!all(TokenScope::Read).can_manage_tokens());
    }
}
