//! Running the PostgreSQL client programs: finding them, starting them and ending them.
//!
//! A [`Tool`] is one started program. Its stderr is read into a shared tally while it runs, and
//! [`Tool::finish`] says how it ended: by itself, with its exit status, or stopped by pow/view.
//! Runners take a [`CancellationToken`] to cancel a run. A child that is dropped is killed too.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::transfer::log_tail::{SharedTally, drain_stderr};
use crate::transfer::pg_target::ClientEnv;

// ---------------------------------------------------------------------------
// Finding programs
// ---------------------------------------------------------------------------

/// A PostgreSQL client program could not be found, or the path set for it does not work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocateError {
    /// No program of this name is on `PATH`.
    NotInstalled {
        /// The program name, such as `psql`.
        program: &'static str,
        /// How to tell pow/view where it is, such as `set POWVIEW_PG_DUMP to its path`.
        advice: &'static str,
    },
    /// A path that was set does not name an executable file.
    NotExecutable {
        /// What set the path, such as `POWVIEW_PG_DUMP`.
        setting: &'static str,
        /// The path as it was looked up.
        path: PathBuf,
    },
}

impl LocateError {
    /// The user-facing message.
    pub fn message(&self) -> String {
        match self {
            Self::NotInstalled { program, advice } => format!(
                "{program} is not installed. The pow/view Docker image includes it. Elsewhere, install the PostgreSQL 19 client, or {advice}."
            ),
            Self::NotExecutable { setting, path } => format!(
                "{setting} points to {}, which is not an executable file.",
                path.display()
            ),
        }
    }
}

impl std::fmt::Display for LocateError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message())
    }
}

impl std::error::Error for LocateError {}

/// The folders that are searched for a program: the value of `PATH`.
pub(crate) fn search_path() -> Option<OsString> {
    std::env::var_os("PATH")
}

/// Finds `program` in the folders of `search`, a value like that of `PATH`, with the platform's
/// executable extensions (`.exe` on Windows). `advice` is the end of the error message, see
/// [`LocateError::NotInstalled`].
pub(crate) fn find_in(
    search: Option<&OsStr>,
    program: &'static str,
    advice: &'static str,
) -> Result<PathBuf, LocateError> {
    which::which_in_global(program, search)
        .ok()
        .and_then(|mut found| found.next())
        .ok_or(LocateError::NotInstalled { program, advice })
}

/// Uses a path that was set in the environment. A bare command name is searched on `PATH`, a
/// path with a folder is used as it is. Either must be an executable file.
pub(crate) fn configured(setting: &'static str, path: &Path) -> Result<PathBuf, LocateError> {
    which::which(path).map_err(|_| LocateError::NotExecutable {
        setting,
        path: path.to_owned(),
    })
}

// ---------------------------------------------------------------------------
// Environment of a child
// ---------------------------------------------------------------------------

/// Variables a client program inherits from the server. Everything else is dropped, because the
/// server's environment can hold secrets.
///
/// `SSL_CERT_FILE` and `SSL_CERT_DIR` tell an OpenSSL build where the system's certificates are.
/// On Windows `SystemRoot` is needed too: without it Winsock cannot open a socket in a child
/// process, see <https://github.com/golang/go/issues/25513>.
#[cfg(not(windows))]
const INHERITED: &[&str] = &["PATH", "SSL_CERT_FILE", "SSL_CERT_DIR"];
#[cfg(windows)]
const INHERITED: &[&str] = &["PATH", "SSL_CERT_FILE", "SSL_CERT_DIR", "SystemRoot"];

/// A command for a PostgreSQL client program. The child gets the variables in [`INHERITED`] that
/// the server has, and nothing else; the caller adds the client settings.
pub(crate) fn tool_command(program: &Path) -> Command {
    let mut command = Command::new(program);
    command.env_clear();
    for name in INHERITED {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
}

/// A command for a client program: the inherited variables, the arguments and `env`.
pub(crate) fn command_for(program: &Path, args: &[String], env: &ClientEnv) -> Command {
    let mut command = tool_command(program);
    command
        .args(args)
        .envs(env.iter().map(|(name, value)| (*name, value.as_str())));
    command
}

// ---------------------------------------------------------------------------
// Running
// ---------------------------------------------------------------------------

/// How a program ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    /// The program ended by itself, with this status.
    Ended(ExitStatus),
    /// pow/view stopped the program, and it did not exit with status 0 first.
    Stopped,
}

