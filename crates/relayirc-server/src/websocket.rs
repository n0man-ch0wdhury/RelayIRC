//! WebSocket access, following the IRCv3 WebSocket specification: each message
//! carries one line, without the line ending.
//!
//! A session only knows byte streams. So a WebSocket is translated into one,
//! and all limits and timeouts apply to it as to any other connection.

use std::net::IpAddr;
use std::pin::pin;
use std::sync::Arc;

use anyhow::{Context, Result};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use relayirc_proto::codec::MAX_TAGGED_LINE;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::{HeaderMap, HeaderValue, StatusCode, header};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};
use tokio_tungstenite::{WebSocketStream, accept_hdr_async_with_config};
use tokio_util::codec::{FramedRead, LinesCodec};
use tracing::{debug, warn};

use crate::config::Config;

/// Carries each line as text. Used as well if the client names no protocol.
const TEXT: &str = "text.ircv3.net";
/// Carries each line as bytes.
const BINARY: &str = "binary.ircv3.net";
/// Bytes between the WebSocket and the session, in each direction.
const BUFFER: usize = 16 * 1024;
/// Lines sent before flushing, if they are ready.
const MAX_BATCH: usize = 64;

pub struct WebSocket<S> {
    stream: WebSocketStream<S>,
    binary: bool,
    pub origin: Client,
}

/// Where a connection comes from, as far as that can be trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Client {
    pub address: IpAddr,
    /// Whether the user's connection is encrypted.
    pub secure: bool,
    /// Whether passwords are safe from eavesdroppers.
    pub private: bool,
}

/// Performs the opening handshake.
pub async fn accept<S>(stream: S, peer: Client, config: &Config) -> Result<WebSocket<S>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut origin = peer;
    let mut binary = false;
    // The error type is the library's.
    #[allow(clippy::result_large_err)]
    let check = |request: &Request, mut response: Response| {
        let headers = request.headers();
        let own_page = config.web_client && is_own_page(headers, peer.secure);
        if !own_page && !is_allowed_origin(headers, &config.ws_origins) {
            debug!(origin = ?headers.get(header::ORIGIN), "refused origin");
            let mut refusal = ErrorResponse::new(Some(
                "This site is not allowed to connect. See --ws-origin.\n".into(),
            ));
            *refusal.status_mut() = StatusCode::FORBIDDEN;
            return Err(refusal);
        }
        origin = find_client(headers, peer, config);
        let offered = list(headers, header::SEC_WEBSOCKET_PROTOCOL.as_str());
        if let Some(protocol) = offered.into_iter().find(|p| [TEXT, BINARY].contains(p)) {
            binary = protocol == BINARY;
            let chosen = HeaderValue::from_static(if binary { BINARY } else { TEXT });
            let headers = response.headers_mut();
            headers.insert(header::SEC_WEBSOCKET_PROTOCOL, chosen);
        }
        Ok(response)
    };
    let limits = WebSocketConfig::default()
        .max_message_size(Some(2 * MAX_TAGGED_LINE))
        .max_frame_size(Some(2 * MAX_TAGGED_LINE));
    let stream = accept_hdr_async_with_config(stream, check, Some(limits))
        .await
        .context("WebSocket handshake failed")?;
    Ok(WebSocket {
        stream,
        binary,
        origin,
    })
}

/// Browsers always name the site a connection was made by. Others do not, and
/// could claim anything, so only a browser can be refused.
fn is_allowed_origin(headers: &HeaderMap, allowed: &[String]) -> bool {
    headers.get_all(header::ORIGIN).iter().all(|origin| {
        let same = |allowed: &String| {
            allowed == "*" || allowed.as_bytes().eq_ignore_ascii_case(origin.as_bytes())
        };
        allowed.iter().any(same)
    })
}

