//! The process-wide auth state: `auth.json`, sessions, tokens, the local key
//! and the sign-in rate limiter.
//!
//! Port of `src/server/auth.server.ts` on top of `powview-core`'s `auth`,
//! `auth_file` and `session` modules. The file is loaded once (and created on
//! a fresh start), then kept in memory like the reference's module cache; every
//! write goes through the same mutex, so concurrent requests cannot interleave
//! a read-modify-write.
//!
//! The reference reads `POWVIEW_AUTH`, `POWVIEW_SESSION_DAYS` and
//! `POWVIEW_ADMIN_USER` on every use. This store captures them at startup with
//! the rest of the configuration; the values only change between restarts in
//! practice.

use std::path::{Path, PathBuf};

use powview_core::auth::{
    self, ChangePasswordError, LoginLimiter, PasswordError, PasswordHashError, SeedAdminOutcome,
    SetupError as CoreSetupError,
};
use powview_core::auth_file::ApiTokenInfo;
use powview_core::auth_file::{self, AuthFile, AuthFileError};
use powview_core::session::{self, IssuedSession};
use powview_core::text::{javascript_length, javascript_trim};
use powview_core::token::{
    self, AuthenticateOptions, Authentication, CreateTokenOptions, CreatedToken, CredentialValues,
    Principal, TokenError,
};
use serde::Serialize;
use tokio::sync::Mutex;
use utoipa::ToSchema;

/// The sign-in state returned by `GET /api/auth/state`, exactly the
/// reference's `AuthState`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AuthState {
    /// Whether browser sign-in is enabled (`POWVIEW_AUTH != "off"`).
    pub auth_enabled: bool,
    /// Whether auth is enabled and no admin account exists yet.
    pub setup_required: bool,
    /// Whether this request is signed in (or auth is off).
    pub authenticated: bool,
    /// The admin username when signed in, otherwise `null`.
    pub username: Option<String>,
}

/// Settings the store needs from the environment. Captured at startup.
#[derive(Debug, Clone)]
pub struct AuthSettings {
    /// `POWVIEW_AUTH != "off"`.
    pub enabled: bool,
    /// `POWVIEW_SESSION_DAYS`, already parsed; sessions use
    /// `session_days * 86400` seconds.
    pub session_days: f64,
    /// Raw `POWVIEW_ADMIN_USER` (or the default), cleaned when it is used.
    pub admin_user: Option<String>,
}

/// Reading, creating or writing `auth.json` failed, including a failed
/// blocking task.
#[derive(Debug)]
pub enum AuthStoreError {
    /// `auth.json` could not be read or written.
    File(AuthFileError),
    /// The blocking task that touched the file panicked or was cancelled.
    Task(tokio::task::JoinError),
}

impl std::fmt::Display for AuthStoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File(error) => error.fmt(formatter),
            Self::Task(error) => write!(formatter, "auth task failed: {error}"),
        }
    }
}

impl std::error::Error for AuthStoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::File(error) => Some(error),
            Self::Task(error) => Some(error),
        }
    }
}

impl From<AuthFileError> for AuthStoreError {
    fn from(error: AuthFileError) -> Self {
        Self::File(error)
    }
}

/// Starting the server failed because the auth store could not be loaded.
#[derive(Debug)]
pub enum StartupError {
    /// `auth.json` could not be read, created or written.
    Store(AuthStoreError),
    /// `POWVIEW_ADMIN_USER` is invalid, so the environment admin could not be
    /// seeded.
    Setup(CoreSetupError),
}

impl std::fmt::Display for StartupError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(error) => write!(formatter, "could not load auth.json: {error}"),
            Self::Setup(error) => {
                write!(formatter, "could not create the environment admin: {error}")
            }
        }
    }
}

impl std::error::Error for StartupError {}

/// Resetting the admin password failed.
#[derive(Debug)]
pub enum ResetPasswordError {
    /// The new password is too short or could not be hashed.
    Password(PasswordHashError),
    /// `POWVIEW_ADMIN_USER` is empty or too long.
    Username,
    /// The auth file could not be saved.
    Store(AuthStoreError),
}

