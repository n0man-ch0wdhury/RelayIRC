//! End-to-end tests: a real server on an ephemeral port, driven over sockets.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use relayirc_proto::Message;
use relayirc_server::{Config, Server, tls};
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadHalf,
    WriteHalf,
};
use tokio::net::{TcpSocket, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout};
use tokio_util::sync::CancellationToken;

const PATIENCE: Duration = Duration::from_secs(10);

struct TestServer {
    addr: SocketAddr,
    shutdown: CancellationToken,
    task: JoinHandle<()>,
}

/// Effectively unlimited rate, so only the rate-limit test is slowed by it.
fn config() -> Config {
    Config {
        server_name: "test.server".into(),
        rate: 1e9,
        burst: 1e9,
        ..Config::default()
    }
}

async fn start_with(config: Config, tls: Option<Arc<rustls::ServerConfig>>) -> TestServer {
    launch(Server::new(config), tls).await
}

async fn launch(mut server: Server, tls: Option<Arc<rustls::ServerConfig>>) -> TestServer {
    let addr = server
        .listen("127.0.0.1:0".parse().unwrap(), tls)
        .await
        .unwrap();
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(server.run(shutdown.clone()));
    TestServer {
        addr,
        shutdown,
        task,
    }
}

async fn start(config: Config) -> TestServer {
    start_with(config, None).await
}

struct Client<S = TcpStream> {
    reader: BufReader<ReadHalf<S>>,
    writer: WriteHalf<S>,
    /// Whether to confirm received messages, as real clients do.
    receipts: bool,
}

impl Client {
    /// Connects without registering.
    async fn connect(server: &TestServer) -> Self {
        Self::over(TcpStream::connect(server.addr).await.unwrap())
    }

    async fn register(server: &TestServer, nick: &str) -> Self {
        let mut client = Self::connect(server).await;
        client.send(&format!("NICK {nick}")).await;
        client.send(&format!("USER {nick} 0 * :Real {nick}")).await;
        client.until("376").await;
        client
    }

    /// Registers and joins `channel`.
    async fn join(server: &TestServer, nick: &str, channel: &str) -> Self {
        let mut client = Self::register(server, nick).await;
        client.send(&format!("JOIN {channel}")).await;
        client.until("366").await;
        client
    }
}

impl<S: AsyncRead + AsyncWrite> Client<S> {
    fn over(stream: S) -> Self {
        let (reader, writer) = tokio::io::split(stream);
        Self {
            reader: BufReader::new(reader),
            writer,
            receipts: true,
        }
    }

    async fn send(&mut self, line: &str) {
        let line = format!("{line}\r\n");
        self.writer.write_all(line.as_bytes()).await.unwrap();
    }

    /// The next line, or `None` at end of stream.
    async fn line(&mut self) -> Option<String> {
        let mut line = String::new();
        let read = timeout(PATIENCE, self.reader.read_line(&mut line))
            .await
            .expect("timed out waiting for the server");
        match read {
            Ok(n) if n > 0 => Some(line.trim_end_matches(['\r', '\n']).to_owned()),
            _ => None,
        }
    }

    async fn recv(&mut self) -> Message {
        loop {
            let message = self.recv_any().await;
            if !is_receipt_request(&message) {
                return message;
            }
            self.answer(&message).await;
        }
    }

    /// Like `recv`, but also returns the server's requests for a receipt.
    async fn recv_any(&mut self) -> Message {
        let line = self.line().await.expect("connection closed");
        assert!(line.len() <= 4096, "oversized line");
        Message::parse(&line).unwrap()
    }

    async fn answer(&mut self, request: &Message) {
        if self.receipts {
            self.send(&format!("PONG :{}", request.params[0])).await;
        }
    }

    /// Waits for the server's next request for a receipt and answers it.
    async fn confirm(&mut self) {
        loop {
            let message = self.recv_any().await;
            if is_receipt_request(&message) {
                self.answer(&message).await;
                return;
            }
        }
    }

    /// Skips ahead to the next message with this command.
    async fn until(&mut self, command: &str) -> Message {
        loop {
            let message = self.recv().await;
            if message.command == command {
                return message;
            }
        }
    }

    /// Everything received up to now, using PING as a fence. The hub handles
    /// events in order, so this proves what was *not* sent, without sleeping.
    async fn pending(&mut self) -> Vec<Message> {
        self.send("PING :fence").await;
        let mut seen = Vec::new();
        loop {
            let message = self.recv().await;
            if message.command == "PONG" {
                return seen;
            }
            seen.push(message);
        }
    }

    async fn rest(&mut self) -> Vec<String> {
        let mut lines = Vec::new();
        while let Some(line) = self.line().await {
            lines.push(line);
        }
        lines
    }

    /// Sends a line and returns the single message it causes.
    async fn ask(&mut self, line: &str) -> Message {
        self.send(line).await;
        self.recv().await
    }
}

fn is_receipt_request(message: &Message) -> bool {
    message.command == "PING" && message.params[0].parse::<i64>().is_ok()
}

fn nick_of(message: &Message) -> &str {
    &message.prefix.as_ref().unwrap().name
}

// --- Registration ---------------------------------------------------------

#[tokio::test]
async fn registration_sends_the_full_welcome_sequence() {
    let server = start(config()).await;
    let mut alice = Client::connect(&server).await;
    alice.send("NICK alice").await;
    assert!(
        alice.pending().await.is_empty(),
        "NICK alone must not register"
    );
    alice.send("USER alice 0 * :Alice A").await;
    let mut codes = Vec::new();
    loop {
        let message = alice.recv().await;
        assert_eq!(message.params[0], "alice");
        codes.push(message.command.clone());
        if message.command == "376" {
            break;
        }
    }
    codes.dedup();
    assert_eq!(
        codes,
        ["001", "002", "003", "004", "005", "375", "372", "376"]
    );
    assert_eq!(alice.ask("USER a 0 * :b").await.command, "462");
}

#[tokio::test]
async fn duplicate_nick_is_rejected_case_insensitively() {
    let server = start(config()).await;
    let _alice = Client::register(&server, "Alice[1]").await;
    let mut other = Client::connect(&server).await;
    let reply = other.ask("NICK aLICE{1}").await;
    assert_eq!(reply.command, "433");
    assert_eq!(reply.params[..2], ["*", "aLICE{1}"]);
    other.send("USER x 0 * :x").await;
    assert!(other.pending().await.is_empty(), "no nick, no welcome");
    assert_eq!(other.ask("NICK bob").await.command, "001");
    other.until("376").await;
    assert_eq!(other.ask("NICK alice[1]").await.command, "433");
    assert_eq!(other.ask("NICK 9lives").await.command, "432");
    assert_eq!(other.ask("NICK").await.command, "431");
}

#[tokio::test]
async fn nick_is_released_on_disconnect() {
    let server = start(config()).await;
    let mut alice = Client::register(&server, "alice").await;
    alice.send("QUIT").await;
    assert_eq!(alice.rest().await, ["ERROR :Quit:"]);
    Client::register(&server, "alice").await;
}

#[tokio::test]
async fn commands_before_registration_are_refused() {
    let server = start(config()).await;
    let mut client = Client::connect(&server).await;
    assert_eq!(client.ask("JOIN #a").await.command, "451");
    client.send("NOTICE alice :hi").await;
    assert!(client.pending().await.is_empty());
}

#[tokio::test]
async fn cap_negotiation_holds_registration_open() {
    let server = start(config()).await;
    let mut client = Client::connect(&server).await;
    let ls = client.ask("CAP LS 302").await;
    assert_eq!(ls.params[..2], ["*", "LS"]);
    assert!(ls.params[2].contains("message-tags"));
    client.send("NICK alice").await;
    client.send("USER alice 0 * :a").await;
    assert!(client.pending().await.is_empty());
    let nak = client.ask("CAP REQ :server-time bogus").await;
    assert_eq!(nak.params[1..], ["NAK", "server-time bogus"]);
    assert_eq!(client.ask("CAP LIST").await.params[2], "cap-notify");
    let ack = client.ask("CAP REQ :server-time multi-prefix").await;
    assert_eq!(ack.params[1..], ["ACK", "server-time multi-prefix"]);
    assert_eq!(client.ask("CAP BOGUS").await.command, "410");
    assert_eq!(client.ask("CAP END").await.command, "001");
}

#[tokio::test]
async fn server_password() {
    let server = start(Config {
        password: Some("hunter2".into()),
        ..config()
    })
    .await;
    for pass in ["", "PASS wrong\r\n"] {
        let mut client = Client::connect(&server).await;
        client.send(&format!("{pass}NICK a\r\nUSER a 0 * :a")).await;
        assert_eq!(client.recv().await.command, "464");
        assert_eq!(client.rest().await, ["ERROR :Bad password"]);
    }
    let mut client = Client::connect(&server).await;
    client.send("PASS hunter2\r\nNICK a\r\nUSER a 0 * :a").await;
    assert_eq!(client.recv().await.command, "001");
}

// --- Messaging ------------------------------------------------------------

#[tokio::test]
async fn channel_join_and_message_isolation() {
    let server = start(config()).await;
    let mut alice = Client::register(&server, "alice").await;
    let join = alice.ask("JOIN #Rust").await;
    assert_eq!((join.command.as_str(), nick_of(&join)), ("JOIN", "alice"));
    let names = alice.recv().await;
    assert_eq!(names.params, ["alice", "=", "#Rust", "@alice"]);
    alice.until("366").await;

    let mut bob = Client::join(&server, "bob", "#rust").await;
    let mut carol = Client::join(&server, "carol", "#other").await;
    assert_eq!(nick_of(&alice.until("JOIN").await), "bob");

    alice.send("PRIVMSG #rust :hello world").await;
    let message = bob.until("PRIVMSG").await;
    assert_eq!(message.params, ["#Rust", "hello world"]);
    assert_eq!(
        message.prefix.unwrap().to_string(),
        "alice!~alice@127.0.0.1"
    );
    assert!(alice.pending().await.is_empty(), "no echo to the sender");
    assert!(
        carol.pending().await.is_empty(),
        "other channels hear nothing"
    );

    carol.send("PRIVMSG BOB :psst").await;
    assert_eq!(bob.until("PRIVMSG").await.params, ["bob", "psst"]);
    assert!(
        alice.pending().await.is_empty(),
        "direct messages are private"
    );
}

#[tokio::test]
async fn privmsg_errors_are_reported_but_notice_is_silent() {
    let server = start(config()).await;
    let mut op = Client::join(&server, "op", "#c").await;
    let mut alice = Client::register(&server, "alice").await;
    for (args, code) in [
        (" nobody :x", "401"),
        (" #nope :x", "403"),
        (" #c :x", "404"),
        ("", "411"),
        (" op", "412"),
        (" op :", "412"),
        (" a,b,c,d,e :x", "401"),
    ] {
        assert_eq!(alice.ask(&format!("PRIVMSG{args}")).await.command, code);
        alice.pending().await;
        alice.send(&format!("NOTICE{args}")).await;
        assert!(alice.pending().await.is_empty(), "NOTICE{args}");
    }
    alice.send("PRIVMSG op,OP,op :once").await;
    op.until("PRIVMSG").await;
    assert!(op.pending().await.is_empty(), "duplicate targets collapse");
}

#[tokio::test]
async fn nick_change_and_quit_reach_each_peer_once() {
    let server = start(config()).await;
    let mut alice = Client::join(&server, "alice", "#a,#b").await;
    alice.until("366").await;
    let mut bob = Client::join(&server, "bob", "#a,#b").await;
    bob.until("366").await;
    let mut carol = Client::join(&server, "carol", "#c").await;
    alice.pending().await;

    alice.send("NICK alicia").await;
    let change = bob.recv().await;
    assert_eq!(
        (nick_of(&change), change.params[0].as_str()),
        ("alice", "alicia")
    );
    assert_eq!(alice.recv().await.command, "NICK");
    alice.send("QUIT :bye").await;
    let quit = bob.recv().await;
    assert_eq!((quit.command.as_str(), nick_of(&quit)), ("QUIT", "alicia"));
    assert_eq!(quit.params, ["Quit: bye"]);
    assert!(bob.pending().await.is_empty());
    assert!(carol.pending().await.is_empty());
}

#[tokio::test]
async fn message_tags_server_time_and_echo() {
    let server = start(config()).await;
    let mut alice = Client::join(&server, "alice", "#c").await;
    alice
        .ask("CAP REQ :message-tags server-time echo-message")
        .await;
    let mut tagged = Client::join(&server, "tagged", "#c").await;
    tagged.ask("CAP REQ :message-tags").await;
    let mut plain = Client::join(&server, "plain", "#c").await;
    alice.pending().await;
    tagged.pending().await;

    alice.send("@+mood=a\\sb;secret=1 PRIVMSG #c :hi").await;
    let echo = alice.recv().await;
    assert_eq!(echo.tags[0].key, "time");
    assert_eq!(echo.tags[1].key, "msgid");
    assert_eq!(
        (echo.tags[2].key.as_str(), echo.tags[2].value.as_str()),
        ("+mood", "a b")
    );
    let relayed = tagged.recv().await;
    assert_eq!(
        relayed.tags.len(),
        2,
        "server and unprefixed tags are not relayed"
    );
    assert!(plain.recv().await.tags.is_empty());

    alice.send("@+typing=active TAGMSG #c").await;
    assert_eq!(tagged.recv().await.command, "TAGMSG");
    assert!(plain.pending().await.is_empty());
}

#[tokio::test]
async fn line_limits() {
    let server = start(config()).await;
    let mut alice = Client::register(&server, "alice").await;
    let long = format!("PING {}", "x".repeat(600));
    assert_eq!(alice.ask(&long).await.command, "417");
    let tagged = format!("@+a={} PING ok", "x".repeat(3000));
    assert_eq!(alice.ask(&tagged).await.command, "417");
    alice.ask("CAP REQ message-tags").await;
    assert_eq!(alice.ask(&tagged).await.command, "PONG");
    let over = format!("@+a={} PING ok", "x".repeat(4096));
    assert_eq!(alice.ask(&over).await.command, "417");

    alice
        .writer
        .write_all(b"PRIVMSG alice :\xff\xfe\r\n")
        .await
        .unwrap();
    assert_eq!(alice.recv().await.command, "NOTICE");

    // Relaying adds a prefix, so a maximum-size message must be truncated.
    let full = format!("PRIVMSG alice :{}", "é".repeat(247));
    alice.send(&full).await;
    let line = alice.line().await.unwrap();
    let (tags, line) = line.split_once(' ').unwrap();
    assert!(tags.starts_with("@msgid="));
    assert!((509..=510).contains(&line.len()), "{}", line.len());
}

// --- Channel management ---------------------------------------------------

#[tokio::test]
async fn kick_requires_operator() {
    let server = start(config()).await;
    let mut op = Client::join(&server, "op", "#c").await;
    let mut bob = Client::join(&server, "bob", "#c").await;
    let mut outsider = Client::register(&server, "outsider").await;
    op.until("JOIN").await;

    assert_eq!(bob.ask("KICK #c op :coup").await.command, "482");
    assert_eq!(outsider.ask("KICK #c op").await.command, "442");
    assert_eq!(outsider.ask("KICK #zzz op").await.command, "403");
    assert_eq!(op.ask("KICK #c ghost").await.command, "401");
    assert_eq!(op.ask("KICK #c outsider").await.command, "441");

    op.send("KICK #c bob :spam").await;
    for client in [&mut op, &mut bob] {
        let kick = client.recv().await;
        assert_eq!(kick.command, "KICK");
        assert_eq!(kick.params, ["#c", "bob", "spam"]);
    }
    assert_eq!(bob.ask("PRIVMSG #c :still here?").await.command, "404");
    op.send("PRIVMSG #c :gone").await;
    assert!(bob.pending().await.is_empty());
}

#[tokio::test]
async fn secret_channels_are_hidden_from_outsiders() {
    let server = start(config()).await;
    let mut op = Client::join(&server, "op", "#den").await;
    op.send("TOPIC #den :plans\r\nMODE #den +s").await;
    op.until("MODE").await;
    let mut eve = Client::register(&server, "eve").await;
    for (line, last) in [("LIST", "323"), ("LIST #den", "323"), ("WHO #den", "315")] {
        assert_eq!(
            eve.ask(line).await.command,
            if last == "323" { "321" } else { last }
        );
        eve.pending().await;
    }
    eve.send("LIST\r\nWHOIS op").await;
    let seen = summary(&eve.pending().await).join("\n");
    assert!(!seen.contains("#den"), "{seen}");
    assert_eq!(eve.ask("NAMES #den").await.command, "366");
    for line in [
        "TOPIC #den",
        "MODE #den",
        "MODE #den b",
        "PART #den",
        "KICK #den op",
        "INVITE eve #den",
        "PRIVMSG #den :hi",
    ] {
        let hidden = eve.ask(line).await;
        // The same answer as for a channel that does not exist.
        let absent = eve.ask(&line.replace("den", "nil")).await;
        assert_eq!(hidden.command, "403", "{line}");
        assert_eq!(hidden.params[2..], absent.params[2..]);
    }

    // It can still be joined by those who know of it, and then seen.
    eve.send("JOIN #den").await;
    assert_eq!(eve.until("353").await.params[1], "@");
    eve.until("366").await;
    assert_eq!(eve.ask("MODE #den").await.params[2], "+nst");
    eve.recv().await;
    eve.send("WHOIS op").await;
    assert_eq!(eve.until("319").await.params[2], "@#den");
}

#[tokio::test]
async fn channels_with_a_password_or_a_limit() {
    let server = start(config()).await;
    let mut op = Client::join(&server, "op", "#k").await;
    for bad in ["a,b", "*", "0123456789012345678901234567890"] {
        let fail = op.ask(&format!("MODE #k +k {bad}")).await;
        assert_eq!((&*fail.command, &*fail.params[2]), ("696", "k"));
    }
    for bad in ["0", "-1", "many", "99999999999"] {
        assert_eq!(op.ask(&format!("MODE #k +l {bad}")).await.command, "696");
    }
    assert_eq!(op.ask("MODE #k +k").await.command, "461");
    assert_eq!(
        op.ask("MODE #k +kl sesame 2").await.params,
        ["#k", "+kl", "sesame", "2"]
    );
    assert_eq!(
        op.ask("MODE #k").await.params[2..],
        ["+ntkl", "sesame", "2"]
    );
    op.recv().await;

    let mut bob = Client::register(&server, "bob").await;
    assert_eq!(bob.ask("MODE #k").await.params[2..], ["+ntkl", "*", "2"]);
    bob.recv().await;
    assert_eq!(bob.ask("JOIN #k").await.command, "475");
    assert_eq!(bob.ask("JOIN #k Sesame").await.command, "475");
    bob.send("JOIN #open,#k x,sesame").await;
    assert_eq!(bob.until("JOIN").await.params, ["#open"]);
    assert_eq!(bob.until("JOIN").await.params, ["#k"]);

    let mut carol = Client::register(&server, "carol").await;
    assert_eq!(carol.ask("JOIN #k sesame").await.command, "471");
    op.send("INVITE carol #k").await;
    assert_eq!(carol.recv().await.command, "INVITE");
    assert_eq!(carol.ask("JOIN #k").await.command, "471");
    op.send("MODE #k +l 3").await;
    op.until("MODE").await;
    assert_eq!(carol.ask("JOIN #k").await.command, "JOIN", "invited");
    carol.send("QUIT").await;
    bob.until("QUIT").await;
    op.until("QUIT").await;
    assert_eq!(
        op.ask("MODE #k -kl sesame").await.params,
        ["#k", "-kl", "*"]
    );
    let mut dave = Client::register(&server, "dave").await;
    assert_eq!(dave.ask("JOIN #k").await.command, "JOIN");
}

