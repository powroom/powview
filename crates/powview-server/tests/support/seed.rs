//! Auth files and states for the tests that need an API token besides the admin.

use powview_core::auth::file::{AuthFile, TokenConnections, TokenScope};
use powview_server::{ApiState, ServerConfig};

use super::{TestDir, create_token, save_auth, seed_admin, state_with};

/// Writes an auth file with the admin and, when `with_token` is set, one API token that the
/// test can send. Returns the file and the token.
pub async fn seed_auth(dir: &TestDir, with_token: bool) -> (AuthFile, Option<String>) {
    let mut file = seed_admin(dir).await;
    let token = with_token
        .then(|| create_token(&mut file, "Agent", TokenScope::Read, TokenConnections::All).token);
    save_auth(dir, &file);
    (file, token)
}

/// [`seed_auth`], then a state over `dir` with the configuration `adjust` sets.
pub async fn state_with_auth(
    dir: &TestDir,
    with_token: bool,
    adjust: impl FnOnce(&mut ServerConfig),
) -> (ApiState, AuthFile, Option<String>) {
    let (file, token) = seed_auth(dir, with_token).await;
    let state = state_with(dir, adjust).await;
    (state, file, token)
}