impl std::fmt::Display for ResetPasswordError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Password(error) => error.fmt(formatter),
            Self::Username => formatter.write_str("Username must be 1-64 characters."),
            Self::Store(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for ResetPasswordError {}

/// A sign-in was refused.
#[derive(Debug)]
pub enum SignInError {
    /// `POWVIEW_AUTH=off`.
    Disabled,
    /// Too many recent failures from this address.
    RateLimited(powview_core::auth::RateLimitError),
    /// The username or password did not match.
    WrongCredentials,
    /// The stored password hash is malformed.
    Password(PasswordError),
    /// The session or file could not be produced.
    Store(AuthStoreError),
    /// A session could not be issued.
    Session(powview_core::session::SessionError),
}

impl std::fmt::Display for SignInError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disabled => formatter.write_str("Sign-in is turned off (POWVIEW_AUTH=off)."),
            Self::RateLimited(error) => error.fmt(formatter),
            Self::WrongCredentials => formatter.write_str("Wrong username or password."),
            Self::Password(error) => error.fmt(formatter),
            Self::Store(error) => error.fmt(formatter),
            Self::Session(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for SignInError {}

/// Creating the first admin through the setup flow failed.
#[derive(Debug)]
pub enum SetupFlowError {
    /// `POWVIEW_AUTH=off`.
    Disabled,
    /// An admin account already exists.
    AlreadySetUp,
    /// The username or password is invalid.
    Setup(CoreSetupError),
    /// The file could not be saved.
    Store(AuthStoreError),
    /// A session could not be issued.
    Session(powview_core::session::SessionError),
}

impl std::fmt::Display for SetupFlowError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disabled => formatter.write_str("Sign-in is turned off (POWVIEW_AUTH=off)."),
            Self::AlreadySetUp => {
                formatter.write_str("An admin account already exists. Sign in instead.")
            }
            Self::Setup(error) => error.fmt(formatter),
            Self::Store(error) => error.fmt(formatter),
            Self::Session(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for SetupFlowError {}

/// Changing the signed-in admin's password failed.
#[derive(Debug)]
pub enum OwnPasswordError {
    /// `POWVIEW_AUTH=off`.
    Disabled,
    /// The session is missing or invalid.
    NotSignedIn,
    /// The current password is wrong, or the new one is invalid.
    Change(ChangePasswordError),
    /// The file could not be saved.
    Store(AuthStoreError),
    /// A session could not be issued.
    Session(powview_core::session::SessionError),
}

impl std::fmt::Display for OwnPasswordError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disabled => formatter.write_str("Sign-in is turned off (POWVIEW_AUTH=off)."),
            Self::NotSignedIn => formatter.write_str("Sign in to change the password."),
            Self::Change(error) => error.fmt(formatter),
            Self::Store(error) => error.fmt(formatter),
            Self::Session(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for OwnPasswordError {}

/// Creating, listing or revoking an API token failed.
#[derive(Debug)]
pub enum TokenStoreError {
    /// The token input or id is invalid.
    Token(TokenError),
    /// `auth.json` could not be saved.
    Store(AuthStoreError),
}

impl std::fmt::Display for TokenStoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Token(error) => error.fmt(formatter),
            Self::Store(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for TokenStoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Token(error) => Some(error),
            Self::Store(error) => Some(error),
        }
    }
}

/// The loaded `auth.json` and the in-memory login limiter.
pub struct AuthStore {
    path: PathBuf,
    file: Mutex<AuthFile>,
    limiter: Mutex<LoginLimiter>,
    settings: AuthSettings,
}

impl std::fmt::Debug for AuthStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AuthStore")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl AuthStore {
    /// Loads `path`, creating a fresh file when it is missing, then seeds the
    /// environment admin exactly like `loadAuthFile`.
    ///
    /// # Errors
    /// [`StartupError`] when the file cannot be read/created/saved, or when
    /// `POWVIEW_ADMIN_USER` is invalid while an environment password is set.
    pub async fn open(path: PathBuf, settings: AuthSettings) -> Result<Self, StartupError> {
        let load_path = path.clone();
        let (mut file, created) =
            tokio::task::spawn_blocking(move || auth_file::load_or_create(&load_path))
                .await
                .map_err(|error| StartupError::Store(AuthStoreError::Task(error)))?
                .map_err(|error| StartupError::Store(AuthStoreError::File(error)))?;
        if created {
            persist(&path, &file).await.map_err(StartupError::Store)?;
        }
        let seed_path = path.clone();
        let (file, outcome) = tokio::task::spawn_blocking(move || {
            let outcome = auth::seed_admin_from_env(&mut file)?;
            Ok::<_, CoreSetupError>((file, outcome))
        })
        .await
        .map_err(|error| StartupError::Store(AuthStoreError::Task(error)))?
        .map_err(StartupError::Setup)?;
        if matches!(outcome, SeedAdminOutcome::Created { .. }) {
            persist(&seed_path, &file)
                .await
                .map_err(StartupError::Store)?;
        }

        match outcome {
            SeedAdminOutcome::PasswordTooShort => tracing::warn!(
                "[powview] POWVIEW_ADMIN_PASSWORD must be at least 8 characters; no admin created"
            ),
            SeedAdminOutcome::Created { username } => tracing::info!(
                "[powview] created admin account \"{username}\" from POWVIEW_ADMIN_PASSWORD"
            ),
            SeedAdminOutcome::NoPassword | SeedAdminOutcome::AdminExists => {}
        }

        Ok(Self {
            path,
            file: Mutex::new(file),
            limiter: Mutex::new(LoginLimiter::new()),
            settings,
        })
    }

    /// Where `auth.json` lives.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The `GET /api/auth/state` answer for a session cookie value.
    pub async fn state(&self, session: Option<&str>) -> AuthState {
        let file = self.file.lock().await;
        state_from(&file, self.settings.enabled, session, now_ms() as f64)
    }

    /// Whether setup is still required.
    pub async fn is_setup_required(&self) -> bool {
        let file = self.file.lock().await;
        self.settings.enabled && file.admin.is_none()
    }

    /// Whether a session token is valid right now.
    pub async fn verify_session(&self, session: Option<&str>) -> bool {
        let file = self.file.lock().await;
        session::verify_session(&file, session, now_ms() as f64)
    }

    /// Whether a candidate is the local key.
    pub async fn is_local_key(&self, candidate: &str) -> bool {
        let file = self.file.lock().await;
        token::is_local_key(&file, candidate)
    }

    /// Issues a session for the current admin.
    fn issue_session_locked(
        &self,
        file: &AuthFile,
    ) -> Result<IssuedSession, powview_core::session::SessionError> {
        session::issue_session(
            file,
            self.settings.session_days * session::SECONDS_PER_DAY,
            now_ms() as f64,
        )
    }

    /// Checks a sign-in and starts a session, like `signIn`.
    ///
    /// # Errors
    /// [`SignInError`] for a disabled sign-in, the rate limit, wrong
    /// credentials, a malformed stored hash, or a storage/session failure.
    pub async fn sign_in(
        &self,
        username: &str,
        password: &str,
        ip: &str,
    ) -> Result<IssuedSession, SignInError> {
        if !self.settings.enabled {
            return Err(SignInError::Disabled);
        }
        let now = now_ms();
        {
            let mut limiter = self.limiter.lock().await;
            limiter.check(ip, now).map_err(SignInError::RateLimited)?;
        }
        let admin = {
            let file = self.file.lock().await;
            file.admin.clone()
        };
        let password_ok = match &admin {
            Some(admin) => {
                let hash = admin.password_hash.clone();
                let password = password.to_owned();
                tokio::task::spawn_blocking(move || auth::verify_password(&password, &hash))
                    .await
                    .map_err(|error| SignInError::Store(AuthStoreError::Task(error)))?
                    .map_err(SignInError::Password)?
            }
            None => false,
        };
        let username_ok = admin.is_some_and(|admin| javascript_trim(username) == admin.username);
        let success = password_ok && username_ok;
        {
            let mut limiter = self.limiter.lock().await;
            if success {
                limiter.clear(ip);
            } else {
                limiter.record_failure(ip, now);
            }
        }
        if !success {
            return Err(SignInError::WrongCredentials);
        }
        let file = self.file.lock().await;
        self.issue_session_locked(&file)
            .map_err(SignInError::Session)
    }

    /// Creates the first admin and starts a session for it, like
    /// `setUpFirstAdmin`.
    ///
    /// # Errors
    /// [`SetupFlowError`] for a disabled sign-in, an existing admin, invalid
    /// input, or a storage/session failure.
    pub async fn set_up_first_admin(
        &self,
        username: &str,
        password: &str,
    ) -> Result<IssuedSession, SetupFlowError> {
        if !self.settings.enabled {
            return Err(SetupFlowError::Disabled);
        }
        let mut file = self.file.lock().await;
        if file.admin.is_some() {
            return Err(SetupFlowError::AlreadySetUp);
        }
        let username = username.to_owned();
        let password = password.to_owned();
        let result = {
            let mut working = file.clone();
            let setup = tokio::task::spawn_blocking(move || {
                auth::setup_admin(&mut working, &username, &password).map(|()| working)
            })
            .await
            .map_err(|error| SetupFlowError::Store(AuthStoreError::Task(error)))?;
            match setup {
                Ok(working) => working,
                Err(CoreSetupError::AlreadyExists) => return Err(SetupFlowError::AlreadySetUp),
                Err(error) => return Err(SetupFlowError::Setup(error)),
            }
        };
        *file = result;
        persist(&self.path, &file)
            .await
            .map_err(SetupFlowError::Store)?;
        self.issue_session_locked(&file)
            .map_err(SetupFlowError::Session)
    }

    /// Resets the admin password with the local key, like
    /// `resetAdminPassword`. Creates the admin when there is none.
    ///
    /// # Errors
    /// [`ResetPasswordError`] for a short password, an invalid admin username,
    /// or a storage failure.
    pub async fn reset_password(&self, password: &str) -> Result<(), ResetPasswordError> {
        let password = password.to_owned();
        let hash = tokio::task::spawn_blocking(move || auth::hash_password(&password))
            .await
            .map_err(|error| ResetPasswordError::Store(AuthStoreError::Task(error)))?
            .map_err(ResetPasswordError::Password)?;
        let mut file = self.file.lock().await;
        match file.admin.as_mut() {
            Some(admin) => {
                admin.password_hash = hash;
                admin.session_version = admin.session_version.saturating_add(1);
            }
            None => {
                let username = match &self.settings.admin_user {
                    Some(value) => {
                        clean_username(value).map_err(|()| ResetPasswordError::Username)?
                    }
                    None => "admin".to_owned(),
                };
                file.admin = Some(auth_file::AdminAccount {
                    username,
                    password_hash: hash,
                    session_version: 1,
                });
            }
        }
        persist(&self.path, &file)
            .await
            .map_err(ResetPasswordError::Store)
    }

    /// Changes the signed-in admin's password and returns its replacement
    /// session, like `changeOwnPassword`.
    ///
    /// # Errors
    /// [`OwnPasswordError`] for a disabled sign-in, an invalid session, a wrong
    /// current password, an invalid new password, or a storage/session failure.
    pub async fn change_own_password(
        &self,
        session: Option<&str>,
        current: &str,
        next: &str,
    ) -> Result<IssuedSession, OwnPasswordError> {
        if !self.settings.enabled {
            return Err(OwnPasswordError::Disabled);
        }
        let mut file = self.file.lock().await;
        if !session::verify_session(&file, session, now_ms() as f64) {
            return Err(OwnPasswordError::NotSignedIn);
        }
        let current = current.to_owned();
        let next = next.to_owned();
        let result = {
            let mut working = file.clone();
            let change = tokio::task::spawn_blocking(move || {
                auth::change_password(&mut working, &current, &next).map(|()| working)
            })
            .await
            .map_err(|error| OwnPasswordError::Store(AuthStoreError::Task(error)))?;
            change.map_err(OwnPasswordError::Change)?
        };
        *file = result;
        persist(&self.path, &file)
            .await
            .map_err(OwnPasswordError::Store)?;
        self.issue_session_locked(&file)
            .map_err(OwnPasswordError::Session)
    }

    /// The stored API tokens, newest first, like `listApiTokens`.
    pub async fn list_api_tokens(&self) -> Vec<ApiTokenInfo> {
        let file = self.file.lock().await;
        token::list_tokens(&file)
    }

    /// Creates an API token and saves `auth.json`, like `createApiToken`.
    ///
    /// The full token is returned once and never stored; the file keeps only
    /// its SHA-256.
    ///
    /// # Errors
    /// [`TokenStoreError`] for invalid options or a write failure.
    pub async fn create_api_token(
        &self,
        options: CreateTokenOptions,
    ) -> Result<CreatedToken, TokenStoreError> {
        let mut file = self.file.lock().await;
        let created =
            token::create_token(&mut file, options, now_ms()).map_err(TokenStoreError::Token)?;
        persist(&self.path, &file)
            .await
            .map_err(TokenStoreError::Store)?;
        Ok(created)
    }

    /// Revokes an API token and saves `auth.json`, like `revokeApiToken`.
    ///
    /// # Errors
    /// [`TokenStoreError`] when no token has this id or the file cannot be
    /// saved.
    pub async fn revoke_api_token(&self, id: &str) -> Result<(), TokenStoreError> {
        let mut file = self.file.lock().await;
        token::revoke_token(&mut file, id).map_err(TokenStoreError::Token)?;
        persist(&self.path, &file)
            .await
            .map_err(TokenStoreError::Store)
    }

    /// Resolves the credentials of one request, like `authenticate`.
    ///
    /// `mcp` and `agent_scope` follow [`AuthenticateOptions`]; the auth-enabled
    /// flag comes from the store's settings. A token's `lastUsedAt` is saved
    /// without delaying the request, and a save failure only logs a warning.
    pub async fn authenticate(
        &self,
        values: CredentialValues<'_>,
        mcp: bool,
        agent_scope: Option<&str>,
    ) -> Result<Option<Principal>, AuthStoreError> {
        let presented = token::presented_credential(values);
        let mut file = self.file.lock().await;
        let result = token::authenticate(
            &mut file,
            presented,
            AuthenticateOptions {
                mcp,
                auth_enabled: self.settings.enabled,
                agent_scope,
            },
            now_ms(),
        );
        let Authentication {
            principal,
            token_last_used_changed,
        } = result;
        if token_last_used_changed {
            let snapshot = file.clone();
            let path = self.path.clone();
            tokio::spawn(async move {
                if let Err(error) = persist(&path, &snapshot).await {
                    tracing::warn!("[powview] could not save token use: {error}");
                }
            });
        }
        Ok(principal)
    }
}

/// The pure `authState` computation, split out for tests.
pub fn state_from(
    file: &AuthFile,
    auth_enabled: bool,
    session_token: Option<&str>,
    now_ms: f64,
) -> AuthState {
    let setup_required = auth_enabled && file.admin.is_none();
    let mut authenticated = !auth_enabled;
    let mut username = None;
    if auth_enabled && !setup_required && session::verify_session(file, session_token, now_ms) {
        authenticated = true;
        username = file.admin.as_ref().map(|admin| admin.username.clone());
    }
    AuthState {
        auth_enabled,
        setup_required,
        authenticated,
        username,
    }
}

/// The username rule from `envAdminUsername`: trimmed, 1-64 JavaScript
/// characters.
fn clean_username(value: &str) -> Result<String, ()> {
    let name = javascript_trim(value);
    if name.is_empty() || javascript_length(name) > 64 {
        Err(())
    } else {
        Ok(name.to_owned())
    }
}

/// Writes the auth file on a blocking thread.
async fn persist(path: &Path, file: &AuthFile) -> Result<(), AuthStoreError> {
    let path = path.to_owned();
    let file = file.clone();
    tokio::task::spawn_blocking(move || auth_file::save(&path, &file))
        .await
        .map_err(AuthStoreError::Task)?
        .map_err(AuthStoreError::File)
}

/// `Date.now()`, in milliseconds. A clock before the epoch counts as 0.
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usernames_are_cleaned_like_the_reference() {
        assert_eq!(clean_username("  admin  "), Ok("admin".to_owned()));
        assert_eq!(clean_username(""), Err(()));
        assert_eq!(clean_username("   "), Err(()));
        assert_eq!(clean_username(&"a".repeat(64)), Ok("a".repeat(64)));
        assert_eq!(clean_username(&"a".repeat(65)), Err(()));
    }
}
