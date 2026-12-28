//! Stopping a run of statements from another request.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::Notify;

use crate::postgres::{CancelToken, PgError};
use crate::query::pg_error::PgErrorInfo;

/// The SQLSTATE of a statement that PostgreSQL stopped. A statement timeout has the same one.
pub(crate) const QUERY_CANCELED: &str = "57014";
/// The message of a run that was stopped.
const STOPPED_MESSAGE: &str = "Query cancelled";

/// Stops a run from another task. A clone stops the same run.
///
/// PostgreSQL ignores a request to stop that arrives while no statement runs, and a function can
/// catch it and go on. So a call of [`Self::cancel`] asks once more. Calls that come while a
/// request is under way are one more request together.
#[derive(Debug, Clone, Default)]
pub struct CancelSignal(Arc<State>);

#[derive(Debug, Default)]
struct State {
    cancelled: AtomicBool,
    requested: Notify,
}

/// Why a statement of a run has no result.
#[derive(Debug)]
pub(crate) struct Failure {
    /// The error to show.
    pub info: Box<PgErrorInfo>,
    /// Whether the run was stopped. The SQLSTATE does not say that.
    pub stopped: bool,
}

impl CancelSignal {
    /// A signal for a run that has not been stopped.
    pub fn new() -> Self {
        Self::default()
    }

    /// Stops the run: the running statement ends, and no other statement starts.
    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::SeqCst);
        self.0.requested.notify_one();
    }

    /// Whether the run was stopped.
    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::SeqCst)
    }

    /// Waits for work that comes before the first statement, unless the run is stopped meanwhile.
    pub(crate) async fn before<T>(&self, work: impl Future<Output = T>) -> Result<T, Failure> {
        tokio::select! {
            biased;
            () = self.0.requested.notified() => Err(Failure::stopped()),
            result = work => Ok(result),
        }
    }

    /// Waits for a statement. A run that was stopped before does not start it. Each time the run is
    /// stopped meanwhile, PostgreSQL is asked to stop the statement; when that request cannot be
    /// sent, the wait ends with its error.
    pub(crate) async fn watch<T>(
        &self,
        token: &CancelToken,
        statement: impl Future<Output = Result<T, PgError>>,
    ) -> Result<T, Failure> {
        if self.is_cancelled() {
            return Err(Failure::stopped());
        }
        let stop = async {
            loop {
                self.0.requested.notified().await;
                if let Err(error) = token.cancel().await {
                    return error;
                }
            }
        };
        let result = tokio::select! {
            biased;
            result = statement => result,
            error = stop => Err(error),
        };
        result.map_err(|error| {
            let mut failure = Failure::from(error);
            if self.is_cancelled() && failure.info.code.as_deref() == Some(QUERY_CANCELED) {
                failure.info.message = STOPPED_MESSAGE.to_owned();
                failure.stopped = true;
            }
            failure
        })
    }
}

impl Failure {
    /// The failure of a statement that did not start, because the run was stopped.
    fn stopped() -> Self {
        Self {
            info: Box::new(PgErrorInfo::message(STOPPED_MESSAGE)),
            stopped: true,
        }
    }
}

impl From<PgError> for Failure {
    fn from(error: PgError) -> Self {
        Self {
            info: Box::new(PgErrorInfo::from(&error)),
            stopped: false,
        }
    }
}
