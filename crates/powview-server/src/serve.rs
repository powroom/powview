//! `powview serve`: the HTTP server's bootstrap.
//!
//! The listener settings are `HOST` (default `127.0.0.1`) and `PORT` (default
//! 3333), also available as flags. Startup is config -> listener -> state -> router. A
//! connection that comes in before the state is ready waits for its answer.
//!
//! A SIGINT or SIGTERM starts the shutdown. The server stops accepting connections, the job store
//! stops its tools, and the running requests finish, together with the work that goes on after its
//! request. When they do not finish in time, their statements are stopped, and then their
//! connections are cut. All of it has one time limit, [`SHUTDOWN_LIMIT`].

mod connections;

use std::future::Future;
use std::io::IsTerminal as _;
use std::pin::{Pin, pin};
use std::process::ExitCode;
use std::time::Duration;

use clap::Args;
use tokio::net::TcpListener;
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::LevelFilter;

use powview_core::config::SettingError;

use crate::signals::StopSignals;
use crate::{ApiState, ServerConfig};
use connections::serve_connections;

/// The time a shutdown may take. Docker sends SIGKILL 10 seconds after its stop signal, so the
/// server stays under that. What is still running when the limit ends is dropped, and the process
/// exits.
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(8);

/// The time that the running requests get to finish by themselves after the stop signal.
const REQUEST_LIMIT: Duration = Duration::from_secs(5);

/// The time that the requests get to send their answers after their statements were stopped.
const STATEMENT_LIMIT: Duration = Duration::from_secs(1);

/// How long a connection may wait for its next request, and how long the head of a request may take.
///
/// A reverse proxy keeps idle connections to its servers and uses them again: nginx for 60 seconds,
/// Traefik for 90 seconds and Caddy for 2 minutes. This is longer than all of them, so that the
/// proxy ends an idle connection first. When the server did it, the next request of the proxy could
/// meet the end of the connection and fail.
const HEAD_LIMIT: Duration = Duration::from_secs(180);

/// Options of `powview serve`.
#[derive(Debug, Args)]
pub struct ServeArgs {
    /// Address to listen on. Default: the HOST variable, else 127.0.0.1.
    #[arg(long)]
    host: Option<String>,

    /// Port to listen on. Default: the PORT variable, else 3333.
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
    port: Option<u16>,
}

/// Runs `powview serve`: starts tracing, then serves until a stop signal arrives.
pub async fn run(args: ServeArgs) -> ExitCode {
    if let Err(message) = init_tracing() {
        // A bad log filter is printed once, without tracing, like the other settings.
        eprintln!("{message}");
        return ExitCode::FAILURE;
    }
    match serve(args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // An invalid setting is printed as it is, without the decoration of a log line.
            if let RunError::Config(config) = &error {
                eprintln!("{config}");
            } else {
                tracing::error!(%error, "pow/view stopped");
            }
            ExitCode::FAILURE
        }
    }
}

/// Starts the listener and serves requests until a stop signal arrives and the shutdown ends.
async fn serve(args: ServeArgs) -> Result<(), RunError> {
    // Registered first, so a process that cannot listen for stop signals does not start.
    let mut signals = StopSignals::register().map_err(RunError::Signals)?;
    let config = ServerConfig::from_env(args.host.as_deref(), args.port)?;
    // Opened before the state. A second server on the same address ends here, before it changes the
    // data folder of the first one: opening the job store marks the running jobs as interrupted.
    let listener = TcpListener::bind((config.host.as_str(), config.port))
        .await
        .map_err(|error| RunError::Listen {
            host: config.host.clone(),
            port: config.port,
            error,
        })?;
    let address = listener.local_addr().map_err(RunError::Address)?;
    let state = ApiState::new(config).await?;
    let router = crate::build_router(state.clone());
    tracing::info!("pow/view running at http://{address}");

    // Cancelling `stop` closes the idle connections and stops the accepting. `cut` ends the
    // connections that are still open at the last step of a shutdown.
    let stop = CancellationToken::new();
    let cut = CancellationToken::new();
    let mut serving = pin!(serve_connections(
        listener,
        router,
        HEAD_LIMIT,
        stop.clone(),
        cut.clone(),
    ));

    tokio::select! {
        // Ends only after `stop`, so this branch does nothing but drive the server.
        () = serving.as_mut() => {}
        _ = signals.recv() => tracing::info!("shutdown signal received"),
    }
    shut_down(&state, &stop, &cut, serving).await;
    Ok(())
}

