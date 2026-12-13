//! Listeners, TLS, and the server's lifecycle.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc};
use tokio::time::{sleep, timeout};
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{Instrument, debug, info, info_span, warn};

use crate::config::Config;
use crate::hub::Hub;
use crate::session;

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
}

impl Server {
    pub fn new(config: Config) -> Self {
        Self {
            config: Arc::new(config),
            listeners: Vec::new(),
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

    /// Runs until `shutdown` is cancelled and every client has been told.
    pub async fn run(self, shutdown: CancellationToken) {
        let (hub_tx, hub_rx) = mpsc::channel(HUB_QUEUE);
        let hub = tokio::spawn(Hub::new(self.config.clone()).run(hub_rx, shutdown.clone()));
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
    let host = host_string(peer.ip());
    let Some(tls) = tls else {
        return session::run(stream, id, host, false, hub, config).await;
    };
    let handshake = timeout(config.registration_timeout, tls.accept(stream));
    let result = tokio::select! {
        () = shutdown.cancelled() => return,
        result = handshake => result,
    };
    match result {
        Ok(Ok(stream)) => session::run(stream, id, host, true, hub, config).await,
        Ok(Err(error)) => debug!(%peer, %error, "TLS handshake failed"),
        Err(_) => debug!(%peer, "TLS handshake timed out"),
    }
}

/// The address as it appears in hostmasks. An IPv6 address starting with `:`
/// would read as a trailing parameter, so it gets a leading zero.
fn host_string(ip: IpAddr) -> String {
    let host = ip.to_canonical().to_string();
    if host.starts_with(':') {
        format!("0{host}")
    } else {
        host
    }
}

#[cfg(test)]
mod tests {
    use super::host_string;

    #[test]
    fn hosts_are_safe_as_parameters() {
        for (ip, host) in [
            ("127.0.0.1", "127.0.0.1"),
            ("::1", "0::1"),
            ("::ffff:10.0.0.1", "10.0.0.1"),
            ("2001:db8::1", "2001:db8::1"),
        ] {
            assert_eq!(host_string(ip.parse().unwrap()), host);
        }
    }
}