#[tokio::test]
async fn smaller_capabilities() {
    let server = start(config()).await;
    let mut op = Client::join(&server, "op", "#c").await;
    let mut bob = Client::join(&server, "bob", "#c").await;
    let mut eve = Client::register(&server, "eve").await;
    op.until("JOIN").await;
    assert!(op.ask("CAP LS 302").await.params[2].contains(" setname "));
    assert_eq!(op.ask("CAP LIST").await.params[2], "cap-notify");
    let wanted = "invite-notify userhost-in-names no-implicit-names setname standard-replies";
    assert_eq!(
        bob.ask(&format!("CAP REQ :{wanted}")).await.params[1],
        "ACK"
    );

    bob.send("NAMES #c").await;
    let mut names: Vec<String> = bob.until("353").await.params[3]
        .split(' ')
        .map(Into::into)
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["@op!~op@127.0.0.1", "bob!~bob@127.0.0.1"]);
    bob.until("366").await;

    op.send("INVITE eve #c").await;
    assert_eq!(op.recv().await.command, "341");
    assert_eq!(bob.recv().await.params, ["eve", "#c"]);
    assert_eq!(eve.recv().await.command, "INVITE");

    let renamed = bob.ask("SETNAME :Bob the Builder").await;
    assert_eq!(renamed.command, "SETNAME");
    assert_eq!(renamed.params, ["Bob the Builder"]);
    for bad in [
        "SETNAME",
        "SETNAME : ",
        &format!("SETNAME {}", "x".repeat(101)),
    ] {
        assert_eq!(bob.ask(bad).await.params[1], "INVALID_REALNAME");
    }
    op.send("SETNAME :\r\nWHOIS bob").await;
    let whois = op.recv().await;
    assert_eq!(whois.params.last().unwrap(), "Bob the Builder", "no notice");

    bob.send("JOIN #d").await;
    assert_eq!(bob.recv().await.command, "JOIN");
    assert!(bob.pending().await.is_empty());
}

#[tokio::test]
async fn monitoring_people() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let mut eve = Client::register(&server, "eve").await;
    let bob = Client::register(&server, "bob").await;
    eve.ask("CAP REQ :extended-monitor away-notify account-notify")
        .await;
    assert_eq!(eve.ask("MONITOR").await.command, "461");
    eve.send("MONITOR + Bob,alice,bob,not*valid").await;
    let seen = eve.pending().await;
    assert_eq!(
        summary(&seen),
        ["730 eve bob!~bob@127.0.0.1", "731 eve alice"]
    );
    bob.quit().await;
    assert_eq!(summary(&[eve.recv().await]), ["731 eve bob"]);

    let mut alice = Client::create_account(&server, "alice").await;
    for expected in ["730 eve alice!~alice@127.0.0.1", "ACCOUNT alice"] {
        assert_eq!(summary(&[eve.recv().await]), [expected]);
    }
    alice.ask("AWAY :lunch").await;
    assert_eq!(summary(&[eve.recv().await]), ["AWAY lunch"]);
    // Another device changes nothing, and neither does the case.
    let phone = Client::device(&server, "alice", "alice").await;
    eve.until("AWAY").await;
    phone.quit().await;
    eve.until("AWAY").await;
    alice.send("NICK ALICE\r\nNICK bob").await;
    alice.until("NICK").await;
    alice.until("NICK").await;
    let seen = eve.pending().await;
    assert_eq!(
        summary(&seen),
        ["731 eve ALICE", "730 eve bob!~alice@127.0.0.1"]
    );

    eve.send("MONITOR - BOB\r\nMONITOR L").await;
    assert_eq!(
        summary(&eve.pending().await),
        ["732 eve alice", "733 eve End of MONITOR list"]
    );
    eve.send("MONITOR C\r\nMONITOR S").await;
    assert!(eve.pending().await.is_empty());
    let many: Vec<String> = (0..101).map(|n| format!("someone{n}")).collect();
    for names in many.chunks(40) {
        eve.send(&format!("MONITOR + {}", names.join(","))).await;
    }
    let seen = eve.pending().await;
    assert_eq!(seen.last().unwrap().command, "734");
    assert_eq!(seen.last().unwrap().params[1..3], ["100", "someone100"]);
    let offline = seen.iter().filter(|m| m.command == "731");
    let offline: usize = offline.map(|m| m.params[1].split(',').count()).sum();
    assert_eq!(offline, 100);
}

#[tokio::test]
async fn labeled_responses() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let mut alice = Client::create_account(&server, "alice").await;
    alice.ask("CAP REQ :labeled-response message-tags").await;
    assert!(
        alice.ask("@label=x PING a").await.tags.is_empty(),
        "no batch"
    );
    alice
        .ask("CAP REQ :batch echo-message draft/chathistory")
        .await;
    let label = |m: &Message| {
        let tag = m.tags.iter().find(|tag| tag.key == "label");
        tag.map(|tag| tag.value.clone())
    };
    for (line, command) in [
        ("@label=a\\:b PING x", "PONG"),
        ("@label=a\\:b PONG x", "ACK"),
        ("@label=a\\:b NOTICE nobody :x", "ACK"),
        ("@label=a\\:b WHAT", "421"),
        ("@label=a\\:b NICK al", "NICK"),
    ] {
        let answer = alice.ask(line).await;
        assert_eq!(
            (&*answer.command, label(&answer)),
            (command, Some("a;b".into()))
        );
    }
    let long = format!("@label={} PING x", "x".repeat(65));
    assert_eq!(label(&alice.ask(&long).await), None);

    // Several lines make a batch.
    alice.send("@label=1 JOIN #c").await;
    let seen = alice.pending().await;
    assert_eq!(label(&seen[0]), Some("1".into()));
    assert_eq!(seen[0].params[1], "labeled-response");
    let commands: Vec<&str> = seen.iter().map(|m| &*m.command).collect();
    assert_eq!(commands, ["BATCH", "JOIN", "353", "366", "BATCH"]);
    for line in &seen[1..4] {
        assert_eq!(line.tags[0].value, seen[0].params[0][1..]);
    }
    assert_eq!(seen[4].params[0][1..], seen[0].params[0][1..]);

    // To oneself: the message, and its echo as the answer.
    alice.send("@label=2 PRIVMSG al :hi").await;
    let seen = alice.pending().await;
    assert_eq!(seen.len(), 2);
    assert_eq!((label(&seen[0]), label(&seen[1])), (None, Some("2".into())));
    assert_eq!(seen[0].params, seen[1].params);

    alice.ask("PRIVMSG #c :one").await;
    alice.send("@label=3 CHATHISTORY LATEST #c * 9").await;
    let seen = alice.pending().await;
    assert_eq!(seen.len(), 3);
    assert_eq!(label(&seen[0]), Some("3".into()));
    assert_eq!(seen[0].params[1], "chathistory", "not another around it");
    let bye = alice.ask("@label=4 QUIT").await;
    assert_eq!((&*bye.command, label(&bye)), ("ACK", Some("4".into())));
    assert!(alice.rest().await[0].starts_with("ERROR"));

    // An answer is not lost if the connection ends with it.
    let server = start(Config {
        password: Some("secret".into()),
        ..config()
    })
    .await;
    let mut eve = Client::connect(&server).await;
    eve.ask("CAP REQ :labeled-response batch").await;
    eve.send("NICK eve\r\nUSER e 0 * :e\r\n@label=5 CAP END")
        .await;
    let refused = eve.recv().await;
    assert_eq!(
        (&*refused.command, label(&refused)),
        ("464", Some("5".into()))
    );
}

#[tokio::test]
async fn strict_transport_security() {
    let server = start(Config {
        sts: Some((6697, Duration::from_secs(86400))),
        ..config()
    })
    .await;
    let mut client = Client::connect(&server).await;
    let offered = client.ask("CAP LS 302").await.params[2].clone();
    assert!(offered.ends_with(" sts=port=6697,duration=86400"));
    assert_eq!(client.ask("CAP REQ sts").await.params[1], "NAK");
    let mut old = Client::connect(&server).await;
    assert!(!old.ask("CAP LS").await.params[2].contains("sts"));
}

#[tokio::test]
async fn invite_only_channels() {
    let server = start(config()).await;
    let mut op = Client::join(&server, "op", "#c").await;
    let mut member = Client::join(&server, "member", "#c").await;
    let mut bob = Client::register(&server, "bob").await;
    op.until("JOIN").await;

    assert_eq!(member.ask("MODE #c +i").await.command, "482");
    assert_eq!(op.ask("MODE #c +i").await.params, ["#c", "+i"]);
    member.until("MODE").await;
    assert_eq!(bob.ask("JOIN #c").await.command, "473");
    assert_eq!(member.ask("INVITE bob #c").await.command, "482");
    assert_eq!(op.ask("INVITE bob #c").await.command, "341");
    let invite = bob.recv().await;
    assert_eq!(
        (invite.command.as_str(), nick_of(&invite)),
        ("INVITE", "op")
    );
    assert_eq!(bob.ask("JOIN #c").await.command, "JOIN");
    bob.until("366").await;

    bob.send("PART #c :brb").await;
    assert_eq!(bob.until("PART").await.params, ["#c", "brb"]);
    assert_eq!(
        bob.ask("JOIN #c").await.command,
        "473",
        "an invite works once"
    );
    op.send("MODE #c -i").await;
    op.until("MODE").await;
    assert_eq!(bob.ask("JOIN #c").await.command, "JOIN");
}

#[tokio::test]
async fn an_invitation_does_not_outlive_its_channel() {
    let server = start(config()).await;
    let mut op = Client::join(&server, "op", "#c").await;
    let mut bob = Client::register(&server, "bob").await;
    op.send("INVITE bob #c\r\nPART #c\r\nJOIN #c\r\nMODE #c +i")
        .await;
    op.until("MODE").await;
    bob.until("INVITE").await;
    assert_eq!(bob.ask("JOIN #c").await.command, "473");
}

#[tokio::test]
async fn moderation_voice_and_topic_lock() {
    let server = start(config()).await;
    let mut op = Client::join(&server, "op", "#c").await;
    let mut bob = Client::join(&server, "bob", "#c").await;
    op.until("JOIN").await;
    assert_eq!(op.ask("MODE #c").await.params[1..], ["#c", "+nt"]);
    op.until("329").await;

    assert_eq!(bob.ask("TOPIC #c :mine").await.command, "482");
    assert_eq!(op.ask("MODE #c +m-t").await.params, ["#c", "+m-t"]);
    bob.until("MODE").await;
    assert_eq!(bob.ask("TOPIC #c :mine").await.params, ["#c", "mine"]);
    op.until("TOPIC").await;
    assert_eq!(bob.ask("PRIVMSG #c :x").await.command, "404");
    assert_eq!(
        op.ask("MODE #c +vo BOB bob").await.params,
        ["#c", "+vo", "bob", "bob"]
    );
    bob.until("MODE").await;
    bob.send("PRIVMSG #c :heard").await;
    assert_eq!(op.recv().await.params[1], "heard");
    assert_eq!(op.ask("MODE #c +x").await.command, "472");

    let mut carol = Client::register(&server, "carol").await;
    carol.send("JOIN #c").await;
    assert_eq!(carol.until("332").await.params[2], "mine");
    assert_eq!(carol.until("353").await.params[3], "@op @bob carol");
    op.until("JOIN").await;
    assert_eq!(op.ask("TOPIC #c :").await.params, ["#c", ""]);
    assert_eq!(op.ask("TOPIC #c").await.command, "331");
}

#[tokio::test]
async fn bans() {
    let server = start(config()).await;
    let mut op = Client::join(&server, "op", "#c").await;
    let mut bob = Client::join(&server, "bob", "#c").await;
    op.until("JOIN").await;
    assert_eq!(
        op.ask("MODE #c +b BOB").await.params,
        ["#c", "+b", "BOB!*@*"]
    );
    assert_eq!(bob.until("MODE").await.params[1], "+b");
    assert_eq!(bob.ask("PRIVMSG #c :x").await.command, "404");
    assert_eq!(bob.ask("MODE #c b").await.params[2], "BOB!*@*");
    bob.until("368").await;
    bob.send("PART #c").await;
    bob.until("PART").await;
    assert_eq!(bob.ask("JOIN #c").await.command, "474");
    op.send("MODE #c -b bob!*@*").await;
    op.until("MODE").await;
    assert_eq!(bob.ask("JOIN #c").await.command, "JOIN");
}

#[tokio::test]
async fn exceptions_to_bans_and_invitations() {
    let server = start(config()).await;
    let mut op = Client::join(&server, "op", "#c").await;
    let mut bob = Client::join(&server, "bob", "#c").await;
    let mut eve = Client::register(&server, "eve").await;
    op.until("JOIN").await;
    assert_eq!(bob.ask("MODE #c +e bob").await.command, "482");
    let change = op.ask("MODE #c +beI *!*@* Bob bob").await;
    assert_eq!(change.params, ["#c", "+beI", "*!*@*", "Bob!*@*", "bob!*@*"]);
    bob.until("MODE").await;
    bob.send("PRIVMSG #c :still here").await;
    assert_eq!(op.recv().await.command, "PRIVMSG");
    assert_eq!(eve.ask("JOIN #c").await.command, "474");
    op.ask("MODE #c -b *!*@*").await;
    op.ask("MODE #c +i").await;
    assert_eq!(eve.ask("JOIN #c").await.command, "473");
    bob.send("PART #c").await;
    bob.until("PART").await;
    op.until("PART").await;
    assert_eq!(
        bob.ask("JOIN #c").await.command,
        "JOIN",
        "any number of times"
    );
    op.until("JOIN").await;

    for (query, row, end) in [("e", "348", "349"), ("+I", "346", "347")] {
        let seen = op.ask(&format!("MODE #c {query}")).await;
        assert_eq!(seen.command, row);
        assert!(seen.params[2].eq_ignore_ascii_case("bob!*@*"));
        assert_eq!(op.recv().await.command, end);
    }
    assert_eq!(
        op.ask("MODE #c b").await.command,
        "368",
        "lists are separate"
    );
    assert_eq!(op.ask("MODE #c -I BOB").await.params[1], "-I");
    assert_eq!(op.ask("MODE #c I").await.command, "347");
}

#[tokio::test]
async fn queries() {
    let server = start(config()).await;
    let mut alice = Client::join(&server, "alice", "#c").await;
    let mut bob = Client::join(&server, "bob", "#d").await;
    alice.send("LIST").await;
    assert_eq!(alice.until("322").await.params[1..], ["#c", "1", ""]);
    assert_eq!(alice.until("322").await.params[1], "#d");
    alice.until("323").await;
    alice.send("WHO #c").await;
    let who = alice.until("352").await;
    assert_eq!(who.params[5..], ["alice", "H@", "0 Real alice"]);
    alice.until("315").await;
    bob.send("WHOIS ALICE").await;
    assert_eq!(bob.until("311").await.params[1..3], ["alice", "~alice"]);
    assert_eq!(bob.until("319").await.params[2], "@#c");
    bob.until("318").await;
    bob.send("WHOIS ghost").await;
    assert_eq!(bob.recv().await.command, "401");
    assert_eq!(bob.recv().await.command, "318");

    assert_eq!(alice.ask("MODE alice +i").await.params, ["alice", "+i"]);
    bob.send("WHO *").await;
    assert_eq!(bob.until("352").await.params[5], "bob");
    assert_eq!(
        bob.recv().await.command,
        "315",
        "invisible users are hidden"
    );
    assert_eq!(bob.ask("MODE alice -i").await.command, "502");
    assert_eq!(bob.ask("FROBNICATE").await.command, "421");
}

/// A long answer must not count as hundreds of SendQ entries.
#[tokio::test]
async fn large_list_does_not_overflow_the_sendq() {
    let server = start(Config {
        sendq: 4,
        ..config()
    })
    .await;
    let mut clients = Vec::new();
    for c in 0..8 {
        let mut client = Client::register(&server, &format!("c{c}")).await;
        for n in 0..50 {
            client.send(&format!("JOIN #c{c}-{n}")).await;
            client.until("366").await;
        }
        clients.push(client);
    }
    clients[0].send("LIST").await;
    let mut rows = 0;
    while clients[0].recv().await.command != "323" {
        rows += 1;
    }
    assert_eq!(rows, 401);
    assert_eq!(clients[0].ask("JOIN #one-more").await.command, "405");
}

// --- Resilience -----------------------------------------------------------

#[tokio::test]
async fn slow_consumer_is_disconnected_without_stalling_others() {
    let server = start(config()).await;
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(4096).unwrap();
    let mut slow = Client::over(socket.connect(server.addr).await.unwrap());
    slow.send("NICK slow\r\nUSER slow 0 * :s\r\nJOIN #c").await;
    slow.until("366").await;

    let mut flooder = Client::join(&server, "flooder", "#c").await;
    let mut witness = Client::join(&server, "witness", "#c").await;
    // `slow` stops reading here; `witness` keeps up.
    let witness = tokio::spawn(async move {
        let mut received = 0;
        loop {
            let message = witness.recv().await;
            match message.command.as_str() {
                "PRIVMSG" => received += 1,
                "QUIT" => return (message, received),
                _ => {}
            }
        }
    });
    let line = format!("PRIVMSG #c :{}", "x".repeat(400));
    let mut sent = 0;
    while !witness.is_finished() {
        flooder.send(&line).await;
        sent += 1;
        assert!(sent < 200_000, "the slow client was never dropped");
        if sent % 64 == 0 {
            // Pace the flood to what the healthy client can read.
            flooder.pending().await;
        }
    }
    let (quit, received) = witness.await.unwrap();
    assert_eq!(nick_of(&quit), "slow");
    assert_eq!(quit.params, ["Max SendQ exceeded"]);
    assert!(received > 256, "only {received} messages before the cutoff");

    let last = slow.rest().await.pop().unwrap();
    assert_eq!(last, "ERROR :Max SendQ exceeded");
    Client::register(&server, "slow").await;
}

#[tokio::test]
async fn ping_timeout_removes_silent_clients_only() {
    let server = start(Config {
        ping_interval: Duration::from_millis(300),
        pong_timeout: Duration::from_millis(300),
        ..config()
    })
    .await;
    let mut alive = Client::join(&server, "alive", "#c").await;
    let mut silent = Client::join(&server, "silent", "#c").await;
    let mut pings = 0;
    let quit = loop {
        let message = alive.recv().await;
        match message.command.as_str() {
            "PING" => {
                assert_eq!(message.params, ["test.server"]);
                alive.send("PONG :test.server").await;
                pings += 1;
            }
            "QUIT" => break message,
            _ => {}
        }
    };
    assert!(pings > 0);
    assert_eq!(nick_of(&quit), "silent");
    assert_eq!(quit.params, ["Ping timeout"]);
    assert_eq!(
        silent.rest().await,
        ["PING :test.server", "ERROR :Ping timeout"]
    );
    alive.send("NAMES #c").await;
    assert_eq!(alive.until("353").await.params[3], "@alive");
}

#[tokio::test]
async fn registration_timeout() {
    let server = start(Config {
        registration_timeout: Duration::from_millis(200),
        ..config()
    })
    .await;
    let mut idle = Client::connect(&server).await;
    idle.send("NICK squatter").await;
    assert_eq!(idle.rest().await, ["ERROR :Registration timeout"]);
    Client::register(&server, "squatter").await;
}

#[tokio::test]
async fn rate_limit_delays_but_does_not_drop() {
    let server = start(Config {
        rate: 20.0,
        burst: 10.0,
        ..config()
    })
    .await;
    let mut client = Client::register(&server, "fast").await;
    let started = Instant::now();
    for n in 0..30 {
        client.send(&format!("PING {n}")).await;
    }
    for n in 0..30 {
        assert_eq!(client.recv().await.params[1], n.to_string());
    }
    // Two tokens went to NICK and USER: 30 messages, at most 10 free, 20/s.
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_millis(950), "{elapsed:?}");
}

