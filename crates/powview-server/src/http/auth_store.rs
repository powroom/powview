//! The process-wide auth state: `auth.json`, sessions, tokens, the local key
//! and the sign-in rate limiter.
//!
//! Built on `powview-core`'s `auth` modules. The file is loaded once (and created on a fresh
//! start), then kept in memory for the life of the process. Requests read the last saved state.
//! A change runs on a blocking thread from its first step to its last: it saves `auth.json`, and
//! only then replaces the state that requests read. A request that goes away does not stop a
//! change, so the file and the memory never end up apart.
//!
//! `POWVIEW_AUTH`, `POWVIEW_SESSION_DAYS` and `POWVIEW_ADMIN_USER` are captured
//! at startup with the rest of the configuration, so changing them takes a
//! restart.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Instant;

use chrono::{DateTime, Utc};
use powview_core::auth::file::ApiTokenInfo;
use powview_core::auth::file::{self, AuthFile, AuthFileError};
use powview_core::auth::limiter::{ClientNetwork, LoginLimiter, RateLimitError};
use powview_core::auth::password::{
    self, ChangePasswordError, PasswordError, PasswordHashError, SeedAdminOutcome,
    SetupError as CoreSetupError,
};
use powview_core::auth::principal::{
    self, AgentScope, AuthenticateOptions, CredentialValues, Principal, Surface,
};
use powview_core::auth::session;
use powview_core::auth::token::{self, CreateTokenOptions, CreatedToken, TokenError};
use powview_core::config::SecretValue;
use serde::{Deserialize, Serialize};
use tokio_util::task::TaskTracker;
use utoipa::ToSchema;

/// The message of every answer while sign-in is off, with `POWVIEW_AUTH=off`.
const SIGN_IN_OFF: &str = "Sign-in is turned off (POWVIEW_AUTH=off).";

/// The sign-in state returned by `GET /api/auth/state`. The client's `AuthState`
/// in `src/lib/types.ts` must match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AuthState {
    /// Whether browser sign-in is enabled (`POWVIEW_AUTH` is not `off`).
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
    /// `POWVIEW_AUTH`: `off` turns browser sign-in off.
    pub enabled: bool,
    /// `POWVIEW_SESSION_DAYS`: the session lifetime in whole days, which is the token expiry.
    pub session_days: u32,
    /// `POWVIEW_ADMIN_USER`, already validated at startup. Names the admin that
    /// environment seeding or a password reset creates.
    pub admin_user: String,
    /// `POWVIEW_ADMIN_PASSWORD`, used to create the admin when none exists.
    pub admin_password: Option<SecretValue>,
}

/// Reading, creating or writing `auth.json` failed, or a change was stopped before it ran.
#[derive(Debug)]
pub enum AuthStoreError {
    /// `auth.json` could not be read or written.
    File(AuthFileError),
    /// The runtime shut down before the change ran. Nothing was written.
    Interrupted,
}

impl std::fmt::Display for AuthStoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File(error) => error.fmt(formatter),
            Self::Interrupted => {
                formatter.write_str("The server shut down before the change to auth.json ran.")
            }
        }
    }
}

impl std::error::Error for AuthStoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::File(error) => Some(error),
            Self::Interrupted => None,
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
    /// No admin exists and `POWVIEW_ADMIN_PASSWORD` is too short or could not be hashed.
    EnvironmentAdmin(PasswordHashError),
}

impl std::fmt::Display for StartupError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(error) => write!(formatter, "could not load auth.json: {error}"),
            Self::EnvironmentAdmin(error) => {
                write!(
                    formatter,
                    "could not create the admin from POWVIEW_ADMIN_PASSWORD: {error}"
                )
            }
        }
    }
}

impl std::error::Error for StartupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(error) => Some(error),
            Self::EnvironmentAdmin(error) => Some(error),
        }
    }
}

impl From<AuthStoreError> for StartupError {
    fn from(error: AuthStoreError) -> Self {
        Self::Store(error)
    }
}

/// Resetting the admin password failed.
#[derive(Debug)]
pub(crate) enum ResetPasswordError {
    /// The new password is too short or could not be hashed.
    Password(PasswordHashError),
    /// The admin's session version cannot grow, so the change was refused.
    Change(ChangePasswordError),
    /// The auth file could not be saved.
    Store(AuthStoreError),
}

