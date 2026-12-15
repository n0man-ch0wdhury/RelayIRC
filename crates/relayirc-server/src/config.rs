//! Server settings, independent of how they were supplied.

use std::path::PathBuf;
use std::time::Duration;

use crate::network::Network;

#[derive(Debug, Clone)]
pub struct Config {
    /// Name used as the prefix of server messages. Must be a single word.
    pub server_name: String,
    pub network: String,
    pub motd: Vec<String>,
    /// If set, clients must send a matching `PASS` before registering.
    pub password: Option<String>,
    /// Accounts that become server operators when they log in. They must exist.
    pub operators: Vec<String>,
    /// How long new channels keep messages for members who are away. `None`
    /// turns history off. Needs a database.
    pub history: Option<Duration>,
    /// The file with the key that kept messages are encrypted with, created if
    /// missing. By default the database's name followed by `.key`.
    pub history_key: Option<PathBuf>,
    /// Whether new channels delete messages once every member has them.
    pub history_until_seen: bool,
    /// How long images that people share are kept. `None` turns that off. Needs
    /// a database and the web client.
    pub images: Option<Duration>,
    /// Bytes in an image, at most.
    pub image_size: usize,
    /// Bytes in all of them.
    pub image_space: u64,
    /// Tell people what linked pages are about, for which the server opens them.
    /// Needs a database.
    pub link_previews: bool,
    /// Also open pages on this machine and in its network, and at any port. Only
    /// for tests.
    pub previews_from_anywhere: bool,
    /// Sites whose pages may connect by WebSocket, such as
    /// `https://chat.example.org`, or `*` for any.
    pub ws_origins: Vec<String>,
    /// Serve the web client on WebSocket listeners.
    pub web_client: bool,
    /// Where others find the web client. Clients that are not web pages need it to
    /// share images. Ends with a slash.
    pub web_url: Option<String>,
    /// Proxies whose `X-Forwarded-For` and `X-Forwarded-Proto` are believed.
    pub ws_proxies: Vec<Network>,
    /// Tells clients to use TLS from now on: the port, and for how long to
    /// insist on it. A time of zero ends that.
    pub sts: Option<(u16, Duration)>,
    /// Simultaneous connections, registered or not.
    pub max_clients: usize,
    /// Queue entries a client may fall behind by before it is dropped.
    pub sendq: usize,
    /// Sustained messages per second, per connection.
    pub rate: f64,
    /// Messages a connection may send at once before `rate` applies.
    pub burst: f64,
    /// Silence after which the server sends `PING`.
    pub ping_interval: Duration,
    /// Further silence after which the client is dropped.
    pub pong_timeout: Duration,
    /// Time allowed to complete the TLS and IRC handshakes.
    pub registration_timeout: Duration,
    /// Time allowed to write out the final lines to a closing connection.
    pub flush_timeout: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server_name: "irc.relayirc.local".into(),
            network: "RelayIRC".into(),
            motd: vec!["Welcome to RelayIRC.".into()],
            password: None,
            operators: Vec::new(),
            history: Some(Duration::from_secs(24 * 3600)),
            history_until_seen: false,
            history_key: None,
            images: Some(Duration::from_secs(24 * 3600)),
            image_size: 5_000_000,
            image_space: 1_000_000_000,
            web_url: None,
            link_previews: false,
            previews_from_anywhere: false,
            ws_origins: Vec::new(),
            web_client: false,
            ws_proxies: Vec::new(),
            sts: None,
            max_clients: 1024,
            sendq: 256,
            rate: 5.0,
            burst: 10.0,
            ping_interval: Duration::from_secs(60),
            pong_timeout: Duration::from_secs(30),
            registration_timeout: Duration::from_secs(60),
            flush_timeout: Duration::from_secs(5),
        }
    }
}
