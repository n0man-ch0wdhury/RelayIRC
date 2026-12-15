//! Command-line entry point for the RelayIRC server.

use std::io::{self, IsTerminal};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use relayirc_server::accounts::{AccountStore, password_problem};
use relayirc_server::history::parse_retention;
use relayirc_server::network::Network;
use relayirc_server::tls::Certificate;
use relayirc_server::{Config, Server, database};
use tokio_util::sync::CancellationToken;
use tracing::{error, info};
use tracing_subscriber::EnvFilter;
use url::{Host, Url};

/// RelayIRC server. Set RUST_LOG=debug for verbose logs.
#[derive(Parser)]
#[command(name = "relayirc-server", version)]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,

    /// Plaintext listen address
    #[arg(long, default_value = "127.0.0.1:6667", env = "RELAYIRC_BIND")]
    bind: SocketAddr,

    /// TLS listen address, used when a certificate is given
    #[arg(long, default_value = "127.0.0.1:6697", env = "RELAYIRC_TLS_BIND")]
    tls_bind: SocketAddr,

    /// PEM certificate chain; enables the TLS listener
    #[arg(
        long,
        value_name = "FILE",
        requires = "tls_key",
        env = "RELAYIRC_TLS_CERT"
    )]
    tls_cert: Option<PathBuf>,

    /// PEM private key for --tls-cert
    #[arg(
        long,
        value_name = "FILE",
        requires = "tls_cert",
        env = "RELAYIRC_TLS_KEY"
    )]
    tls_key: Option<PathBuf>,

    /// Serve TLS only, without a plaintext listener
    #[arg(long, requires = "tls_cert", env = "RELAYIRC_TLS_ONLY")]
    tls_only: bool,

    /// Tell clients to connect only with TLS for this many days. They will
    /// refuse anything else, so the certificate must be, and stay, one that they
    /// trust. 0 takes it back
    #[arg(
        long,
        value_name = "DAYS",
        requires = "tls_cert",
        value_parser = clap::value_parser!(u32).range(..=3650),
        env = "RELAYIRC_STS"
    )]
    sts: Option<u32>,

    /// The TLS port as clients see it, for --sts [default: that of --tls-bind]
    #[arg(long, value_name = "PORT", requires = "sts", env = "RELAYIRC_STS_PORT")]
    sts_port: Option<u16>,

    /// WebSocket listen address without TLS, for use behind a proxy
    #[arg(long, value_name = "ADDRESS", env = "RELAYIRC_WS_BIND")]
    ws_bind: Option<SocketAddr>,

    /// WebSocket listen address with TLS
    #[arg(
        long,
        value_name = "ADDRESS",
        requires = "tls_cert",
        env = "RELAYIRC_WSS_BIND"
    )]
    wss_bind: Option<SocketAddr>,

    /// Site whose pages may connect by WebSocket, such as
    /// https://chat.example.org, or * for any. May be repeated, or a list
    /// separated by commas
    #[arg(
        long,
        value_name = "ORIGIN",
        value_parser = parse_origin,
        env = "RELAYIRC_WS_ORIGIN",
        value_delimiter = ','
    )]
    ws_origin: Vec<String>,

    /// Serve a web page to chat from, on the WebSocket addresses
    #[arg(long, env = "RELAYIRC_WEB_CLIENT")]
    web_client: bool,

    /// Address or range of a proxy that reports the actual client in
    /// X-Forwarded-For and X-Forwarded-Proto. May be repeated, or a list
    /// separated by commas
    #[arg(
        long,
        value_name = "ADDRESS",
        value_parser = Network::parse,
        env = "RELAYIRC_WS_PROXY",
        value_delimiter = ','
    )]
    ws_proxy: Vec<Network>,

    /// Address to serve metrics on for Prometheus, at /metrics. Anyone who can
    /// connect to it can read them
    #[arg(long, value_name = "ADDRESS", env = "RELAYIRC_METRICS_BIND")]
    metrics_bind: Option<SocketAddr>,

    /// Server name shown to clients
    #[arg(
        long,
        default_value = "irc.relayirc.local",
        env = "RELAYIRC_SERVER_NAME"
    )]
    server_name: String,

    /// Network name shown to clients
    #[arg(long, default_value = "RelayIRC", env = "RELAYIRC_NETWORK")]
    network: String,

    /// Message of the day, or @FILE to read it from a file
    #[arg(
        long,
        value_name = "TEXT|@FILE",
        default_value = "Welcome to RelayIRC.",
        env = "RELAYIRC_MOTD"
    )]
    motd: String,

    /// Require this password (PASS). Prefer the environment variable: command
    /// lines are visible to other local users
    #[arg(long, env = "RELAYIRC_PASSWORD", hide_env_values = true)]
    password: Option<String>,

    /// SQLite file for accounts, created if missing. Without it, accounts are
    /// disabled
    #[arg(long, value_name = "FILE", env = "RELAYIRC_DB")]
    db: Option<PathBuf>,

    /// Account that becomes a server operator when it logs in. It must already
    /// be registered. May be repeated, or a list separated by commas
    #[arg(
        long,
        value_name = "ACCOUNT",
        requires = "db",
        env = "RELAYIRC_OPERATOR",
        value_delimiter = ','
    )]
    operator: Vec<String>,

    /// How long channels keep messages for logged-in members who are away: from
    /// 1m to 7d, or off. Channel operators can change it with mode +H. Needs
    /// --db
    #[arg(long, value_name = "TIME", default_value = "24h", value_parser = parse_history, env = "RELAYIRC_HISTORY")]
    history: History,

    /// File with the key that encrypts kept messages, created if missing
    /// [default: the --db file's name followed by .key]
    #[arg(long, value_name = "FILE", env = "RELAYIRC_HISTORY_KEY")]
    history_key: Option<PathBuf>,

    /// Delete kept messages as soon as every member has received them. Channel
    /// operators can change it with mode +D
    #[arg(long, env = "RELAYIRC_HISTORY_UNTIL_SEEN")]
    history_until_seen: bool,

    /// Public address of the web client, such as https://chat.example.org/. The
    /// terminal client needs it to share images
    #[arg(long, value_name = "URL", requires = "web_client", value_parser = parse_web_url, env = "RELAYIRC_WEB_URL")]
    web_url: Option<String>,

    /// How long shared images are kept: from 1m to 7d, or off.
    /// Needs --db and --web-client
    #[arg(long, value_name = "TIME", default_value = "24h", value_parser = parse_history, env = "RELAYIRC_IMAGES")]
    images: History,

    /// Largest image accepted, in megabytes
    #[arg(long, value_name = "MB", default_value_t = 5, value_parser = clap::value_parser!(u16).range(1..=100), env = "RELAYIRC_IMAGE_SIZE")]
    image_size: u16,

    /// Space for all images, in megabytes. An account can use a tenth of it
    #[arg(long, value_name = "MB", default_value_t = 1000, value_parser = clap::value_parser!(u32).range(1..), env = "RELAYIRC_IMAGE_SPACE")]
    image_space: u32,

    /// Show the title and description of linked pages in the web client. The
    /// server opens the links for that, so their sites see its address. Needs
    /// --db
    #[arg(long, requires = "db", env = "RELAYIRC_LINK_PREVIEWS")]
    link_previews: bool,

    /// Maximum simultaneous connections
    #[arg(long, default_value_t = 1024, value_parser = clap::value_parser!(u32).range(1..=1_000_000), env = "RELAYIRC_MAX_CLIENTS")]
    max_clients: u32,

    /// Sustained messages per second allowed per client
    #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u32).range(1..), env = "RELAYIRC_RATE")]
    rate: u32,

    /// Messages a client may send in a burst
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..), env = "RELAYIRC_BURST")]
    burst: u32,

    /// Seconds of silence before a client is pinged
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..=86_400), env = "RELAYIRC_PING_INTERVAL")]
    ping_interval: u64,

    /// Seconds a pinged client has to respond
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(1..=86_400), env = "RELAYIRC_PONG_TIMEOUT")]
    pong_timeout: u64,
}