impl Exit {
    /// Whether the program ended by itself with status 0.
    pub fn succeeded(self) -> bool {
        matches!(self, Self::Ended(status) if status.success())
    }

    /// The exit code, or `None` when the program was stopped by a signal or by pow/view.
    pub fn code(self) -> Option<i32> {
        match self {
            Self::Ended(status) => status.code(),
            Self::Stopped => None,
        }
    }

    /// The failure sentence for a program that did not succeed, such as `pg_dump exited with code 1:
    /// <first error line>`. A signal is named as the signal.
    pub fn message(self, tool: &str, first_error: Option<&str>) -> String {
        match self {
            Self::Stopped => format!("{tool} was stopped."),
            Self::Ended(_) => match (self.code(), self.signal(), first_error) {
                (Some(code), _, Some(line)) => format!("{tool} exited with code {code}: {line}"),
                (Some(code), _, None) => format!("{tool} exited with code {code}."),
                (None, Some(signal), _) => format!("{tool} was stopped by signal {signal}."),
                (None, None, _) => format!("{tool} ended without an exit code."),
            },
        }
    }

    /// The signal that stopped the program, when a signal did. Windows has no signals.
    pub fn signal(self) -> Option<i32> {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt as _;
            match self {
                Self::Ended(status) => status.signal(),
                Self::Stopped => None,
            }
        }
        #[cfg(not(unix))]
        {
            None
        }
    }
}

/// One started client program. Its stderr is read into a tally while it runs.
pub(crate) struct Tool {
    child: Child,
    drain: JoinHandle<()>,
    /// Whether pow/view asked the program to stop.
    stopped: bool,
}

/// How long a program that was asked to stop may take, before it is killed.
///
/// The cancel of a statement is one short request to PostgreSQL. The limit fits into the time that
/// the server gives itself to shut down.
const STOP_LIMIT: Duration = Duration::from_secs(5);

/// How often a program that still runs is asked again. `psql` answers the first interrupt inside a
/// `COPY` from its input with the end of that `COPY` only, and the next one with its own end.
const INTERRUPT_INTERVAL: Duration = Duration::from_millis(500);

impl Tool {
    /// Starts `command` with stderr piped into `tally`. `stdin` and `stdout` are the
    /// pipes or nulls the caller chooses; the piped ones are taken with [`Tool::take_stdin`]
    /// and [`Tool::take_stdout`].
    ///
    /// # Errors
    /// [`std::io::Error`] when the program cannot start.
    pub(crate) fn start(
        command: &mut Command,
        stdin: Stdio,
        stdout: Stdio,
        tally: &SharedTally,
    ) -> std::io::Result<Self> {
        // In a group of its own, a program does not get the Ctrl+C of the terminal that pow/view runs
        // in. pow/view gets it, notes the job as interrupted, and then stops the program.
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command
            .stdin(stdin)
            .stdout(stdout)
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| std::io::Error::other("the stderr of the program is not piped"))?;
        let drain = tokio::spawn(drain_stderr(stderr, tally.clone()));
        Ok(Self {
            child,
            drain,
            stopped: false,
        })
    }

    /// The piped stdin, once. `None` when stdin was not piped or was taken already.
    pub(crate) fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    /// The piped stdout, once. `None` when stdout was not piped or was taken already.
    pub(crate) fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    /// Asks a program that is still running to stop. A program that has ended already is left
    /// alone, so its status stays what it was. [`Tool::finish`] waits for the end.
    pub(crate) fn stop(&mut self) {
        match self.child.try_wait() {
            Ok(None) => {
                self.stopped = true;
                interrupt(&mut self.child);
            }
            Ok(Some(_)) => {}
            Err(error) => tracing::warn!(%error, "could not check whether a program is running"),
        }
    }

    /// Waits for a program that was asked to stop. It is asked again at every
    /// [`INTERRUPT_INTERVAL`], and killed when it still runs at [`STOP_LIMIT`].
    async fn end(&mut self) -> std::io::Result<ExitStatus> {
        let child = &mut self.child;
        let asked = async {
            loop {
                match timeout(INTERRUPT_INTERVAL, child.wait()).await {
                    Ok(status) => return status,
                    Err(_) => interrupt(child),
                }
            }
        };
        if let Ok(status) = timeout(STOP_LIMIT, asked).await {
            return status;
        }
        self.child.start_kill()?;
        self.child.wait().await
    }

    /// Waits for the program to end and says how it ended.
    ///
    /// A program that has ended already wins over a stop. A stop that finds the program running
    /// ends it with [`Exit::Stopped`]; a stop that arrives after a program already exited with
    /// status 0 changes nothing. Stderr is read to its end, or dropped when the program was stopped,
    /// because a grandchild that inherited stderr would keep it open.
    ///
    /// # Errors
    /// [`std::io::Error`] when the program's status cannot be read.
    pub(crate) async fn finish(mut self, cancel: &CancellationToken) -> std::io::Result<Exit> {
        let status = if self.stopped {
            self.end().await?
        } else {
            tokio::select! {
                biased;
                status = self.child.wait() => status?,
                () = cancel.cancelled() => {
                    self.stop();
                    self.end().await?
                }
            }
        };
        if self.stopped {
            self.drain.abort();
        }
        let _ = self.drain.await;
        if self.stopped && !status.success() {
            Ok(Exit::Stopped)
        } else {
            Ok(Exit::Ended(status))
        }
    }
}