#[tokio::test]
async fn graceful_shutdown_notifies_everyone() {
    let server = start(config()).await;
    let mut alice = Client::register(&server, "alice").await;
    let mut unregistered = Client::connect(&server).await;
    assert!(unregistered.pending().await.is_empty());
    server.shutdown.cancel();
    assert_eq!(
        alice.rest().await,
        [
            ":test.server NOTICE alice :Server shutting down",
            "ERROR :Server shutting down",
        ]
    );
    assert_eq!(
        unregistered.rest().await.last().unwrap(),
        "ERROR :Server shutting down"
    );
    timeout(PATIENCE, server.task).await.unwrap().unwrap();
    assert!(TcpStream::connect(server.addr).await.is_err());
}

#[tokio::test]
async fn connection_limit() {
    let server = start(Config {
        max_clients: 1,
        ..config()
    })
    .await;
    let first = Client::register(&server, "first").await;
    let mut second = Client::connect(&server).await;
    assert_eq!(second.rest().await, ["ERROR :Server full"]);
    drop(first);
    for _ in 0..100 {
        let mut third = Client::connect(&server).await;
        let _ = third.writer.write_all(b"PING x\r\n").await;
        if third.line().await.is_some_and(|l| l.contains("PONG")) {
            return;
        }
        sleep(Duration::from_millis(20)).await;
    }
    panic!("the slot was never released");
}

#[tokio::test]
async fn hostile_bytes_do_not_take_the_server_down() {
    let server = start(config()).await;
    let mut alice = Client::register(&server, "alice").await;
    for garbage in [
        &b"\0\0\0\r\n\r\n\n\n:\r\n@\r\n@;;=\r\n: :\r\n"[..],
        b"JOIN :#a b\r\nKICK : : :\r\nMODE #\r\nWHOIS :\r\nNICK :a b\r\nINVITE : :\r\n",
        b"JOIN ,,,\r\nMODE alice :\r\nWHO :a b\r\nNAMES :,\r\nTOPIC :\r\nLIST :,\r\nCAP\r\nCAP REQ\r\n",
        b"JOIN #m\r\nMODE #m +bbbb-ov+++ a!b@c :x y ::z\r\nMODE #m :\r\nPRIVMSG #m\r\nUSERHOST :\r\n",
    ] {
        alice.writer.write_all(garbage).await.unwrap();
        alice.pending().await;
    }
    let mut flood = Client::connect(&server).await;
    // The server may hang up partway through, so write errors are expected.
    let _ = flood.writer.write_all(&vec![b'x'; 1 << 20]).await;
    let mut sink = Vec::new();
    let _ = timeout(PATIENCE, flood.reader.read_to_end(&mut sink))
        .await
        .unwrap();
    assert!(alice.pending().await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_concurrent_clients_receive_every_message_in_order() {
    const CLIENTS: usize = 30;
    const MESSAGES: usize = 20;
    let server = start(Config {
        sendq: 2048,
        ..config()
    })
    .await;
    let barrier = Arc::new(tokio::sync::Barrier::new(CLIENTS));
    let mut tasks = Vec::new();
    for c in 0..CLIENTS {
        let mut client = Client::join(&server, &format!("c{c}"), "#busy").await;
        let barrier = barrier.clone();
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            for m in 0..MESSAGES {
                client.send(&format!("PRIVMSG #busy :{m}")).await;
            }
            let mut next = [0; CLIENTS];
            for _ in 0..(CLIENTS - 1) * MESSAGES {
                let message = client.until("PRIVMSG").await;
                let from: usize = nick_of(&message)[1..].parse().unwrap();
                assert_eq!(message.params[1], next[from].to_string());
                next[from] += 1;
            }
            barrier.wait().await;
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
}

type TlsClient = Client<tokio_rustls::client::TlsStream<TcpStream>>;

/// Connects, trusting only the given certificate.
async fn connect_tls(
    server: &TestServer,
    trusted: &rustls::pki_types::CertificateDer<'static>,
) -> std::io::Result<TlsClient> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(trusted.clone()).unwrap();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let client_config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(client_config));
    let tcp = TcpStream::connect(server.addr).await.unwrap();
    let name = "localhost".try_into().unwrap();
    Ok(Client::over(connector.connect(name, tcp).await?))
}

#[tokio::test]
async fn tls_connections_survive_a_certificate_change() {
    let dir = tempfile::tempdir().unwrap();
    let (cert_file, key_file) = (dir.path().join("cert.pem"), dir.path().join("key.pem"));
    let renew = || {
        let new = rcgen::generate_simple_self_signed(["localhost".to_owned()]).unwrap();
        std::fs::write(&cert_file, new.cert.pem()).unwrap();
        std::fs::write(&key_file, new.signing_key.serialize_pem()).unwrap();
        new.cert.der().clone()
    };
    let old = renew();
    let certificate = tls::Certificate::load(cert_file.clone(), key_file.clone()).unwrap();
    let server = start_with(config(), Some(certificate.server_config().unwrap())).await;
    let mut client = connect_tls(&server, &old).await.unwrap();
    client.send("NICK sec\r\nUSER sec 0 * :s").await;
    client.until("376").await;

    std::fs::write(&key_file, "not a key").unwrap();
    assert!(certificate.reload().is_err());
    assert!(connect_tls(&server, &old).await.is_ok(), "still in use");

    let new = renew();
    certificate.reload().unwrap();
    assert!(connect_tls(&server, &new).await.is_ok());
    assert!(connect_tls(&server, &old).await.is_err());

    client.send("WHOIS sec").await;
    client.until("671").await;
    client.until("318").await;
    client.send("QUIT :done").await;
    assert_eq!(client.rest().await, ["ERROR :Quit: done"]);
}

// --- Accounts ---------------------------------------------------------------

/// A server with accounts. The directory must outlive it.
async fn start_with_accounts(dir: &tempfile::TempDir) -> TestServer {
    let mut server = Server::new(config());
    server.use_database(&dir.path().join("irc.db")).unwrap();
    launch(server, None).await
}

fn plain(name: &str, password: &str) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(format!("\0{name}\0{password}"))
}

impl Client {
    /// Registers the nickname as an account with the password `password`.
    async fn create_account(server: &TestServer, nick: &str) -> Self {
        let mut client = Self::register(server, nick).await;
        let success = client.ask("REGISTER * * password").await;
        assert_eq!(success.params[..2], ["SUCCESS", nick]);
        assert_eq!(client.recv().await.command, "900");
        client
    }

    /// Attempts a login and returns the final numeric.
    async fn login(&mut self, name: &str, password: &str) -> String {
        assert_eq!(self.ask("AUTHENTICATE PLAIN").await.params, ["+"]);
        self.send(&format!("AUTHENTICATE {}", plain(name, password)))
            .await;
        match self.recv().await.command {
            code if code == "900" => self.recv().await.command,
            code => code,
        }
    }
}

#[tokio::test]
async fn accounts_survive_a_restart_and_allow_login() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let mut alice = Client::create_account(&server, "Alice").await;
    alice.send("WHOIS alice").await;
    assert_eq!(
        alice.until("330").await.params[..3],
        ["Alice", "Alice", "Alice"]
    );
    server.shutdown.cancel();
    server.task.await.unwrap();

    let server = start_with_accounts(&dir).await;
    let mut client = Client::connect(&server).await;
    let ls = client.ask("CAP LS 302").await;
    assert!(ls.params[2].contains("sasl=PLAIN"), "{ls:?}");
    assert!(ls.params[2].contains("draft/account-registration"));
    client.send("NICK Alice\r\nUSER a 0 * :a").await;
    assert_eq!(client.ask("CAP REQ sasl").await.params[1], "ACK");
    assert_eq!(client.login("aLICE", "password").await, "903");
    assert_eq!(client.ask("AUTHENTICATE PLAIN").await.command, "907");
    assert_eq!(client.ask("CAP END").await.command, "001");
}

#[tokio::test]
async fn ending_negotiation_early_still_waits_for_the_login() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let _alice = Client::create_account(&server, "alice").await;
    let mut client = Client::connect(&server).await;
    let response = plain("alice", "password");
    for line in [
        "CAP LS",
        "NICK other",
        "USER a 0 * :a",
        "AUTHENTICATE PLAIN",
        &format!("AUTHENTICATE {response}"),
        "CAP END",
    ] {
        client.send(line).await;
    }
    let mut seen = Vec::new();
    while seen.last().is_none_or(|last| last != "001") {
        seen.push(client.recv().await.command);
    }
    assert_eq!(seen, ["CAP", "AUTHENTICATE", "900", "903", "001"]);
}

#[tokio::test]
async fn login_failures() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let _alice = Client::create_account(&server, "alice").await;
    let mut client = Client::register(&server, "mallory").await;
    let mechanisms = client.ask("AUTHENTICATE EXTERNAL").await;
    assert_eq!(mechanisms.command, "908");
    assert_eq!(mechanisms.params[1], "PLAIN");
    assert_eq!(client.recv().await.command, "904");
    client.ask("AUTHENTICATE PLAIN").await;
    assert_eq!(client.ask("AUTHENTICATE *").await.command, "906");
    client.ask("AUTHENTICATE PLAIN").await;
    let chunk = format!("AUTHENTICATE {}", "A".repeat(400));
    client.send(&format!("{chunk}\r\n{chunk}")).await;
    assert_eq!(client.ask(&chunk).await.command, "905");

    assert_eq!(client.login("alice", "wrong").await, "904");
    assert_eq!(client.login("nobody", "password").await, "904");
    assert_eq!(client.login("alice", "").await, "904");
    assert_eq!(client.rest().await, ["ERROR :Too many failed logins"]);

    // Reconnecting does not reset the count for the address: creating the
    // account and three failures used up four of ten attempts.
    for round in 0..3 {
        let mut client = Client::register(&server, &format!("m{round}")).await;
        for _ in 0..2 {
            assert_eq!(client.login("alice", "wrong").await, "904");
        }
    }
    let mut client = Client::register(&server, "late").await;
    assert_eq!(client.login("alice", "password").await, "904", "locked out");
}

#[tokio::test]
async fn account_registration_rules() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let mut early = Client::connect(&server).await;
    let refusal = early.ask("REGISTER * * password").await;
    assert_eq!(refusal.params[1], "COMPLETE_CONNECTION_REQUIRED");

    let mut alice = Client::register(&server, "alice").await;
    assert_eq!(alice.ask("REGISTER *").await.command, "461");
    for (line, code) in [
        ("REGISTER bob * password", "ACCOUNT_NAME_MUST_BE_NICK"),
        ("REGISTER * * short", "WEAK_PASSWORD"),
    ] {
        let fail = alice.ask(line).await;
        assert_eq!(
            (fail.command.as_str(), fail.params[1].as_str()),
            ("FAIL", code)
        );
    }
    let success = alice.ask("REGISTER ALICE * :pass phrase").await;
    assert_eq!(success.params[0], "SUCCESS");
    alice.recv().await;
    let fail = alice.ask("REGISTER * * password").await;
    assert_eq!(fail.params[1], "ALREADY_AUTHENTICATED");
}

#[tokio::test]
async fn servers_without_a_database_offer_no_accounts() {
    let server = start(config()).await;
    let mut client = Client::register(&server, "alice").await;
    assert!(!client.ask("CAP LS 302").await.params[2].contains("sasl"));
    assert_eq!(client.ask("CAP REQ sasl").await.params[1], "NAK");
    assert_eq!(client.ask("AUTHENTICATE PLAIN").await.command, "904");
    assert_eq!(client.ask("REGISTER * * password").await.command, "FAIL");
}

#[tokio::test]
async fn account_nicknames_are_reserved() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let mut alice = Client::create_account(&server, "alice").await;
    alice.ask("NICK away").await;

    let mut bob = Client::register(&server, "bob").await;
    assert_eq!(bob.ask("NICK ALICE").await.command, "433");
    let mut guest = Client::connect(&server).await;
    guest.send("NICK alice\r\nUSER g 0 * :g").await;
    let refusal = guest.recv().await;
    assert_eq!(
        (refusal.command.as_str(), refusal.params[1].as_str()),
        ("433", "alice")
    );
    assert_eq!(guest.ask("NICK guest").await.command, "001");
    assert_eq!(alice.ask("NICK alice").await.command, "NICK");
}

// --- Several devices ----------------------------------------------------------

impl Client {
    /// Connects and logs in as a standard client does, sending `NICK` first.
    async fn device(server: &TestServer, account: &str, nick: &str) -> Self {
        let mut client = Self::connect(server).await;
        client.ask("CAP REQ :sasl").await;
        client.send(&format!("NICK {nick}\r\nUSER d 0 * :d")).await;
        assert_eq!(client.login(account, "password").await, "903");
        client.send("CAP END").await;
        client
    }
}

/// Everything a client has received, in short.
fn summary(messages: &[Message]) -> Vec<String> {
    let line = |m: &Message| format!("{} {}", m.command, m.params.join(" "));
    messages.iter().map(line).collect()
}

#[tokio::test]
async fn devices_of_an_account_are_one_user() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let mut laptop = Client::create_account(&server, "alice").await;
    laptop.send("JOIN #c\r\nTOPIC #c :hello").await;
    laptop.until("TOPIC").await;
    let mut bob = Client::join(&server, "bob", "#c").await;
    laptop.until("JOIN").await;

    // It gets the state of things, whatever nickname it asks for.
    let mut phone = Client::device(&server, "alice", "phone").await;
    assert_eq!(phone.recv().await.params[0], "alice");
    let join = phone.until("JOIN").await;
    assert_eq!((nick_of(&join), &*join.params[0]), ("alice", "#c"));
    assert_eq!(phone.recv().await.params, ["alice", "#c", "hello"]);
    assert_eq!(phone.until("353").await.params[3], "@alice bob");
    phone.until("376").await;
    assert!(bob.pending().await.is_empty(), "nothing has changed");

    // What one device does happens on all of them.
    bob.send("PRIVMSG #c :to all\r\nPRIVMSG alice :to you")
        .await;
    phone.send("JOIN #d\r\nNICK al").await;
    for device in [&mut laptop, &mut phone] {
        let mut seen = Vec::new();
        while seen.last().is_none_or(|m: &Message| m.command != "NICK") || seen.len() < 6 {
            seen.push(device.recv().await);
        }
        let mut seen = summary(&seen);
        seen.sort();
        assert_eq!(
            seen,
            [
                "353 alice = #d @alice",
                "366 alice #d End of /NAMES list",
                "JOIN #d",
                "NICK al",
                "PRIVMSG #c to all",
                "PRIVMSG alice to you",
            ]
        );
    }
    laptop.send("PART #d").await;
    assert_eq!(phone.recv().await.command, "PART");
    assert_eq!(laptop.recv().await.command, "PART");
    assert_eq!(bob.recv().await.command, "NICK");

    // Others notice only the last one leaving.
    laptop.send("QUIT").await;
    laptop.rest().await;
    assert!(bob.pending().await.is_empty());
    assert!(phone.pending().await.is_empty());
    phone.send("QUIT :bye").await;
    assert_eq!(bob.recv().await.params, ["Quit: bye"]);
    let mut guest = Client::register(&server, "al").await;
    assert_eq!(guest.ask("NICK alice").await.command, "433");
}

#[tokio::test]
async fn sent_messages_appear_on_the_other_devices() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let mut laptop = Client::create_account(&server, "alice").await;
    laptop.send("JOIN #c").await;
    laptop.until("366").await;
    let mut phone = Client::device(&server, "alice", "alice").await;
    phone.until("376").await;
    let mut bob = Client::join(&server, "bob", "#c").await;
    for device in [&mut laptop, &mut phone] {
        device.until("JOIN").await;
    }
    laptop
        .send("PRIVMSG #c :one\r\nPRIVMSG bob :two\r\nNOTICE alice :note to self")
        .await;
    let seen = phone.pending().await;
    assert!(seen.iter().all(|message| nick_of(message) == "alice"));
    let own = [
        "PRIVMSG #c one",
        "PRIVMSG bob two",
        "NOTICE alice note to self",
    ];
    assert_eq!(summary(&seen), own);
    assert_eq!(summary(&laptop.pending().await), own[2..], "no echo");
    assert_eq!(summary(&bob.pending().await), own[..2]);
}

#[tokio::test]
async fn users_are_away_when_all_their_devices_are() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let mut laptop = Client::create_account(&server, "alice").await;
    laptop.send("JOIN #c").await;
    laptop.until("366").await;
    let mut phone = Client::device(&server, "alice", "alice").await;
    phone.until("376").await;
    let mut bob = Client::join(&server, "bob", "#c").await;
    bob.ask("CAP REQ away-notify").await;
    for device in [&mut laptop, &mut phone] {
        device.until("JOIN").await;
    }

    let answer = laptop.ask("AWAY :lunch").await;
    assert_eq!(answer.command, "306");
    assert!(answer.params[1].contains("other devices"), "{answer:?}");
    assert!(bob.pending().await.is_empty(), "still at the phone");
    phone.ask("AWAY :in a tunnel").await;
    assert_eq!(bob.recv().await.params, ["in a tunnel"]);
    assert_eq!(bob.ask("PRIVMSG alice :hi").await.params[2], "in a tunnel");
    phone.until("PRIVMSG").await;
    assert_eq!(phone.ask("AWAY").await.command, "305");
    assert!(bob.recv().await.params.is_empty());
    // When the phone is gone, only the laptop counts. Another device is there.
    phone.send("QUIT").await;
    assert_eq!(bob.recv().await.params, ["lunch"]);
    let mut tablet = Client::device(&server, "alice", "alice").await;
    tablet.until("376").await;
    assert_eq!(bob.recv().await.command, "AWAY");
}

#[tokio::test]
async fn a_guest_who_logs_in_becomes_another_device() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let mut laptop = Client::create_account(&server, "alice").await;
    laptop.send("JOIN #a").await;
    laptop.until("366").await;
    let mut op = Client::join(&server, "op", "#open").await;
    op.send("JOIN #closed\r\nMODE #closed +b alice!*@*").await;
    op.until("MODE").await;
    let mut phone = Client::join(&server, "alice_", "#open").await;
    phone.send("JOIN #closed").await;
    phone.until("366").await;
    op.pending().await;

    assert_eq!(phone.login("alice", "password").await, "903");
    assert_eq!(
        summary(&phone.pending().await),
        [
            "PART #closed",
            "PART #open",
            "NICK alice",
            "JOIN #a",
            "353 alice = #a @alice",
            "366 alice #a End of /NAMES list",
            "474 alice #closed Cannot join channel (+b)",
            "JOIN #open",
            "353 alice = #open alice @op",
            "366 alice #open End of /NAMES list",
        ]
    );
    assert_eq!(
        summary(&op.pending().await),
        ["QUIT Logged in", "JOIN #open"]
    );
    assert_eq!(laptop.until("JOIN").await.params, ["#open"]);
}

#[tokio::test]
async fn an_account_has_a_limited_number_of_devices() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let mut devices = vec![Client::create_account(&server, "alice").await];
    for _ in 1..10 {
        let mut device = Client::device(&server, "alice", "alice").await;
        device.until("376").await;
        devices.push(device);
    }
    let mut guest = Client::register(&server, "guest").await;
    assert_eq!(guest.login("alice", "password").await, "903");
    assert_eq!(guest.rest().await, ["ERROR :Too many devices"]);
    let mut extra = Client::device(&server, "alice", "alice").await;
    assert_eq!(extra.rest().await, ["ERROR :Too many devices"]);
    devices.pop().unwrap().send("QUIT").await;
    devices[0].pending().await;
    sleep(Duration::from_millis(50)).await;
    let mut device = Client::device(&server, "alice", "alice").await;
    device.until("376").await;
}