impl std::fmt::Display for ResetPasswordError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Password(error) => error.fmt(formatter),
            Self::Change(error) => error.fmt(formatter),
            Self::Store(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for ResetPasswordError {}

impl From<AuthStoreError> for ResetPasswordError {
    fn from(error: AuthStoreError) -> Self {
        Self::Store(error)
    }
}

/// A sign-in was refused.
#[derive(Debug)]
pub enum SignInError {
    /// `POWVIEW_AUTH=off`.
    Disabled,
    /// Too many recent failures of this client.
    RateLimited(RateLimitError),
    /// The username or password did not match.
    WrongCredentials,
    /// The stored password hash is malformed.
    Password(PasswordError),
    /// The session or file could not be produced.
    Store(AuthStoreError),
    /// A session could not be issued.
    Session(powview_core::auth::session::SessionError),
}

impl std::fmt::Display for SignInError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disabled => formatter.write_str(SIGN_IN_OFF),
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
    Session(powview_core::auth::session::SessionError),
}

impl std::fmt::Display for SetupFlowError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disabled => formatter.write_str(SIGN_IN_OFF),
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

impl From<AuthStoreError> for SetupFlowError {
    fn from(error: AuthStoreError) -> Self {
        Self::Store(error)
    }
}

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
    Session(powview_core::auth::session::SessionError),
}