/// Stops the server in three steps, which all end within [`SHUTDOWN_LIMIT`]:
///
/// 1. The running requests get [`REQUEST_LIMIT`] to finish by themselves.
/// 2. Their SQL statements are stopped, and the requests get [`STATEMENT_LIMIT`] more to answer.
/// 3. The connections are cut: the requests that are still running, such as an export, are dropped.
///
/// Dropping a request stops its statement too. Then the tasks that go on after their requests end,
/// and the pools are closed, which stops the statements that were abandoned.
///
/// More stop signals change nothing. One Ctrl+C can arrive several times: the terminal sends it to
/// every program in front, and npm and the launcher pass theirs on.
async fn shut_down(
    state: &ApiState,
    stop: &CancellationToken,
    cut: &CancellationToken,
    serving: Pin<&mut impl Future<Output = ()>>,
) {
    let started = Instant::now();
    stop.cancel();
    let mut drained = pin!(async {
        // The job store stops its tools while the connections are drained.
        tokio::join!(state.jobs().stop(), serving);
        // No request runs any more, so no new work starts.
        state.finish_work().await;
    });

    if timeout_at(started + REQUEST_LIMIT, drained.as_mut())
        .await
        .is_ok()
    {
        return;
    }
    tracing::info!(
        "the running requests did not finish within {REQUEST_LIMIT:?}; their statements are stopped"
    );
    state.stop_queries();
    // Counted from here: a machine that stood still for a moment must not use up this time.
    let answered = (Instant::now() + STATEMENT_LIMIT).min(started + SHUTDOWN_LIMIT);
    if timeout_at(answered, drained.as_mut()).await.is_ok() {
        return;
    }
    tracing::warn!("the requests still running are cut off");
    cut.cancel();
    if timeout_at(started + SHUTDOWN_LIMIT, drained).await.is_err() {
        tracing::warn!(
            "pow/view stopped after {SHUTDOWN_LIMIT:?}; the work still running was dropped"
        );
    }
}

/// Anything that stops the server before or while it serves.
#[derive(Debug)]
enum RunError {
    /// The process could not listen for stop signals.
    Signals(std::io::Error),
    /// Invalid configuration.
    Config(SettingError),
    /// The state could not be built, for example because `auth.json` could not be loaded.
    Startup(crate::http::state::StateError),
    /// The address could not be opened.
    Listen {
        /// The `HOST` that was asked for.
        host: String,
        /// The `PORT` that was asked for.
        port: u16,
        /// Why it could not be opened.
        error: std::io::Error,
    },
    /// The address of the listener could not be read.
    Address(std::io::Error),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Signals(error) => write!(formatter, "could not listen for stop signals: {error}"),
            Self::Config(error) => error.fmt(formatter),
            Self::Startup(error) => error.fmt(formatter),
            Self::Listen { host, port, error } => {
                write!(
                    formatter,
                    "could not listen on {host}, port {port}: {error}"
                )
            }
            Self::Address(error) => {
                write!(
                    formatter,
                    "could not read the address of the listener: {error}"
                )
            }
        }
    }
}

impl std::error::Error for RunError {}

impl From<SettingError> for RunError {
    fn from(error: SettingError) -> Self {
        Self::Config(error)
    }
}

impl From<crate::http::state::StateError> for RunError {
    fn from(error: crate::http::state::StateError) -> Self {
        Self::Startup(error)
    }
}

/// The log filter without `RUST_LOG`. The MCP library logs every request at `info` and every mistake
/// of a client at `warn`, and the client gets the mistake as its answer.
const DEFAULT_LOG_FILTER: &str = "info,rmcp=error";

/// Installs the log subscriber. `RUST_LOG` sets the filter, and unset or empty means
/// [`DEFAULT_LOG_FILTER`]. A filter that does not parse is an error.
fn init_tracing() -> Result<(), String> {
    let filter = match std::env::var_os("RUST_LOG") {
        None => EnvFilter::new(DEFAULT_LOG_FILTER),
        Some(_) => EnvFilter::builder()
            .with_default_directive(LevelFilter::INFO.into())
            .try_from_env()
            .map_err(|error| {
                format!(
                    "[powview] RUST_LOG must be a valid log filter: {error}. Fix it or unset it."
                )
            })?,
    };
    // Colors are for a terminal. A log file, `docker logs` and a log collector get plain text.
    let colors = std::io::stdout().is_terminal()
        && std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(colors)
        .init();
    Ok(())
}