/// `None` is off. An alias, because clap gives `Option` fields another meaning.
type History = std::option::Option<Duration>;

fn parse_history(text: &str) -> Result<History> {
    match text {
        "off" => Ok(None),
        _ => parse_retention(text).map(Some),
    }
}

/// Accepts what browsers send as `Origin`: a scheme and host without a path.
fn parse_origin(text: &str) -> Result<String> {
    let host = text.split_once("://").map(|(_, host)| host);
    ensure!(
        text == "*" || host.is_some_and(|h| !h.is_empty() && !h.contains('/')),
        "use a scheme and host without a path, such as https://chat.example.org"
    );
    Ok(text.to_owned())
}

/// Accepts the address of a page that others can reach safely.
fn parse_web_url(text: &str) -> Result<String> {
    let mut url = Url::parse(text).context("use an address such as https://chat.example.org/")?;
    let local = match url.host() {
        Some(Host::Domain(name)) => name == "localhost",
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && local),
        "it must start with https://, unless it is on this machine"
    );
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "use only a host and a path"
    );
    if !url.path().ends_with('/') {
        url.set_path(&format!("{}/", url.path()));
    }
    // It is sent in one line, along with other things.
    ensure!(url.as_str().len() <= 200, "it is too long");
    Ok(url.into())
}