#[tokio::test]
async fn a_reserved_nickname_does_not_use_up_the_server_password() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = Server::new(Config {
        password: Some("hunter2".into()),
        ..config()
    });
    server.use_database(&dir.path().join("irc.db")).unwrap();
    let server = launch(server, None).await;
    let mut alice = Client::connect(&server).await;
    alice
        .send("PASS hunter2\r\nNICK alice\r\nUSER a 0 * :a")
        .await;
    alice.until("376").await;
    assert_eq!(
        alice.ask("REGISTER * * password").await.params[0],
        "SUCCESS"
    );
    alice.send("QUIT").await;
    alice.rest().await;

    let mut guest = Client::connect(&server).await;
    guest
        .send("PASS hunter2\r\nNICK alice\r\nUSER g 0 * :g")
        .await;
    assert_eq!(guest.recv().await.command, "433");
    assert_eq!(guest.ask("NICK guest").await.command, "001");
}

#[tokio::test]
async fn changing_a_password_ends_other_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let mut alice = Client::create_account(&server, "alice").await;
    let mut other = Client::register(&server, "other").await;
    let fail = other.ask("PASSWD :new password").await;
    assert_eq!(fail.params[..2], ["PASSWD", "NOT_LOGGED_IN"]);
    assert_eq!(other.login("alice", "password").await, "903");

    assert_eq!(alice.ask("PASSWD").await.command, "461");
    // An open session is not enough.
    let fail = alice.ask("PASSWD :new password").await;
    assert_eq!(fail.params[..3], ["PASSWD", "WRONG_PASSWORD", "alice"]);
    let next = alice.ask("PASSWD password").await;
    assert_eq!(next.params[..2], ["CONTINUE", "alice"]);
    assert_eq!(alice.ask("PASSWD short").await.params[1], "WEAK_PASSWORD");
    let success = alice.ask("PASSWD :new password").await;
    assert_eq!(success.command, "PASSWD");
    assert_eq!(success.params[..2], ["SUCCESS", "alice"]);
    assert_eq!(other.recv().await.params, ["alice"], "now one user");
    assert_eq!(other.rest().await, ["ERROR :Password changed"]);
    assert!(alice.pending().await.is_empty(), "this session stays");

    let mut again = Client::register(&server, "again").await;
    assert_eq!(again.login("alice", "password").await, "904");
    assert_eq!(again.login("alice", "new password").await, "903");

    // The confirmation counted only once, and guessing ends the session.
    for _ in 0..2 {
        let fail = alice.ask("PASSWD :a guess").await;
        assert_eq!(fail.params[1], "WRONG_PASSWORD");
    }
    assert_eq!(alice.rest().await, ["ERROR :Too many failed logins"]);
}

// --- History ------------------------------------------------------------------

impl Client {
    /// Logs in during the handshake and joins `channel`.
    async fn return_to(server: &TestServer, nick: &str, channel: &str, caps: &str) -> Self {
        let mut client = Self::connect(server).await;
        client.ask(&format!("CAP REQ :sasl {caps}")).await;
        client.send(&format!("NICK {nick}\r\nUSER u 0 * :u")).await;
        assert_eq!(client.login(nick, "password").await, "903");
        client.send(&format!("CAP END\r\nJOIN {channel}")).await;
        client.until("366").await;
        client
    }
}

const TAGS: &str = "batch server-time message-tags";

fn texts(messages: &[Message]) -> Vec<&str> {
    let messages = messages.iter().filter(|m| m.command == "PRIVMSG");
    messages.map(|m| m.params[1].as_str()).collect()
}

#[tokio::test]
async fn missed_messages_are_replayed_once_even_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let mut bob = Client::join(&server, "bob", "#c").await;
    bob.send("PRIVMSG #c :before").await;
    let mut alice = Client::create_account(&server, "alice").await;
    alice.send("JOIN #c").await;
    alice.until("366").await;
    assert!(
        alice.pending().await.is_empty(),
        "nothing from before joining"
    );
    bob.send("PRIVMSG #c :live").await;
    alice.until("PRIVMSG").await;
    alice.confirm().await;
    alice.send("QUIT").await;
    bob.until("QUIT").await;
    bob.send("PRIVMSG #c :one\r\nPRIVMSG #c :two").await;
    bob.pending().await;
    server.shutdown.cancel();
    server.task.await.unwrap();

    let server = start_with_accounts(&dir).await;
    let mut alice = Client::return_to(&server, "alice", "#c", TAGS).await;
    let seen = alice.pending().await;
    assert_eq!(seen.len(), 4, "{seen:?}");
    assert_eq!(seen[0].params[1..], ["chathistory", "#c"]);
    assert_eq!(texts(&seen), ["one", "two"]);
    assert_eq!(nick_of(&seen[1]), "bob");
    let keys: Vec<&str> = seen[1].tags.iter().map(|t| t.key.as_str()).collect();
    assert_eq!(keys, ["batch", "msgid", "time"]);
    alice.send("QUIT").await;
    alice.rest().await;

    let mut alice = Client::return_to(&server, "alice", "#c", TAGS).await;
    assert!(alice.pending().await.is_empty(), "already delivered");
    // Guests get nothing, and neither does someone who left on purpose.
    alice.send("PART #c").await;
    alice.until("PART").await;
    let mut guest = Client::join(&server, "guest", "#c").await;
    assert!(guest.pending().await.is_empty());
    guest.send("PRIVMSG #c :behind your back").await;
    guest.pending().await;
    alice.send("JOIN #c").await;
    alice.until("366").await;
    assert!(alice.pending().await.is_empty());
}

const ASKS: &str = "batch server-time message-tags draft/chathistory";

#[tokio::test]
async fn clients_can_ask_for_earlier_messages() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let mut bob = Client::join(&server, "bob", "#C").await;
    let mut owner = Client::create_account(&server, "owner").await;
    owner.send("JOIN #c").await;
    owner.until("366").await;
    bob.send("PRIVMSG #c :before alice").await;
    bob.pending().await;
    let mut alice = Client::create_account(&server, "alice").await;
    alice.send("JOIN #c\r\nQUIT").await;
    alice.rest().await;
    for n in 1..=5 {
        bob.send(&format!("PRIVMSG #c :{n}")).await;
    }
    bob.pending().await;

    let mut alice = Client::return_to(&server, "alice", "#c", ASKS).await;
    assert!(alice.pending().await.is_empty(), "only on request");
    alice.send("CHATHISTORY LATEST #c * 2").await;
    let seen = alice.pending().await;
    assert_eq!(texts(&seen), ["4", "5"]);
    assert_eq!(seen[0].params[1..], ["chathistory", "#C"]);
    assert!(seen[0].tags.is_empty(), "there are more");
    let tag = |message: &Message, key: &str| {
        let tag = message.tags.iter().find(|tag| tag.key == key);
        tag.map(|tag| tag.value.clone())
    };
    let msgid = tag(&seen[1], "msgid").unwrap();
    let time = tag(&seen[2], "time").unwrap();

    alice
        .send(&format!("CHATHISTORY before #c msgid={msgid} 1000"))
        .await;
    let seen = alice.pending().await;
    assert_eq!(texts(&seen), ["1", "2", "3"], "nothing from before joining");
    assert_eq!(seen[0].tags[0].key, "draft/chathistory-end");
    alice
        .send(&format!("CHATHISTORY AFTER #c timestamp={time} 10"))
        .await;
    assert_eq!(alice.pending().await.len(), 2, "an empty batch");
    alice
        .send("CHATHISTORY TARGETS timestamp=2000-01-01T00:00:00.000Z timestamp=2100-01-01T00:00:00.000Z 9")
        .await;
    let seen = alice.pending().await;
    assert_eq!(seen[0].params[1], "draft/chathistory-targets");
    assert_eq!(seen[1].params, ["TARGETS", "#C", &time]);

    for (command, code) in [
        ("CHATHISTORY", "INVALID_PARAMS"),
        ("CHATHISTORY NEWEST #c * 5", "INVALID_PARAMS"),
        ("CHATHISTORY LATEST #c *", "INVALID_PARAMS"),
        ("CHATHISTORY LATEST #c * 5 6", "INVALID_PARAMS"),
        ("CHATHISTORY LATEST #c * 0", "INVALID_PARAMS"),
        ("CHATHISTORY BEFORE #c timestamp=noon 5", "INVALID_PARAMS"),
        ("CHATHISTORY BEFORE #c * 5", "INVALID_MSGREFTYPE"),
        ("CHATHISTORY LATEST bob * 5", "INVALID_TARGET"),
        ("CHATHISTORY LATEST #none * 5", "INVALID_TARGET"),
        ("CHATHISTORY LATEST #c * :5 ", "INVALID_PARAMS"),
    ] {
        let answer = alice.ask(command).await;
        assert_eq!(answer.command, "FAIL", "{command}");
        assert_eq!(answer.params[1], code, "{command}");
    }

    // Only members, and only with an account.
    alice.send("PART #c").await;
    alice.until("PART").await;
    let answer = alice.ask("CHATHISTORY LATEST #c * 5").await;
    assert_eq!(answer.params[1], "INVALID_TARGET");
    alice.send("JOIN #c").await;
    alice.until("366").await;
    alice.send("CHATHISTORY LATEST #c * 5").await;
    assert!(texts(&alice.pending().await).is_empty(), "a fresh start");
    bob.pending().await;
    assert_eq!(bob.ask("CHATHISTORY LATEST #c * 5").await.command, "421");
    assert_eq!(bob.ask(&format!("CAP REQ :{ASKS}")).await.params[1], "ACK");
    let answer = bob.ask("CHATHISTORY LATEST #c * 5").await;
    assert_eq!(answer.params[1], "INVALID_TARGET");
}

#[tokio::test]
async fn another_device_gets_what_the_first_has_received() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let mut laptop = Client::create_account(&server, "alice").await;
    laptop.send("JOIN #c").await;
    laptop.until("366").await;
    let mut bob = Client::join(&server, "bob", "#c").await;
    for n in 1..=60 {
        bob.send(&format!("PRIVMSG #c :{n}")).await;
    }
    bob.pending().await;
    laptop.pending().await;
    laptop.confirm().await;
    laptop.send("PRIVMSG #c :mine").await;
    laptop.pending().await;

    let mut phone = Client::device(&server, "alice", "alice").await;
    phone.until("366").await;
    let seen = phone.pending().await;
    let seen = texts(&seen);
    assert_eq!(seen.len(), 50);
    assert!(seen[0].ends_with(" 12") && seen[49].ends_with(" mine"));
}

#[tokio::test]
async fn messages_not_asked_for_still_count_as_missed() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let mut bob = Client::join(&server, "bob", "#c").await;
    let mut alice = Client::create_account(&server, "alice").await;
    alice.send("JOIN #c\r\nQUIT").await;
    alice.rest().await;
    for n in 1..=3 {
        bob.send(&format!("PRIVMSG #c :{n}")).await;
    }
    bob.pending().await;

    // She asks for the newest only, and confirms later messages.
    let mut alice = Client::return_to(&server, "alice", "#c", ASKS).await;
    alice.send("CHATHISTORY LATEST #c * 1").await;
    assert_eq!(texts(&alice.pending().await), ["3"]);
    bob.send("PRIVMSG #c :4").await;
    alice.until("PRIVMSG").await;
    alice.confirm().await;
    alice.send("QUIT").await;
    alice.rest().await;

    let mut alice = Client::return_to(&server, "alice", "#c", ASKS).await;
    alice.send("CHATHISTORY LATEST #c * 2").await;
    alice.send("CHATHISTORY LATEST #c * 50").await;
    let seen = alice.pending().await;
    assert_eq!(texts(&seen), ["3", "4", "1", "2", "3", "4"]);
    alice.send("QUIT").await;
    alice.rest().await;
    let mut alice = Client::return_to(&server, "alice", "#c", TAGS).await;
    assert!(alice.pending().await.is_empty(), "has everything now");
}

// --- Private history ----------------------------------------------------------

impl Client {
    /// Creates an account that keeps private messages.
    async fn keeper(server: &TestServer, nick: &str) -> Self {
        let mut client = Self::create_account(server, nick).await;
        assert_eq!(client.ask("HISTORY on").await.params[1], "ON");
        client
    }

    async fn quit(mut self) {
        self.send("QUIT").await;
        self.rest().await;
    }

    /// Logs in and returns what arrives after the message of the day.
    async fn back(server: &TestServer, nick: &str, caps: &str) -> (Self, Vec<Message>) {
        let mut client = Self::connect(server).await;
        client.ask(&format!("CAP REQ :sasl {caps}")).await;
        client.send(&format!("NICK {nick}\r\nUSER u 0 * :u")).await;
        assert_eq!(client.login(nick, "password").await, "903");
        client.send("CAP END").await;
        client.until("376").await;
        let seen = client.pending().await;
        (client, seen)
    }
}

fn stored_messages(dir: &tempfile::TempDir) -> i64 {
    let db = rusqlite::Connection::open(dir.path().join("irc.db")).unwrap();
    db.query_row("SELECT count(*) FROM messages", [], |row| row.get(0))
        .unwrap()
}

#[tokio::test]
async fn private_messages_wait_for_people_who_are_offline() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let mut alice = Client::keeper(&server, "alice").await;
    let bob = Client::keeper(&server, "Bob").await;
    bob.quit().await;
    let away = alice.ask("PRIVMSG bob :are you there?").await;
    assert_eq!((&*away.command, &*away.params[1]), ("301", "bob"));
    assert!(away.params[2].starts_with("Offline"), "{away:?}");
    alice.send("NOTICE bob :psst").await;
    assert!(alice.pending().await.is_empty(), "never an answer");
    server.shutdown.cancel();
    server.task.await.unwrap();

    let server = start_with_accounts(&dir).await;
    let (bob, seen) = Client::back(&server, "bob", TAGS).await;
    assert_eq!(seen[0].params[1..], ["chathistory", "alice"]);
    assert_eq!(
        summary(&seen[1..3]),
        ["PRIVMSG bob are you there?", "NOTICE bob psst"]
    );
    assert_eq!(nick_of(&seen[1]), "alice");
    bob.quit().await;
    let (mut bob, seen) = Client::back(&server, "bob", TAGS).await;
    assert!(seen.is_empty(), "only once");

    // The conversation goes on under another name, and reaches all devices.
    bob.ask("NICK robert").await;
    let (mut alice, seen) = Client::back(&server, "alice", TAGS).await;
    assert!(seen.is_empty(), "nobody has answered");
    alice.send("PRIVMSG bob :hi again").await;
    let hi = bob.recv().await;
    assert_eq!(hi.params, ["robert", "hi again"]);
    bob.send("PRIVMSG alice :hello").await;
    alice.until("PRIVMSG").await;
    let (_phone, seen) = Client::back(&server, "alice", TAGS).await;
    assert_eq!(seen[0].params[2], "robert");
    assert_eq!(
        summary(&seen[1..5]),
        [
            "PRIVMSG robert are you there?",
            "NOTICE robert psst",
            "PRIVMSG robert hi again",
            "PRIVMSG alice hello",
        ]
    );
    let from: Vec<&str> = seen[1..5].iter().map(nick_of).collect();
    assert_eq!(from, ["alice", "alice", "alice", "robert"]);
}

#[tokio::test]
async fn private_messages_are_kept_only_if_both_agree() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let mut alice = Client::create_account(&server, "alice").await;
    let mut bob = Client::create_account(&server, "bob").await;
    let mut guest = Client::register(&server, "guest").await;
    assert_eq!(alice.ask("HISTORY").await.params[1], "OFF", "the default");
    assert_eq!(guest.ask("HISTORY on").await.params[1], "NOT_LOGGED_IN");
    for (bad, about) in [
        ("soon", "number"),
        ("8d", "between"),
        ("1h later", "second"),
    ] {
        let fail = alice.ask(&format!("HISTORY {bad}")).await;
        assert_eq!(fail.params[..2], ["HISTORY", "INVALID_PARAMS"]);
        assert!(fail.params[3].contains(about), "{fail:?}");
    }

    bob.send("PRIVMSG alice :neither").await;
    bob.ask("HISTORY 2h").await;
    for (from, line) in [
        (&mut bob, "PRIVMSG alice :only bob"),
        (&mut alice, "PRIVMSG bob :only bob as well"),
        (&mut guest, "PRIVMSG bob :a guest"),
    ] {
        from.send(line).await;
        from.pending().await;
    }
    alice.pending().await;
    assert_eq!(
        alice.ask("HISTORY 1h seen").await.params[..4],
        ["HISTORY", "ON", "alice", "1h"]
    );
    bob.pending().await;
    bob.quit().await;
    // Nobody can tell whether bob exists, except those he may hear from.
    assert_eq!(guest.ask("PRIVMSG bob :x").await.command, "401");
    assert_eq!(alice.ask("PRIVMSG bob :kept").await.command, "301");
    let (mut bob, seen) = Client::back(&server, "bob", TAGS).await;
    assert_eq!(texts(&seen), ["kept"]);

    // The end of it for either is the end for both.
    alice.send("PRIVMSG bob :kept too").await;
    bob.until("PRIVMSG").await;
    assert_eq!(alice.ask("HISTORY off").await.params[1], "OFF");
    alice.send("PRIVMSG bob :not kept").await;
    bob.until("PRIVMSG").await;
    bob.quit().await;
    assert_eq!(alice.ask("PRIVMSG bob :lost").await.command, "401");
    server.shutdown.cancel();
    server.task.await.unwrap();
    assert_eq!(stored_messages(&dir), 0);
    let server = start_with_accounts(&dir).await;
    let (mut alice, _) = Client::back(&server, "alice", TAGS).await;
    assert_eq!(alice.ask("HISTORY").await.params[1], "OFF");
    let (mut bob, seen) = Client::back(&server, "bob", TAGS).await;
    assert!(seen.is_empty());
    assert_eq!(bob.ask("HISTORY").await.params[3], "2h");
}

#[tokio::test]
async fn replies_and_reactions_are_stored() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let mut alice = Client::keeper(&server, "alice").await;
    let mut bob = Client::keeper(&server, "bob").await;
    for client in [&mut alice, &mut bob] {
        client.send("JOIN #c").await;
        client.until("366").await;
    }
    alice.until("JOIN").await;
    bob.confirm().await;
    bob.quit().await;
    alice.pending().await;
    let long = "x".repeat(65);
    for target in ["#c", "bob"] {
        for line in [
            format!("@+reply=1;+other=x PRIVMSG {target} :an answer"),
            format!("@+reply=1;+draft/react=a\\sb TAGMSG {target}"),
            format!("@+draft/reply=1;+draft/unreact=👍 TAGMSG {target} :text"),
            // Nothing to keep.
            format!("@+typing=active TAGMSG {target}"),
            format!("@+draft/react=👍 TAGMSG {target}"),
            format!("@+draft/reply=1;+draft/react={long} TAGMSG {target}"),
        ] {
            alice.send(&line).await;
        }
        for message in alice.pending().await {
            assert_eq!(message.command, "301");
        }
    }
    server.shutdown.cancel();
    server.task.await.unwrap();

    let server = start_with_accounts(&dir).await;
    let caps = format!("{ASKS} draft/event-playback");
    let (mut bob, _) = Client::back(&server, "bob", &caps).await;
    let (mut old, _) = Client::back(&server, "bob", ASKS).await;
    for client in [&mut bob, &mut old] {
        client.send("JOIN #c").await;
    }
    bob.pending().await;
    old.pending().await;
    for target in ["#c", "alice"] {
        let line = format!("CHATHISTORY LATEST {target} * 50");
        bob.send(&line).await;
        let seen = bob.pending().await;
        let stored: Vec<_> = seen[1..seen.len() - 1]
            .iter()
            .map(|m| {
                let tags = m.tags.iter().filter(|tag| tag.key.starts_with('+'));
                let tags: Vec<_> = tags.map(|tag| (&*tag.key, &*tag.value)).collect();
                (&*m.command, m.params.len(), tags)
            })
            .collect();
        let reply = ("+reply", "1");
        let draft = ("+draft/reply", "1");
        assert_eq!(
            stored,
            [
                ("PRIVMSG", 2, vec![reply]),
                ("TAGMSG", 1, vec![reply, ("+draft/react", "a b")]),
                ("TAGMSG", 1, vec![draft, ("+draft/unreact", "👍")]),
            ]
        );
        old.send(&line).await;
        let seen = old.pending().await;
        assert_eq!(summary(&seen[1..seen.len() - 1]).len(), 1, "no reactions");
    }
}

