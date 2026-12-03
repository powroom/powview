//! Primitives shared by the dump and restore runners.
//!
//! The TypeScript runners pass an `AbortSignal` and register each child
//! process for the exit hook. Here [`CancelFlag`] is the cancellable signal
//! and [`ProcessKiller`] is the exit-hook handle; both are job-agnostic, so a
//! later task can wire them into the job store. [`which`] locates the
//! PostgreSQL client programs, like `Bun.which`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::{Notify, mpsc};

/// Serializes tests that touch the process environment. Unit tests run in
/// threads, so a test reading `PATH` (or the `POWVIEW_*` variables) must
/// hold this while a mutating test could otherwise change the value
/// mid-test. Held only around the environment reads, never across sleeps.
#[cfg(test)]
pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Holds [`ENV_LOCK`], recovering from a poisoned mutex (a test that
/// panicked mid-mutation still restored nothing, but must not fail others).
#[cfg(test)]
pub(crate) fn lock_env_for_test() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A cancellable signal, like the `AbortSignal` the TypeScript runners take.
///
/// Cloned handles share one flag: [`CancelFlag::cancel`] cancels every
/// runner holding a clone, and [`CancelFlag::cancelled`] waits for it.
#[derive(Debug, Clone, Default)]
pub struct CancelFlag {
    inner: Arc<CancelInner>,
}

#[derive(Debug, Default)]
struct CancelInner {
    cancelled: AtomicBool,
    notify: Notify,
}

impl CancelFlag {
    /// A flag that is not cancelled.
    pub fn new() -> Self {
        Self::default()
    }

    /// Cancels the flag. Idempotent.
    pub fn cancel(&self) {
        self.inner.cancelled.store(true, Ordering::SeqCst);
        self.inner.notify.notify_waiters();
    }

    /// Whether the flag was cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    /// Waits until the flag is cancelled.
    pub async fn cancelled(&self) {
        loop {
            let notified = self.inner.notify.notified();
            tokio::pin!(notified);
            // Registered before the flag is checked: `notify_waiters`
            // stores no permit, so a cancel between the check and the wait
            // would otherwise be lost. A cancel between registration and
            // the check still wakes this future.
            let _ = notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

/// Kills one child process, like the `proc` object the TypeScript runners
/// hand to `onProc`.
///
/// The runner owns the child and watches the kill channel; calling
/// [`ProcessKiller::kill`] asks it to stop the child. Best effort and
/// idempotent: a child that already exited is fine.
#[derive(Debug, Clone)]
pub struct ProcessKiller {
    sender: mpsc::UnboundedSender<()>,
}

impl ProcessKiller {
    /// Asks the runner to stop the child. Never blocks.
    pub fn kill(&self) {
        let _ = self.sender.send(());
    }
}

/// The runner's end of a kill channel. One channel per child process.
#[derive(Debug)]
pub(crate) struct KillReceiver {
    receiver: mpsc::UnboundedReceiver<()>,
}

/// Creates a killer and its runner end for one child process.
pub(crate) fn kill_channel() -> (ProcessKiller, KillReceiver) {
    let (sender, receiver) = mpsc::unbounded_channel();
    (ProcessKiller { sender }, KillReceiver { receiver })
}

impl KillReceiver {
    /// Waits until the child is asked to stop. Only an explicit kill ends
    /// the wait: a dropped killer (no `on_proc`, or the owner went away)
    /// never kills, so a closed channel waits forever.
    pub(crate) async fn killed(&mut self) {
        if self.receiver.recv().await.is_some() {
            return;
        }
        std::future::pending::<()>().await;
    }
}

/// Locates `name` like `Bun.which`: an absolute or relative path with a slash
/// is used as is when it is executable, otherwise each `PATH` directory is
/// searched. Returns `None` when the program is not there.
pub(crate) fn which(name: &str) -> Option<String> {
    if name.contains('/') {
        return is_executable(Path::new(name)).then(|| name.to_owned());
    }
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        // An empty PATH entry means the current directory, like execvp.
        let dir = if dir.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            dir
        };
        let candidate = dir.join(name);
        if is_executable(&candidate)
            && let Some(text) = candidate.to_str()
        {
            return Some(text.to_owned());
        }
    }
    None
}

/// Whether `path` is a file that can be executed.
fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancel_flag_wakes_waiters_and_sticks() {
        let flag = CancelFlag::new();
        assert!(!flag.is_cancelled());
        let waiter = flag.clone();
        let task = tokio::spawn(async move { waiter.cancelled().await });
        tokio::task::yield_now().await;
        flag.cancel();
        task.await.expect("waiter wakes");
        assert!(flag.is_cancelled());
        flag.cancelled().await;
    }

    #[tokio::test]
    async fn kill_channel_delivers() {
        let (killer, mut receiver) = kill_channel();
        killer.kill();
        receiver.killed().await;
        // Idempotent: killing twice is fine.
        killer.kill();
    }

    #[tokio::test]
    async fn cancel_never_loses_a_wakeup() {
        // Cancelling the moment a waiter registers must still wake it.
        for _ in 0..200 {
            let flag = CancelFlag::new();
            let waiter = flag.clone();
            let task = tokio::spawn(async move {
                tokio::select! {
                    () = waiter.cancelled() => true,
                    () = tokio::time::sleep(std::time::Duration::from_secs(5)) => false,
                }
            });
            flag.cancel();
            assert!(task.await.expect("joined"));
        }
    }

    #[tokio::test]
    async fn dropped_killer_never_kills() {
        let (killer, mut receiver) = kill_channel();
        drop(killer);
        let waited =
            tokio::time::timeout(std::time::Duration::from_millis(50), receiver.killed()).await;
        assert!(waited.is_err(), "a closed channel waits forever");
    }

    #[test]
    fn which_finds_executables_only() {
        // An absolute path to an executable resolves to itself.
        assert_eq!(which("/bin/sh"), Some("/bin/sh".to_owned()));
        assert_eq!(which("/nonexistent/powview/pg_dump"), None);
        // A directory is not an executable.
        assert_eq!(which("/tmp"), None);
    }
}
