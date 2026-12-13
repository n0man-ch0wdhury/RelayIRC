//! Listeners, TLS, and the server's lifecycle.

use std::collections::HashSet;
use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use chrono::Utc;
use relayirc_proto::irc_lower;
use tokio::io::AsyncWriteExt;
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
use crate::registry::Registry;
use crate::session::{self, Peer};
use crate::vault::Vault;

/// Events waiting for the hub. When full, sessions stop reading their sockets.
const HUB_QUEUE: usize = 1024;

struct Listener {
    tcp: TcpListener,
    tls: Option<TlsAcceptor>,
}

/// A server whose sockets are bound but which is not yet accepting.
pub struct Server {
    config: Arc<Config>,
    listeners: Vec<Listener>,
    accounts: Option<(AccountStore, HashSet<String>)>,
    history: Option<(History, JoinHandle<()>, MessageId)>,
    registry: Option<(Registry, JoinHandle<()>)>,
}

impl Server {
    pub fn new(config: Config) -> Self {
        Self {
            config: Arc::new(config),
            listeners: Vec::new(),
            accounts: None,
            history: None,
            registry: None,
        }
    }

    /// Adds a listener and returns its address, which is useful with port 0.
    pub async fn listen(
        &mut self,
        addr: SocketAddr,
        tls: Option<Arc<rustls::ServerConfig>>,
    ) -> io::Result<SocketAddr> {
        let tcp = TcpListener::bind(addr).await?;
        let local = tcp.local_addr()?;
        info!(%local, tls = tls.is_some(), "listening");
        self.listeners.push(Listener {
            tcp,
            tls: tls.map(TlsAcceptor::from),
        });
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
        let db = database::open(path)?;
        if self.config.history.is_none() {
            return history::erase(&db);
        }
        let key = self.config.history_key.clone().unwrap_or_else(|| {
            let mut name = path.as_os_str().to_owned();
            name.push(".key");
            name.into()
        });
        let advice = || {
            let key = key.display();
            format!(
                "stored messages need the key they were encrypted with; restore {key}, \
                 or start once with --history off to delete them"
            )
        };
        let vault = match Vault::open(&key)? {
            Some(vault) => vault,
            None if history::has_encrypted(&db)? => bail!("{}", advice()),
            None => {
                info!(path = %key.display(), "created a key for message history");
                Vault::create(&key)?
            }
        };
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
        let mut hub = Hub::new(self.config.clone(), accounts);
        let mut writers = Vec::new();
        if let Some((history, writer, newest)) = self.history {
            hub.use_history(history, newest);
            writers.push(writer);
        }
        if let Some((registry, writer)) = self.registry {
            hub.use_registry(registry);
            writers.push(writer);
        }
        let hub = tokio::spawn(hub.run(hub_rx, shutdown.clone()));
        let slots = Arc::new(Semaphore::new(self.config.max_clients));
        let sessions = TaskTracker::new();
        let ids = Arc::new(std::sync::atomic::AtomicU64::new(1));

        let acceptors = TaskTracker::new();
        for listener in self.listeners {
            let config = self.config.clone();
            let (hub_tx, slots, sessions) = (hub_tx.clone(), slots.clone(), sessions.clone());
            let (ids, shutdown) = (ids.clone(), shutdown.clone());
            acceptors.spawn(async move {
                loop {
                    let (stream, peer) = tokio::select! {
                        () = shutdown.cancelled() => return,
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
                        if listener.tls.is_none() {
                            // A fresh socket is writable at once, so the bound
                            // is only a safeguard for the accept loop.
                            let mut stream = stream;
                            let refusal = stream.write_all(b"ERROR :Server full\r\n");
                            let _ = timeout(Duration::from_millis(100), refusal).await;
                        }
                        continue;
                    };
                    let id = ids.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let (tls, hub_tx) = (listener.tls.clone(), hub_tx.clone());
                    let (config, shutdown) = (config.clone(), shutdown.clone());
                    let session = async move {
                        let _slot = slot;
                        serve(stream, peer, id, tls, hub_tx, config, shutdown).await;
                    };
                    sessions.spawn(session.instrument(info_span!("client", id)));
                }
            });
        }
        acceptors.close();
        drop(hub_tx);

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

async fn serve(
    stream: TcpStream,
    peer: SocketAddr,
    id: u64,
    tls: Option<TlsAcceptor>,
    hub: mpsc::Sender<crate::hub::HubEvent>,
    config: Arc<Config>,
    shutdown: CancellationToken,
) {
    debug!(%peer, "connected");
    if let Err(error) = stream.set_nodelay(true) {
        debug!(%error, "set_nodelay failed");
    }
    let ip = peer.ip().to_canonical();
    let mut client = Peer {
        address: ip,
        host: host_string(ip),
        network: network_string(ip),
        secure: false,
        private: ip.is_loopback(),
    };
    let Some(tls) = tls else {
        return session::run(stream, id, client, hub, config).await;
    };
    let handshake = timeout(config.registration_timeout, tls.accept(stream));
    let result = tokio::select! {
        () = shutdown.cancelled() => return,
        result = handshake => result,
    };
    match result {
        Ok(Ok(stream)) => {
            client.secure = true;
            client.private = true;
            session::run(stream, id, client, hub, config).await;
        }
        Ok(Err(error)) => debug!(%peer, %error, "TLS handshake failed"),
        Err(_) => debug!(%peer, "TLS handshake timed out"),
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
