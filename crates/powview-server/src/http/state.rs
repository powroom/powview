//! The application state shared by every route group, and the configuration it
//! is built from.

use std::collections::BTreeSet;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use powview_core::auth::audit::AuditLog;
use powview_core::config::{
    self, DataSettings, InstallMethod, PgToolPaths, SecretValue, SecureCookieMode, SettingError,
    UploadLimit,
};
use powview_core::connections::pool::PoolRegistry;
use powview_core::connections::store::ConnectionStore;
use powview_core::saved::baselines::Baselines;
use powview_core::saved::queries::SavedQueries;
use powview_core::saved::views::SavedViews;
use powview_core::transfer::jobs::{JobStore, JobStoreError, JobStoreOptions};

use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::auth_store::{AuthSettings, AuthStore, StartupError};
use crate::routes::update::UpdateChecker;

/// Seconds in one day, for the session cookie `Max-Age`.
const SECONDS_PER_DAY: u64 = 24 * 60 * 60;

/// The server settings, read once at startup from the environment
/// variables (`PORT`, `HOST`, `POWVIEW_ALLOWED_HOSTS`, …).
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// The address to bind (`HOST`, default `127.0.0.1`).
    pub host: String,
    /// The port to bind (`PORT`, default 3333).
    pub port: u16,
    /// Accepted `Host` header names, from `POWVIEW_ALLOWED_HOSTS` plus the
    /// listener hostname.
    pub allowed_hosts: BTreeSet<String>,
    /// The data folder and the store and key settings that come with it:
    /// `POWVIEW_DATA_DIR`, `POWVIEW_CONFIG`, `POWVIEW_CONNECTIONS` and `POWVIEW_SECRET`.
    pub data: DataSettings,
    /// `POWVIEW_TRUST_PROXY=true`.
    pub trust_proxy: bool,
    /// `POWVIEW_SECURE_COOKIES`, default `auto`.
    pub secure_cookies: SecureCookieMode,
    /// `POWVIEW_AUTH`, default on: `off` turns browser sign-in off.
    pub auth_enabled: bool,
    /// `POWVIEW_SESSION_DAYS`, default 30: the sign-in lifetime in whole days.
    pub session_days: u32,
    /// `POWVIEW_ADMIN_USER`, trimmed and 1 to 64 characters; `admin` when unset.
    pub admin_user: String,
    /// `POWVIEW_ADMIN_PASSWORD`: when set and no admin exists, the admin is
    /// created at startup. Empty means not set.
    pub admin_password: Option<SecretValue>,
    /// `POWVIEW_MAX_IMPORT_MB`, default 200: the largest CSV import upload.
    pub import_limit: UploadLimit,
    /// `POWVIEW_MAX_RESTORE_MB`, default 2048: the largest restore upload.
    pub restore_limit: UploadLimit,
    /// `POWVIEW_MAX_JOBS`, default 3: how many backups and restores run at once.
    pub max_running_jobs: NonZeroUsize,
    /// `POWVIEW_JOB_RETENTION_HOURS`, default 24: how long a finished job is kept.
    pub job_retention: Duration,
    /// `POWVIEW_INSTALL`, default `source`: how pow/view was installed, as the
    /// update check reports it.
    pub install_method: InstallMethod,
    /// `POWVIEW_UPDATE_CHECK`, default on: whether the update check runs.
    pub update_check_enabled: bool,
    /// `POWVIEW_UPDATE_URL`, default the GitHub latest-release URL.
    pub update_url: String,
    /// `POWVIEW_PG_DUMP` and `POWVIEW_PG_BIN`: where the backup and restore
    /// programs are found.
    pub pg_tools: PgToolPaths,
}