/// Whether the request comes from the web client as served by us.
///
/// `Host` alone does not prove it: anyone can point a domain of theirs at our
/// address, and their page then has that domain as its origin, too. They cannot
/// get past our certificate, though, nor do so with a bare address.
fn is_own_page(headers: &HeaderMap, secure: bool) -> bool {
    let text = |name| headers.get(name).and_then(|value| value.to_str().ok());
    let (Some(origin), Some(host)) = (text(header::ORIGIN), text(header::HOST)) else {
        return false;
    };
    let scheme = if secure { "https" } else { "http" };
    let name = host.rsplit_once(':').map_or(
        host,
        |(name, port)| {
            if port.ends_with(']') { host } else { name }
        },
    );
    let address = name.trim_start_matches('[').trim_end_matches(']');
    let genuine = secure || name == "localhost" || address.parse::<IpAddr>().is_ok();
    headers.get_all(header::ORIGIN).iter().count() == 1
        && genuine
        && origin.eq_ignore_ascii_case(&format!("{scheme}://{host}"))
}

/// The items of a header that may be repeated and hold comma-separated lists.
fn list<'a>(headers: &'a HeaderMap, name: &str) -> Vec<&'a str> {
    let values = headers.get_all(name).iter();
    let values = values.filter_map(|value| value.to_str().ok());
    values.flat_map(|v| v.split(',')).map(str::trim).collect()
}