/// The ID of the only message in an answer.
fn id_of(messages: &[Message]) -> String {
    let ids = messages.iter().flat_map(|m| &m.tags);
    let mut ids = ids.filter(|tag| tag.key == "msgid");
    let id = ids.next().expect("a message").value.clone();
    assert!(ids.next().is_none());
    id
}

#[tokio::test]
async fn deleting_messages() {
    let server = start(config()).await;
    let caps = "CAP REQ :echo-message message-tags draft/message-redaction";
    let mut op = Client::register(&server, "op").await;
    let mut alice = Client::register(&server, "alice").await;
    let mut bob = Client::register(&server, "bob").await;
    let mut old = Client::register(&server, "old").await;
    for client in [&mut op, &mut alice, &mut bob] {
        client.ask(caps).await;
    }
    assert_eq!(old.ask("REDACT #c 1").await.command, "421");
    for client in [&mut op, &mut alice, &mut bob, &mut old] {
        client.send("JOIN #c").await;
        client.until("366").await;
    }
    for client in [&mut op, &mut alice, &mut bob] {
        client.pending().await;
    }
    alice.send("PRIVMSG #c :oops").await;
    let id = id_of(&alice.pending().await);
    old.pending().await;
    bob.pending().await;
    op.pending().await;

    let fail = bob.ask(&format!("REDACT #c {id}")).await;
    assert_eq!(fail.params[..4], ["REDACT", "REDACT_FORBIDDEN", "#c", &id]);
    for (command, code) in [
        ("REDACT #c 1", "UNKNOWN_MSGID"),
        ("REDACT #c x", "UNKNOWN_MSGID"),
        ("REDACT #none 1", "INVALID_TARGET"),
        ("REDACT nobody 1", "INVALID_TARGET"),
    ] {
        assert_eq!(bob.ask(command).await.params[1], code);
    }
    // Not even its author finds it in the wrong place.
    let wrong = alice.ask(&format!("REDACT bob {id}")).await;
    assert_eq!(wrong.params[1], "UNKNOWN_MSGID");

    // Names do not matter.
    alice.send("NICK alicia").await;
    let long = "x".repeat(300);
    alice.send(&format!("REDACT #C {id} :{long}")).await;
    for client in [&mut alice, &mut bob, &mut op] {
        let seen = client.pending().await;
        let deleted = seen.last().unwrap();
        assert_eq!(deleted.command, "REDACT");
        assert_eq!(nick_of(deleted), "alicia");
        assert_eq!(deleted.params, ["#c", &id, &long[..200]]);
    }
    assert!(old.pending().await.iter().all(|m| m.command == "NICK"));
    let again = alice.ask(&format!("REDACT #c {id}")).await;
    assert_eq!(again.params[1], "UNKNOWN_MSGID");

    // Operators may delete what others wrote.
    bob.send("PRIVMSG #c :spam").await;
    let id = id_of(&bob.pending().await);
    op.pending().await;
    op.send(&format!("REDACT #c {id}")).await;
    let seen = bob.pending().await;
    assert_eq!((nick_of(&seen[0]), &*seen[0].command), ("op", "REDACT"));
    assert_eq!(seen[0].params, ["#c", &id]);

    // Nobody but the author may, in private.
    alice.pending().await;
    bob.send("PRIVMSG alicia :psst").await;
    let id = id_of(&bob.pending().await);
    alice.pending().await;
    let refused = alice.ask(&format!("REDACT bob {id}")).await;
    assert_eq!(refused.params[1], "UNKNOWN_MSGID");
    bob.send(&format!("REDACT alicia {id}")).await;
    let seen = alice.pending().await;
    assert_eq!(seen[0].params, ["alicia", &id]);
    assert_eq!(bob.pending().await.len(), 1);
}

#[tokio::test]
async fn deleted_messages_leave_the_history() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let caps = format!("{ASKS} draft/event-playback draft/message-redaction");
    let mut alice = Client::keeper(&server, "alice").await;
    let mut bob = Client::keeper(&server, "bob").await;
    let request = "CAP REQ :echo-message message-tags draft/message-redaction";
    alice.ask(request).await;
    for client in [&mut alice, &mut bob] {
        client.send("JOIN #c").await;
        client.until("366").await;
    }
    alice.until("JOIN").await;
    bob.confirm().await;
    bob.quit().await;
    alice.pending().await;
    let mut ids = Vec::new();
    for target in ["#c", "bob"] {
        for text in ["first", "second"] {
            alice.send(&format!("PRIVMSG {target} :{text}")).await;
            let seen = alice.pending().await;
            ids.push(id_of(&seen));
            let react = format!(
                "@+reply={};+draft/react=x TAGMSG {target}",
                ids[ids.len() - 1]
            );
            alice.send(&react).await;
            alice.pending().await;
        }
    }
    alice.send(&format!("REDACT #c {} :typo", ids[0])).await;
    alice.pending().await;
    server.shutdown.cancel();
    server.task.await.unwrap();

    // The author is still known, by account.
    let server = start_with_accounts(&dir).await;
    let (mut alice, _) = Client::back(&server, "alice", &caps).await;
    alice.send(&format!("REDACT bob {}", ids[2])).await;
    alice.pending().await;
    let (mut bob, _) = Client::back(&server, "bob", &caps).await;
    let (mut old, _) = Client::back(&server, "bob", ASKS).await;
    for client in [&mut bob, &mut old] {
        client.send("JOIN #c").await;
    }
    bob.pending().await;
    old.pending().await;
    for (target, deleted) in [("#c", 0), ("alice", 2)] {
        let line = format!("CHATHISTORY LATEST {target} * 50");
        bob.send(&line).await;
        let seen = bob.pending().await;
        let seen = &seen[1..seen.len() - 1];
        let commands: Vec<&str> = seen.iter().map(|m| &*m.command).collect();
        assert_eq!(commands, ["PRIVMSG", "TAGMSG", "REDACT"]);
        assert_eq!(texts(seen), ["second"]);
        assert_eq!(seen[2].params[1], ids[deleted]);
        assert_eq!(seen[2].params.get(2).is_some(), deleted == 0);
        old.send(&line).await;
        assert_eq!(texts(&old.pending().await), ["second"]);
    }
}

fn tag<'a>(message: &'a Message, key: &str) -> Option<&'a str> {
    let tag = message.tags.iter().find(|tag| tag.key == key);
    tag.map(|tag| tag.value.as_str())
}

#[tokio::test]
async fn editing_messages() {
    let server = start(config()).await;
    let caps = "echo-message message-tags draft/message-redaction";
    let mut alice = Client::register(&server, "alice").await;
    let mut bob = Client::register(&server, "bob").await;
    let mut old = Client::register(&server, "old").await;
    alice.ask(&format!("CAP REQ :{caps} relayirc/edit")).await;
    bob.ask(&format!("CAP REQ :{caps} relayirc/edit")).await;
    old.ask(&format!("CAP REQ :{caps}")).await;
    for client in [&mut alice, &mut bob, &mut old] {
        client.send("JOIN #c").await;
        client.until("366").await;
    }
    alice.pending().await;
    alice.send("PRIVMSG #c :helo").await;
    let id = id_of(&alice.pending().await);
    bob.pending().await;

    // Only its author, only in its place, and only with text.
    let edit = format!("@+draft/edit={id}");
    let refused = bob.ask(&format!("{edit} PRIVMSG #c :x")).await;
    assert_eq!(
        refused.params[..4],
        ["PRIVMSG", "EDIT_FORBIDDEN", "#c", &id]
    );
    let refused = alice.ask(&format!("{edit} PRIVMSG bob :x")).await;
    assert_eq!(
        refused.params[..4],
        ["PRIVMSG", "UNKNOWN_MSGID", "bob", &id]
    );
    let refused = alice.ask("@+draft/edit=a\\sb PRIVMSG #c :x").await;
    assert_eq!(refused.params[1..4], ["UNKNOWN_MSGID", "#c", "*"]);
    assert_eq!(
        alice.ask(&format!("{edit} PRIVMSG #c")).await.command,
        "412"
    );
    alice.send(&format!("{edit} NOTICE #c :x")).await;
    old.pending().await;
    for client in [&mut alice, &mut bob] {
        let seen = client.pending().await;
        assert_eq!(tag(&seen[0], "+draft/edit"), None);
    }

    alice.send(&format!("{edit} PRIVMSG #c :hello")).await;
    let seen = bob.pending().await;
    assert_eq!(seen[0].params, ["#c", "hello"]);
    assert_eq!(tag(&seen[0], "+draft/edit"), Some(&*id));
    let first = id_of(&alice.pending().await);
    // The new text has an ID as well, and means the same message.
    let again = format!("@+draft/edit={first} PRIVMSG #c :hello!");
    alice.send(&again).await;
    let seen = bob.pending().await;
    assert_eq!(tag(&seen[0], "+draft/edit"), Some(&*id));
    let second = id_of(&alice.pending().await);
    assert_eq!(texts(&old.pending().await), ["hello", "hello!"]);

    alice.send(&format!("REDACT #c {second}")).await;
    let ids =
        |seen: &[Message]| -> Vec<String> { seen.iter().map(|m| m.params[1].clone()).collect() };
    assert_eq!(ids(&bob.pending().await), [&*id]);
    assert_eq!(ids(&old.pending().await), [&*id, &*first, &*second]);
    alice.pending().await;
    let gone = alice.ask(&again).await;
    assert_eq!(gone.params[1], "UNKNOWN_MSGID");
}

#[tokio::test]
async fn edited_messages_in_the_history() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let caps = format!("{ASKS} relayirc/edit");
    let mut alice = Client::keeper(&server, "alice").await;
    let mut bob = Client::keeper(&server, "bob").await;
    alice.ask("CAP REQ :echo-message message-tags").await;
    for client in [&mut alice, &mut bob] {
        client.send("JOIN #c").await;
        client.until("366").await;
    }
    alice.until("JOIN").await;
    let mut ids = Vec::new();
    for target in ["#c", "bob"] {
        alice.send(&format!("PRIVMSG {target} :helo")).await;
        ids.push(id_of(&alice.pending().await));
    }
    bob.confirm().await;
    bob.quit().await;
    alice.pending().await;
    let edit = |index: usize, text: &str| {
        let target = ["#c", "bob"][index];
        format!("@+draft/edit={} PRIVMSG {target} :{text}", ids[index])
    };
    for index in [0, 1] {
        alice.send(&edit(index, "hallo")).await;
    }
    alice.pending().await;
    server.shutdown.cancel();
    server.task.await.unwrap();

    let server = start_with_accounts(&dir).await;
    let (mut alice, _) = Client::back(&server, "alice", "echo-message message-tags").await;
    let mut changes = Vec::new();
    alice.send("JOIN #c").await;
    alice.pending().await;
    for index in [0, 1] {
        alice.send(&edit(index, "hello")).await;
        let seen = alice.pending().await;
        let seen: Vec<Message> = seen
            .into_iter()
            .filter(|m| m.command == "PRIVMSG")
            .collect();
        changes.push(id_of(&seen));
    }
    // Someone who only has the old text gets the new one, once.
    let (mut plain, seen) = Client::back(&server, "bob", TAGS).await;
    assert_eq!(texts(&seen), ["hello"]);
    plain.send("JOIN #c").await;
    assert_eq!(texts(&plain.pending().await), ["hello"]);
    let (mut bob, _) = Client::back(&server, "bob", &caps).await;
    let (mut old, _) = Client::back(&server, "bob", ASKS).await;
    for client in [&mut bob, &mut old] {
        client.send("JOIN #c").await;
        client.pending().await;
    }
    for (index, target) in ["#c", "alice"].into_iter().enumerate() {
        let line = format!("CHATHISTORY LATEST {target} * 50");
        bob.send(&line).await;
        let seen = bob.pending().await;
        assert_eq!(texts(&seen), ["hello", "hello"]);
        let (message, change) = (&seen[1], &seen[2]);
        assert_eq!(tag(message, "msgid"), Some(&*ids[index]));
        assert_eq!(tag(message, "relayirc/edited"), Some(&*changes[index]));
        assert_eq!(tag(change, "msgid"), Some(&*changes[index]));
        assert_eq!(tag(change, "+draft/edit"), Some(&*ids[index]));
        old.send(&line).await;
        assert_eq!(texts(&old.pending().await), ["hello"]);
    }
}

/// Lines as they come, with the text and the tags that matter for batches.
fn outline(messages: &[Message]) -> Vec<String> {
    let line = |message: &Message| {
        let mut line = message.params.join(" ");
        for key in ["batch", "draft/multiline-concat", "+reply", "label"] {
            if let Some(value) = tag(message, key) {
                line += &format!(" {key}={value}");
            }
        }
        let id = if tag(message, "msgid").is_some() {
            "ID "
        } else {
            ""
        };
        format!("{id}{} {line}", message.command)
    };
    messages.iter().map(line).collect()
}

const MULTILINE: &str = "CAP REQ :batch message-tags echo-message draft/multiline";

#[tokio::test]
async fn messages_of_several_lines() {
    let server = start(config()).await;
    let mut alice = Client::register(&server, "alice").await;
    let mut bob = Client::register(&server, "bob").await;
    let mut old = Client::register(&server, "old").await;
    let offer = alice.ask("CAP LS 302").await;
    assert!(offer.params[2].contains("draft/multiline=max-bytes=4096,max-lines=24"));
    let offer = alice.ask("CAP LS").await;
    assert!(offer.params[2].ends_with(" draft/multiline"));
    assert_eq!(
        alice.ask("BATCH +a draft/multiline #c").await.command,
        "421"
    );
    alice.ask(&format!("{MULTILINE} labeled-response")).await;
    bob.ask(MULTILINE).await;
    old.ask("CAP REQ :message-tags").await;
    for client in [&mut alice, &mut bob, &mut old] {
        client.send("JOIN #c").await;
        client.until("366").await;
    }
    alice.pending().await;
    bob.pending().await;

    for line in [
        "@label=x;+reply=1 BATCH +a draft/multiline #c",
        "@batch=a PRIVMSG #c :one",
        "@batch=a PRIVMSG #c :",
        "@batch=a PRIVMSG #C :tw",
        "@batch=a;draft/multiline-concat PRIVMSG #c :o ",
        "BATCH -a",
    ] {
        alice.send(line).await;
    }
    let seen = alice.pending().await;
    let name = format!("lines{}", id_of(&seen));
    assert_eq!(
        outline(&seen),
        [
            format!("ID BATCH +{name} draft/multiline #c +reply=1 label=x"),
            format!("PRIVMSG #c one batch={name}"),
            format!("PRIVMSG #c  batch={name}"),
            format!("PRIVMSG #c two  batch={name}"),
            format!("BATCH -{name}"),
        ]
    );
    assert_eq!(bob.pending().await.len(), 5);
    let expected = ["ID PRIVMSG #c one +reply=1", "PRIVMSG #c two "];
    assert_eq!(outline(&old.pending().await), expected);

    // Nothing is cut off, however long the sender's name is.
    let words = "wörd ".repeat(78);
    for (index, text) in [&words, &words].iter().enumerate() {
        let tags = ["@batch=b", "@batch=b;draft/multiline-concat"][index];
        if index == 0 {
            alice.send("BATCH +b draft/multiline bob").await;
        }
        alice.send(&format!("{tags} PRIVMSG bob :{text}")).await;
    }
    alice.send("BATCH -b").await;
    alice.pending().await;
    let seen = bob.pending().await;
    let lines: Vec<&Message> = seen.iter().filter(|m| m.command == "PRIVMSG").collect();
    let text: String = lines.iter().map(|m| m.params[1].as_str()).collect();
    assert_eq!(text, words.repeat(2));
    let continued = |m: &&Message| tag(m, "draft/multiline-concat").is_some();
    assert_eq!(
        lines.iter().filter(|m| continued(m)).count(),
        lines.len() - 1
    );

    // It is one message, so it can be edited, and deleted, as a whole.
    for client in [&mut alice, &mut bob] {
        client
            .ask("CAP REQ :relayirc/edit draft/message-redaction")
            .await;
    }
    alice.send("PRIVMSG #c :short").await;
    let id = id_of(&alice.pending().await);
    bob.pending().await;
    let edit = format!("@+draft/edit={id} BATCH +a draft/multiline #c");
    for line in [
        &edit,
        "@batch=a PRIVMSG #c :1",
        "@batch=a PRIVMSG #c :2",
        "BATCH -a",
    ] {
        alice.send(line).await;
    }
    alice.pending().await;
    let seen = bob.pending().await;
    assert_eq!(tag(&seen[0], "+draft/edit"), Some(&*id));
    assert_eq!(seen.len(), 4);
}

#[tokio::test]
async fn mistakes_in_messages_of_several_lines() {
    let server = start(config()).await;
    let mut alice = Client::register(&server, "alice").await;
    alice.ask(MULTILINE).await;
    alice.send("JOIN #c").await;
    alice.pending().await;
    let long = format!("@batch=a PRIVMSG #c :{}", "x".repeat(450));
    let start = "BATCH +a draft/multiline #c";
    let line = "@batch=a PRIVMSG #c :x";
    let more = "@batch=a;draft/multiline-concat PRIVMSG #c :x";
    for (lines, code) in [
        (vec!["BATCH a draft/multiline #c"], "MULTILINE_INVALID"),
        (vec!["BATCH +a chathistory #c"], "MULTILINE_INVALID"),
        (vec!["BATCH -a"], "MULTILINE_INVALID"),
        (vec![line], "MULTILINE_INVALID"),
        (
            vec!["BATCH +a draft/multiline #c,#d", line, "BATCH -a"],
            "MULTILINE_INVALID",
        ),
        (vec![start, "BATCH -a"], "MULTILINE_INVALID"),
        (
            vec![start, "@batch=a PRIVMSG #c : ", "BATCH -a"],
            "MULTILINE_INVALID",
        ),
        (vec![start, more, "BATCH -a"], "MULTILINE_INVALID"),
        (
            vec![start, line, "@batch=a NOTICE #c :x", "BATCH -a"],
            "MULTILINE_INVALID",
        ),
        (
            vec![start, "@batch=a TAGMSG #c", "BATCH -a"],
            "MULTILINE_INVALID",
        ),
        (
            vec![start, "@batch=a PRIVMSG #c :\u{1}x", "BATCH -a"],
            "MULTILINE_INVALID",
        ),
        (
            vec![start, "@batch=a PRIVMSG #d :x", line, "BATCH -a"],
            "MULTILINE_INVALID_TARGET",
        ),
        (
            [&[start][..], &[line; 26], &["BATCH -a"]].concat(),
            "MULTILINE_MAX_LINES",
        ),
        (
            [&[start][..], &[&*long; 11], &["BATCH -a"]].concat(),
            "MULTILINE_MAX_BYTES",
        ),
    ] {
        for line in &lines {
            alice.send(line).await;
        }
        let seen = alice.pending().await;
        assert_eq!(seen.len(), 1, "{lines:?}: {seen:?}");
        assert_eq!(seen[0].params[..2], ["BATCH", code], "{lines:?}");
    }
    alice.send(start).await;
    let seen = alice.ask("BATCH +b draft/multiline #c").await;
    assert_eq!(seen.params[1], "MULTILINE_INVALID");
    alice.send(line).await;
    alice.send("BATCH -a").await;
    assert_eq!(outline(&alice.pending().await), ["ID PRIVMSG #c x"]);
}