impl ServerConfig {
    /// Reads the environment once. `host` and `port` are command-line overrides
    /// that win over `HOST`/`PORT`, so those variables are not read when the
    /// override is given.
    ///
    /// # Errors
    /// [`SettingError`] naming the first setting whose value cannot be used,
    /// including a value that is not valid Unicode.
    pub fn from_env(host: Option<&str>, port: Option<u16>) -> Result<Self, SettingError> {
        let port = match port {
            Some(port) => port,
            None => config::port(config::env_value("PORT")?.as_deref())?,
        };
        let host = match host {
            Some(host) => host.to_owned(),
            None => config::hostname(config::env_value("HOST")?.as_deref()).to_owned(),
        };
        let allowed_hosts = config::allowed_hosts(
            config::env_value("POWVIEW_ALLOWED_HOSTS")?.as_deref(),
            &host,
        );
        let pg_dump = config::env_value("POWVIEW_PG_DUMP")?;
        let pg_bin = config::env_value("POWVIEW_PG_BIN")?;
        Ok(Self {
            host,
            port,
            allowed_hosts,
            data: DataSettings::from_env()?,
            trust_proxy: config::trust_proxy(config::env_value("POWVIEW_TRUST_PROXY")?.as_deref())?,
            secure_cookies: config::secure_cookie_mode(
                config::env_value("POWVIEW_SECURE_COOKIES")?.as_deref(),
            )?,
            auth_enabled: config::auth_enabled(config::env_value("POWVIEW_AUTH")?.as_deref())?,
            session_days: config::session_days(
                config::env_value("POWVIEW_SESSION_DAYS")?.as_deref(),
            )?,
            admin_user: config::admin_user(config::env_value("POWVIEW_ADMIN_USER")?.as_deref())?,
            admin_password: config::admin_password(
                config::env_value("POWVIEW_ADMIN_PASSWORD")?.as_deref(),
            )
            .map(|password| SecretValue::new(password.to_owned())),
            import_limit: config::import_limit(
                config::env_value("POWVIEW_MAX_IMPORT_MB")?.as_deref(),
            )?,
            restore_limit: config::restore_limit(
                config::env_value("POWVIEW_MAX_RESTORE_MB")?.as_deref(),
            )?,
            max_running_jobs: config::max_running_jobs(
                config::env_value("POWVIEW_MAX_JOBS")?.as_deref(),
            )?,
            job_retention: config::job_retention(
                config::env_value("POWVIEW_JOB_RETENTION_HOURS")?.as_deref(),
            )?,
            install_method: config::install_method(
                config::env_value("POWVIEW_INSTALL")?.as_deref(),
            )?,
            update_check_enabled: config::update_check_enabled(
                config::env_value("POWVIEW_UPDATE_CHECK")?.as_deref(),
            )?,
            update_url: config::update_url(config::env_value("POWVIEW_UPDATE_URL")?.as_deref())?,
            pg_tools: PgToolPaths::from_values(pg_dump.as_deref(), pg_bin.as_deref()),
        })
    }

    /// The session cookie `Max-Age` in seconds: `session_days` whole days.
    pub fn session_max_age_secs(&self) -> u64 {
        u64::from(self.session_days) * SECONDS_PER_DAY
    }
}

/// Building the application state failed.
#[derive(Debug)]
pub enum StateError {
    /// `auth.json` could not be loaded or created.
    Auth(StartupError),
    /// The jobs folder could not be opened.
    Jobs(JobStoreError),
}

impl std::fmt::Display for StateError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Auth(error) => error.fmt(formatter),
            Self::Jobs(error) => write!(formatter, "could not load the jobs: {error}"),
        }
    }
}

impl std::error::Error for StateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Auth(error) => Some(error),
            Self::Jobs(error) => Some(error),
        }
    }
}

impl From<StartupError> for StateError {
    fn from(error: StartupError) -> Self {
        Self::Auth(error)
    }
}

/// Everything a handler can reach through `State<ApiState>`.
#[derive(Clone)]
pub struct ApiState {
    config: Arc<ServerConfig>,
    auth: Arc<AuthStore>,
    audit: AuditLog,
    connections: ConnectionStore,
    saved_queries: SavedQueries,
    saved_views: SavedViews,
    baselines: Baselines,
    pools: Arc<PoolRegistry>,
    executions: super::executions::ExecutionRegistry,
    jobs: JobStore,
    tasks: TaskTracker,
    /// Cancelled when the server stops its queries. The calls of `run_query` end with it, and none
    /// of them starts after it.
    stopping: CancellationToken,
    update: Arc<UpdateChecker>,
}

impl std::fmt::Debug for ApiState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ApiState")
            .field("config", &self.config)
            .field("auth", &self.auth)
            .finish_non_exhaustive()
    }
}

