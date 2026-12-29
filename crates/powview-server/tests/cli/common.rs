//! Helpers shared by the CLI tests: a `powview serve` child process with its own
//! data folder, the runner for client commands, and the replacement of values
//! that change from run to run (ids, tokens, times and durations).

use std::path::PathBuf;
use std::process::Stdio;

#[cfg(unix)]
use crate::support::local_key;
use crate::support::{TestDir, free_port, wait_until};

/// The `powview` binary of this package.
pub const BIN: &str = env!("CARGO_BIN_EXE_powview");

/// Whether the server at `url` answers `GET /healthz`. Its port is open before its state is
/// ready, so a connection alone proves nothing.
async fn answers(url: &str) -> bool {
    reqwest::get(format!("{url}/healthz"))
        .await
        .is_ok_and(|answer| answer.status() == reqwest::StatusCode::OK)
}

/// The PostgreSQL client tools of the test run, when `POWVIEW_TEST_PG_BIN`
/// names their folder: the variables that point the server at them.
fn pg_tool_variables() -> Vec<(&'static str, std::ffi::OsString)> {
    match std::env::var_os("POWVIEW_TEST_PG_BIN") {
        Some(pg_bin) => {
            let dump = PathBuf::from(&pg_bin).join("pg_dump");
            vec![
                ("POWVIEW_PG_BIN", pg_bin),
                ("POWVIEW_PG_DUMP", dump.into_os_string()),
            ]
        }
        None => Vec::new(),
    }
}

/// Removes every variable that the program reads, so the variables of the developer's shell do not
/// leak into a run. Each run sets the ones it needs.
pub fn clear_environment(command: &mut std::process::Command) {
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("POWVIEW_") {
            command.env_remove(name);
        }
    }
    for name in [
        "HOST",
        "PORT",
        "RUST_LOG",
        "NO_COLOR",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
    ] {
        command.env_remove(name);
    }
}

/// A `powview serve` child process with its own data folder. The process is
/// killed when the value drops.
pub struct Server {
    #[cfg_attr(
        not(unix),
        expect(
            dead_code,
            reason = "only a stop signal reads it, and dropping it ends the program"
        )
    )]
    child: tokio::process::Child,
    /// The data folder (`POWVIEW_DATA_DIR`).
    pub data: TestDir,
    /// Where the server listens, `http://127.0.0.1:<port>`.
    pub url: String,
    /// The port.
    pub port: u16,
    log: TestDir,
}

impl Server {
    /// Starts a server with an admin account and waits until it answers.
    pub async fn start(name: &str) -> Self {
        Self::start_with(name, &[]).await
    }

    /// Like [`Server::start`], with more environment variables.
    pub async fn start_with(name: &str, extra: &[(&str, &str)]) -> Self {
        let data = TestDir::new(&format!("{name}-data"));
        let log = TestDir::new(&format!("{name}-log"));
        let port = free_port();
        let log_file =
            std::fs::File::create(log.path().join("server.log")).expect("the log file is created");
        let mut command = tokio::process::Command::new(BIN);
        command
            .arg("serve")
            .stdin(Stdio::null())
            .stdout(log_file.try_clone().expect("the log file clones"))
            .stderr(log_file)
            .kill_on_drop(true);
        clear_environment(command.as_std_mut());
        command
            .env("POWVIEW_DATA_DIR", data.path())
            .env("HOST", "127.0.0.1")
            .env("PORT", port.to_string())
            .env("POWVIEW_UPDATE_CHECK", "off")
            .env("POWVIEW_ADMIN_PASSWORD", crate::support::PASSWORD);
        for (name, value) in pg_tool_variables() {
            command.env(name, value);
        }
        for (name, value) in extra {
            command.env(name, value);
        }
        let child = command.spawn().expect("the server starts");
        let url = format!("http://127.0.0.1:{port}");
        wait_until("the server answers", async || answers(&url).await).await;
        Self {
            child,
            data,
            url,
            port,
            log,
        }
    }

