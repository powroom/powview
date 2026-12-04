//! The application state shared by every route group, and the configuration it
//! is built from.

use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use powview_core::config::{self, SecureCookieMode};
use powview_core::dirs;
use powview_core::pool::PoolRegistry;

use super::auth_store::{AuthSettings, AuthStore, StartupError};
use super::static_assets::AssetTable;

/// The server settings, read once at startup from the reference's environment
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
    /// Where `auth.json` and `connections.json` live.
    pub data_dir: PathBuf,
    /// `POWVIEW_TRUST_PROXY=true`.
    pub trust_proxy: bool,
    /// `POWVIEW_SECURE_COOKIES`, default `auto`.
    pub secure_cookies: SecureCookieMode,
    /// `POWVIEW_AUTH != "off"`.
    pub auth_enabled: bool,
    /// `POWVIEW_SESSION_DAYS`, default 30; may be fractional.
    pub session_days: f64,
    /// Raw `POWVIEW_ADMIN_USER`; the default `admin` applies when it is absent.
    pub admin_user: Option<String>,
    /// Bun's `maxRequestBodySize`: the larger of the import and restore limits.
    pub request_body_limit_bytes: u64,
}

/// The startup configuration is invalid.
#[derive(Debug)]
pub enum ConfigError {
    /// `PORT` is not a whole number from 1 to 65535. The message is the
    /// reference's, including the offending value.
    Port(String),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Port(value) => formatter.write_str(&config::port_error_message(value)),
        }
    }
}

impl std::error::Error for ConfigError {}

impl ServerConfig {
    /// Reads the environment. `host` and `port` are command-line overrides that
    /// win over `HOST`/`PORT`.
    ///
    /// # Errors
    /// [`ConfigError::Port`] when `PORT` is set but invalid.
    pub fn from_env(host: Option<&str>, port: Option<u16>) -> Result<Self, ConfigError> {
        let raw_port = std::env::var("PORT").ok();
        let port = match port {
            Some(port) => port,
            None => config::parse_port(raw_port.as_deref())
                .ok_or_else(|| ConfigError::Port(raw_port.unwrap_or_default()))?,
        };
        let environment_host = std::env::var("HOST").ok();
        let host = host
            .map(str::to_owned)
            .unwrap_or_else(|| config::hostname(environment_host.as_deref()).to_owned());
        let allowed_hosts = config::allowed_hosts(
            std::env::var("POWVIEW_ALLOWED_HOSTS").ok().as_deref(),
            &host,
        );
        Ok(Self {
            host,
            port,
            allowed_hosts,
            data_dir: dirs::data_dir(),
            trust_proxy: config::trust_proxy(std::env::var("POWVIEW_TRUST_PROXY").ok().as_deref()),
            secure_cookies: config::secure_cookie_mode(
                std::env::var("POWVIEW_SECURE_COOKIES").ok().as_deref(),
            ),
            auth_enabled: std::env::var("POWVIEW_AUTH").map_or(true, |value| value != "off"),
            session_days: config::session_days(
                std::env::var("POWVIEW_SESSION_DAYS").ok().as_deref(),
            ),
            admin_user: std::env::var("POWVIEW_ADMIN_USER").ok(),
            request_body_limit_bytes: config::request_body_limit_bytes(
                std::env::var("POWVIEW_MAX_IMPORT_MB").ok().as_deref(),
                std::env::var("POWVIEW_MAX_RESTORE_MB").ok().as_deref(),
            ),
        })
    }

    /// A minimal configuration for in-process tests: `data_dir` for the files,
    /// `localhost`/`127.0.0.1`/`[::1]` accepted, auth on, 30-day sessions.
    pub fn for_tests(data_dir: PathBuf) -> Self {
        let allowed_hosts = config::allowed_hosts(None, "127.0.0.1");
        Self {
            host: "127.0.0.1".to_owned(),
            port: 3333,
            allowed_hosts,
            data_dir,
            trust_proxy: false,
            secure_cookies: SecureCookieMode::Auto,
            auth_enabled: true,
            session_days: 30.0,
            admin_user: None,
            request_body_limit_bytes: config::request_body_limit_bytes(None, None),
        }
    }
}

/// Everything a handler can reach through `State<ApiState>`.
#[derive(Clone)]
pub struct ApiState {
    config: Arc<ServerConfig>,
    auth: Arc<AuthStore>,
    pools: Arc<PoolRegistry>,
    shutdown: Arc<ShutdownRegistry>,
    assets: Arc<AssetTable>,
    // --- Phase 5C-3 ---
    executions: super::executions::ExecutionRegistry,
    // --- Phase 5D-2 ---
    jobs: powview_core::jobs::JobStore,
    loaded_jobs: Arc<HashSet<String>>,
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
    /// Builds the state: loads `auth.json`, creates the pool/tunnel registry,
    /// the shutdown registry and the embedded asset table.
    ///
    /// # Errors
    /// [`StartupError`] when `auth.json` cannot be loaded or created.
    pub async fn new(config: ServerConfig) -> Result<Self, StartupError> {
        let auth_path = config.data_dir.join(powview_core::auth_file::FILE_NAME);
        let auth = AuthStore::open(
            auth_path,
            AuthSettings {
                enabled: config.auth_enabled,
                session_days: config.session_days,
                admin_user: config.admin_user.clone(),
            },
        )
        .await?;
        // --- Phase 5D-2 ---
        let jobs = job_store_for(&config);
        // Loading now starts the retention timer and marks jobs a previous
        // process left running as interrupted. The ids are the records that
        // came from disk: the reference re-creates those through its schema,
        // so their JSON key order is the schema order, while a job this
        // process creates keeps its object-literal order.
        let loaded_jobs = match jobs.list().await {
            Ok(list) => list.into_iter().map(|job| job.id).collect(),
            Err(error) => {
                tracing::error!("[powview] could not load the job store: {error}");
                HashSet::new()
            }
        };
        Ok(Self {
            config: Arc::new(config),
            auth: Arc::new(auth),
            pools: Arc::new(PoolRegistry::new()),
            shutdown: Arc::new(ShutdownRegistry::new()),
            assets: Arc::new(AssetTable::embedded()),
            // --- Phase 5C-3 ---
            executions: super::executions::ExecutionRegistry::new(),
            // --- Phase 5D-2 ---
            jobs,
            loaded_jobs: Arc::new(loaded_jobs),
        })
    }

