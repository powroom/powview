//! The signals that stop the server and the downloads of the command line.

/// A stop signal that arrived: SIGINT or Ctrl+C, or SIGTERM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopSignal {
    /// SIGINT, or Ctrl+C.
    Interrupt,
    /// SIGTERM.
    #[cfg(unix)]
    Terminate,
}

impl StopSignal {
    /// The exit code a shell reports for this signal: 128 plus the signal number. SIGINT is 2 and
    /// SIGTERM is 15. Ctrl+C is SIGINT.
    pub(crate) fn exit_code(self) -> u8 {
        match self {
            Self::Interrupt => 128 + 2,
            #[cfg(unix)]
            Self::Terminate => 128 + 15,
        }
    }
}

/// The stop signals of the process: SIGINT and SIGTERM on Unix, Ctrl+C elsewhere. From the first
/// registration on, the process no longer ends by itself when one arrives, also after this value was
/// dropped.
#[cfg(unix)]
pub(crate) struct StopSignals {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl StopSignals {
    /// Listens for SIGINT and SIGTERM. Fails when the OS refuses either one.
    pub(crate) fn register() -> std::io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};

        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
        })
    }

    /// Resolves at the next SIGINT or SIGTERM. Cancel safe, so it can be a branch of a `select!`.
    pub(crate) async fn recv(&mut self) -> StopSignal {
        tokio::select! {
            _ = self.interrupt.recv() => StopSignal::Interrupt,
            _ = self.terminate.recv() => StopSignal::Terminate,
        }
    }
}

#[cfg(not(unix))]
pub(crate) struct StopSignals {
    ctrl_c: tokio::signal::windows::CtrlC,
}

#[cfg(not(unix))]
impl StopSignals {
    /// Listens for Ctrl+C. Fails when the OS refuses it.
    pub(crate) fn register() -> std::io::Result<Self> {
        Ok(Self {
            ctrl_c: tokio::signal::windows::ctrl_c()?,
        })
    }

    /// Resolves at the next Ctrl+C.
    pub(crate) async fn recv(&mut self) -> StopSignal {
        self.ctrl_c.recv().await;
        StopSignal::Interrupt
    }
}