    /// What the server has logged so far.
    pub fn log(&self) -> String {
        std::fs::read_to_string(self.log.path().join("server.log")).expect("the log is readable")
    }

    /// Sends a signal to the process, by its name without `SIG`.
    #[cfg(unix)]
    pub fn send_signal(&self, signal: &str) {
        let pid = self.child.id().expect("the process is running");
        let kill = std::process::Command::new("kill")
            .args(["-s", signal, &pid.to_string()])
            .status()
            .expect("kill runs");
        assert!(kill.success(), "SIG{signal} is not sent: {kill}");
    }

    /// Sends SIGTERM and waits for the end of the process. Returns its exit status and the time
    /// that took.
    #[cfg(unix)]
    pub async fn stop(&mut self) -> (std::process::ExitStatus, std::time::Duration) {
        let sent = std::time::Instant::now();
        self.send_signal("TERM");
        (self.ended().await, sent.elapsed())
    }

    /// Waits for the end of the process and returns its exit status.
    #[cfg(unix)]
    pub async fn ended(&mut self) -> std::process::ExitStatus {
        tokio::time::timeout(std::time::Duration::from_secs(30), self.child.wait())
            .await
            .expect("the server stops within 30 seconds")
            .expect("the process is waited for")
    }

    /// The local key that the server wrote to its data folder.
    #[cfg(unix)]
    pub fn local_key(&self) -> String {
        let file = powview_core::auth::file::load(&self.data.path().join("auth.json"))
            .expect("the auth file loads");
        local_key(&file)
    }

    /// A runner for client commands against this server.
    pub fn cli(&self) -> Cli {
        Cli {
            url: self.url.clone(),
            data: self.data.path().to_owned(),
            token: None,
        }
    }
}

/// Runs client commands of the `powview` binary.
pub struct Cli {
    /// `POWVIEW_URL`.
    pub url: String,
    /// `POWVIEW_DATA_DIR`.
    pub data: PathBuf,
    /// `POWVIEW_TOKEN`, when set.
    pub token: Option<String>,
}

/// The result of one run, with the values it names replaced by placeholders.
#[derive(Debug, Clone)]
pub struct Run {
    /// The exit code.
    pub code: Option<i32>,
    /// Standard output.
    pub stdout: String,
    /// Standard error.
    pub stderr: String,
}

impl Run {
    /// Replaces `from` with `to` in both streams.
    pub fn replace(mut self, from: &str, to: &str) -> Self {
        self.stdout = self.stdout.replace(from, to);
        self.stderr = self.stderr.replace(from, to);
        self
    }

    /// Replaces times and durations, then checks the exit code and both
    /// streams exactly.
    pub fn expect(&self, code: i32, stdout: &str, stderr: &str) {
        let run = scrub_run(self.clone());
        assert_eq!(
            run.code,
            Some(code),
            "exit code\nstdout: {:?}\nstderr: {:?}",
            run.stdout,
            run.stderr
        );
        assert_eq!(run.stdout, stdout, "stdout");
        assert_eq!(run.stderr, stderr, "stderr");
    }
}

/// Replaces the times and durations of a run with placeholders.
fn scrub_run(run: Run) -> Run {
    Run {
        code: run.code,
        stdout: scrub_times(&run.stdout),
        stderr: scrub_times(&run.stderr),
    }
}

impl Cli {
    /// Runs `powview <args>` with no standard input.
    pub async fn run(&self, args: &[&str]) -> Run {
        self.run_with(args, &[], None).await
    }

    /// Runs `powview <args>` with `stdin` as standard input (`None`: no input).
    pub async fn run_stdin(&self, args: &[&str], stdin: &[u8]) -> Run {
        self.run_with(args, &[], Some(stdin)).await
    }

