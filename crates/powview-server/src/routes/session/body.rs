//! The bodies of the browser sign-in. serde checks their shape; the handlers check the values
//! (the rules for the username and the length of the password).

use serde::Deserialize;
use utoipa::ToSchema;

/// The sign-in and setup body.
#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct Credentials {
    /// The admin username, trimmed by the handler; 1 to 64 characters.
    pub username: String,
    /// The password.
    pub password: String,
}

/// The password change body.
#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct PasswordChange {
    /// The current password.
    pub current: String,
    /// The new password; at least 8 characters.
    pub next: String,
}