impl std::fmt::Display for OwnPasswordError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disabled => formatter.write_str(SIGN_IN_OFF),
            Self::NotSignedIn => formatter.write_str("Sign in to change the password."),
            Self::Change(error) => error.fmt(formatter),
            Self::Store(error) => error.fmt(formatter),
            Self::Session(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for OwnPasswordError {}

impl From<AuthStoreError> for OwnPasswordError {
    fn from(error: AuthStoreError) -> Self {
        Self::Store(error)
    }
}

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

impl From<AuthStoreError> for TokenStoreError {
    fn from(error: AuthStoreError) -> Self {
        Self::Store(error)
    }
}

/// What a change does with the file after its work ran.
enum Edit<T> {
    /// The file changed: save it, then show it to requests.
    Save(T),
    /// Nothing changed: the file is not written.
    Keep(T),
}

/// The file and its lock, shared with the background saves of token use.
struct Inner {
    path: PathBuf,
    /// What requests read. A change replaces it as a whole, after its file is saved.
    current: RwLock<Arc<AuthFile>>,
    /// Held by a change from its first read until the new state is in `current`.
    changes: Mutex<()>,
}

impl Inner {
    fn new(path: PathBuf, file: AuthFile) -> Self {
        Self {
            path,
            current: RwLock::new(Arc::new(file)),
            changes: Mutex::new(()),
        }
    }

    /// The file as of the last completed change.
    fn snapshot(&self) -> Arc<AuthFile> {
        Arc::clone(&self.current.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// Applies one change to `auth.json`.
    ///
    /// `work` gets a copy of the file, under the `changes` lock. A `Save` writes the copy and then
    /// replaces the state that requests read. An error of `work` or of the save leaves both the
    /// file and the memory as they were. The change runs on a blocking thread from its first step
    /// to its last, so it finishes even when the request that asked for it has gone away.
    async fn change<T, E>(
        self: Arc<Self>,
        work: impl FnOnce(&mut AuthFile) -> Result<Edit<T>, E> + Send + 'static,
    ) -> Result<T, E>
    where
        T: Send + 'static,
        E: From<AuthStoreError> + Send + 'static,
    {
        let result = blocking(move || -> Result<T, E> {
            let _changes = self.changes.lock().unwrap_or_else(PoisonError::into_inner);
            let mut working = (*self.snapshot()).clone();
            match work(&mut working)? {
                Edit::Keep(value) => Ok(value),
                Edit::Save(value) => {
                    file::save(&self.path, &working)
                        .map_err(|error| E::from(AuthStoreError::File(error)))?;
                    *self.current.write().unwrap_or_else(PoisonError::into_inner) =
                        Arc::new(working);
                    Ok(value)
                }
            }
        })
        .await;
        match result {
            Ok(outcome) => outcome,
            Err(error) => Err(E::from(error)),
        }
    }
}

/// Runs blocking work on a blocking thread and waits for it.
///
/// A panic in the work is passed on to the caller. A task that the runtime cancelled before it
/// started did not run, and that is an error.
async fn blocking<T>(work: impl FnOnce() -> T + Send + 'static) -> Result<T, AuthStoreError>
where
    T: Send + 'static,
{
    match tokio::task::spawn_blocking(work).await {
        Ok(value) => Ok(value),
        Err(error) => match error.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(_) => Err(AuthStoreError::Interrupted),
        },
    }
}

/// The checks of sign-in passwords, one after another.
///
/// A check needs 64 MiB of memory and a processor for a moment, and anybody can ask for one. One at
/// a time, many sign-ins cannot use up the machine: the others wait, and there is one account.
#[derive(Default)]
struct PasswordChecks(Arc<tokio::sync::Mutex<()>>);

impl PasswordChecks {
    /// Runs `check` on a blocking thread when the checks before it have ended.
    ///
    /// The check itself keeps the turn, because it goes on when its request goes away.
    async fn run<T>(&self, check: impl FnOnce() -> T + Send + 'static) -> Result<T, AuthStoreError>
    where
        T: Send + 'static,
    {
        let turn = Arc::clone(&self.0).lock_owned().await;
        blocking(move || {
            let _turn = turn;
            check()
        })
        .await
    }
}

/// The loaded `auth.json` and the in-memory login limiter.
pub struct AuthStore {
    inner: Arc<Inner>,
    limiter: Mutex<LoginLimiter>,
    password_checks: PasswordChecks,
    settings: AuthSettings,
    /// The background saves of token use, so they can be waited for.
    background: TaskTracker,
}

impl std::fmt::Debug for AuthStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AuthStore")
            .field("path", &self.inner.path)
            .finish_non_exhaustive()
    }
}

impl AuthStore {
    /// Loads `path`, creating a fresh file when it is missing, then seeds the
    /// environment admin.
    ///
    /// # Errors
    /// [`StartupError`] when the file cannot be read, created or saved, or
    /// when `POWVIEW_ADMIN_PASSWORD` is needed and too short.
    pub async fn open(path: PathBuf, settings: AuthSettings) -> Result<Self, StartupError> {
        let load_path = path.clone();
        // A missing file is created and saved by `load_or_create` itself.
        let (file, _created) = blocking(move || file::load_or_create(&load_path))
            .await
            .map_err(StartupError::Store)?
            .map_err(|error| StartupError::Store(AuthStoreError::File(error)))?;
        let inner = Arc::new(Inner::new(path, file));

        let admin_user = settings.admin_user.clone();
        let admin_password = settings
            .admin_password
            .as_ref()
            .map(|password| password.expose().to_owned());
        let outcome = Arc::clone(&inner)
            .change(move |file| {
                let outcome = password::seed_admin(file, &admin_user, admin_password.as_deref())
                    .map_err(StartupError::EnvironmentAdmin)?;
                Ok::<_, StartupError>(match outcome {
                    SeedAdminOutcome::Created { .. } => Edit::Save(outcome),
                    _ => Edit::Keep(outcome),
                })
            })
            .await?;

        match outcome {
            SeedAdminOutcome::Created { username } => tracing::info!(
                "[powview] created admin account \"{username}\" from POWVIEW_ADMIN_PASSWORD"
            ),
            SeedAdminOutcome::NoPassword | SeedAdminOutcome::AdminExists => {}
        }

        Ok(Self {
            inner,
            limiter: Mutex::new(LoginLimiter::new()),
            password_checks: PasswordChecks::default(),
            settings,
            background: TaskTracker::new(),
        })
    }

    /// Where `auth.json` lives.
    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    /// The `GET /api/auth/state` answer for a session cookie value.
    pub fn state(&self, session: Option<&str>) -> AuthState {
        let file = self.inner.snapshot();
        state_from(&file, self.settings.enabled, session, Utc::now())
    }

    /// Whether a candidate is the local key.
    pub(crate) fn is_local_key(&self, candidate: &str) -> bool {
        let file = self.inner.snapshot();
        token::is_local_key(&file, candidate)
    }

    /// Checks a sign-in and starts a session.
    ///
    /// The attempt is counted under the limiter's lock before the password is checked, so
    /// attempts that run at the same time count against the limit together. A success clears the
    /// count of the client.
    ///
    /// # Errors
    /// [`SignInError`] for a disabled sign-in, the rate limit, wrong
    /// credentials, a malformed stored hash, or a storage/session failure.
    pub async fn sign_in(
        &self,
        username: &str,
        password: &str,
        address: IpAddr,
    ) -> Result<String, SignInError> {
        if !self.settings.enabled {
            return Err(SignInError::Disabled);
        }
        let client = ClientNetwork::from(address);
        let attempted = Instant::now();
        {
            let mut limiter = self.limiter.lock().unwrap_or_else(PoisonError::into_inner);
            limiter
                .check(client, attempted)
                .map_err(SignInError::RateLimited)?;
            limiter.record_failure(client, attempted);
        }
        // The password is checked against this copy, and the session is issued from it too.
        let file = self.inner.snapshot();
        let password_ok = match &file.admin {
            Some(admin) => {
                let hash = admin.password_hash.clone();
                let password = password.to_owned();
                self.password_checks
                    .run(move || password::verify_password(&password, &hash))
                    .await
                    .map_err(SignInError::Store)?
                    .map_err(SignInError::Password)?
            }
            None => false,
        };
        let username_ok = file
            .admin
            .as_ref()
            .is_some_and(|admin| username == admin.username);
        if !(password_ok && username_ok) {
            return Err(SignInError::WrongCredentials);
        }
        self.limiter
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear(client);
        session::issue_session(&file, self.settings.session_days, Utc::now())
            .map_err(SignInError::Session)
    }

    /// Creates the first admin and starts a session for it.
    ///
    /// # Errors
    /// [`SetupFlowError`] for a disabled sign-in, an existing admin, invalid
    /// input, or a storage/session failure.
    pub async fn set_up_first_admin(
        &self,
        username: &str,
        password: &str,
    ) -> Result<String, SetupFlowError> {
        if !self.settings.enabled {
            return Err(SetupFlowError::Disabled);
        }
        let username = username.to_owned();
        let password = password.to_owned();
        let lifetime_days = self.settings.session_days;
        Arc::clone(&self.inner)
            .change(move |file| {
                if file.admin.is_some() {
                    return Err(SetupFlowError::AlreadySetUp);
                }
                password::setup_admin(file, &username, &password).map_err(|error| match error {
                    CoreSetupError::AlreadyExists => SetupFlowError::AlreadySetUp,
                    error => SetupFlowError::Setup(error),
                })?;
                let session = session::issue_session(file, lifetime_days, Utc::now())
                    .map_err(SetupFlowError::Session)?;
                Ok(Edit::Save(session))
            })
            .await
    }

    /// Resets the admin password with the local key. Creates the admin when there is none.
    ///
    /// # Errors
    /// [`ResetPasswordError`] for a short password or a storage failure.
    pub(crate) async fn reset_password(&self, password: &str) -> Result<(), ResetPasswordError> {
        let password = password.to_owned();
        let hash = blocking(move || password::hash_password(&password))
            .await
            .map_err(ResetPasswordError::Store)?
            .map_err(ResetPasswordError::Password)?;
        let admin_user = self.settings.admin_user.clone();
        Arc::clone(&self.inner)
            .change(move |file| {
                match file.admin.as_mut() {
                    Some(admin) => {
                        password::replace_hash(admin, hash).map_err(ResetPasswordError::Change)?;
                    }
                    None => {
                        file.admin = Some(file::AdminAccount {
                            username: admin_user,
                            password_hash: hash,
                            session_version: 1,
                        });
                    }
                }
                Ok::<_, ResetPasswordError>(Edit::Save(()))
            })
            .await
    }

    /// Changes the signed-in admin's password and returns its replacement
    /// session.
    ///
    /// # Errors
    /// [`OwnPasswordError`] for a disabled sign-in, an invalid session, a wrong
    /// current password, an invalid new password, or a storage/session failure.
    pub async fn change_own_password(
        &self,
        session: Option<&str>,
        current: &str,
        next: &str,
    ) -> Result<String, OwnPasswordError> {
        if !self.settings.enabled {
            return Err(OwnPasswordError::Disabled);
        }
        let session = session.map(str::to_owned);
        let current = current.to_owned();
        let next = next.to_owned();
        let lifetime_days = self.settings.session_days;
        Arc::clone(&self.inner)
            .change(move |file| {
                let now = Utc::now();
                if session::verify_session(file, session.as_deref(), now).is_none() {
                    return Err(OwnPasswordError::NotSignedIn);
                }
                password::change_password(file, &current, &next)
                    .map_err(OwnPasswordError::Change)?;
                let issued = session::issue_session(file, lifetime_days, now)
                    .map_err(OwnPasswordError::Session)?;
                Ok(Edit::Save(issued))
            })
            .await
    }

    /// The stored API tokens, newest first.
    pub fn list_api_tokens(&self) -> Vec<ApiTokenInfo> {
        let file = self.inner.snapshot();
        token::list_tokens(&file)
    }

    /// Creates an API token and saves `auth.json`.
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
        Arc::clone(&self.inner)
            .change(move |file| {
                let created = token::create_token(file, options, Utc::now())
                    .map_err(TokenStoreError::Token)?;
                Ok(Edit::Save(created))
            })
            .await
    }

    /// Revokes an API token and saves `auth.json`.
    ///
    /// # Errors
    /// [`TokenStoreError`] when no token has this id or the file cannot be
    /// saved.
    pub async fn revoke_api_token(&self, id: &str) -> Result<(), TokenStoreError> {
        let id = id.to_owned();
        Arc::clone(&self.inner)
            .change(move |file| {
                token::revoke_token(file, &id).map_err(TokenStoreError::Token)?;
                Ok::<_, TokenStoreError>(Edit::Save(()))
            })
            .await
    }

    /// Resolves the credentials of one request, like `authenticate`.
    ///
    /// `surface` and `agent_scope` follow [`AuthenticateOptions`]; the auth-enabled
    /// flag comes from the store's settings. The token's `lastUsedAt` is saved
    /// in the background: the request does not wait for it, and a save failure
    /// only logs a warning.
    pub fn authenticate(
        &self,
        values: CredentialValues<'_>,
        surface: Surface,
        agent_scope: AgentScope,
    ) -> Option<Principal> {
        let presented = principal::presented_credential(values);
        let now = Utc::now();
        let file = self.inner.snapshot();
        let authentication = principal::authenticate(
            &file,
            presented,
            AuthenticateOptions {
                surface,
                auth_enabled: self.settings.enabled,
                agent_scope,
            },
            now,
        );
        if let Some(token_id) = authentication.token_to_mark {
            self.save_token_use(token_id, now);
        }
        authentication.principal
    }

    /// Waits until the saves of token use that have started are written.
    ///
    /// The tracker is closed for the wait and then reopened, so later saves are still tracked.
    /// Call it when no request is running, for example from a test.
    pub async fn wait_for_token_saves(&self) {
        self.background.close();
        self.background.wait().await;
        self.background.reopen();
    }

    /// Starts the save of a token's use in the background.
    fn save_token_use(&self, token_id: String, now: DateTime<Utc>) {
        let inner = Arc::clone(&self.inner);
        self.background.spawn(async move {
            let saved = inner
                .change(move |file| {
                    // The token may have been revoked, or saved by another request, since the
                    // request read it. The save then changes nothing.
                    let changed = token::mark_used(file, &token_id, now);
                    Ok::<_, TokenStoreError>(if changed {
                        Edit::Save(())
                    } else {
                        Edit::Keep(())
                    })
                })
                .await;
            if let Err(error) = saved {
                tracing::warn!("[powview] could not save token use: {error}");
            }
        });
    }
}

/// The answer of [`AuthStore::state`] for the content of the file, the setting and the time.
pub(crate) fn state_from(
    file: &AuthFile,
    auth_enabled: bool,
    session_token: Option<&str>,
    now: DateTime<Utc>,
) -> AuthState {
    let setup_required = password::is_setup_required(file, auth_enabled);
    // Without sign-in there is no session to read.
    let session_admin = if auth_enabled {
        session::verify_session(file, session_token, now)
    } else {
        None
    };
    AuthState {
        auth_enabled,
        setup_required,
        authenticated: !auth_enabled || session_admin.is_some(),
        username: session_admin.map(|admin| admin.username.clone()),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn password_checks_run_one_after_another() {
        let checks = Arc::new(PasswordChecks::default());
        let running = Arc::new(AtomicU32::new(0));
        let tasks: Vec<_> = (0..8)
            .map(|_| {
                let checks = Arc::clone(&checks);
                let running = Arc::clone(&running);
                tokio::spawn(async move {
                    checks
                        .run(move || {
                            let others = running.fetch_add(1, Ordering::SeqCst);
                            std::thread::sleep(Duration::from_millis(2));
                            running.fetch_sub(1, Ordering::SeqCst);
                            others
                        })
                        .await
                })
            })
            .collect();
        for task in tasks {
            let others = task.await.expect("the task ends").expect("the check ran");
            assert_eq!(others, 0, "another check was running");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_check_whose_request_went_away_keeps_its_turn_until_it_ends() {
        let checks = Arc::new(PasswordChecks::default());
        let (started, has_started) = mpsc::channel();
        let (finish, may_finish) = mpsc::channel::<()>();
        let request = {
            let checks = Arc::clone(&checks);
            tokio::spawn(async move {
                checks
                    .run(move || {
                        started.send(()).expect("the test waits");
                        may_finish.recv().expect("the test answers");
                    })
                    .await
            })
        };
        has_started.recv().expect("the check starts");
        request.abort();
        assert!(request.await.expect_err("aborted").is_cancelled());

        assert!(checks.0.try_lock().is_err(), "the check still runs");
        finish.send(()).expect("the check waits");
        checks.run(|| ()).await.expect("the next check runs");
    }
}