#[tokio::test]
async fn messages_of_several_lines_in_the_history() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let mut alice = Client::keeper(&server, "alice").await;
    alice.ask(MULTILINE).await;
    alice.send("JOIN #c").await;
    alice.until("366").await;
    for line in [
        "BATCH +a draft/multiline #c",
        "@batch=a PRIVMSG #c :one",
        "@batch=a PRIVMSG #c :two",
        "BATCH -a",
    ] {
        alice.send(line).await;
    }
    alice.pending().await;
    server.shutdown.cancel();
    server.task.await.unwrap();

    let server = start_with_accounts(&dir).await;
    let caps = "batch message-tags draft/multiline server-time soju.im/search draft/chathistory";
    let (mut alice, _) = Client::back(&server, "alice", caps).await;
    alice.send("JOIN #c").await;
    alice.pending().await;
    for request in ["CHATHISTORY LATEST #c * 5", "SEARCH text=two"] {
        alice.send(request).await;
        let seen = alice.pending().await;
        let outer = &seen[0].params[0][1..];
        let inner = &seen[1].params[0][1..];
        assert_eq!(
            outline(&seen[1..5]),
            [
                format!("ID BATCH +{inner} draft/multiline #c batch={outer}"),
                format!("PRIVMSG #c one batch={inner}"),
                format!("PRIVMSG #c two batch={inner}"),
                format!("BATCH -{inner} batch={outer}"),
            ]
        );
    }
    let (mut plain, _) = Client::back(&server, "alice", "message-tags").await;
    let seen = plain.ask("CAP REQ :soju.im/search").await;
    assert_eq!(seen.params[1], "ACK");
    sleep(Duration::from_millis(1100)).await;
    plain.send("SEARCH text=two").await;
    let seen = plain.pending().await;
    assert_eq!(seen.len(), 2);
    assert!(seen[0].params[1].ends_with("UTC] one") && seen[1].params[1].ends_with("UTC] two"));
}

#[tokio::test]
async fn searching_messages() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let mut alice = Client::keeper(&server, "alice").await;
    let mut bob = Client::keeper(&server, "bob").await;
    let mut eve = Client::keeper(&server, "eve").await;
    assert_eq!(alice.ask("SEARCH text=x").await.command, "421");
    for client in [&mut alice, &mut bob, &mut eve] {
        let caps = "CAP REQ :batch message-tags server-time soju.im/search relayirc/edit";
        client.ask(caps).await;
    }
    bob.send("JOIN #c").await;
    bob.until("366").await;
    bob.send("PRIVMSG #c :lunch before alice came").await;
    bob.pending().await;
    alice
        .send("JOIN #c\r\nJOIN #secret\r\nMODE #secret +s")
        .await;
    for line in [
        "PRIVMSG #c :When is Lunch, at ten?",
        "PRIVMSG #c :\u{1}ACTION eats ÄPFEL for lunch\u{1}",
        "NOTICE #c :no match",
        "PRIVMSG #secret :secret lunch",
        "PRIVMSG bob :private lunch",
    ] {
        alice.send(line).await;
        alice.pending().await;
    }
    bob.send("PRIVMSG #c :lunch at noon").await;
    bob.pending().await;
    let seen = alice.pending().await;
    let id = id_of(&seen);
    let edit = format!("@+reply={id};+draft/react=lunch TAGMSG #c");
    bob.send(&edit).await;
    bob.send(&format!("@+draft/edit={id} PRIVMSG #c :lunch at one"))
        .await;
    bob.pending().await;
    alice.pending().await;

    let pause = || tokio::time::sleep(Duration::from_millis(1010));
    let cases = [
        (
            "text=LUNCH",
            vec!["When", "\u{1}ACTION", "secret", "private", "lunch at one"],
        ),
        ("text=lunch\\sat;from=bob;in=#C", vec!["lunch at one"]),
        ("text=äpfel", vec!["\u{1}ACTION"]),
        ("text=action", vec![]),
        ("text=lunch;limit=2", vec!["private", "lunch at one"]),
        (
            "text=lunch;limit=1;after=2020-01-01T00:00:00.000Z",
            vec!["When"],
        ),
        ("before=2020-01-01T00:00:00.000Z", vec![]),
        ("from=BOB", vec!["lunch at one"]),
        ("in=bob", vec!["private"]),
    ];
    for (query, expected) in cases {
        pause().await;
        alice.send(&format!("SEARCH {query}")).await;
        let seen = alice.pending().await;
        assert_eq!(seen[0].params[1], "soju.im/search", "{query}");
        let found = texts(&seen[1..seen.len() - 1]);
        assert_eq!(found.len(), expected.len(), "{query}: {found:?}");
        for (text, start) in found.iter().zip(expected) {
            assert!(text.starts_with(start), "{query}: {text}");
        }
    }
    assert_eq!(alice.ask("SEARCH text=x").await.params[1], "INTERNAL_ERROR");

    // Nothing of what others can read, nor that it is there.
    eve.send("SEARCH text=lunch").await;
    assert_eq!(eve.pending().await.len(), 2);
    for bad in ["in=#secret", "in=#none", "limit=0", "after=x", "color=red"] {
        pause().await;
        let fail = eve.ask(&format!("SEARCH {bad}")).await;
        assert_eq!(fail.params[..2], ["SEARCH", "INVALID_PARAMS"], "{bad}");
    }
    pause().await;
    // Under a new name, with the old one, and without escapes.
    bob.send("NICK robert").await;
    bob.pending().await;
    alice.pending().await;
    alice.send("SEARCH :from=robert;text=lunch at").await;
    let seen = alice.pending().await;
    assert_eq!(texts(&seen), ["lunch at one"]);
    assert!(tag(&seen[1], "msgid").is_some() && tag(&seen[1], "time").is_some());
}

#[tokio::test]
async fn clients_can_ask_for_private_conversations() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let mut alice = Client::keeper(&server, "alice").await;
    let mut bob = Client::keeper(&server, "bob").await;
    let eve = Client::keeper(&server, "eve").await;
    alice.send("PRIVMSG bob :one\r\nPRIVMSG bob :two").await;
    for _ in 0..2 {
        bob.until("PRIVMSG").await;
    }
    bob.confirm().await;
    bob.quit().await;
    eve.quit().await;
    alice.ask("PRIVMSG bob :three").await;

    let (mut bob, seen) = Client::back(&server, "bob", ASKS).await;
    assert!(seen.is_empty(), "only on request");
    let all = "timestamp=2000-01-01T00:00:00.000Z timestamp=2100-01-01T00:00:00.000Z";
    bob.send(&format!("CHATHISTORY TARGETS {all} 9")).await;
    let seen = bob.pending().await;
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[1].params[..2], ["TARGETS", "alice"]);
    for attempt in 0..2 {
        bob.send("CHATHISTORY LATEST ALICE * 50").await;
        let seen = bob.pending().await;
        assert_eq!(texts(&seen), ["one", "two", "three"]);
        let missed: Vec<bool> = seen[1..4]
            .iter()
            .map(|m| m.tags.iter().any(|tag| tag.key == "relayirc/missed"))
            .collect();
        assert_eq!(missed, [false, false, attempt == 0]);
    }

    let (mut eve, _) = Client::back(&server, "eve", ASKS).await;
    eve.send(&format!("CHATHISTORY TARGETS {all} 9")).await;
    assert_eq!(eve.pending().await.len(), 2, "nothing to see");
    for target in ["alice", "bob", "eve", "nobody", ":alice bob"] {
        let line = format!("CHATHISTORY LATEST {target} * 50");
        assert_eq!(eve.ask(&line).await.command, "FAIL", "{target}");
        eve.pending().await;
    }
    let line = "CHATHISTORY LATEST #x:alice * 50";
    assert_eq!(eve.ask(line).await.params[1], "INVALID_TARGET");
}

#[tokio::test]
async fn unconfirmed_messages_are_replayed_after_a_dead_connection() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let mut alice = Client::create_account(&server, "alice").await;
    alice.send("JOIN #c").await;
    alice.until("366").await;
    let mut bob = Client::join(&server, "bob", "#c").await;
    bob.send("PRIVMSG #c :confirmed").await;
    alice.until("PRIVMSG").await;
    alice.confirm().await;
    // Being alive is not proof of having received everything.
    alice.receipts = false;
    bob.send("PRIVMSG #c :maybe lost").await;
    bob.pending().await;
    alice.pending().await;
    alice
        .send("PONG :test.server\r\nPONG :9223372036854775807")
        .await;
    alice.pending().await;
    drop(alice);
    bob.until("QUIT").await;
    // Also when the replay itself is cut off.
    for _ in 0..2 {
        let mut alice = Client::return_to(&server, "alice", "#c", TAGS).await;
        alice.receipts = false;
        assert_eq!(alice.until("PRIVMSG").await.params[1], "maybe lost");
        alice.pending().await;
        drop(alice);
        bob.until("QUIT").await;
    }
}

#[tokio::test]
async fn clients_without_tags_see_the_time_in_the_text() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let mut alice = Client::create_account(&server, "alice").await;
    alice.send("JOIN #c").await;
    alice.until("366").await;
    let mut bob = Client::join(&server, "bob", "#c").await;
    alice.send("QUIT").await;
    bob.until("QUIT").await;
    bob.send("PRIVMSG #c :hi\r\nPRIVMSG #c :\u{1}ACTION waves\u{1}")
        .await;
    bob.pending().await;
    let mut alice = Client::return_to(&server, "alice", "#c", "").await;
    let seen = alice.pending().await;
    assert_eq!(seen.len(), 2);
    assert!(seen[0].params[1].ends_with(" UTC] hi"), "{seen:?}");
    assert!(seen[1].params[1].starts_with("\u{1}ACTION ["), "{seen:?}");
}

#[tokio::test]
async fn operators_control_how_long_messages_are_kept() {
    let plain = start(config()).await;
    let mut op = Client::join(&plain, "op", "#c").await;
    assert_eq!(op.ask("MODE #c +H 1h").await.command, "472");

    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let mut op = Client::join(&server, "op", "#c").await;
    assert_eq!(op.ask("MODE #c").await.params[1..], ["#c", "+ntH", "1d"]);
    op.recv().await;
    for bad in ["8d", "0m", "soon"] {
        assert_eq!(op.ask(&format!("MODE #c +H {bad}")).await.command, "696");
    }
    assert_eq!(op.ask("MODE #c +H").await.command, "461");
    assert_eq!(op.ask("MODE #c +DH 120m").await.params, ["#c", "+DH", "2h"]);
    assert_eq!(op.ask("MODE #c").await.params[2..], ["+DntH", "2h"]);
    op.recv().await;
    let mut bob = Client::join(&server, "bob", "#c").await;
    op.until("JOIN").await;
    assert_eq!(bob.ask("MODE #c -H").await.command, "482");

    let mut alice = Client::create_account(&server, "alice").await;
    alice.send("JOIN #c\r\nQUIT").await;
    op.until("QUIT").await;
    op.send("PRIVMSG #c :kept\r\nMODE #c -H\r\nPRIVMSG #c :not kept")
        .await;
    op.pending().await;
    let mut alice = Client::return_to(&server, "alice", "#c", TAGS).await;
    assert_eq!(texts(&alice.pending().await), ["kept"]);
}

#[tokio::test]
async fn disappearing_messages_are_deleted_once_everyone_has_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("irc.db");
    let mut server = Server::new(Config {
        history_until_seen: true,
        // Also sets how often history is swept.
        registration_timeout: Duration::from_millis(400),
        ..config()
    });
    server.use_database(&path).unwrap();
    let server = launch(server, None).await;
    let stored = || -> i64 {
        let db = rusqlite::Connection::open(&path).unwrap();
        db.query_row("SELECT count(*) FROM messages", [], |row| row.get(0))
            .unwrap()
    };
    let mut alice = Client::create_account(&server, "alice").await;
    let mut bob = Client::create_account(&server, "bob").await;
    for client in [&mut alice, &mut bob] {
        client.send("JOIN #c").await;
        client.until("366").await;
    }
    alice.send("QUIT").await;
    bob.until("QUIT").await;
    bob.send("PRIVMSG #c :secret").await;
    bob.pending().await;
    sleep(Duration::from_millis(500)).await;
    assert_eq!(stored(), 1, "alice does not have it yet");

    let mut alice = Client::return_to(&server, "alice", "#c", TAGS).await;
    assert_eq!(texts(&alice.pending().await), ["secret"]);
    let deadline = Instant::now() + PATIENCE;
    while stored() > 0 {
        assert!(Instant::now() < deadline, "never deleted");
        alice.pending().await;
        bob.pending().await;
        sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn history_settings_outlive_the_channel_and_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let mut op = Client::join(&server, "op", "#Quiet").await;
    op.ask("MODE #quiet -H+D").await;
    op.send("PART #quiet\r\nJOIN #quiet").await;
    op.until("366").await;
    assert_eq!(op.ask("MODE #quiet").await.params[2..], ["+Dnt"]);
    server.shutdown.cancel();
    server.task.await.unwrap();

    let server = start_with_accounts(&dir).await;
    let mut op = Client::join(&server, "op", "#quiet").await;
    assert_eq!(op.ask("MODE #quiet").await.params[2..], ["+Dnt"]);
    op.recv().await;
    op.send("JOIN #other").await;
    op.until("366").await;
    assert_eq!(op.ask("MODE #other").await.params[2..], ["+ntH", "1d"]);
}

#[tokio::test]
async fn stored_messages_need_their_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("irc.db");
    let server = start_with_accounts(&dir).await;
    let mut alice = Client::create_account(&server, "alice").await;
    alice.send("JOIN #c\r\nPRIVMSG #c :hi").await;
    alice.until("366").await;
    alice.pending().await;
    server.shutdown.cancel();
    server.task.await.unwrap();

    let key = dir.path().join("irc.db.key");
    let moved = dir.path().join("elsewhere");
    std::fs::rename(&key, &moved).unwrap();
    let open = |config: Config| Server::new(config).use_database(&path);
    let error = open(config()).unwrap_err().to_string();
    assert!(error.contains("restore"), "{error}");
    assert!(!key.exists(), "a new key would only hide the problem");
    let with_key = || Config {
        history_key: Some(moved.clone()),
        ..config()
    };
    open(with_key()).unwrap();
    let off = Config {
        history: None,
        ..config()
    };
    open(off).unwrap();
    open(config()).expect("nothing is left that needs the old key");
}

// --- Server operators ---------------------------------------------------------

/// Starts a server on which the account `root` exists and is an operator.
async fn start_with_operator(dir: &tempfile::TempDir) -> TestServer {
    let server = start_with_accounts(dir).await;
    Client::create_account(&server, "root").await;
    server.shutdown.cancel();
    server.task.await.unwrap();
    restart_with_operator(dir).await
}

async fn restart_with_operator(dir: &tempfile::TempDir) -> TestServer {
    let mut server = Server::new(Config {
        operators: vec!["Root".into()],
        ..config()
    });
    server.use_database(&dir.path().join("irc.db")).unwrap();
    launch(server, None).await
}

/// Logs in during the handshake.
async fn log_in(server: &TestServer, account: &str) -> Client {
    let mut client = Client::connect(server).await;
    client.ask("CAP REQ sasl").await;
    client
        .send(&format!("NICK {account}\r\nUSER u 0 * :u"))
        .await;
    assert_eq!(client.login(account, "password").await, "903");
    client.send("CAP END").await;
    client.until("376").await;
    client
}

#[tokio::test]
async fn operators_are_existing_accounts_that_log_in() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = Server::new(Config {
        operators: vec!["root".into()],
        ..config()
    });
    let error = server
        .use_database(&dir.path().join("irc.db"))
        .unwrap_err()
        .to_string();
    assert!(error.contains("register"), "{error}");

    let server = start_with_operator(&dir).await;
    let mut root = log_in(&server, "root").await;
    assert_eq!(root.recv().await.params, ["root", "+o"]);
    assert_eq!(root.recv().await.command, "381");
    assert_eq!(root.ask("MODE root").await.params[1], "+o");
    let mut user = Client::register(&server, "user").await;
    assert_eq!(user.ask("OPER root password").await.command, "491");
    user.send("MODE user +o").await;
    assert!(user.pending().await.is_empty(), "cannot be taken");
    assert_eq!(user.ask("KILL root :no").await.command, "481");
    user.send("WHOIS root").await;
    user.until("313").await;
    user.until("318").await;

    assert_eq!(root.ask("MODE root -o").await.params[1], "-o");
    assert_eq!(root.ask("KILL user").await.command, "481");
    assert_eq!(root.ask("OPER root x").await.params[1], "+o");
}

#[tokio::test]
async fn operators_can_kill_and_step_into_channels() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_operator(&dir).await;
    let mut root = log_in(&server, "root").await;
    root.until("381").await;
    let mut op = Client::join(&server, "op", "#c").await;
    let mut bad = Client::join(&server, "bad", "#c").await;
    op.until("JOIN").await;

    // Not a member of the channel, but sees the effect.
    for command in ["MODE #c +m", "TOPIC #c :calm down", "KICK #c bad :out"] {
        let name = command.split(' ').next().unwrap();
        assert_eq!(root.ask(command).await.command, name);
        assert_eq!(nick_of(&op.until(name).await), "root");
    }
    bad.until("KICK").await;
    assert_eq!(root.ask("PART #c").await.command, "442");

    assert_eq!(root.ask("KILL nobody").await.command, "401");
    root.send("KILL bad :spam").await;
    let lines = bad.rest().await;
    assert_eq!(lines.last().unwrap(), "ERROR :Killed by root: spam");
}

/// Connects from another loopback address, to look like another machine.
async fn connect_from(server: &TestServer, address: &str) -> Client {
    let socket = TcpSocket::new_v4().unwrap();
    socket
        .bind(format!("{address}:0").parse().unwrap())
        .unwrap();
    Client::over(socket.connect(server.addr).await.unwrap())
}

#[cfg(target_os = "linux")] // elsewhere, only 127.0.0.1 is set up
#[tokio::test]
async fn server_bans_disconnect_and_keep_out() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_operator(&dir).await;
    let mut root = log_in(&server, "root").await;
    root.until("381").await;
    let mut bad = connect_from(&server, "127.9.0.1").await;
    bad.send("NICK bad\r\nUSER bad 0 * :x").await;
    bad.until("376").await;
    assert_eq!(bad.ask("KLINE root").await.command, "481");
    assert_eq!(bad.ask("STATS k").await.command, "481");

    for refused in ["root", "127.0.0.0/8", "nonsense", "0.0.0.0/0"] {
        let notice = root.ask(&format!("KLINE {refused} :x")).await;
        assert!(notice.params[1].starts_with("Cannot ban"), "{notice:?}");
    }
    root.send("KLINE 2h bad :spam").await;
    let lines = bad.rest().await;
    assert_eq!(lines.last().unwrap(), "ERROR :Banned: spam");
    assert!(root.recv().await.params[1].contains("disconnected 1"));
    root.ask("KLINE 127.8.0.0/16").await;

    server.shutdown.cancel();
    server.task.await.unwrap();
    let server = restart_with_operator(&dir).await;
    for (address, reason) in [("127.9.0.1", "Banned: spam"), ("127.8.1.2", "Banned")] {
        let lines = connect_from(&server, address).await.rest().await;
        assert!(lines[0].contains(" 465 "), "{lines:?}");
        assert_eq!(lines[1], format!("ERROR :{reason}"));
    }
    let mut root = log_in(&server, "root").await;
    root.until("381").await;
    root.send("STATS k").await;
    let entries = [root.recv().await, root.recv().await];
    let entry = entries.iter().find(|e| e.params[2] == "127.9.0.1").unwrap();
    assert!(entry.params[3].ends_with(", by root: spam"), "{entry:?}");
    root.until("219").await;
    let gone = root.ask("UNKLINE 127.9.0.1").await;
    assert!(gone.params[1].starts_with("Unbanned"));
    let none = root.ask("UNKLINE 127.9.0.1").await;
    assert!(none.params[1].starts_with("There is no ban"));
    let mut back = connect_from(&server, "127.9.0.1").await;
    assert_eq!(back.ask("PING x").await.command, "PONG");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn operators_act_on_all_devices_of_a_user() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_operator(&dir).await;
    let mut root = log_in(&server, "root").await;
    root.until("381").await;
    let mut account = Client::create_account(&server, "bad").await;
    account.send("QUIT").await;
    account.rest().await;

    for (command, reason) in [
        ("KILL bad :stop", "Killed by root: stop"),
        ("KLINE bad :stop", "Banned: stop"),
    ] {
        let mut devices = Vec::new();
        for address in ["127.7.0.1", "127.7.0.2"] {
            let mut device = connect_from(&server, address).await;
            device.ask("CAP REQ sasl").await;
            device.send("NICK bad\r\nUSER b 0 * :b").await;
            assert_eq!(device.login("bad", "password").await, "903");
            device.send("CAP END").await;
            device.until("376").await;
            devices.push(device);
        }
        root.send(command).await;
        for device in &mut devices {
            assert_eq!(device.rest().await, [format!("ERROR :{reason}")]);
        }
    }
    let text = "Banned 127.7.0.1, 127.7.0.2 permanently; disconnected 2";
    assert_eq!(root.recv().await.params[1], text);
}