#[derive(Subcommand)]
enum Command {
    /// Replace the password of an account, for someone who has forgotten it.
    /// Works while the server is running. Needs --db
    SetPassword {
        /// Account name
        account: String,
    },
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
            operators: self.operator.clone(),
            history: self.history,
            history_until_seen: self.history_until_seen,
            history_key: self.history_key.clone(),
            images: self.images,
            image_size: usize::from(self.image_size) * 1_000_000,
            image_space: u64::from(self.image_space) * 1_000_000,
            web_url: self.web_url.clone(),
            link_previews: self.link_previews,
            ws_origins: self.ws_origin.clone(),
            web_client: self.web_client,
            ws_proxies: self.ws_proxy.clone(),
            sts: self.sts.map(|days| {
                let port = self.sts_port.unwrap_or(self.tls_bind.port());
                (port, Duration::from_secs(u64::from(days) * 24 * 3600))
            }),
            max_clients: self.max_clients as usize,
            rate: self.rate.into(),
            burst: self.burst.into(),
            ping_interval: Duration::from_secs(self.ping_interval),
            pong_timeout: Duration::from_secs(self.pong_timeout),
            ..Config::default()
        })
    }
}

/// Asks for a new password, or reads one line if input is not a terminal.
fn read_new_password(account: &str) -> Result<String> {
    if !io::stdin().is_terminal() {
        let mut line = String::new();
        io::stdin().read_line(&mut line)?;
        return Ok(line.trim_end_matches(['\r', '\n']).to_owned());
    }
    let password = rpassword::prompt_password(format!("New password for {account}: "))?;
    let repeated = rpassword::prompt_password("Repeat it: ")?;
    ensure!(password == repeated, "the passwords do not match");
    Ok(password)
}

fn set_password(db: &Path, account: &str) -> Result<()> {
    // Opening would create it, and then report a missing account instead.
    ensure!(db.exists(), "there is no database at {}", db.display());
    let store = AccountStore::new(database::open(db)?);
    let password = read_new_password(account).context("cannot read the password")?;
    if let Some((_, problem)) = password_problem(&password) {
        bail!("{problem}");
    }
    ensure!(
        store.set_password(account, &password)?,
        "there is no account named '{account}'"
    );
    println!("Password changed.");
    Ok(())
}

/// Returns on `SIGINT` or `SIGTERM`. Until then, `SIGHUP` reloads the certificate.
#[cfg(unix)]
async fn wait_for_termination(certificate: Option<&Certificate>) -> io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut reload = signal(SignalKind::hangup())?;
    loop {
        tokio::select! {
            _ = terminate.recv() => return Ok(()),
            _ = interrupt.recv() => return Ok(()),
            _ = reload.recv() => match certificate.map(Certificate::reload) {
                Some(Ok(())) => info!("certificate reloaded"),
                Some(Err(error)) => {
                    error!("cannot reload the certificate, keeping the old one: {error:#}");
                }
                None => info!("nothing to reload without a certificate"),
            },
        }
    }
}

#[cfg(not(unix))]
async fn wait_for_termination(_: Option<&Certificate>) -> io::Result<()> {
    tokio::signal::ctrl_c().await
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    if let Some(Command::SetPassword { account }) = &args.command {
        let db = args.db.as_deref().context("--db is required")?;
        return set_password(db, account);
    }
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_ansi(io::stderr().is_terminal())
        .with_writer(io::stderr)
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
    let mut certificate = None;
    if let (Some(cert), Some(key)) = (args.tls_cert, args.tls_key) {
        let loaded = Certificate::load(cert, key)?;
        let tls = certificate.insert(loaded).server_config()?;
        server
            .listen(args.tls_bind, Some(tls.clone()))
            .await
            .with_context(|| format!("cannot listen on {}", args.tls_bind))?;
        if let Some(bind) = args.wss_bind {
            server
                .listen_websocket(bind, Some(tls))
                .await
                .with_context(|| format!("cannot listen on {bind}"))?;
        }
    }
    if let Some(bind) = args.metrics_bind {
        server
            .listen_metrics(bind)
            .await
            .with_context(|| format!("cannot listen on {bind}"))?;
    }
    if let Some(bind) = args.ws_bind {
        server
            .listen_websocket(bind, None)
            .await
            .with_context(|| format!("cannot listen on {bind}"))?;
    }

    ensure!(
        !args.web_client || args.ws_bind.is_some() || args.wss_bind.is_some(),
        "--web-client needs an address: add --ws-bind or --wss-bind"
    );

    let shutdown = CancellationToken::new();
    let running = tokio::spawn(server.run(shutdown.clone()));
    wait_for_termination(certificate.as_deref())
        .await
        .context("cannot listen for signals")?;
    info!("shutting down");
    shutdown.cancel();
    running.await.context("server task failed")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_addresses() {
        let parse = |text| parse_web_url(text).ok();
        assert_eq!(parse("https://a.b"), Some("https://a.b/".into()));
        assert_eq!(parse("https://a.b/chat"), Some("https://a.b/chat/".into()));
        assert!(parse("http://localhost:8067").is_some());
        for wrong in [
            "a.b",
            "http://a.b/",
            "https://u@a.b/",
            "https://a.b/?x",
            "ftp://localhost",
        ] {
            assert_eq!(parse(wrong), None, "{wrong}");
        }
    }
}
