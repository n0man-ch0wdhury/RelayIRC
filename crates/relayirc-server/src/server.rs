//! Listeners, TLS, and the server's lifecycle.

use std::collections::HashSet;
use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use chrono::Utc;
use futures_util::future::Either;
use relayirc_proto::irc_lower;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{Instrument, debug, info, info_span, warn};

use crate::accounts::{AccountStore, Accounts};
use crate::config::Config;
use crate::database;
use crate::history::{self, History, MessageId};
use crate::hub::Hub;
use crate::images::{self, Images};
use crate::keys::Keys;
use crate::metrics::{Metrics, Transport};
use crate::previews::Fetcher;
use crate::registry::Registry;
use crate::session::{self, Peer};
use crate::vault::Vault;
use crate::web::{self, Served};
use crate::websocket::{self, WebSocket};

/// Events waiting for the hub. When full, sessions stop reading their sockets.
const HUB_QUEUE: usize = 1024;
/// Requests for metrics answered at once.
const MAX_METRICS_REQUESTS: usize = 16;
/// Time allowed to send or receive an image.
const IMAGE_PATIENCE: Duration = Duration::from_secs(300);

struct Listener {
    tcp: TcpListener,
    protocol: Protocol,
}

/// What a listener expects on top of TCP.
#[derive(Clone)]
struct Protocol {
    tls: Option<TlsAcceptor>,
    websocket: bool,
}

/// A server whose sockets are bound but which is not yet accepting.
pub struct Server {
    config: Arc<Config>,
    listeners: Vec<Listener>,
    metrics_listener: Option<TcpListener>,
    accounts: Option<(AccountStore, HashSet<String>)>,
    history: Option<(History, JoinHandle<()>, MessageId)>,
    registry: Option<(Registry, JoinHandle<()>)>,
    keys: Option<(Keys, JoinHandle<()>)>,
    images: Option<Arc<Images>>,
    previews: Option<Fetcher>,
}

impl Server {
    pub fn new(config: Config) -> Self {
        Self {
            config: Arc::new(config),
            listeners: Vec::new(),
            metrics_listener: None,
            accounts: None,
            history: None,
            registry: None,
            keys: None,
            images: None,
            previews: None,
        }
    }

    /// Adds a listener and returns its address, which is useful with port 0.
    pub async fn listen(
        &mut self,
        addr: SocketAddr,
        tls: Option<Arc<rustls::ServerConfig>>,
    ) -> io::Result<SocketAddr> {
        self.add_listener(addr, tls, false).await
    }

    /// Like `listen`, but for WebSocket connections.
    pub async fn listen_websocket(
        &mut self,
        addr: SocketAddr,
        tls: Option<Arc<rustls::ServerConfig>>,
    ) -> io::Result<SocketAddr> {
        self.add_listener(addr, tls, true).await
    }

    async fn add_listener(
        &mut self,
        addr: SocketAddr,
        tls: Option<Arc<rustls::ServerConfig>>,
        websocket: bool,
    ) -> io::Result<SocketAddr> {
        let tcp = TcpListener::bind(addr).await?;
        let local = tcp.local_addr()?;
        info!(%local, tls = tls.is_some(), websocket, "listening");
        self.listeners.push(Listener {
            tcp,
            protocol: Protocol {
                tls: tls.map(TlsAcceptor::from),
                websocket,
            },
        });
        Ok(local)
    }

    /// Adds a listener that answers `GET /metrics` over plain HTTP.
    pub async fn listen_metrics(&mut self, addr: SocketAddr) -> io::Result<SocketAddr> {
        let tcp = TcpListener::bind(addr).await?;
        let local = tcp.local_addr()?;
        info!(%local, "serving metrics");
        self.metrics_listener = Some(tcp);
        Ok(local)
    }