impl ApiState {
    /// Builds the state: loads `auth.json`, opens the job store and creates the
    /// pool/tunnel registry and the update checker.
    ///
    /// # Errors
    /// [`StateError`] when `auth.json` cannot be loaded or created, or the jobs
    /// folder cannot be opened.
    pub async fn new(config: ServerConfig) -> Result<Self, StateError> {
        let auth_path = config
            .data
            .data_dir()
            .join(powview_core::auth::file::FILE_NAME);
        let auth = AuthStore::open(
            auth_path,
            AuthSettings {
                enabled: config.auth_enabled,
                session_days: config.session_days,
                admin_user: config.admin_user.clone(),
                admin_password: config.admin_password.clone(),
            },
        )
        .await?;
        let audit = AuditLog::new(config.data.data_dir().to_path_buf());
        let connections = ConnectionStore::new(config.data.clone());
        let saved_queries = SavedQueries::new(config.data.data_dir());
        let saved_views = SavedViews::new(config.data.data_dir());
        let baselines = Baselines::new(config.data.data_dir());
        let pools = Arc::new(PoolRegistry::new(connections.clone()));
        // Opening the store marks the jobs a previous process left running as
        // interrupted, so it runs before the first request.
        let jobs = JobStore::open(job_store_options(&config, &pools))
            .await
            .map_err(StateError::Jobs)?;
        Ok(Self {
            config: Arc::new(config),
            auth: Arc::new(auth),
            audit,
            connections,
            saved_queries,
            saved_views,
            baselines,
            pools,
            executions: super::executions::ExecutionRegistry::new(),
            jobs,
            tasks: TaskTracker::new(),
            stopping: CancellationToken::new(),
            update: Arc::default(),
        })
    }

    /// The startup configuration.
    pub fn config(&self) -> &ServerConfig {
        &self.config
    }

    /// The auth store.
    pub fn auth(&self) -> &AuthStore {
        &self.auth
    }

    /// The AI access audit log. Every appending and reading goes through it.
    pub fn audit(&self) -> &AuditLog {
        &self.audit
    }

    /// The saved connections. Every read and change of `connections.json` goes through it.
    pub fn connections(&self) -> &ConnectionStore {
        &self.connections
    }

    /// The saved SQL queries. Every read and change of `saved-queries.json` goes through it.
    pub fn saved_queries(&self) -> &SavedQueries {
        &self.saved_queries
    }

    /// The saved table views. Every read and change of `saved-views.json` goes through it.
    pub fn saved_views(&self) -> &SavedViews {
        &self.saved_views
    }

    /// The saved baselines of the query statistics. Every read and save goes through it.
    pub fn baselines(&self) -> &Baselines {
        &self.baselines
    }

    /// The pool and tunnel registry.
    pub fn pools(&self) -> &PoolRegistry {
        &self.pools
    }

    /// The running SQL executions, for `POST /api/cancel` and client aborts.
    pub(crate) fn executions(&self) -> &super::executions::ExecutionRegistry {
        &self.executions
    }

    /// The background job store: backups and restores shared by the jobs and
    /// transfer routes.
    pub fn jobs(&self) -> &JobStore {
        &self.jobs
    }

    /// The tasks that go on when their request has gone away, see
    /// [`run_to_end`](super::util::run_to_end).
    pub(crate) fn tasks(&self) -> TaskTracker {
        self.tasks.clone()
    }

    /// The token that is cancelled when the server stops its queries. A call of `run_query` ends
    /// with the cancellation, and none starts after it.
    pub(crate) fn stopping(&self) -> &CancellationToken {
        &self.stopping
    }

    /// Stops the queries that run now: the token of [`stopping`](Self::stopping) is cancelled, and
    /// every running SQL execution is asked to stop, so that PostgreSQL ends its statement.
    pub(crate) fn stop_queries(&self) {
        self.stopping.cancel();
        self.executions.cancel_all();
    }

    /// Waits for the work that goes on after its request: the tasks of [`tasks`](Self::tasks), the
    /// saves of token use, and the requests that stop a statement on PostgreSQL, which the pools
    /// close. Call it when no request is running any more, so no new work starts.
    pub(crate) async fn finish_work(&self) {
        self.tasks.close();
        self.tasks.wait().await;
        self.auth.wait_for_token_saves().await;
        self.pools.close().await;
    }

    /// The update check: its HTTP client and its cached answer.
    pub(crate) fn update(&self) -> &UpdateChecker {
        &self.update
    }
}

/// The job store's options from the startup configuration. The files live in
/// `<data_dir>/jobs`, and the tools connect with the connection options of the pools.
fn job_store_options(config: &ServerConfig, pools: &Arc<PoolRegistry>) -> JobStoreOptions {
    JobStoreOptions {
        pools: Arc::clone(pools),
        max_running: config.max_running_jobs,
        retention: config.job_retention,
    }
}