    /// The `powview` command for this server and data folder, with the
    /// environment the tests need and `env` added. The caller sets the
    /// standard streams.
    pub fn command(&self, args: &[&str], env: &[(&str, &str)]) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(BIN);
        command.args(args).kill_on_drop(true);
        clear_environment(command.as_std_mut());
        command
            .env("POWVIEW_URL", &self.url)
            .env("POWVIEW_DATA_DIR", &self.data)
            .env("POWVIEW_UPDATE_CHECK", "off");
        if let Some(token) = &self.token {
            command.env("POWVIEW_TOKEN", token);
        }
        for (name, value) in pg_tool_variables() {
            command.env(name, value);
        }
        for (name, value) in env {
            command.env(name, value);
        }
        command
    }

    /// Runs `powview <args>` with extra environment variables and optional input.
    pub async fn run_with(&self, args: &[&str], env: &[(&str, &str)], stdin: Option<&[u8]>) -> Run {
        use tokio::io::AsyncWriteExt as _;

        let mut command = self.command(args, env);
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            });
        let mut child = command.spawn().expect("the command starts");
        if let Some(bytes) = stdin {
            let mut pipe = child.stdin.take().expect("stdin is piped");
            pipe.write_all(bytes).await.expect("the input is written");
            drop(pipe);
        }
        let output = child.wait_with_output().await.expect("the command ends");
        Run {
            code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }
}

/// Replaces ISO times (with optional milliseconds and `Z`) with `<time>`,
/// padded with dashes to the same length, the durations `N ms` and
/// `"durationMs": N` with `<ms>`, and byte counts such as `1.4 KB` with `<size>`.
pub fn scrub_times(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < bytes.len() {
        if is_iso_time(&bytes[index..]) {
            let mut end = index + 19;
            if bytes.get(end) == Some(&b'.') {
                end += 4;
            }
            if bytes.get(end) == Some(&b'Z') {
                end += 1;
            }
            // The placeholder keeps the length of the time, so table columns keep their width.
            out.push_str("<time>");
            out.push_str(&"-".repeat(end - index - "<time>".len()));
            index = end;
            continue;
        }
        if bytes[index].is_ascii_digit() && (index == 0 || !bytes[index - 1].is_ascii_digit()) {
            let digits = bytes[index..]
                .iter()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
            if bytes[index + digits..].starts_with(b" ms") {
                out.push_str("<ms>");
                index += digits;
                continue;
            }
        }
        if let Some(length) = size_length(&bytes[index..]) {
            out.push_str("<size>");
            index += length;
            continue;
        }
        let rest = &text[index..];
        if let Some(after) = rest.strip_prefix("\"durationMs\": ") {
            let digits = after
                .bytes()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
            if digits > 0 {
                out.push_str("\"durationMs\": <ms>");
                index += "\"durationMs\": ".len() + digits;
                continue;
            }
        }
        let width = text[index..].chars().next().map_or(1, char::len_utf8);
        out.push_str(&text[index..index + width]);
        index += width;
    }
    out
}

/// The length of a byte count such as `1.4 KB` or `684 B` at the start of
/// `bytes`, when there is one.
fn size_length(bytes: &[u8]) -> Option<usize> {
    let digits = bytes
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    if digits == 0 {
        return None;
    }
    let mut length = digits;
    if bytes.get(length) == Some(&b'.') && bytes.get(length + 1).is_some_and(u8::is_ascii_digit) {
        length += 1 + bytes[length + 1..]
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
    }
    for unit in [&b" KB"[..], b" MB", b" GB", b" B"] {
        if bytes[length..].starts_with(unit)
            && !bytes
                .get(length + unit.len())
                .is_some_and(u8::is_ascii_alphabetic)
        {
            return Some(length + unit.len());
        }
    }
    None
}

fn is_iso_time(bytes: &[u8]) -> bool {
    const SHAPE: &[u8; 19] = b"dddd-dd-ddTdd:dd:dd";
    bytes.len() >= 19
        && SHAPE.iter().zip(bytes).all(|(shape, byte)| match shape {
            b'd' => byte.is_ascii_digit(),
            other => other == byte,
        })
}

/// The `id` of a JSON answer of the CLI.
pub fn json_id(stdout: &str) -> String {
    let value: serde_json::Value = serde_json::from_str(stdout).expect("stdout is JSON");
    value["id"].as_str().expect("an id").to_owned()
}