/// Asks a client program to stop, as Ctrl+C does. `psql`, `pg_dump` and `pg_restore` then cancel the
/// statement that PostgreSQL runs for them and end. A killed program cannot do that: PostgreSQL
/// would go on with the statement to its end, and hold its locks.
#[cfg(unix)]
fn interrupt(child: &mut Child) {
    // The id is `None` after the program was waited for, so it never names another program.
    let pid = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .and_then(rustix::process::Pid::from_raw);
    if let Some(pid) = pid
        && let Err(error) = rustix::process::kill_process(pid, rustix::process::Signal::INT)
    {
        tracing::warn!(%error, "could not interrupt a running program");
    }
}

/// Ends a client program. This system has no signal that asks a program without a console to stop.
#[cfg(not(unix))]
fn interrupt(child: &mut Child) {
    if let Err(error) = child.start_kill() {
        tracing::warn!(%error, "could not stop a running program");
    }
}

/// The program's version as it prints it for `--version`, such as `"18.1"`. `None` when the
/// program cannot run or does not report one.
pub async fn tool_version(program: &Path) -> Option<String> {
    let output = tool_command(program)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let decoded = String::from_utf8_lossy(&output.stdout);
    let out = decoded.trim();
    // "pg_dump (PostgreSQL) 18.1 (Debian 18.1-1.pgdg120+1)"
    if let Some(at) = out.find("(PostgreSQL)") {
        let rest = &out[at + "(PostgreSQL)".len()..];
        if rest.starts_with(char::is_whitespace) {
            let token: String = rest
                .trim_start_matches(char::is_whitespace)
                .chars()
                .take_while(|character| !character.is_whitespace())
                .collect();
            if !token.is_empty() {
                return Some(token);
            }
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out.to_owned())
    }
}