    /// Enables accounts and, unless the configuration says otherwise, message
    /// history, both stored in the given SQLite file. Must be called within a
    /// Tokio runtime.
    pub fn use_database(&mut self, path: &Path) -> anyhow::Result<()> {
        let store = AccountStore::new(database::open(path)?);
        let keys = store.keys()?;
        for name in &self.config.operators {
            // Otherwise whoever registered the name first would get the status.
            ensure!(
                keys.contains(&irc_lower(name)),
                "operator '{name}' has no account yet; register it before naming it an operator"
            );
        }
        self.accounts = Some((store, keys));
        // Each part has its own connection, since each has its own thread.
        self.registry = Some(Registry::start(database::open(path)?)?);
        self.keys = Some(Keys::start(database::open(path)?)?);
        if self.config.link_previews {
            let fetcher = Fetcher::new(self.config.previews_from_anywhere)?;
            self.previews = Some(fetcher);
        }
        let db = database::open(path)?;
        let images_db = database::open(path)?;
        let image_lifetime = self.config.images.filter(|_| self.config.web_client);
        if self.config.images.is_none() {
            images::erase(&images_db)?;
        }
        if self.config.history.is_none() {
            history::erase(&db)?;
            if image_lifetime.is_none() {
                return Ok(());
            }
        }
        let key = self.config.history_key.clone().unwrap_or_else(|| {
            let mut name = path.as_os_str().to_owned();
            name.push(".key");
            name.into()
        });
        let advice = || {
            let key = key.display();
            format!(
                "stored messages and images need the key they were encrypted with; restore \
                 {key}, or start once with --history off --images off to delete them"
            )
        };
        let vault = match Vault::open(&key)? {
            Some(vault) => vault,
            None if history::has_encrypted(&db)? || images::has_any(&images_db)? => {
                bail!("{}", advice());
            }
            None => {
                info!(path = %key.display(), "created a key for stored messages and images");
                Vault::create(&key)?
            }
        };
        if let Some(lifetime) = image_lifetime {
            let limits = images::Limits {
                lifetime,
                size: self.config.image_size,
                space: self.config.image_space,
            };
            // Each has its own copy of the key.
            let vault = Vault::open(&key)?.with_context(advice)?;
            self.images = Some(Arc::new(Images::new(images_db, vault, limits)?));
        }
        if self.config.history.is_none() {
            return Ok(());
        }
        let now = Utc::now().timestamp_micros();
        self.history = Some(History::start(db, vault, now).with_context(advice)?);
        Ok(())
    }

    /// Runs until `shutdown` is cancelled and every client has been told.
    pub async fn run(self, shutdown: CancellationToken) {
        let (hub_tx, hub_rx) = mpsc::channel(HUB_QUEUE);
        let accounts = self
            .accounts
            .map(|(store, keys)| Accounts::start(store, keys, hub_tx.clone()));
        let metrics = Arc::new(Metrics::default());
        metrics.max_clients.set(self.config.max_clients);
        let mut hub = Hub::new(self.config.clone(), accounts, metrics.clone());
        let mut writers = Vec::new();
        if let Some((history, writer, newest)) = self.history {
            hub.use_history(history, newest);
            writers.push(writer);
        }
        if let Some((registry, writer)) = self.registry {
            hub.use_registry(registry);
            writers.push(writer);
        }
        if let Some((keys, writer)) = self.keys {
            hub.use_keys(keys);
            writers.push(writer);
        }
        if let Some(fetcher) = self.previews {
            hub.use_previews(fetcher, hub_tx.clone());
        }
        if let Some(images) = &self.images {
            hub.use_images(images.clone());
        }
        let hub = tokio::spawn(hub.run(hub_rx, shutdown.clone()));
        let slots = Arc::new(Semaphore::new(self.config.max_clients));
        let sessions = TaskTracker::new();
        let ids = Arc::new(std::sync::atomic::AtomicU64::new(1));

        let acceptors = TaskTracker::new();
        if let Some(listener) = self.metrics_listener {
            acceptors.spawn(serve_metrics(listener, metrics.clone(), shutdown.clone()));
        }
        if let Some(images) = &self.images {
            acceptors.spawn(images.clone().tidy(shutdown.clone()));
        }
        let shared = Shared {
            images: self.images,
            hub: hub_tx,
            config: self.config.clone(),
            metrics,
            shutdown,
        };
        for listener in self.listeners {
            let (shared, ids) = (shared.clone(), ids.clone());
            let (slots, sessions) = (slots.clone(), sessions.clone());
            acceptors.spawn(async move {
                loop {
                    let (stream, peer) = tokio::select! {
                        () = shared.shutdown.cancelled() => return,
                        accepted = listener.tcp.accept() => match accepted {
                            Ok(connection) => connection,
                            Err(error) => {
                                // Typically out of file descriptors; retrying
                                // at once would spin.
                                warn!(%error, "accept failed");
                                sleep(Duration::from_millis(100)).await;
                                continue;
                            }
                        },
                    };
                    let Ok(slot) = slots.clone().try_acquire_owned() else {
                        warn!(%peer, "refused: server full");
                        shared.metrics.refused.add(1);
                        if listener.protocol.tls.is_none() && !listener.protocol.websocket {
                            // A fresh socket is writable at once, so the bound
                            // is only a safeguard for the accept loop.
                            let mut stream = stream;
                            let refusal = stream.write_all(b"ERROR :Server full\r\n");
                            let _ = timeout(Duration::from_millis(100), refusal).await;
                        }
                        continue;
                    };
                    let id = ids.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let (protocol, shared) = (listener.protocol.clone(), shared.clone());
                    let session = async move {
                        let _slot = slot;
                        serve(stream, peer, id, protocol, shared).await;
                    };
                    sessions.spawn(session.instrument(info_span!("client", id)));
                }
            });
        }
        acceptors.close();
        drop(shared);

        acceptors.wait().await;
        let _ = hub.await;
        for writer in writers {
            // The hub is gone, so this only waits for the last writes.
            let _ = writer.await;
        }
        sessions.close();
        let grace = self.config.flush_timeout + Duration::from_secs(2);
        if timeout(grace, sessions.wait()).await.is_err() {
            warn!(
                remaining = sessions.len(),
                "abandoning unresponsive clients"
            );
        }
        info!("shutdown complete");
    }
}