#[tokio::test]
async fn registered_channels_belong_to_their_owner() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let mut guest = Client::join(&server, "guest", "#Den").await;
    assert_eq!(guest.ask("MODE #den +r").await.command, "NOTICE");
    guest.send("PART #den").await;
    guest.until("PART").await;

    let mut alice = Client::create_account(&server, "alice").await;
    let mut bob = Client::create_account(&server, "bob").await;
    alice.send("JOIN #den").await;
    alice.until("366").await;
    assert_eq!(alice.ask("MODE #den +a bob").await.command, "NOTICE");
    assert_eq!(alice.ask("MODE #den +r").await.params, ["#den", "+r"]);
    assert_eq!(alice.ask("MODE #den +a nobody").await.command, "401");
    assert_eq!(
        alice.ask("MODE #den +a bob").await.params[1..],
        ["+a", "bob"]
    );
    alice.ask("MODE #den +ib guest").await;
    alice.ask("TOPIC #den :private").await;
    assert_eq!(alice.ask("MODE #den").await.params[2], "+intrH");
    alice.recv().await;

    // A permanent operator gets in and is one, but does not own the channel.
    bob.send("JOIN #den").await;
    assert_eq!(bob.until("332").await.params[2], "private");
    assert_eq!(bob.until("353").await.params[3], "@alice @bob");
    bob.until("366").await;
    alice.until("JOIN").await;
    assert_eq!(bob.ask("MODE #den -r").await.command, "482");
    assert_eq!(bob.ask("MODE #den -a bob").await.command, "482");
    // Nor can one get rid of the owner.
    bob.send("MODE #den -o alice").await;
    bob.until("MODE").await;
    alice.until("MODE").await;
    assert_eq!(alice.ask("MODE #den +o alice").await.params[1], "+o");
    server.shutdown.cancel();
    server.task.await.unwrap();

    // Empty, and after a restart, it is still the same channel.
    let server = start_with_accounts(&dir).await;
    let mut guest = Client::register(&server, "guest").await;
    assert_eq!(guest.ask("JOIN #den").await.command, "474");
    let mut other = Client::register(&server, "other").await;
    assert_eq!(other.ask("JOIN #den").await.command, "473");
    assert_eq!(other.ask("MODE #den").await.command, "403", "left no trace");
    let mut alice = log_in(&server, "alice").await;
    alice.send("JOIN #den").await;
    assert_eq!(alice.until("353").await.params[3], "@alice");
    alice.until("366").await;
    alice.ask("MODE #den -i").await;
    alice.send("MODE #den +a").await;
    assert_eq!(alice.recv().await.params[2..], ["alice", "owner"]);
    assert_eq!(alice.recv().await.params[2..], ["bob", "operator"]);
    alice.recv().await;

    // Without the owner, the first to come is not made an operator.
    alice.send("PART #den").await;
    alice.until("PART").await;
    other.send("JOIN #den").await;
    assert_eq!(other.until("353").await.params[3], "other");
    other.until("366").await;
    assert_eq!(other.ask("MODE #den -t").await.command, "482");

    // Logging in while already in the channel counts as well.
    alice.send("QUIT").await;
    alice.rest().await;
    let mut late = Client::connect(&server).await;
    late.ask("CAP REQ sasl").await;
    late.send("NICK late\r\nUSER u 0 * :u\r\nCAP END\r\nJOIN #den")
        .await;
    late.until("366").await;
    other.until("JOIN").await;
    assert_eq!(late.login("alice", "password").await, "903");
    assert_eq!(other.recv().await.params, ["#den", "+o", "late"]);
    assert_eq!(late.recv().await.params, ["#den", "+o", "late"]);

    assert_eq!(late.ask("MODE #den -r").await.params[1], "-r");
    late.send("PART #den").await;
    other.until("PART").await;
    other.send("PART #den\r\nJOIN #den").await;
    assert_eq!(other.until("353").await.params[3], "@other", "released");
}

#[tokio::test]
async fn server_operators_can_release_channels() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_operator(&dir).await;
    let mut alice = Client::create_account(&server, "alice").await;
    alice.send("JOIN #c\r\nMODE #c +ri").await;
    alice.until("MODE").await;
    let mut root = log_in(&server, "root").await;
    root.until("381").await;
    root.send("JOIN #c").await;
    root.until("366").await;
    assert_eq!(root.ask("MODE #c -r").await.params, ["#c", "-r"]);
}

// --- Presence -----------------------------------------------------------------

#[tokio::test]
async fn away_status() {
    let server = start(config()).await;
    let mut alice = Client::join(&server, "alice", "#c").await;
    let mut plain = Client::join(&server, "plain", "#c").await;
    let mut bob = Client::register(&server, "bob").await;
    bob.ask("CAP REQ away-notify").await;
    bob.send("JOIN #c").await;
    bob.until("366").await;
    plain.until("JOIN").await;
    alice.pending().await;

    assert_eq!(alice.ask("AWAY :lunch").await.command, "306");
    let notice = bob.recv().await;
    assert_eq!(
        (notice.command.as_str(), nick_of(&notice)),
        ("AWAY", "alice")
    );
    assert_eq!(notice.params, ["lunch"]);
    alice.ask("AWAY :lunch").await;
    assert!(bob.pending().await.is_empty(), "nothing changed");
    assert!(plain.pending().await.is_empty(), "did not ask to know");

    let reply = bob.ask("PRIVMSG alice :hi").await;
    assert_eq!(reply.command, "301");
    assert_eq!(reply.params[1..], ["alice", "lunch"]);
    assert_eq!(alice.recv().await.command, "PRIVMSG", "still delivered");
    bob.send("NOTICE alice :hi\r\nPRIVMSG #c :hi").await;
    assert!(bob.pending().await.is_empty());
    bob.send("WHOIS alice").await;
    assert_eq!(bob.until("301").await.params[2], "lunch");
    bob.until("318").await;
    assert_eq!(bob.ask("WHO alice").await.params[6], "G");
    bob.recv().await;
    assert!(bob.ask("USERHOST alice").await.params[1].starts_with("alice=-"));

    // Joining while away tells the others at once.
    alice.pending().await;
    alice.send("PART #c\r\nJOIN #c").await;
    bob.until("JOIN").await;
    assert_eq!(bob.recv().await.params, ["lunch"]);
    alice.until("366").await;
    assert_eq!(alice.ask("AWAY").await.command, "305");
    let back = bob.recv().await;
    assert_eq!((back.command.as_str(), back.params.len()), ("AWAY", 0));
}

#[tokio::test]
async fn accounts_are_visible_to_clients_that_ask() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    Client::create_account(&server, "alice")
        .await
        .send("QUIT")
        .await;
    let mut plain = Client::join(&server, "plain", "#c").await;
    let mut bob = Client::register(&server, "bob").await;
    let ack = bob
        .ask("CAP REQ :account-notify account-tag extended-join")
        .await;
    assert_eq!(ack.params[1], "ACK");
    bob.send("JOIN #c").await;
    assert_eq!(bob.until("JOIN").await.params, ["#c", "*", "Real bob"]);
    bob.until("366").await;
    assert_eq!(plain.until("JOIN").await.params, ["#c"]);

    // Logging in while in a channel.
    let mut late = Client::register(&server, "late").await;
    late.ask("CAP REQ sasl").await;
    late.send("JOIN #c").await;
    late.until("366").await;
    assert_eq!(bob.recv().await.params, ["#c", "*", "Real late"]);
    assert_eq!(late.login("alice", "password").await, "903");
    let notice = bob.recv().await;
    assert_eq!(
        (notice.command.as_str(), nick_of(&notice)),
        ("ACCOUNT", "late")
    );
    assert_eq!(notice.params, ["alice"]);

    late.send("PRIVMSG #c :hi\r\nPART #c\r\nJOIN #c").await;
    for command in ["PRIVMSG", "PART", "JOIN"] {
        let message = bob.recv().await;
        assert_eq!(message.command, command);
        assert_eq!(message.tags.len(), 1, "{message:?}");
        assert_eq!(
            message.tags[0],
            relayirc_proto::Tag::new("account", "alice")
        );
    }
    plain.until("PRIVMSG").await;
    for message in plain.pending().await {
        assert!(message.tags.is_empty() && message.command != "ACCOUNT");
    }
    plain.send("PRIVMSG #c :hi").await;
    assert!(bob.recv().await.tags.is_empty(), "not logged in");
}

#[tokio::test]
async fn whox() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let mut alice = Client::create_account(&server, "alice").await;
    alice.send("JOIN #c\r\nAWAY :x").await;
    alice.until("306").await;
    let row = alice.ask("WHO #c %tcuhnfdar,42").await;
    assert_eq!(row.command, "354");
    assert_eq!(
        row.params[1..],
        [
            "42",
            "#c",
            "~alice",
            "127.0.0.1",
            "alice",
            "G@",
            "0",
            "alice",
            "Real alice"
        ]
    );
    assert_eq!(alice.recv().await.command, "315");
    let mut guest = Client::register(&server, "guest").await;
    assert_eq!(guest.ask("WHO guest %na").await.params[1..], ["guest", "0"]);
    guest.recv().await;
    assert_eq!(guest.ask("WHO guest o").await.command, "352", "plain WHO");
}

// --- WebSocket ----------------------------------------------------------------

use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::{Error as WsError, Message as Frame};

struct WebClient {
    stream: WebSocketStream<TcpStream>,
    protocol: Option<String>,
}

impl WebClient {
    async fn connect(
        server: &TestServer,
        headers: &[(&'static str, &'static str)],
    ) -> Result<Self, WsError> {
        let tcp = TcpStream::connect(server.addr).await.unwrap();
        let mut request = format!("ws://{}/", server.addr)
            .into_client_request()
            .unwrap();
        for (name, value) in headers {
            request
                .headers_mut()
                .append(*name, HeaderValue::from_static(value));
        }
        let (stream, response) = tokio_tungstenite::client_async(request, tcp).await?;
        let protocol = response.headers().get("sec-websocket-protocol");
        let protocol = protocol.map(|p| p.to_str().unwrap().to_owned());
        Ok(Self { stream, protocol })
    }

    async fn register(&mut self, nick: &str) {
        self.send(&format!("NICK {nick}")).await;
        self.send(&format!("USER {nick} 0 * :{nick}")).await;
        self.until("376").await;
    }

    async fn send(&mut self, line: &str) {
        self.stream.send(Frame::text(line)).await.unwrap();
    }

    /// The next message, or `None` once the server has closed properly.
    async fn recv(&mut self) -> Option<Message> {
        let frame = timeout(PATIENCE, self.stream.next()).await.unwrap();
        match frame.expect("cut off").unwrap() {
            Frame::Text(text) => {
                assert!(!text.contains(['\r', '\n']), "{text:?}");
                Some(Message::parse(&text).unwrap())
            }
            Frame::Close(_) => None,
            other => panic!("unexpected {other:?}"),
        }
    }

    async fn until(&mut self, command: &str) -> Message {
        loop {
            let message = self.recv().await.expect("closed");
            if message.command == command {
                return message;
            }
        }
    }
}

async fn start_websocket(config: Config) -> TestServer {
    let mut server = Server::new(config);
    let addr = server
        .listen_websocket("127.0.0.1:0".parse().unwrap(), None)
        .await
        .unwrap();
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(server.run(shutdown.clone()));
    TestServer {
        addr,
        shutdown,
        task,
    }
}

#[tokio::test]
async fn websockets_carry_one_line_per_message() {
    let server = start_websocket(config()).await;
    let mut alice = WebClient::connect(&server, &[]).await.unwrap();
    assert_eq!(alice.protocol, None);
    alice.register("alice").await;
    alice.send("JOIN #c").await;
    alice.until("366").await;
    let offer = ("sec-websocket-protocol", "other, text.ircv3.net");
    let mut bob = WebClient::connect(&server, &[offer]).await.unwrap();
    assert_eq!(bob.protocol.as_deref(), Some("text.ircv3.net"));
    bob.register("bob").await;
    bob.send("JOIN #c").await;
    bob.until("366").await;
    // A line ending does no harm.
    bob.send("PRIVMSG #c :héllo\r\n").await;
    assert_eq!(alice.until("PRIVMSG").await.params[1], "héllo");

    alice.send(&format!("PING {}", "x".repeat(600))).await;
    alice.until("417").await;
    alice.send("QUIT :bye").await;
    assert_eq!(alice.until("ERROR").await.params, ["Quit: bye"]);
    assert!(alice.recv().await.is_none());
    assert_eq!(bob.until("QUIT").await.params, ["Quit: bye"]);

    // Far beyond any line, the connection ends.
    bob.send(&"x".repeat(10_000)).await;
    let end = timeout(PATIENCE, bob.stream.next()).await.unwrap();
    assert!(!matches!(end, Some(Ok(Frame::Text(_)))), "{end:?}");

    let mut carol = WebClient::connect(&server, &[]).await.unwrap();
    carol.register("carol").await;
    server.shutdown.cancel();
    carol.until("ERROR").await;
    assert!(carol.recv().await.is_none());
    server.task.await.unwrap();
}

#[tokio::test]
async fn websockets_can_carry_bytes() {
    let server = start_websocket(config()).await;
    let offer = ("sec-websocket-protocol", "binary.ircv3.net");
    let mut client = WebClient::connect(&server, &[offer]).await.unwrap();
    assert_eq!(client.protocol.as_deref(), Some("binary.ircv3.net"));
    let ping = Frame::binary(b"PING x".to_vec());
    client.stream.send(ping).await.unwrap();
    let pong = client.stream.next().await.unwrap().unwrap();
    assert!(pong.is_binary());
    assert!(pong.into_data().ends_with(b"PONG test.server :x"));
}

#[tokio::test]
async fn websites_need_permission() {
    let server = start_websocket(Config {
        ws_origins: vec!["https://chat.example.org".into()],
        ..config()
    })
    .await;
    let good = ("origin", "https://chat.example.org");
    assert!(WebClient::connect(&server, &[good]).await.is_ok());
    match WebClient::connect(&server, &[("origin", "https://evil.example")]).await {
        Err(WsError::Http(response)) => assert_eq!(response.status(), 403),
        other => panic!("not refused: {:?}", other.map(|c| c.protocol)),
    }
    // Something that does not speak WebSocket at all.
    let mut raw = Client::connect(&server).await;
    raw.send("NICK alice\r\nUSER a 0 * :a\r\n").await;
    let mut rest = Vec::new();
    let _ = timeout(PATIENCE, raw.reader.read_to_end(&mut rest)).await;
    assert!(!String::from_utf8_lossy(&rest).contains("001"));
}

#[tokio::test]
async fn proxies_reveal_the_actual_client() {
    let server = start_websocket(Config {
        ws_proxies: vec![relayirc_server::network::Network::parse("127.0.0.1").unwrap()],
        ..config()
    })
    .await;
    let headers = [
        ("x-forwarded-for", "6.6.6.6, 203.0.113.5"),
        ("x-forwarded-proto", "https"),
    ];
    let mut client = WebClient::connect(&server, &headers).await.unwrap();
    client.register("alice").await;
    client.send("WHOIS alice").await;
    assert_eq!(client.until("311").await.params[3], "203.0.113.5");
    client.until("671").await;
}

#[tokio::test]
async fn websocket_clients_that_stop_reading_are_dropped() {
    let server = start_websocket(Config {
        sendq: 8,
        flush_timeout: Duration::from_millis(200),
        ..config()
    })
    .await;
    let mut slow = WebClient::connect(&server, &[]).await.unwrap();
    slow.register("slow").await;
    slow.send("JOIN #c").await;
    slow.until("366").await;
    let mut fast = WebClient::connect(&server, &[]).await.unwrap();
    fast.register("fast").await;
    fast.send("JOIN #c").await;
    fast.until("366").await;
    let line = format!("PRIVMSG #c :{}", "x".repeat(400));
    let deadline = Instant::now() + PATIENCE;
    let quit = loop {
        assert!(Instant::now() < deadline, "never dropped");
        for _ in 0..100 {
            fast.stream.feed(Frame::text(line.as_str())).await.unwrap();
        }
        fast.send("PING x").await;
        let message = loop {
            let message = fast.recv().await.unwrap();
            if matches!(message.command.as_str(), "PONG" | "QUIT") {
                break message;
            }
        };
        if message.command == "QUIT" {
            break message;
        }
    };
    assert_eq!(quit.params, ["Max SendQ exceeded"]);
    server.shutdown.cancel();
    timeout(Duration::from_secs(2), server.task)
        .await
        .expect("the stuck connection must not hold up the server")
        .unwrap();
}

#[tokio::test]
async fn the_web_client_is_served_and_may_connect() {
    for web_client in [true, false] {
        let server = start_websocket(Config {
            web_client,
            ..config()
        })
        .await;
        let mut browser = Client::connect(&server).await;
        browser.send("GET / HTTP/1.1\r\nHost: x\r\n\r\n").await;
        let mut page = String::new();
        let read = browser.reader.read_to_string(&mut page);
        timeout(PATIENCE, read).await.unwrap().unwrap();
        assert_eq!(page.contains("<title>RelayIRC</title>"), web_client);

        // Headers live as long as the program, which a test can afford.
        let own: &'static str = format!("http://{}", server.addr).leak();
        let own = WebClient::connect(&server, &[("origin", own)]).await;
        assert_eq!(own.is_ok(), web_client);
        let other = WebClient::connect(&server, &[("origin", "http://evil.example")]).await;
        assert!(other.is_err());
        if let Ok(mut client) = own {
            client.register("alice").await;
        }
    }
}

// --- Images ---------------------------------------------------------------

const GIF: &str = "GIF89a, as far as anyone can tell";

/// A server with accounts and the web client, and the address of the latter.
async fn start_with_images(dir: &tempfile::TempDir, config: Config) -> (TestServer, SocketAddr) {
    let mut server = Server::new(Config {
        web_client: true,
        ..config
    });
    server.use_database(&dir.path().join("irc.db")).unwrap();
    let any = "127.0.0.1:0".parse().unwrap();
    let web = server.listen_websocket(any, None).await.unwrap();
    (launch(server, None).await, web)
}

async fn http(web: SocketAddr, request: &str) -> String {
    let mut stream = TcpStream::connect(web).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = String::new();
    let read = stream.read_to_string(&mut answer);
    timeout(PATIENCE, read).await.unwrap().unwrap();
    answer
}

async fn upload(web: SocketAddr, permit: &str, content: &str) -> String {
    let length = content.len();
    let head = format!(
        "POST /images HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {permit}\r\n\
         Content-Length: {length}\r\n\r\n"
    );
    http(web, &(head + content)).await
}

async fn look_at(web: SocketAddr, id: &str) -> String {
    http(
        web,
        &format!("GET /images/{id} HTTP/1.1\r\nHost: x\r\n\r\n"),
    )
    .await
}