/// Looks past trusted proxies to the actual client.
fn find_client(headers: &HeaderMap, peer: Client, config: &Config) -> Client {
    let trusted = |address: IpAddr| config.ws_proxies.iter().any(|p| p.contains(address));
    let forwarded = list(headers, "x-forwarded-for");
    if !trusted(peer.address) {
        if forwarded.is_empty() {
            return peer;
        }
        // Either a client is making this up, or a proxy has not been named.
        // Then everyone would seem to be local, and trusted accordingly.
        warn!(address = %peer.address, "ignored X-Forwarded-For; is this a proxy? See --ws-proxy");
        return Client {
            private: peer.secure,
            ..peer
        };
    }
    if forwarded.is_empty() {
        // Either not through the proxy, or it does not say for whom. Being
        // local means nothing then, but encryption does.
        return Client {
            private: peer.secure,
            ..peer
        };
    }
    // Each proxy appends the address it saw, so only the end can be trusted.
    let mut address = peer.address;
    for hop in forwarded.into_iter().rev() {
        let Ok(hop) = hop.parse::<IpAddr>() else {
            break;
        };
        address = hop.to_canonical();
        if !trusted(address) {
            break;
        }
    }
    let scheme = list(headers, "x-forwarded-proto").last().copied();
    let secure = scheme.is_some_and(|s| s.eq_ignore_ascii_case("https"));
    Client {
        address,
        secure,
        private: secure,
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> WebSocket<S> {
    /// Runs a session over this connection. It gets a stream of lines.
    pub async fn serve<F: Future<Output = ()>>(
        self,
        config: &Arc<Config>,
        session: impl FnOnce(DuplexStream) -> F,
    ) {
        let (near, far) = tokio::io::duplex(BUFFER);
        let mut session = pin!(session(near));
        let mut translation = pin!(self.translate(far));
        tokio::select! {
            () = &mut session => {
                // Let the last lines and the closing handshake through.
                let _ = timeout(config.flush_timeout, translation).await;
            }
            () = &mut translation => session.await,
        }
    }

    /// Moves lines both ways until one side ends. Returning closes both.
    async fn translate(self, far: DuplexStream) {
        let (mut sink, mut source) = self.stream.split();
        let (reader, mut writer) = tokio::io::split(far);

        let outbound = async {
            let lines = FramedRead::new(reader, LinesCodec::new());
            let mut batches = lines.ready_chunks(MAX_BATCH);
            while let Some(batch) = batches.next().await {
                for line in batch {
                    let Ok(line) = line else { return };
                    let message = if self.binary {
                        Message::Binary(Bytes::from(line))
                    } else {
                        Message::Text(Utf8Bytes::from(line))
                    };
                    if sink.feed(message).await.is_err() {
                        return;
                    }
                }
                if sink.flush().await.is_err() {
                    return;
                }
            }
            let _ = sink.close().await;
        };
        let inbound = async {
            while let Some(Ok(message)) = source.next().await {
                let line = match message {
                    Message::Text(text) => Bytes::from(text),
                    Message::Binary(bytes) => bytes,
                    // The library answers pings and closes.
                    _ => continue,
                };
                let mut line = line.to_vec();
                line.extend_from_slice(b"\r\n");
                if writer.write_all(&line).await.is_err() {
                    // The session has ended. Wait for the answer to our close.
                    while let Some(Ok(_)) = source.next().await {}
                    return;
                }
            }
        };
        let mut inbound = pin!(inbound);
        tokio::select! {
            () = outbound => inbound.await,
            () = &mut inbound => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::Network;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.append(*name, HeaderValue::from_static(value));
        }
        headers
    }

    #[test]
    fn origins() {
        let allowed = ["https://chat.example.org".to_owned()];
        let check = |origin| is_allowed_origin(&headers(&[("origin", origin)]), &allowed);
        assert!(check("https://Chat.example.org"));
        for other in [
            "http://chat.example.org",
            "https://chat.example.org.evil.net",
            "https://chat.example.org:8443",
            "null",
        ] {
            assert!(!check(other), "{other}");
        }
        assert!(is_allowed_origin(&headers(&[]), &[]), "not a browser");
        let any = ["*".to_owned()];
        assert!(is_allowed_origin(&headers(&[("origin", "null")]), &any));
        let two = headers(&[
            ("origin", "https://chat.example.org"),
            ("origin", "https://evil.net"),
        ]);
        assert!(!is_allowed_origin(&two, &allowed));
    }

    #[test]
    fn the_own_page_is_allowed() {
        let check = |origin, host, secure| {
            is_own_page(&headers(&[("origin", origin), ("host", host)]), secure)
        };
        assert!(check(
            "https://irc.example.org:8443",
            "irc.example.org:8443",
            true
        ));
        assert!(check("http://localhost:8067", "localhost:8067", false));
        assert!(check("http://192.168.1.5:8067", "192.168.1.5:8067", false));
        assert!(check("http://[::1]:8067", "[::1]:8067", false));
        assert!(check("http://[::1]", "[::1]", false));
        // A domain pointed at us by someone else.
        assert!(!check(
            "http://evil.example:8067",
            "evil.example:8067",
            false
        ));
        assert!(!check(
            "http://1.2.3.4.evil.example",
            "1.2.3.4.evil.example",
            false
        ));
        assert!(!check("https://evil.example", "irc.example.org", true));
        assert!(!check("http://irc.example.org", "irc.example.org", true));
        assert!(!check("http://localhost:3000", "localhost:8067", false));
        assert!(!check("null", "localhost", false));
    }

    #[test]
    fn only_trusted_proxies_are_believed() {
        let config = Config {
            ws_proxies: ["127.0.0.1", "10.0.0.0/8"]
                .map(|network| Network::parse(network).unwrap())
                .into(),
            ..Config::default()
        };
        let from = |address: &str, pairs: &[(&'static str, &'static str)]| {
            let address: IpAddr = address.parse().unwrap();
            let peer = Client {
                address,
                secure: false,
                private: address.is_loopback(),
            };
            let client = find_client(&headers(pairs), peer, &config);
            (client.address.to_string(), client.secure, client.private)
        };
        let https = ("x-forwarded-proto", "https");
        let result = |address: &str, secure, private| (address.to_owned(), secure, private);

        let hops = ("x-forwarded-for", "6.6.6.6, 203.0.113.5, 10.1.1.1");
        assert_eq!(
            from("127.0.0.1", &[hops, https]),
            result("203.0.113.5", true, true)
        );
        assert_eq!(
            from("127.0.0.1", &[hops]),
            result("203.0.113.5", false, false)
        );
        let split = [
            ("x-forwarded-for", "6.6.6.6"),
            ("x-forwarded-for", "203.0.113.5"),
        ];
        assert_eq!(from("10.2.2.2", &split).0, "203.0.113.5");
        let junk = ("x-forwarded-for", "6.6.6.6, unknown");
        assert_eq!(from("127.0.0.1", &[junk]).0, "127.0.0.1");
        // Without the header, all we know is our own connection.
        let direct = Client {
            address: IpAddr::from([127, 0, 0, 1]),
            secure: true,
            private: true,
        };
        assert_eq!(find_client(&headers(&[]), direct, &config), direct);
        assert_eq!(from("127.0.0.1", &[]), result("127.0.0.1", false, false));

        // Not a proxy we know.
        assert_eq!(
            from("8.8.8.8", &[hops, https]),
            result("8.8.8.8", false, false)
        );
        assert_eq!(from("::1", &[hops]), result("::1", false, false));
        assert_eq!(from("::1", &[]), result("::1", false, true));
    }
}
