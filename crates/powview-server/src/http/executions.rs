//! Running SQL executions and their cancellation.
//!
//! Port of the `running` map in `src/server/execute.server.ts`. An execution is
//! registered under the caller's `executionId` before its statements run;
//! [`crate::routes::query`] and [`crate::routes::explain`] take the
//! [`CancelToken`] that core execution checks, and `POST /api/cancel` looks the
//! entry up, sets the token and sends `pg_cancel_backend` on a fresh
//! connection, exactly like `cancelExecution`.
//!
//! A registration is removed in its `Drop`, so an execution that ends either
//! way (success, SQL error, task abort) never leaves an entry behind. When the
//! HTTP request future is dropped because the browser aborted, `Drop` also
//! cancels the PostgreSQL backend: that is the reference's "frontend aborts →
//! the backend cancels the statement" behaviour.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use powview_core::execute::CancelToken;
use sqlx::Connection as _;
use sqlx::postgres::PgConnectOptions;

/// How long a cancel request waits for the execution to report its backend pid.
const PID_WAIT: Duration = Duration::from_secs(10);
const PID_POLL: Duration = Duration::from_millis(20);

/// One running execution, as the cancel route needs it.
struct Running {
    token: CancelToken,
    options: PgConnectOptions,
    external_pid: Option<Arc<AtomicI32>>,
}

/// The process-wide registry of running executions.
#[derive(Clone, Default)]
pub struct ExecutionRegistry {
    running: Arc<Mutex<HashMap<String, Running>>>,
}

impl std::fmt::Debug for ExecutionRegistry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self
            .running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        formatter
            .debug_struct("ExecutionRegistry")
            .field("running", &count)
            .finish()
    }
}

impl ExecutionRegistry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers one execution. The returned guard removes it when dropped and
    /// cancels the backend if the HTTP future is dropped before it finishes.
    pub fn register(
        &self,
        execution_id: String,
        options: PgConnectOptions,
        token: CancelToken,
        external_pid: Option<Arc<AtomicI32>>,
    ) -> ExecutionGuard {
        self.running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                execution_id.clone(),
                Running {
                    token: token.clone(),
                    options: options.clone(),
                    external_pid: external_pid.clone(),
                },
            );
        ExecutionGuard {
            registry: self.clone(),
            execution_id,
            token,
            options: options.clone(),
            external_pid,
            finished: false,
        }
    }

    /// Marks one execution cancelled and returns what its backend needs, or
    /// `None` when no execution with that id is running (the reference's
    /// `cancelExecution` returns false in that case).
    pub async fn cancel(&self, execution_id: &str) -> Option<(PgConnectOptions, i32)> {
        let (token, options, external_pid) = {
            let running = self
                .running
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entry = running.get(execution_id)?;
            (
                entry.token.clone(),
                entry.options.clone(),
                entry.external_pid.clone(),
            )
        };
        // The reference registers an entry only after the pooled client is
        // connected, so its pid is always there. This port registers first;
        // wait for the backend pid core records once it acquires the client.
        let deadline = tokio::time::Instant::now() + PID_WAIT;
        loop {
            if let Some(pid) = backend_pid(&token, external_pid.as_deref()) {
                token.cancel();
                return Some((options, pid));
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(PID_POLL).await;
        }
    }

    fn remove(&self, execution_id: &str) {
        self.running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(execution_id);
    }
}

/// The registration of one execution.
#[derive(Debug)]
pub struct ExecutionGuard {
    registry: ExecutionRegistry,
    execution_id: String,
    token: CancelToken,
    options: PgConnectOptions,
    external_pid: Option<Arc<AtomicI32>>,
    finished: bool,
}

impl ExecutionGuard {
    /// Marks the run as finished, so dropping the guard does not cancel it.
    pub fn finish(&mut self) {
        self.finished = true;
    }
}

impl Drop for ExecutionGuard {
    fn drop(&mut self) {
        self.registry.remove(&self.execution_id);
        if self.finished {
            return;
        }
        self.token.cancel();
        let Some(pid) = backend_pid(&self.token, self.external_pid.as_deref()) else {
            return;
        };
        let options = self.options.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = cancel_backend(&options, pid).await;
            });
        }
    }
}

/// The backend pid core recorded, or the one a dedicated explain pool wrote.
fn backend_pid(token: &CancelToken, external: Option<&AtomicI32>) -> Option<i32> {
    token.backend_pid().or_else(|| {
        external
            .map(|pid| pid.load(Ordering::SeqCst))
            .filter(|pid| *pid != 0)
    })
}

/// Sends `pg_cancel_backend` for one pid on a fresh connection, like
/// `cancelExecution`. The reference never refuses this for a read-only
/// connection (unlike `signalBackend`, which core's `signal_backend` mirrors).
pub async fn cancel_backend(options: &PgConnectOptions, pid: i32) -> Result<bool, sqlx::Error> {
    let mut connection = tokio::time::timeout(
        powview_core::pool::CONNECT_TIMEOUT,
        sqlx::PgConnection::connect_with(options),
    )
    .await
    .map_err(|_| sqlx::Error::PoolTimedOut)??;
    let ok: bool = sqlx::query_scalar("SELECT pg_cancel_backend($1) AS ok")
        .bind(pid)
        .fetch_one(&mut connection)
        .await?;
    let _ = connection.close().await;
    Ok(ok)
}