/// Until the server has deleted an image, which it does not wait for.
async fn is_deleted(web: SocketAddr, id: &str) -> bool {
    for _ in 0..100 {
        if look_at(web, id).await.starts_with("HTTP/1.1 404 ") {
            return true;
        }
        sleep(Duration::from_millis(20)).await;
    }
    false
}

impl Client {
    async fn share(&mut self, web: SocketAddr) -> String {
        self.send("UPLOAD").await;
        let permit = self.until("UPLOAD").await;
        let answer = upload(web, &permit.params[0], GIF).await;
        assert!(answer.starts_with("HTTP/1.1 201 "), "{answer}");
        answer.rsplit_once("\r\n\r\n").unwrap().1.to_owned()
    }
}

#[tokio::test]
async fn sharing_images() {
    let dir = tempfile::tempdir().unwrap();
    let small = || Config {
        image_size: 100,
        web_url: Some("https://chat.example/".into()),
        ..config()
    };
    let (server, web) = start_with_images(&dir, small()).await;
    let mut guest = Client::connect(&server).await;
    guest.send("NICK guest").await;
    guest.send("USER guest 0 * :guest").await;
    let web_token = "relayirc/WEB=https://chat.example/";
    while !guest.until("005").await.params.contains(&web_token.into()) {}
    guest.until("376").await;
    assert_eq!(guest.ask("UPLOAD").await.params[1], "ACCOUNT_REQUIRED");
    let mut alice = Client::create_account(&server, "alice").await;
    let id = alice.share(web).await;

    let answer = look_at(web, &id).await;
    assert!(answer.ends_with(GIF) && answer.contains("Content-Type: image/gif\r\n"));
    assert!(answer.contains("sandbox") && answer.contains("nosniff"));
    let head = format!("HEAD /images/{id} HTTP/1.1\r\n\r\n");
    assert!(http(web, &head).await.ends_with("\r\n\r\n"));
    for wrong in ["", "x", "../irc.db", &"0".repeat(32)] {
        assert!(look_at(web, wrong).await.starts_with("HTTP/1.1 404 "));
    }

    let permit = alice.ask("UPLOAD").await.params.remove(0);
    let refused = upload(web, &permit, "<svg onload='alert(1)'/>").await;
    assert!(refused.starts_with("HTTP/1.1 415 "), "{refused}");
    let again = upload(web, &permit, GIF).await;
    assert!(again.starts_with("HTTP/1.1 403 "), "a permit works once");
    let permit = alice.ask("UPLOAD").await.params.remove(0);
    let large = upload(web, &permit, &format!("GIF89a{}", "x".repeat(100))).await;
    assert!(large.starts_with("HTTP/1.1 413 "), "{large}");

    // Still there after a restart, and gone once this is turned off.
    server.shutdown.cancel();
    server.task.await.unwrap();
    let (server, web) = start_with_images(&dir, small()).await;
    assert!(look_at(web, &id).await.ends_with(GIF));
    server.shutdown.cancel();
    server.task.await.unwrap();
    let off = Config {
        images: None,
        ..config()
    };
    let (server, web) = start_with_images(&dir, off).await;
    let mut guest = Client::register(&server, "guest").await;
    assert_eq!(guest.ask("UPLOAD").await.command, "421");
    assert!(look_at(web, &id).await.starts_with("HTTP/1.1 404 "));
    server.shutdown.cancel();
    server.task.await.unwrap();
    let (_server, web) = start_with_images(&dir, small()).await;
    assert!(look_at(web, &id).await.starts_with("HTTP/1.1 404 "));
}

#[tokio::test]
async fn images_need_their_key() {
    let dir = tempfile::tempdir().unwrap();
    let without_history = || Config {
        history: None,
        ..config()
    };
    let (server, web) = start_with_images(&dir, without_history()).await;
    let mut alice = Client::create_account(&server, "alice").await;
    let id = alice.share(web).await;
    assert!(look_at(web, &id).await.ends_with(GIF));
    server.shutdown.cancel();
    server.task.await.unwrap();
    std::fs::remove_file(dir.path().join("irc.db.key")).unwrap();
    let mut server = Server::new(Config {
        web_client: true,
        ..without_history()
    });
    let error = server.use_database(&dir.path().join("irc.db")).unwrap_err();
    assert!(error.to_string().contains("--images off"), "{error}");
}

#[tokio::test]
async fn images_are_deleted_with_their_message() {
    for history in [None, Config::default().history] {
        let dir = tempfile::tempdir().unwrap();
        let (server, web) = start_with_images(
            &dir,
            Config {
                history,
                ..config()
            },
        )
        .await;
        let mut alice = Client::create_account(&server, "alice").await;
        let mut bob = Client::create_account(&server, "bob").await;
        for client in [&mut alice, &mut bob] {
            let caps = "message-tags echo-message draft/message-redaction";
            client.ask(&format!("CAP REQ :{caps}")).await;
            client.send("JOIN #c").await;
            client.until("366").await;
        }
        let (first, second) = (alice.share(web).await, alice.share(web).await);
        bob.send(&format!("PRIVMSG #c :http://{web}/images/{first}"))
            .await;
        let quoted = tag(&bob.until("PRIVMSG").await, "msgid")
            .unwrap()
            .to_owned();
        bob.send(&format!("REDACT #c {quoted}")).await;
        bob.until("REDACT").await;
        alice
            .send(&format!("PRIVMSG #c :see http://{web}/images/{second}"))
            .await;
        let own = loop {
            let message = alice.until("PRIVMSG").await;
            if nick_of(&message) == "alice" {
                break tag(&message, "msgid").unwrap().to_owned();
            }
        };
        alice.send(&format!("REDACT #c {own}")).await;
        assert!(is_deleted(web, &second).await);
        let answer = look_at(web, &first).await;
        assert!(answer.ends_with(GIF), "it was not for bob to delete");
    }
}

// --- Link previews ----------------------------------------------------------

/// A web server that answers with what it has for a path, and counts requests.
async fn start_site(pages: Vec<(&'static str, String)>) -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (address, requests) = (
        listener.local_addr().unwrap(),
        Arc::new(AtomicUsize::new(0)),
    );
    let count = requests.clone();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            let path = line.split(' ').nth(1).unwrap_or_default().to_owned();
            while stream.read_line(&mut line).await.unwrap() > 2 {}
            count.fetch_add(1, Ordering::Relaxed);
            let page = pages.iter().find(|(name, _)| *name == path);
            let answer = page.map_or("HTTP/1.1 404 Not Found\r\n\r\n", |(_, answer)| answer);
            // Long enough for a second question to arrive meanwhile.
            sleep(Duration::from_millis(100)).await;
            let _ = stream.write_all(answer.as_bytes()).await;
        }
    });
    (address, requests)
}

impl Client {
    async fn preview(&mut self, url: &str) -> Vec<String> {
        self.send(&format!("PREVIEW x {url}")).await;
        self.preview_answer().await
    }

    async fn preview_answer(&mut self) -> Vec<String> {
        let mut parts = Vec::new();
        loop {
            let message = self.until("PREVIEW").await;
            assert_eq!(message.params[0], "x");
            if message.params[1] == "END" {
                return parts;
            }
            parts.push(message.params[1..].join(" "));
        }
    }
}

#[tokio::test]
async fn link_previews() {
    let html = "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n";
    let page = "<title>Crabs</title><meta name=description content='All of them'>";
    let chunked = format!(
        "{html}Transfer-Encoding: chunked\r\n\r\n{:x}\r\n{page}\r\n0\r\n\r\n",
        page.len()
    );
    let (site, requests) = start_site(vec![
        ("/", chunked),
        (
            "/plain?a=b",
            format!("{html}Connection: close\r\n\r\n{page}"),
        ),
        (
            "/moved",
            "HTTP/1.1 302 Found\r\nLocation: /?\r\n\r\n".into(),
        ),
        ("/?", format!("{html}\r\n<title>There</title>")),
        (
            "/loop",
            "HTTP/1.1 302 Found\r\nLocation: /loop\r\n\r\n".into(),
        ),
        (
            "/pdf",
            "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\n\r\n<title>x</title>".into(),
        ),
    ])
    .await;
    let start = async |dir: &tempfile::TempDir, link_previews, previews_from_anywhere| {
        let mut server = Server::new(Config {
            link_previews,
            previews_from_anywhere,
            ..config()
        });
        server.use_database(&dir.path().join("irc.db")).unwrap();
        launch(server, None).await
    };
    let dir = tempfile::tempdir().unwrap();
    let server = start(&dir, true, true).await;
    let mut guest = Client::register(&server, "guest").await;
    assert_eq!(
        guest.ask("PREVIEW x http://a.b").await.params[1],
        "ACCOUNT_REQUIRED"
    );
    let mut alice = Client::create_account(&server, "alice").await;
    let mut bob = Client::create_account(&server, "bob").await;
    let expected = ["HOST 127.0.0.1", "TITLE Crabs", "DESCRIPTION All of them"];
    let url = format!("http://{site}/");
    alice.send(&format!("PREVIEW x {url}#top")).await;
    assert_eq!(bob.preview(&url).await, expected);
    assert_eq!(alice.preview_answer().await, expected);
    assert_eq!(alice.preview(&url).await, expected);
    assert_eq!(requests.load(Ordering::Relaxed), 1, "one fetch for all");
    assert_eq!(bob.preview(&format!("{url}plain?a=b")).await, expected);
    assert_eq!(bob.preview(&format!("{url}moved")).await[1], "TITLE There");
    for nothing in ["loop", "pdf", "missing"] {
        assert!(bob.preview(&format!("{url}{nothing}")).await.is_empty());
    }
    assert!(bob.preview("nonsense").await.is_empty());

    // As it is outside of tests.
    let before = requests.load(Ordering::Relaxed);
    let dir = tempfile::tempdir().unwrap();
    let server = start(&dir, true, false).await;
    let mut alice = Client::create_account(&server, "alice").await;
    assert!(alice.preview(&url).await.is_empty());
    assert_eq!(requests.load(Ordering::Relaxed), before);

    let dir = tempfile::tempdir().unwrap();
    let server = start(&dir, false, false).await;
    let mut alice = Client::create_account(&server, "alice").await;
    assert_eq!(alice.ask("PREVIEW x http://a.b").await.command, "421");
}

// --- Keys -------------------------------------------------------------------

fn fake_key(name: &str) -> String {
    format!("{name:A<43}")
}

fn fake_signed(name: &str) -> String {
    format!("{} {}", fake_key(name), "s".repeat(86))
}

impl Client {
    async fn keys(&mut self, command: &str) -> Vec<String> {
        self.send(&format!("KEYS {command}")).await;
        let mut lines = Vec::new();
        loop {
            let message = self.until("KEYS").await;
            if message.params[0] == "END" {
                return lines;
            }
            let names = message.params[1..].iter();
            let names: Vec<&str> = names.map(|p| p.trim_end_matches('A')).collect();
            lines.push(names.join(" "));
        }
    }
}

#[tokio::test]
async fn keys_of_devices() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let mut guest = Client::register(&server, "guest").await;
    assert_eq!(
        guest.ask("KEYS LIST alice").await.params[1],
        "ACCOUNT_REQUIRED"
    );
    let mut alice = Client::create_account(&server, "Alice").await;
    let mut bob = Client::create_account(&server, "bob").await;
    let early = alice.ask(&format!("KEYS ADD {}", fake_signed("x"))).await;
    assert_eq!(early.params[1], "UNKNOWN_DEVICE");
    for wrong in [
        "PUBLISH a b c d".to_owned(),
        "ADD x".into(),
        "ADD".into(),
        "GET".into(),
        "WHAT".into(),
    ] {
        let answer = alice.ask(&format!("KEYS {wrong}")).await;
        assert_eq!(answer.params[1], "INVALID_PARAMS", "{wrong}");
    }
    let publish = |name: &str| {
        let fallback = fake_signed("fallback");
        format!(
            "KEYS PUBLISH {} {} {fallback}",
            fake_key(name),
            fake_key("sign")
        )
    };
    let count = alice.ask(&publish("laptop")).await;
    assert_eq!(count.params, ["COUNT", &fake_key("laptop"), "0"]);
    let two = format!("KEYS ADD {} {}", fake_signed("one"), fake_signed("two"));
    let added = alice.ask(&two).await;
    assert_eq!(added.params, ["ADDED", &fake_key("laptop"), "2"]);

    assert_eq!(bob.keys("LIST alice").await, ["alice laptop sign"]);
    let signature = "s".repeat(86);
    for key in ["one", "two", "fallback", "fallback"] {
        let expected = format!("alice laptop sign {key} {signature}");
        assert_eq!(bob.keys("GET alice").await, [expected]);
    }
    assert_eq!(
        alice.until("KEYS").await.params[2],
        "0",
        "told to send more"
    );
    assert!(bob.keys("GET nobody").await.is_empty());

    // A device does not get keys to talk to itself.
    let mut phone = log_in(&server, "Alice").await;
    phone.send(&publish("phone")).await;
    phone.until("KEYS").await;
    let others = phone.keys("GET alice").await;
    assert!(
        others.len() == 1 && others[0].starts_with("alice laptop"),
        "{others:?}"
    );
    bob.send(&format!("KEYS REMOVE {}", fake_key("laptop")))
        .await;
    assert_eq!(bob.until("FAIL").await.params[1], "UNKNOWN_DEVICE");
    phone
        .send(&format!("KEYS REMOVE {}", fake_key("laptop")))
        .await;
    assert_eq!(phone.until("KEYS").await.params[0], "REMOVED");
    assert_eq!(bob.keys("LIST alice").await, ["alice phone sign"]);

    server.shutdown.cancel();
    server.task.await.unwrap();
    let server = start_with_accounts(&dir).await;
    let mut bob = log_in(&server, "bob").await;
    assert_eq!(bob.keys("LIST alice").await, ["alice phone sign"]);
}

#[tokio::test]
async fn encrypted_messages() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_accounts(&dir).await;
    let mut alice = Client::create_account(&server, "Alice").await;
    let mut bob = Client::create_account(&server, "bob").await;
    let mut laptop = log_in(&server, "Alice").await;
    let mut web = log_in(&server, "bob").await;
    let publish = async |client: &mut Client, name: &str| {
        let fallback = fake_signed("fallback");
        let keys = format!("{} {} {fallback}", fake_key(name), fake_key("sign"));
        client.send(&format!("KEYS PUBLISH {keys}")).await;
        client.until("KEYS").await;
    };
    let part = |device: &str, text: &str| format!("ENCRYPTED PART {} {text}", fake_key(device));
    let refusal = async |client: &mut Client| {
        client.send("ENCRYPTED SEND r Bob").await;
        let fail = client.until("FAIL").await;
        assert_eq!(fail.params[2], "r");
        fail.params[1].clone()
    };
    assert_eq!(refusal(&mut alice).await, "UNKNOWN_DEVICE");
    publish(&mut alice, "a").await;
    assert_eq!(refusal(&mut alice).await, "NO_DEVICES");
    publish(&mut laptop, "l").await;
    publish(&mut bob, "b").await;

    // Every device has to get a copy, and nobody else.
    alice.send(&part("b", "x")).await;
    assert_eq!(refusal(&mut alice).await, "DEVICES_CHANGED");
    for device in ["b", "l", "other"] {
        alice.send(&part(device, "x")).await;
    }
    assert_eq!(refusal(&mut alice).await, "DEVICES_CHANGED");
    for _ in 0..40 {
        alice.send(&part("b", &"x".repeat(400))).await;
    }
    assert_eq!(refusal(&mut alice).await, "TOO_LONG");

    let long = "0123456789".repeat(40);
    alice.send(&part("b", &long)).await;
    alice.send(&part("l", "forlaptop")).await;
    alice.send(&part("b", "end")).await;
    alice.send("ENCRYPTED SEND r1 BOB").await;
    let sent = alice.until("ENCRYPTED").await;
    assert_eq!(sent.params[..2], ["SENT", "r1"]);
    let receive = async |client: &mut Client| {
        let mut copy = String::new();
        loop {
            let message = client.until("ENCRYPTED").await;
            if message.params[0] == "MESSAGE" {
                assert_eq!(message.params[1..], ["bob", "Alice", &fake_key("a")]);
                assert_eq!(nick_of(&message), "Alice");
                return copy;
            }
            copy.push_str(&message.params[1]);
        }
    };
    assert_eq!(receive(&mut bob).await, long + "end");
    assert_eq!(receive(&mut laptop).await, "forlaptop");
    let notice = web.until("PRIVMSG").await;
    assert!(notice.params[1].starts_with("(Encrypted message."));

    // It can be deleted like any other.
    alice.send("CAP REQ draft/message-redaction").await;
    alice.send(&format!("REDACT bob {}", sent.params[2])).await;
    alice.send("ENCRYPTED WHAT").await;
    assert_eq!(
        alice.until("FAIL").await.params[..2],
        ["ENCRYPTED", "INVALID_PARAMS"]
    );

    bob.send("QUIT").await;
    web.send("QUIT").await;
    alice.send("MONITOR + bob").await;
    while alice.until("731").await.params[1] != "bob" {}
    for device in ["b", "l"] {
        alice.send(&part(device, "x")).await;
    }
    assert_eq!(refusal(&mut alice).await, "OFFLINE");
}

// --- Metrics ------------------------------------------------------------------

#[tokio::test]
async fn metrics_count_what_happens() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = Server::new(Config {
        max_clients: 3,
        rate: 50.0,
        burst: 20.0,
        registration_timeout: Duration::from_millis(400),
        ..config()
    });
    server.use_database(&dir.path().join("irc.db")).unwrap();
    let metrics = server
        .listen_metrics("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let server = launch(server, None).await;
    let fetch = async |path: &str| {
        let mut stream = TcpStream::connect(metrics).await.unwrap();
        let request = format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut page = String::new();
        stream.read_to_string(&mut page).await.unwrap();
        page
    };
    let value = async |name: &str| -> u64 {
        let page = fetch("/metrics").await;
        let line = page.lines().find_map(|l| l.strip_prefix(name)).unwrap();
        line.trim().parse().unwrap()
    };

    let mut alice = Client::create_account(&server, "alice").await;
    alice.send("JOIN #c").await;
    alice.until("366").await;
    let mut bob = Client::join(&server, "bob", "#c").await;
    bob.send("PRIVMSG #c,alice :hi\r\nNOTICE #c :hi").await;
    bob.pending().await;
    assert_eq!(value("relayirc_messages_total").await, 3);
    assert_eq!(value("relayirc_channels").await, 1);
    assert_eq!(value("relayirc_clients{state=\"registered\"}").await, 2);
    assert_eq!(value("relayirc_accounts_created_total").await, 1);
    assert_eq!(value("relayirc_throttled_total").await, 0);

    // A full server still answers.
    let _third = Client::connect(&server).await;
    Client::connect(&server).await.rest().await;
    assert_eq!(value("relayirc_refused_connections_total").await, 1);
    assert_eq!(value("relayirc_max_clients").await, 3);
    assert_eq!(value("relayirc_clients{state=\"registering\"}").await, 1);

    bob.send(&"PING x\r\n".repeat(30)).await;
    bob.send("QUIT :Ping timeout").await;
    bob.rest().await;
    assert!(value("relayirc_throttled_total").await > 0);
    assert_eq!(
        value("relayirc_disconnections_total{reason=\"quit\"}").await,
        1
    );
    let name = "relayirc_disconnections_total{reason=\"registration_timeout\"}";
    let deadline = Instant::now() + PATIENCE;
    while value(name).await == 0 || value("relayirc_history_messages").await != 2 {
        assert!(Instant::now() < deadline);
        sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(value("relayirc_clients{state=\"registered\"}").await, 1);
    assert_eq!(
        value("relayirc_connections_total{transport=\"tcp\"}").await,
        3
    );

    let page = fetch("/metrics").await;
    assert!(page.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(!page.contains("alice") && !page.contains("#c"));
    assert!(fetch("/").await.starts_with("HTTP/1.1 404 "));
}