    /// Replaces the asset table (tests use this to serve fixture files).
    #[must_use]
    pub fn with_assets(mut self, assets: Arc<AssetTable>) -> Self {
        self.assets = assets;
        self
    }

    /// The startup configuration.
    pub fn config(&self) -> &ServerConfig {
        &self.config
    }

    /// The auth store.
    pub fn auth(&self) -> &AuthStore {
        &self.auth
    }

    /// The pool and tunnel registry.
    pub fn pools(&self) -> &PoolRegistry {
        &self.pools
    }

    /// The SSH tunnel manager shared with the pool registry.
    pub fn tunnels(&self) -> &powview_core::tunnel::TunnelManager {
        self.pools.tunnels()
    }

    /// The shutdown hook registry.
    pub fn shutdown(&self) -> &ShutdownRegistry {
        &self.shutdown
    }

    /// The static asset table.
    pub fn assets(&self) -> &AssetTable {
        &self.assets
    }

    // --- Phase 5C-3 ---
    /// The running SQL executions, for `POST /api/cancel` and client aborts.
    pub fn executions(&self) -> &super::executions::ExecutionRegistry {
        &self.executions
    }

    // --- Phase 5D-2 ---

    /// The background job store: backups and restores shared by the jobs and
    /// transfer routes.
    pub fn jobs(&self) -> &powview_core::jobs::JobStore {
        &self.jobs
    }

    /// Whether this job was loaded from disk at startup, so its JSON follows
    /// the reference's schema key order rather than its creation order.
    pub fn is_loaded_job(&self, id: &str) -> bool {
        self.loaded_jobs.contains(id)
    }
}

// --- Phase 5D-2 ---

/// Builds the process's job store from the same environment rules as the
/// reference's `jobStore()`: `POWVIEW_MAX_JOBS` and
/// `POWVIEW_JOB_RETENTION_HOURS` are read at startup, and the files live in
/// `<data_dir>/jobs`.
///
/// The store's tunnels are its own: `PoolRegistry` owns its `TunnelManager`
/// inline and exposes only a reference, while `JobStoreOptions::tunnels`
/// needs an `Arc`. A job on an SSH connection therefore opens its own tunnel
/// instead of reusing the pool's; sharing it would need a non-visibility
/// change in `powview-core`.
fn job_store_for(config: &ServerConfig) -> powview_core::jobs::JobStore {
    powview_core::jobs::JobStore::new(powview_core::jobs::JobStoreOptions {
        dir: Some(config.data_dir.join("jobs")),
        max_running: Some(powview_core::config::max_running_jobs(
            std::env::var("POWVIEW_MAX_JOBS").ok().as_deref(),
        ) as usize),
        retention_ms: Some(
            powview_core::config::job_retention_hours(
                std::env::var("POWVIEW_JOB_RETENTION_HOURS").ok().as_deref(),
            )
            .saturating_mul(60 * 60 * 1000),
        ),
        keep: None,
        tunnels: None,
    })
}

/// One shutdown callback.
pub type ShutdownHook = Box<dyn FnOnce() + Send + 'static>;

/// Callbacks that stop background work before the process exits.
///
/// The reference keeps one global hook (`JOBS_STOP`): the jobs store registers
/// it, and `server.ts` calls it on SIGINT/SIGTERM before stopping the listener.
/// The jobs phase registers its own callback here.
#[derive(Clone, Default)]
pub struct ShutdownRegistry {
    hooks: Arc<Mutex<Vec<ShutdownHook>>>,
}

impl ShutdownRegistry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds one hook. Hooks run in registration order.
    pub fn register(&self, hook: ShutdownHook) {
        self.hooks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(hook);
    }

    /// Runs every registered hook once. Later calls do nothing.
    pub fn run(&self) {
        let hooks = std::mem::take(
            &mut *self
                .hooks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for hook in hooks {
            hook();
        }
    }
}

impl std::fmt::Debug for ShutdownRegistry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self
            .hooks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        formatter
            .debug_struct("ShutdownRegistry")
            .field("hooks", &count)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn shutdown_hooks_run_in_order_and_only_once() {
        let registry = ShutdownRegistry::new();
        let order = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        for index in 0..3 {
            let order = Arc::clone(&order);
            let calls = Arc::clone(&calls);
            registry.register(Box::new(move || {
                calls.fetch_add(1, Ordering::SeqCst);
                order
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(index);
            }));
        }
        registry.run();
        registry.run();
        assert_eq!(*order.lock().expect("order lock"), vec![0, 1, 2]);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }
}
