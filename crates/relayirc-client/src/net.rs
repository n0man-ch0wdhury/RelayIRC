//! The network side: connecting, and reader and writer tasks that talk to the
//! UI only through channels.

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use futures_util::StreamExt;
use relayirc_proto::{Frame, Limits, LineCodec, Message, MessageRef};
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_util::codec::FramedRead;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Silence after which the server is pinged, and then given up on.
const IDLE_PING: Duration = Duration::from_secs(120);
const IDLE_GIVE_UP: Duration = Duration::from_secs(45);
const QUEUE: usize = 1024;

#[derive(Debug)]
pub enum NetEvent {
    Message(Message),
    Closed(String),
}

pub struct Connection {
    pub events: mpsc::Receiver<NetEvent>,
    /// Dropping this closes the connection once queued messages are written.
    pub outgoing: mpsc::Sender<Message>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Address {
    pub host: String,
    pub port: u16,
}

impl Address {
    /// Parses `host`, `host:port`, `[v6]:port` or a bare IPv6 address.
    pub fn parse(s: &str, default_port: u16) -> Result<Self> {
        let (host, port) = match s.strip_prefix('[') {
            Some(rest) => {
                let (host, tail) = rest.split_once(']').context("missing ']' in address")?;
                (host, tail.strip_prefix(':'))
            }
            None if s.matches(':').count() == 1 => {
                let (host, port) = s.split_once(':').unwrap_or((s, ""));
                (host, Some(port))
            }
            None => (s, None),
        };
        ensure!(!host.is_empty(), "missing host name in '{s}'");
        let port = match port {
            Some(port) => port
                .parse()
                .with_context(|| format!("invalid port '{port}'"))?,
            None => default_port,
        };
        Ok(Self {
            host: host.into(),
            port,
        })
    }
}

impl std::fmt::Display for Address {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.host.contains(':') {
            write!(f, "[{}]:{}", self.host, self.port)
        } else {
            write!(f, "{}:{}", self.host, self.port)
        }
    }
}

impl Address {
    /// Whether this is the same machine, so that nobody can listen in.
    pub fn is_local(&self) -> bool {
        match self.host.parse::<IpAddr>() {
            Ok(ip) => ip.is_loopback(),
            Err(_) => self.host.eq_ignore_ascii_case("localhost"),
        }
    }
}

/// Trust roots: the public CAs, or only the given file if there is one.
pub fn tls_config(ca_file: Option<&PathBuf>) -> Result<ClientConfig> {
    let mut roots = RootCertStore::empty();
    if let Some(path) = ca_file {
        let certs = CertificateDer::pem_file_iter(path)
            .and_then(Iterator::collect::<Result<Vec<_>, _>>)
            .with_context(|| format!("cannot read {}", path.display()))?;
        ensure!(
            !certs.is_empty(),
            "no certificate found in {}",
            path.display()
        );
        for cert in certs {
            roots.add(cert).context("unusable CA certificate")?;
        }
    } else {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }
    Ok(
        ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

pub async fn connect(
    address: &Address,
    tls: bool,
    ca_file: Option<&PathBuf>,
) -> Result<Connection> {
    let Address { host, port } = address;
    let tls_config = tls.then(|| tls_config(ca_file)).transpose()?;
    let attempt = async {
        let tcp = TcpStream::connect((host.as_str(), *port)).await?;
        tcp.set_nodelay(true)?;
        Ok::<_, anyhow::Error>(match tls_config {
            Some(config) => {
                let name = ServerName::try_from(host.clone())?;
                let connector = TlsConnector::from(Arc::new(config));
                let stream = connector
                    .connect(name, tcp)
                    .await
                    .context("TLS handshake failed")?;
                spawn(stream)
            }
            None => spawn(tcp),
        })
    };
    timeout(CONNECT_TIMEOUT, attempt)
        .await
        .context("timed out")
        .flatten()
        .with_context(|| format!("cannot connect to {host} port {port}"))
}

fn spawn<S: AsyncRead + AsyncWrite + Send + 'static>(stream: S) -> Connection {
    let (reader, writer) = tokio::io::split(stream);
    let (event_tx, events) = mpsc::channel(QUEUE);
    let (outgoing, out_rx) = mpsc::channel(QUEUE);
    tokio::spawn(read_loop(reader, event_tx, outgoing.downgrade()));
    tokio::spawn(write_loop(writer, out_rx));
    Connection { events, outgoing }
}

async fn read_loop<R: AsyncRead + Unpin>(
    reader: R,
    events: mpsc::Sender<NetEvent>,
    // Weak, so that this task does not keep the write side open.
    outgoing: mpsc::WeakSender<Message>,
) {
    let mut frames = FramedRead::new(reader, LineCodec::new(Limits::FROM_SERVER));
    let mut pinged = false;
    let reason = loop {
        let patience = if pinged { IDLE_GIVE_UP } else { IDLE_PING };
        let frame = match timeout(patience, frames.next()).await {
            Err(_) if pinged => break "Server stopped responding".to_owned(),
            Err(_) => {
                pinged = true;
                if let Some(outgoing) = outgoing.upgrade() {
                    let _ = outgoing.try_send(Message::new("PING").param("keepalive"));
                }
                continue;
            }
            Ok(None) => break "Connection closed by server".to_owned(),
            Ok(Some(Err(error))) => break error.to_string(),
            Ok(Some(Ok(frame))) => frame,
        };
        pinged = false;
        let Frame::Line(line) = frame else { continue };
        // Other servers may relay legacy encodings; show what can be shown.
        let line = String::from_utf8_lossy(&line);
        if let Ok(message) = MessageRef::parse(&line)
            && events
                .send(NetEvent::Message(message.to_owned()))
                .await
                .is_err()
        {
            return;
        }
    };
    let _ = events.send(NetEvent::Closed(reason)).await;
}

/// Ends on a write error without reporting it: the reader sees the same broken
/// connection and reports it once.
async fn write_loop<W: AsyncWrite + Unpin>(mut writer: W, mut outgoing: mpsc::Receiver<Message>) {
    while let Some(message) = outgoing.recv().await {
        // The app validates what it builds; anything else is safest unsent.
        let Ok(line) = message.encode() else { continue };
        let write = async {
            writer.write_all(line.as_bytes()).await?;
            writer.flush().await
        };
        // Bounded, so that a dead connection does not keep this task around.
        if !matches!(timeout(IDLE_GIVE_UP, write).await, Ok(Ok(()))) {
            return;
        }
    }
    let _ = writer.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        let parse = |s| Address::parse(s, 6667).map(|a| (a.host, a.port)).ok();
        assert_eq!(parse("irc.example"), Some(("irc.example".into(), 6667)));
        assert_eq!(
            parse("irc.example:7000"),
            Some(("irc.example".into(), 7000))
        );
        assert_eq!(parse("[::1]:7000"), Some(("::1".into(), 7000)));
        assert_eq!(parse("[::1]"), Some(("::1".into(), 6667)));
        assert_eq!(parse("::1"), Some(("::1".into(), 6667)));
        assert_eq!(parse("host:notaport"), None);
        assert_eq!(parse(":6667"), None);
        let local = |s| Address::parse(s, 1).unwrap().is_local();
        assert!(local("127.0.0.1") && local("[::1]:7000") && local("LocalHost"));
        assert!(!local("10.0.0.1") && !local("localhost.example"));
    }
}
