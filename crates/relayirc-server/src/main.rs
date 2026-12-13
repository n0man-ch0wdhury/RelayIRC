//! Command-line entry point for the RelayIRC server.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use clap::Parser;
use relayirc_server::{Config, Server, tls};
use tokio_util::sync::CancellationToken;
use tracing::info;
use tracing_subscriber::EnvFilter;

/// RelayIRC server. Set RUST_LOG=debug for verbose logs.
#[derive(Parser)]
#[command(name = "relayirc-server", version)]
struct Args {
    /// Plaintext listen address
    #[arg(long, default_value = "127.0.0.1:6667")]
    bind: SocketAddr,

    /// TLS listen address, used when a certificate is given
    #[arg(long, default_value = "127.0.0.1:6697")]
    tls_bind: SocketAddr,

    /// PEM certificate chain; enables the TLS listener
    #[arg(long, value_name = "FILE", requires = "tls_key")]
    tls_cert: Option<PathBuf>,

    /// PEM private key for --tls-cert
    #[arg(long, value_name = "FILE", requires = "tls_cert")]
    tls_key: Option<PathBuf>,

    /// Serve TLS only, without a plaintext listener
    #[arg(long, requires = "tls_cert")]
    tls_only: bool,

    /// Server name shown to clients
    #[arg(long, default_value = "irc.relayirc.local")]
    server_name: String,

    /// Network name shown to clients
    #[arg(long, default_value = "RelayIRC")]
    network: String,

    /// Message of the day, or @FILE to read it from a file
    #[arg(
        long,
        value_name = "TEXT|@FILE",
        default_value = "Welcome to RelayIRC."
    )]
    motd: String,

    /// Require this password (PASS). Prefer the environment variable: command
    /// lines are visible to other local users
    #[arg(long, env = "RELAYIRC_PASSWORD", hide_env_values = true)]
    password: Option<String>,

    /// SQLite file for accounts, created if missing. Without it, accounts are
    /// disabled
    #[arg(long, value_name = "FILE")]
    db: Option<PathBuf>,

    /// Maximum simultaneous connections
    #[arg(long, default_value_t = 1024, value_parser = clap::value_parser!(u32).range(1..=1_000_000))]
    max_clients: u32,

    /// Sustained messages per second allowed per client
    #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u32).range(1..))]
    rate: u32,

    /// Messages a client may send in a burst
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..))]
    burst: u32,

    /// Seconds of silence before a client is pinged
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..=86_400))]
    ping_interval: u64,

    /// Seconds a pinged client has to respond
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(1..=86_400))]
    pong_timeout: u64,
}

impl Args {
    fn config(&self) -> Result<Config> {
        for (flag, value) in [
            ("--server-name", &self.server_name),
            ("--network", &self.network),
        ] {
            ensure!(
                !value.is_empty()
                    && value.len() <= 63
                    && value.chars().all(|c| c.is_ascii_graphic()),
                "{flag} must be 1 to 63 printable ASCII characters without spaces"
            );
        }
        ensure!(
            !self.server_name.contains([':', '!', '@']),
            "--server-name must not contain ':', '!' or '@'"
        );
        let motd = match self.motd.strip_prefix('@') {
            Some(path) => std::fs::read_to_string(path)
                .with_context(|| format!("cannot read MOTD file {path}"))?,
            None => self.motd.clone(),
        };
        Ok(Config {
            server_name: self.server_name.clone(),
            network: self.network.clone(),
            motd: motd.lines().map(str::to_owned).collect(),
            password: self.password.clone().filter(|p| !p.is_empty()),
            max_clients: self.max_clients as usize,
            rate: self.rate.into(),
            burst: self.burst.into(),
            ping_interval: Duration::from_secs(self.ping_interval),
            pong_timeout: Duration::from_secs(self.pong_timeout),
            ..Config::default()
        })
    }
}

#[cfg(unix)]
async fn termination() -> std::io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result,
        _ = terminate.recv() => Ok(()),
    }
}

#[cfg(not(unix))]
async fn termination() -> std::io::Result<()> {
    tokio::signal::ctrl_c().await
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_writer(std::io::stderr)
        .init();

    let mut server = Server::new(args.config()?);
    if let Some(path) = &args.db {
        server.use_database(path)?;
    }
    if !args.tls_only {
        server
            .listen(args.bind, None)
            .await
            .with_context(|| format!("cannot listen on {}", args.bind))?;
    }
    if let (Some(cert), Some(key)) = (&args.tls_cert, &args.tls_key) {
        server
            .listen(args.tls_bind, Some(tls::load(cert, key)?))
            .await
            .with_context(|| format!("cannot listen on {}", args.tls_bind))?;
    }

    let shutdown = CancellationToken::new();
    let running = tokio::spawn(server.run(shutdown.clone()));
    termination().await.context("cannot listen for signals")?;
    info!("shutting down");
    shutdown.cancel();
    running.await.context("server task failed")
}
