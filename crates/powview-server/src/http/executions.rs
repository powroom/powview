//! Running SQL executions and their cancellation.
//!
//! An execution is registered under the id that its client chose, before its statements run. The
//! registration is removed when its [`Execution`] is dropped, so a run that ends in any way (a
//! result, an error or a dropped request) leaves no entry behind.
//!
//! `POST /api/cancel` sets the [`CancelSignal`] of a running execution. Core then asks PostgreSQL to
//! stop the statement. A request that is dropped closes its connection, and PostgreSQL stops the
//! statement too.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use axum::http::StatusCode;
use powview_core::query::cancel::CancelSignal;

use crate::http::error::{ApiError, ErrorCode};

/// The process-wide registry of running executions, by id.
#[derive(Clone, Default)]
pub(crate) struct ExecutionRegistry {
    running: Arc<Mutex<HashMap<String, CancelSignal>>>,
}

impl std::fmt::Debug for ExecutionRegistry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExecutionRegistry")
            .field("running", &self.lock().len())
            .finish()
    }
}

impl ExecutionRegistry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a run under the id that its client chose, until the returned value is dropped.
    ///
    /// # Errors
    /// [`ApiError`] 409 `already_running` when a run with this id has not ended yet.
    pub(crate) fn register(&self, execution_id: String) -> Result<Execution, ApiError> {
        let mut running = self.lock();
        if running.contains_key(&execution_id) {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                ErrorCode::AlreadyRunning,
                "A run with this id has not ended yet.",
            ));
        }
        let signal = CancelSignal::new();
        running.insert(execution_id.clone(), signal.clone());
        Ok(Execution {
            registry: self.clone(),
            execution_id,
            signal,
        })
    }

    /// Asks the run with this id to stop. Returns whether a run with this id is running.
    pub(crate) fn cancel(&self, execution_id: &str) -> bool {
        match self.lock().get(execution_id) {
            Some(signal) => {
                signal.cancel();
                true
            }
            None => false,
        }
    }

    /// Asks every running run to stop. Each one ends with PostgreSQL's answer to the stop.
    pub(crate) fn cancel_all(&self) {
        for signal in self.lock().values() {
            signal.cancel();
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, CancelSignal>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn remove(&self, execution_id: &str) {
        self.lock().remove(execution_id);
    }
}

/// A registered run. Dropping it removes the registration.
pub(crate) struct Execution {
    registry: ExecutionRegistry,
    execution_id: String,
    signal: CancelSignal,
}

impl Execution {
    /// The signal that stops this run.
    pub(crate) fn signal(&self) -> &CancelSignal {
        &self.signal
    }
}

impl Drop for Execution {
    fn drop(&mut self) {
        self.registry.remove(&self.execution_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_all_stops_every_registered_run() {
        let registry = ExecutionRegistry::new();
        let first = registry.register("first".to_owned()).expect("registered");
        let second = registry.register("second".to_owned()).expect("registered");
        assert!(!first.signal().is_cancelled());

        registry.cancel_all();

        assert!(first.signal().is_cancelled());
        assert!(second.signal().is_cancelled());
    }
}