/// The major version of a version string such as `"18.1"`, `"18beta1"` or `"18devel"`: `Some(18)`.
pub(crate) fn major_version(version: &str) -> Option<u32> {
    version
        .split(|character: char| !character.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::collections::BTreeMap;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStrExt as _;

    #[cfg(unix)]
    use tokio::io::AsyncBufReadExt as _;

    use super::*;
    #[cfg(unix)]
    use crate::transfer::log_tail::new_shared_tally;

    #[test]
    fn which_finds_executables_only() {
        // An absolute path to an executable resolves to itself.
        assert_eq!(
            configured("POWVIEW_PG_DUMP", Path::new("/bin/sh")).expect("found"),
            PathBuf::from("/bin/sh")
        );
        assert_eq!(
            configured("POWVIEW_PG_DUMP", Path::new("/nonexistent/powview/pg_dump")),
            Err(LocateError::NotExecutable {
                setting: "POWVIEW_PG_DUMP",
                path: PathBuf::from("/nonexistent/powview/pg_dump"),
            })
        );
        // A directory is not an executable.
        assert!(configured("POWVIEW_PG_DUMP", Path::new("/tmp")).is_err());
    }

    #[test]
    fn a_missing_path_names_the_path_in_its_message() {
        let error = configured("POWVIEW_PG_BIN", Path::new("/nonexistent/powview/psql"))
            .expect_err("missing");
        assert_eq!(
            error.message(),
            "POWVIEW_PG_BIN points to /nonexistent/powview/psql, which is not an executable file."
        );
    }

    #[test]
    fn major_version_reads_the_first_number() {
        assert_eq!(major_version("18.1"), Some(18));
        assert_eq!(major_version("16"), Some(16));
        assert_eq!(major_version("18beta1"), Some(18));
        assert_eq!(major_version("18devel"), Some(18));
        assert_eq!(major_version("weird"), None);
        assert_eq!(major_version(""), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_tool_sees_only_the_inherited_variables() {
        let own: BTreeMap<OsString, OsString> = std::env::vars_os().collect();
        let (inherited, dropped): (BTreeMap<_, _>, BTreeMap<_, _>) = own
            .into_iter()
            .partition(|(name, _)| INHERITED.iter().any(|kept| name == kept));
        assert!(inherited.contains_key(OsStr::new("PATH")));
        assert!(!dropped.is_empty(), "there is a variable to keep back");

        let output = tool_command(Path::new("/usr/bin/env"))
            .into_std()
            .arg("-0")
            .output()
            .expect("env runs");
        let seen: BTreeMap<OsString, OsString> = output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|line| !line.is_empty())
            .map(|line| {
                let mut parts = line.splitn(2, |byte| *byte == b'=');
                let mut part = || OsStr::from_bytes(parts.next().expect("a pair")).to_owned();
                (part(), part())
            })
            .collect();
        assert_eq!(seen, inherited);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_program_that_ended_before_the_stop_keeps_its_status() {
        let tally = new_shared_tally();
        let mut tool = Tool::start(
            &mut tool_command(Path::new("/bin/sh")),
            Stdio::null(),
            Stdio::null(),
            &tally,
        )
        .expect("sh starts");
        // Waiting here makes the program's end certain before the token is cancelled.
        let status = tool.child.wait().await.expect("sh ends");
        assert!(status.success());
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert_eq!(
            tool.finish(&cancel).await.expect("finished"),
            Exit::Ended(status)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_stop_ends_a_running_program() {
        let tally = new_shared_tally();
        let mut command = tool_command(Path::new("/bin/sh"));
        command.args(["-c", "exec /bin/sleep 30"]);
        let tool =
            Tool::start(&mut command, Stdio::null(), Stdio::null(), &tally).expect("sh starts");
        let cancel = CancellationToken::new();
        cancel.cancel();
        let exit = tool.finish(&cancel).await.expect("finished");
        assert_eq!(exit, Exit::Stopped);
        assert_eq!(exit.message("sleep", None), "sleep was stopped.");
    }

    /// Starts a shell script that prints a line when it is ready, and waits for that line.
    #[cfg(unix)]
    async fn ready_script(script: &str) -> Tool {
        let mut command = tool_command(Path::new("/bin/sh"));
        command.args(["-c", script]);
        let tally = new_shared_tally();
        let mut tool =
            Tool::start(&mut command, Stdio::null(), Stdio::piped(), &tally).expect("sh starts");
        let mut line = String::new();
        let stdout = tool.take_stdout().expect("the output is piped");
        tokio::io::BufReader::new(stdout)
            .read_line(&mut line)
            .await
            .expect("the script writes its line");
        assert_eq!(line, "ready\n");
        tool
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_stop_interrupts_the_program_so_that_it_can_clean_up() {
        let folder = tempfile::tempdir().expect("a folder");
        let note = folder.path().join("note");
        let mut tool = ready_script(&format!(
            "trap 'echo cleaned > \"{}\"; exit 3' INT; echo ready; while :; do /bin/sleep 0.05; done",
            note.display()
        ))
        .await;
        tool.stop();
        let exit = tool
            .finish(&CancellationToken::new())
            .await
            .expect("finished");
        assert_eq!(exit, Exit::Stopped);
        assert_eq!(
            std::fs::read_to_string(note).expect("the script wrote its note"),
            "cleaned\n"
        );
    }

    // The clock is paused, so the limit passes at once while the program waits.
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn a_program_that_ignores_the_interrupt_is_killed_at_the_limit() {
        let mut tool =
            ready_script("trap '' INT; echo ready; while :; do /bin/sleep 0.05; done").await;
        let started = tokio::time::Instant::now();
        tool.stop();
        let status = tool.end().await.expect("ended");
        assert!(started.elapsed() >= STOP_LIMIT, "it was killed too early");
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&status),
            Some(9)
        );
    }
}
