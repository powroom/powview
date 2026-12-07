//! Entry point of the pow/view server binary.
//!
//! The listener settings are the reference's: `HOST` (default `127.0.0.1`)
//! and `PORT` (default 3333), also available as flags on the `serve`
//! subcommand. Every other subcommand is the CLI port (`src/cli/**`), whose
//! root command carries the reference's argument-parsing quirks; `serve` is
//! added to that root as one more subcommand.

use std::process::ExitCode;

use axum::serve::ListenerExt;
use clap::{Args, FromArgMatches};
use powview_server::cli::{self, Cli};
use powview_server::{ApiState, ConfigError, ServerConfig};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

/// Options of `powview serve`.
#[derive(Debug, clap::Args)]
struct ServeArgs {
    /// Address to listen on (default: HOST, else 127.0.0.1).
    #[arg(long, env = "HOST")]
    host: Option<String>,

    /// Port to listen on (default: PORT, else 3333).
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
    port: Option<u16>,
}

/// The root command: the CLI port's root (which reproduces the reference
/// parser, including its handling of `--help`, unknown commands and unknown
/// flags) with `serve` added as one more subcommand.
fn root_command() -> clap::Command {
    let serve = ServeArgs::augment_args(clap::Command::new("serve"))
        .about("Start the HTTP server.")
        .disable_version_flag(true)
        // The CLI root turns clap's help flag off for every subcommand, so
        // `serve` carries its own.
        .arg(
            clap::Arg::new("help")
                .long("help")
                .short('h')
                .action(clap::ArgAction::Help)
                .help("Print help."),
        );
    cli::command().subcommand(serve)
}

#[tokio::main]
async fn main() -> ExitCode {
    let matches = root_command().get_matches();
    if let Some(serve) = matches.subcommand_matches("serve") {
        let Ok(serve) = ServeArgs::from_arg_matches(serve) else {
            return ExitCode::FAILURE;
        };
        init_tracing();
        return match run(serve).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                // The reference prints an invalid PORT exactly once, with no
                // tracing decoration, and exits 1.
                if let RunError::Config(config) = &error {
                    eprintln!("{config}");
                } else {
                    tracing::error!(%error, "pow/view stopped");
                }
                ExitCode::FAILURE
            }
        };
    }
    // The CLI root never fails to parse: unknown input becomes an outcome
    // that prints the reference's message.
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());
    cli::run(cli).await
}

/// Starts the listener and serves requests until a stop signal arrives.
async fn run(args: ServeArgs) -> Result<(), RunError> {
    let config = ServerConfig::from_env(args.host.as_deref(), args.port)?;
    let state = ApiState::new(config.clone()).await?;
    let jobs = state.jobs().clone();
    let router = powview_server::build_router(state.clone());
    let listener = TcpListener::bind((config.host.as_str(), config.port)).await?;
    let address = listener.local_addr()?;
    // Small responses should not wait for Nagle; axum does not set this itself.
    let listener = listener.tap_io(|stream| {
        if let Err(error) = stream.set_nodelay(true) {
            tracing::warn!(%error, "could not set TCP_NODELAY");
        }
    });
    tracing::info!("pow/view running at http://{address}");
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal(state.shutdown().clone(), jobs))
    .await?;
    // `server.ts` forces the process out 250 ms after a stop signal, so child
    // processes cannot keep the loop alive. The timer below does the forcing;
    // this sleep gives it the chance before the runtime shuts down.
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    Ok(())
}

/// Anything that stops the server before it starts serving.
#[derive(Debug)]
enum RunError {
    /// Invalid configuration.
    Config(ConfigError),
    /// The auth store or data directory could not be loaded.
    Startup(powview_server::http::auth_store::StartupError),
    /// The listener could not be bound or failed while serving.
    Io(std::io::Error),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config(error) => error.fmt(formatter),
            Self::Startup(error) => error.fmt(formatter),
            Self::Io(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for RunError {}

impl From<ConfigError> for RunError {
    fn from(error: ConfigError) -> Self {
        Self::Config(error)
    }
}

impl From<powview_server::http::auth_store::StartupError> for RunError {
    fn from(error: powview_server::http::auth_store::StartupError) -> Self {
        Self::Startup(error)
    }
}

impl From<std::io::Error> for RunError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// Installs the log subscriber. `RUST_LOG` overrides the info-level default.
fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

/// Resolves when the process receives SIGINT or SIGTERM.
///
/// The reference runs the jobs stop hook, stops accepting connections, and
/// forces an exit 250 ms later in case a child process keeps the loop alive.
/// The hook registry and the timer are ported here. The state's job store is
/// stopped the same way `stop_jobs()` stops the process-wide one: running
/// jobs become `interrupted` with the reference's message, their children are
/// killed, and `stop().await` waits for the runners to settle before the
/// graceful shutdown drains the requests.
async fn shutdown_signal(
    shutdown: powview_server::ShutdownRegistry,
    jobs: powview_core::jobs::JobStore,
) {
    wait_for_signal().await;
    tracing::info!("shutdown signal received");
    powview_core::jobs::stop_jobs();
    jobs.stop_sync();
    jobs.stop().await;
    shutdown.run();
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        std::process::exit(0);
    });
}

/// Waits for SIGINT or SIGTERM. If neither can be registered the server keeps
/// serving instead of shutting down on an error it cannot observe.
async fn wait_for_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{Signal, SignalKind, signal};

        fn stream(kind: SignalKind, name: &str) -> Option<Signal> {
            match signal(kind) {
                Ok(stream) => Some(stream),
                Err(error) => {
                    tracing::error!(%error, "cannot listen for {name}");
                    None
                }
            }
        }

        let mut interrupt = stream(SignalKind::interrupt(), "SIGINT");
        let mut terminate = stream(SignalKind::terminate(), "SIGTERM");
        if interrupt.is_none() && terminate.is_none() {
            tracing::error!("no stop signal is available; the server keeps running");
            std::future::pending::<()>().await;
        }
        tokio::select! {
            () = receive(interrupt.as_mut()) => {}
            () = receive(terminate.as_mut()) => {}
        }
    }
    #[cfg(not(unix))]
    {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::error!(%error, "cannot listen for Ctrl+C; the server keeps running");
            std::future::pending::<()>().await;
        }
    }
}

/// Waits for one signal, or forever when that stream could not be registered.
#[cfg(unix)]
async fn receive(stream: Option<&mut tokio::signal::unix::Signal>) {
    match stream {
        Some(stream) => {
            stream.recv().await;
        }
        None => std::future::pending().await,
    }
}
