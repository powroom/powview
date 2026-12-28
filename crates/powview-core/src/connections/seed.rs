//! The connections that `POWVIEW_CONNECTIONS` gives a new data folder.
//!
//! The variable is read only when `connections.json` does not exist yet. Its passwords are plain
//! text, and they are encrypted with the same key as the saved ones.

use crate::config::{self, DataSettings};
use crate::connections::store::{StoreError, seal_at_load};
use crate::connections::types::{
    AiAccess, CONNECTION_COLORS, ConnectionColor, ConnectionConfig, default_connection_name,
};
use crate::connections::url::{DEFAULT_SSL, DEFAULT_USER, parse_connection_url};
use crate::id::new_id;
use crate::time::Timestamp;

/// The connections of `POWVIEW_CONNECTIONS`: one per line (or separated by `;`), either a plain URL
/// or `Name=postgresql://user:pass@host:5432/db`. Only used when no connections file exists yet.
/// An entry that is not a valid URL is skipped, and its text is never logged.
pub(super) fn seed_connections(
    context: &DataSettings,
) -> Result<Vec<ConnectionConfig>, StoreError> {
    let colors: Vec<ConnectionColor> = CONNECTION_COLORS
        .into_iter()
        .filter(|color| *color != ConnectionColor::Neutral)
        .collect();
    let mut out: Vec<ConnectionConfig> = Vec::new();
    for seed in config::connection_seeds(context.connections_seed()) {
        let Some(parsed) = parse_connection_url(&seed.url) else {
            // Never print the entry or any part of it: a password can contain
            // "/" and slip past any masking.
            tracing::warn!(
                "[powview] ignoring invalid connection #{} in POWVIEW_CONNECTIONS (passwords are not printed; check its postgres:// URL)",
                seed.number
            );
            continue;
        };
        let name = seed
            .name
            .clone()
            .unwrap_or_else(|| default_connection_name(&parsed.database, &parsed.host));
        let password = seal_at_load(context, parsed.password.as_deref())?;
        let id = new_id(|candidate: &str| out.iter().any(|connection| connection.id == candidate))
            .map_err(StoreError::Random)?;
        out.push(ConnectionConfig {
            id,
            name,
            color: colors[out.len() % colors.len()],
            host: parsed.host,
            port: parsed.port,
            database: parsed.database,
            user: parsed.user.unwrap_or_else(|| DEFAULT_USER.to_owned()),
            password,
            password_env: None,
            ssl: parsed.ssl.unwrap_or(DEFAULT_SSL),
            read_only: false,
            production: false,
            ai_access: AiAccess::Read,
            ssh: None,
            managed: false,
            created_at: Timestamp::now(),
            last_used_at: None,
        });
    }
    Ok(out)
}
