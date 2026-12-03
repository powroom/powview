//! Entry point of the pow/view server binary.
//!
//! Phase 0 serves the health probe and the OpenAPI document only. The listener
//! defaults match `server.ts` (`HOST=127.0.0.1`, `PORT=3333`); both can be set
//! with a flag or the environment variable of the same name.

use std::process::ExitCode;

use clap::Parser;
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

/// Command-line options for the pow/view server.
#[derive(Debug, Parser)]
#[command(
    version,
    about = "A web app for browsing and managing PostgreSQL databases."
)]
struct Args {
    /// Address to listen on.
    #[arg(
        long,
        env = "HOST",
        default_value = "127.0.0.1",
        value_parser = clap::builder::NonEmptyStringValueParser::new()
    )]
    host: String,

    /// Port to listen on.
    #[arg(
        long,
        env = "PORT",
        default_value_t = 3333,
        value_parser = clap::value_parser!(u16).range(1..)
    )]
    port: u16,
}

#[tokio::main]
async fn main() -> ExitCode {
    init_tracing();
    let args = Args::parse();
    match run(args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(%error, "pow/view stopped");
            ExitCode::FAILURE
        }
    }
}

/// Starts the listener and serves requests until a stop signal arrives.
async fn run(args: Args) -> std::io::Result<()> {
    let listener = TcpListener::bind((args.host.as_str(), args.port)).await?;
    let address = listener.local_addr()?;
    tracing::info!(%address, "pow/view listening");
    axum::serve(listener, powview_server::router())
        .with_graceful_shutdown(shutdown_signal())
        .await
}

/// Installs the log subscriber. `RUST_LOG` overrides the info-level default.
fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

/// Resolves when the process receives SIGINT or SIGTERM.
///
/// Both streams are registered up front. If one cannot be registered the
/// other still stops the server; if neither can, the server keeps serving
/// instead of shutting down on an error it cannot observe.
async fn shutdown_signal() {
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

    tracing::info!("shutdown signal received");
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