/// What every connection needs.
#[derive(Clone)]
struct Shared {
    images: Option<Arc<Images>>,
    hub: mpsc::Sender<crate::hub::HubEvent>,
    config: Arc<Config>,
    metrics: Arc<Metrics>,
    shutdown: CancellationToken,
}

/// Answers requests for the metrics. They do not count as clients, so a full
/// server can still be observed.
async fn serve_metrics(listener: TcpListener, metrics: Arc<Metrics>, shutdown: CancellationToken) {
    let slots = Arc::new(Semaphore::new(MAX_METRICS_REQUESTS));
    loop {
        let stream = tokio::select! {
            () = shutdown.cancelled() => return,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(error) => {
                    warn!(%error, "accept failed");
                    sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            continue;
        };
        let metrics = metrics.clone();
        tokio::spawn(async move {
            let _slot = slot;
            let answer = web::answer(stream, |request| web::metrics_page(request, &metrics));
            let _ = timeout(Duration::from_secs(5), answer).await;
        });
    }
}

async fn serve(stream: TcpStream, peer: SocketAddr, id: u64, protocol: Protocol, shared: Shared) {
    let Shared {
        config, metrics, ..
    } = &shared;
    debug!(%peer, "connected");
    if let Err(error) = stream.set_nodelay(true) {
        debug!(%error, "set_nodelay failed");
    }
    let address = peer.ip().to_canonical();
    let client = websocket::Client {
        address,
        secure: protocol.tls.is_some(),
        private: protocol.tls.is_some() || address.is_loopback(),
    };
    let transport = match (protocol.websocket, client.secure) {
        (false, false) => Transport::Tcp,
        (false, true) => Transport::Tls,
        (true, false) => Transport::Ws,
        (true, true) => Transport::Wss,
    };
    let handshakes = async {
        if let Some(tls) = protocol.tls {
            let stream = tls.accept(stream).await.context("TLS handshake failed")?;
            Connection::open(stream, client, protocol.websocket, &shared)
                .await
                .map(|connection| connection.map(Either::Left))
        } else {
            Connection::open(stream, client, protocol.websocket, &shared)
                .await
                .map(|connection| connection.map(Either::Right))
        }
    };
    let result = tokio::select! {
        () = shared.shutdown.cancelled() => return,
        result = timeout(config.registration_timeout, handshakes) => result,
    };
    let connection = match result {
        Ok(Ok(Some(connection))) => connection,
        Ok(Ok(None)) => return metrics.web_requests.add(1),
        Ok(Err(error)) => {
            debug!(%peer, "{error:#}");
            return metrics.failed_handshakes.add(1);
        }
        Err(_) => {
            debug!(%peer, "handshake timed out");
            return metrics.failed_handshakes.add(1);
        }
    };
    match connection {
        Either::Left(connection) => connection.serve(id, transport, shared).await,
        Either::Right(connection) => connection.serve(id, transport, shared).await,
    }
}

/// A connection that is ready for IRC, or that asks for an image.
enum Connection<S> {
    Plain(S, websocket::Client),
    WebSocket(Box<WebSocket<web::Rewound<S>>>),
    Image(web::Request, web::Rewound<S>),
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> Connection<S> {
    /// Performs the WebSocket handshake, if there is to be one. `None` if it was
    /// only a request for the web client, which has been answered.
    async fn open(
        stream: S,
        client: websocket::Client,
        websocket: bool,
        shared: &Shared,
    ) -> anyhow::Result<Option<Self>> {
        let config = &shared.config;
        if !websocket {
            return Ok(Some(Self::Plain(stream, client)));
        }
        let images = shared.images.is_some();
        let stream = match web::serve(stream, config.web_client, images).await? {
            Served::Passed(stream) => stream,
            Served::Answered => return Ok(None),
            Served::Image(request, stream) => return Ok(Some(Self::Image(request, stream))),
        };
        let accepted = websocket::accept(stream, client, config).await?;
        Ok(Some(Self::WebSocket(accepted.into())))
    }

    async fn serve(self, id: u64, transport: Transport, shared: Shared) {
        let Shared {
            hub,
            config,
            metrics,
            images,
            shutdown,
        } = shared;
        if matches!(self, Self::Image(..)) {
            metrics.web_requests.add(1);
        } else {
            metrics.connected(transport);
        }
        match self {
            Self::Plain(stream, client) => {
                session::run(stream, id, describe(client), hub, config, metrics).await;
            }
            Self::WebSocket(websocket) => {
                let peer = describe(websocket.origin);
                let session = |stream| session::run(stream, id, peer, hub, config.clone(), metrics);
                websocket.serve(&config, session).await;
            }
            Self::Image(request, stream) => {
                let Some(images) = images else { return };
                let answer = web::serve_image(request, stream, &images);
                tokio::select! {
                    () = shutdown.cancelled() => {}
                    result = timeout(IMAGE_PATIENCE, answer) => {
                        if let Ok(Err(error)) = result {
                            debug!("{error:#}");
                        }
                    }
                }
            }
        }
    }
}

fn describe(client: websocket::Client) -> Peer {
    Peer {
        address: client.address,
        host: host_string(client.address),
        network: network_string(client.address),
        secure: client.secure,
        private: client.private,
    }
}

/// The address as it appears in hostmasks. An IPv6 address starting with `:`
/// would read as a trailing parameter, so it gets a leading zero.
fn host_string(ip: IpAddr) -> String {
    let host = ip.to_string();
    if host.starts_with(':') {
        format!("0{host}")
    } else {
        host
    }
}

/// The address for IPv4, and the /64 network for IPv6.
fn network_string(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => {
            let [a, b, c, d, ..] = ip.segments();
            Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0).to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{host_string, network_string};

    #[test]
    fn hosts_are_safe_as_parameters() {
        for (ip, host) in [
            ("127.0.0.1", "127.0.0.1"),
            ("::1", "0::1"),
            ("2001:db8::1", "2001:db8::1"),
        ] {
            assert_eq!(host_string(ip.parse().unwrap()), host);
        }
        assert_eq!(network_string("10.0.0.1".parse().unwrap()), "10.0.0.1");
        let v6 = "2001:db8:1:2:3:4:5:6".parse().unwrap();
        assert_eq!(network_string(v6), "2001:db8:1:2::");
    }
}
