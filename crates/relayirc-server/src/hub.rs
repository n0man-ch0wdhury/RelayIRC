//! The hub: a single task that owns all clients, nicknames and channels.
//!
//! Every command is applied here, one at a time, so there are no locks and no
//! partially applied changes. The hub never waits on a client. Output goes
//! through `try_send`, and a client whose SendQ is full is disconnected.
//!
//! Command handlers live in the submodules; this file holds the state, message
//! delivery, client removal, and the operator check they all share.

mod accounts;
mod changes;
mod channels;
mod devices;
mod encrypted;
mod history;
mod keys;
mod label;
mod messaging;
mod monitor;
mod multiline;
mod operators;
mod ownership;
mod presence;
mod previews;
mod private;
mod queries;
mod registration;
mod search;

pub use devices::MAX_DEVICES;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use chrono::{DateTime, SecondsFormat, Utc};
use relayirc_proto::numerics::*;
use relayirc_proto::{Message, Prefix, Tag, irc_lower};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::accounts::{Accounts, Outcome};
use crate::channel::Channel;
use crate::config::Config;
use crate::history::{Extras, History, MessageId};
use crate::images::Images;
use crate::metrics::Metrics;
use crate::previews::Preview;
use crate::registry::Registry;
use crate::session::{Close, Peer};
use history::{MAX_PAGE, RECEIPT_INTERVAL};

/// A connection.
pub type ClientId = u64;

/// Someone as others see them, whatever they are connected with. Named after
/// their first connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct UserId(pub ClientId);

/// What a session tells the hub.
#[derive(Debug)]
pub enum HubEvent {
    Connect(NewClient),
    Command {
        id: ClientId,
        message: Message,
    },
    Reject {
        id: ClientId,
        reason: RejectReason,
    },
    Disconnect {
        id: ClientId,
        reason: String,
    },
    /// The account worker finished a job for this client.
    Account {
        id: ClientId,
        outcome: Outcome,
    },
    /// What was found behind a link, if anything.
    Preview {
        url: String,
        preview: Option<Preview>,
    },
}

/// Input that could not be parsed but deserves an answer.
#[derive(Debug, Clone, Copy)]
pub enum RejectReason {
    TooLong,
    InvalidUtf8,
}

#[derive(Debug)]
pub struct NewClient {
    pub id: ClientId,
    pub peer: Peer,
    pub out: mpsc::Sender<Bytes>,
    pub close: watch::Sender<Option<Close>>,
    /// Set by the hub to raise the session's line limit.
    pub tags_enabled: Arc<AtomicBool>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Caps {
    message_tags: bool,
    server_time: bool,
    echo_message: bool,
    multi_prefix: bool,
    batch: bool,
    away_notify: bool,
    account_notify: bool,
    account_tag: bool,
    extended_join: bool,
    sasl: bool,
    account_registration: bool,
    chathistory: bool,
    event_playback: bool,
    invite_notify: bool,
    userhost_in_names: bool,
    no_implicit_names: bool,
    setname: bool,
    standard_replies: bool,
    cap_notify: bool,
    extended_monitor: bool,
    labeled_response: bool,
    redaction: bool,
    edits: bool,
    search: bool,
    multiline: bool,
}

impl Caps {
    const NAMES: [&str; 25] = [
        "message-tags",
        "server-time",
        "echo-message",
        "multi-prefix",
        "batch",
        "away-notify",
        "account-notify",
        "account-tag",
        "extended-join",
        "sasl",
        "draft/account-registration",
        "draft/chathistory",
        "draft/event-playback",
        "invite-notify",
        "userhost-in-names",
        "no-implicit-names",
        "setname",
        "standard-replies",
        "cap-notify",
        "extended-monitor",
        "labeled-response",
        "draft/message-redaction",
        "relayirc/edit",
        "soju.im/search",
        "draft/multiline",
    ];

    /// Capabilities that only exist where accounts can be used.
    fn needs_accounts(name: &str) -> bool {
        matches!(
            name,
            "sasl"
                | "draft/account-registration"
                | "draft/chathistory"
                | "draft/event-playback"
                | "soju.im/search"
        )
    }

    fn get_mut(&mut self, name: &str) -> Option<&mut bool> {
        match name {
            "message-tags" => Some(&mut self.message_tags),
            "server-time" => Some(&mut self.server_time),
            "echo-message" => Some(&mut self.echo_message),
            "multi-prefix" => Some(&mut self.multi_prefix),
            "batch" => Some(&mut self.batch),
            "away-notify" => Some(&mut self.away_notify),
            "account-notify" => Some(&mut self.account_notify),
            "account-tag" => Some(&mut self.account_tag),
            "extended-join" => Some(&mut self.extended_join),
            "sasl" => Some(&mut self.sasl),
            "draft/account-registration" => Some(&mut self.account_registration),
            "draft/chathistory" => Some(&mut self.chathistory),
            "draft/event-playback" => Some(&mut self.event_playback),
            "invite-notify" => Some(&mut self.invite_notify),
            "userhost-in-names" => Some(&mut self.userhost_in_names),
            "no-implicit-names" => Some(&mut self.no_implicit_names),
            "setname" => Some(&mut self.setname),
            "standard-replies" => Some(&mut self.standard_replies),
            "cap-notify" => Some(&mut self.cap_notify),
            "extended-monitor" => Some(&mut self.extended_monitor),
            "labeled-response" => Some(&mut self.labeled_response),
            "draft/message-redaction" => Some(&mut self.redaction),
            "relayirc/edit" => Some(&mut self.edits),
            "soju.im/search" => Some(&mut self.search),
            "draft/multiline" => Some(&mut self.multiline),
            _ => None,
        }
    }

    /// What the client can be shown of the history besides messages.
    fn extras(self) -> Extras {
        Extras {
            reactions: self.event_playback && self.message_tags,
            deletions: self.redaction,
            edits: self.edits && self.message_tags,
        }
    }

    /// Whether the client can send and receive messages of several lines.
    fn takes_multiline(self) -> bool {
        self.multiline && self.batch && self.message_tags
    }

    fn enabled(mut self) -> Vec<&'static str> {
        Self::NAMES
            .into_iter()
            .filter(|name| self.get_mut(name).is_some_and(|on| *on))
            .collect()
    }
}

/// What others can see of someone, and what belongs to them rather than to one
/// of their connections.
struct User {
    nick: Option<String>,
    user: Option<String>,
    realname: String,
    host: String,
    registered: bool,
    /// User mode `+o`: a server operator.
    operator: bool,
    /// User mode `+i`: hidden from `WHO` unless a channel is shared.
    invisible: bool,
    /// Why the user is away, if all of their devices are.
    away: Option<String>,
    /// The account this user has logged in to.
    account: Option<String>,
    /// Keys of joined channels.
    channels: HashSet<String>,
    /// Keys of channels holding an unused invitation for this user.
    invites: HashSet<String>,
    signed_on: i64,
    last_spoke: Instant,
    /// When the user last used `SEARCH`.
    searched: Option<Instant>,
    /// Pages fetched for this user, and since when that is counted.
    previews: (Instant, u32),
    /// At least one.
    devices: Vec<ClientId>,
}

impl User {
    fn new(first: ClientId, host: &str) -> Self {
        Self {
            nick: None,
            user: None,
            realname: String::new(),
            host: host.into(),
            registered: false,
            operator: false,
            invisible: false,
            away: None,
            account: None,
            channels: HashSet::new(),
            invites: HashSet::new(),
            signed_on: 0,
            last_spoke: Instant::now(),
            searched: None,
            previews: (Instant::now(), 0),
            devices: vec![first],
        }
    }

    fn nick(&self) -> &str {
        self.nick.as_deref().unwrap_or("*")
    }

    fn user(&self) -> &str {
        self.user.as_deref().unwrap_or("~unknown")
    }

    /// Whether a case-folded nickname is this user's account name.
    fn owns(&self, key: &str) -> bool {
        self.account.as_deref().is_some_and(|a| irc_lower(a) == key)
    }

    fn prefix(&self) -> Prefix {
        Prefix::user(self.nick(), self.user(), &self.host)
    }
}

/// One connection.
struct Client {
    user: UserId,
    /// Why the user is away from this device, if they are.
    away: Option<String>,
    peer: Peer,
    password: Option<String>,
    /// `CAP` negotiation is open, which holds back registration.
    negotiating: bool,
    /// An unfinished SASL exchange, holding the base64 received so far.
    sasl: Option<String>,
    /// The account worker has a job from this client. Holds back registration.
    account_busy: bool,
    failed_logins: u8,
    /// When the client last gave its current password, to set a new one.
    password_confirmed: Option<Instant>,
    caps: Caps,
    /// The device whose keys this client has published.
    device: Option<String>,
    /// An encrypted message that is not complete yet.
    copies: encrypted::Copies,
    /// A message of several lines that is not complete yet.
    incoming: Option<multiline::Incoming>,
    tags_enabled: Arc<AtomicBool>,
    /// The client has certainly received all messages up to this ID.
    confirmed: MessageId,
    /// The ID in the last `PING` that asked for confirmation.
    asked: MessageId,
    /// When missed messages were sent for each channel, as an ID. Until that is
    /// confirmed, `confirmed` says nothing about those older messages.
    replayed: HashMap<String, MessageId>,
    /// Missed messages that a client using `CHATHISTORY` has yet to ask for, by
    /// channel. Meanwhile, the entry in `replayed` cannot be confirmed.
    unfetched: HashMap<String, HashSet<MessageId>>,
    /// Nicknames this client wants to hear about, by key.
    monitoring: BTreeMap<String, String>,
    connected: Instant,
    out: mpsc::Sender<Bytes>,
    close: watch::Sender<Option<Close>>,
    /// The SendQ overflowed; removal follows at the end of the current event.
    overflowed: bool,
}

impl Client {
    fn new(new: NewClient) -> Self {
        Self {
            user: UserId(new.id),
            away: None,
            peer: new.peer,
            password: None,
            negotiating: false,
            sasl: None,
            account_busy: false,
            failed_logins: 0,
            password_confirmed: None,
            caps: Caps::default(),
            device: None,
            copies: encrypted::Copies::default(),
            incoming: None,
            tags_enabled: new.tags_enabled,
            confirmed: 0,
            asked: 0,
            replayed: HashMap::new(),
            unfetched: HashMap::new(),
            monitoring: BTreeMap::new(),
            connected: Instant::now(),
            out: new.out,
            close: new.close,
            overflowed: false,
        }
    }
}

/// A message on its way to several clients. Each wire form is built once and
/// then shared; clients differ only in which tags they accept.
struct Relay {
    body: String,
    /// Tags for clients with `message-tags`: the message ID, and client-only
    /// tags to pass on. Already encoded.
    tags: String,
    /// The sender's account as a tag, for clients with `account-tag`.
    account: String,
    time: DateTime<Utc>,
    /// The message itself with its ID, if it takes more than one line. It then
    /// has the same tags as above.
    long: Option<(MessageId, Message)>,
    /// Indexed by `server_time + 2 * message_tags + 4 * account_tag`, and 8 more
    /// for those who take several lines as one message.
    cache: [Option<Bytes>; 16],
}

impl Relay {
    /// `id` is given for messages that clients may want to refer to.
    fn new(message: &Message, client_tags: &[Tag], id: Option<MessageId>) -> Option<Self> {
        let long = id.filter(|_| multiline::is_long(message));
        let body = match message.encode_body() {
            _ if long.is_some() => String::new(),
            Ok(body) => body,
            Err(error) => {
                warn!(%error, command = message.command, "dropped unencodable message");
                return None;
            }
        };
        let long = long.map(|id| {
            let mut message = message.clone();
            let valid = |tag: &&Tag| tag.encode(&mut String::new()).is_ok();
            message.tags = vec![Tag::new("msgid", id.to_string())];
            message
                .tags
                .extend(client_tags.iter().filter(valid).cloned());
            (id, message)
        });
        let mut encoded = id.map(|id| format!("msgid={id}")).unwrap_or_default();
        for tag in client_tags {
            let rollback = encoded.len();
            if !encoded.is_empty() {
                encoded.push(';');
            }
            if tag.encode(&mut encoded).is_err() {
                encoded.truncate(rollback);
            }
        }
        Some(Self {
            body,
            tags: encoded,
            account: String::new(),
            time: id
                .and_then(DateTime::from_timestamp_micros)
                .unwrap_or_else(Utc::now),
            long,
            cache: [const { None }; 16],
        })
    }

    /// Names the account that the sender is logged in to.
    fn with_account(mut self, account: Option<&str>) -> Self {
        if let Some(account) = account {
            self.account = format!("account={account}");
        }
        self
    }

    fn lines(&self, id: MessageId, mut message: Message, caps: Caps) -> String {
        if !caps.message_tags {
            message.tags.clear();
        }
        if caps.server_time {
            let time = self.time.to_rfc3339_opts(SecondsFormat::Millis, true);
            message.tags.push(Tag::new("time", time));
        }
        if let Some((key, account)) = self.account.split_once('=').filter(|_| caps.account_tag) {
            message.tags.push(Tag::new(key, account));
        }
        history::encode(&multiline::expand(message, id, caps))
    }

    fn for_caps(&mut self, caps: Caps) -> Bytes {
        let with_tags = caps.message_tags && !self.tags.is_empty();
        let with_account = caps.account_tag && !self.account.is_empty();
        let slot = usize::from(caps.server_time)
            + 2 * usize::from(with_tags)
            + 4 * usize::from(with_account)
            + 8 * usize::from(self.long.is_some() && caps.takes_multiline());
        if let Some((id, message)) = &self.long {
            if let Some(lines) = &self.cache[slot] {
                return lines.clone();
            }
            let lines = Bytes::from(self.lines(*id, message.clone(), caps));
            self.cache[slot] = Some(lines.clone());
            return lines;
        }
        self.cache[slot]
            .get_or_insert_with(|| {
                let mut tags = Vec::new();
                if caps.server_time {
                    let time = self.time.to_rfc3339_opts(SecondsFormat::Millis, true);
                    tags.push(format!("time={time}"));
                }
                if with_tags {
                    tags.push(self.tags.clone());
                }
                if with_account {
                    tags.push(self.account.clone());
                }
                Bytes::from(if tags.is_empty() {
                    self.body.clone()
                } else {
                    format!("@{} {}", tags.join(";"), self.body)
                })
            })
            .clone()
    }
}

/// Collects the lines that answer one command, so that a long answer (`LIST`,
/// `WHO`) occupies a single SendQ entry.
struct Reply {
    server: String,
    nick: String,
    lines: String,
}

impl Reply {
    /// Appends a numeric. Middle parameters may echo raw user input, so any
    /// that would break the grammar are replaced.
    fn numeric(&mut self, code: u16, middles: &[&str], trailing: Option<&str>) {
        let mut message = Message::new(format!("{code:03}"))
            .from(Prefix::server(&self.server))
            .param(&self.nick);
        for &middle in middles {
            let valid = !middle.is_empty() && !middle.starts_with(':') && !middle.contains(' ');
            message = message.param(if valid { middle } else { "*" });
        }
        if let Some(text) = trailing {
            message = message.trailing(text);
        }
        self.message(&message);
    }

    fn message(&mut self, message: &Message) {
        match message.encode_body() {
            Ok(line) => self.lines.push_str(&line),
            Err(error) => warn!(%error, command = message.command, "dropped unencodable reply"),
        }
    }
}

pub struct Hub {
    config: Arc<Config>,
    started: DateTime<Utc>,
    clients: HashMap<ClientId, Client>,
    /// Includes those still registering. Each has a connection.
    users: HashMap<UserId, User>,
    /// Case-folded nickname to holder. Includes users still registering.
    nicks: HashMap<String, UserId>,
    /// Case-folded account name to the registered user logged in to it.
    online: HashMap<String, UserId>,
    /// Case-folded name to channel. Every channel has at least one member.
    channels: HashMap<String, Channel>,
    /// Who monitors a nickname, by its key.
    monitors: HashMap<String, HashSet<ClientId>>,
    /// `None` if the server runs without a database.
    accounts: Option<Accounts>,
    history: Option<History>,
    /// `None` without a database, as is `history`.
    registry: Option<Registry>,
    /// `None` if the server runs without a database.
    keys: Option<crate::keys::Keys>,
    /// `None` if images cannot be shared.
    images: Option<Arc<Images>>,
    /// `None` unless people can ask about links.
    previews: Option<previews::Previews>,
    /// The last message ID given out.
    last_message: MessageId,
    /// Who sent the latest messages, to let them change those.
    sent: BTreeMap<MessageId, changes::Sent>,
    /// Recent login and registration attempts by network.
    attempts: HashMap<String, accounts::Attempts>,
    /// The answer to the current command, if that has a label.
    response: Option<label::Response>,
    /// Clients whose SendQ overflowed during the current event.
    overflowed: Vec<ClientId>,
    /// How many of the clients are registered.
    registered: usize,
    metrics: Arc<Metrics>,
}

impl Hub {
    pub fn new(config: Arc<Config>, accounts: Option<Accounts>, metrics: Arc<Metrics>) -> Self {
        Self {
            config,
            started: Utc::now(),
            clients: HashMap::new(),
            users: HashMap::new(),
            nicks: HashMap::new(),
            online: HashMap::new(),
            channels: HashMap::new(),
            monitors: HashMap::new(),
            accounts,
            history: None,
            registry: None,
            keys: None,
            last_message: 0,
            images: None,
            previews: None,
            sent: BTreeMap::new(),
            attempts: HashMap::new(),
            response: None,
            overflowed: Vec::new(),
            registered: 0,
            metrics,
        }
    }

    /// Lets people share images.
    pub fn use_images(&mut self, images: Arc<Images>) {
        self.images = Some(images);
    }

    /// Processes events until `shutdown` is cancelled.
    pub async fn run(mut self, mut events: mpsc::Receiver<HubEvent>, shutdown: CancellationToken) {
        let period = (self.config.registration_timeout / 4)
            .clamp(Duration::from_millis(50), Duration::from_secs(5));
        let mut sweep = tokio::time::interval(period);
        sweep.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut receipts = tokio::time::interval(period.min(RECEIPT_INTERVAL));
        receipts.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => return self.shut_down(),
                _ = sweep.tick() => {
                    self.drop_unregistered();
                    self.forget_attempts();
                    self.forget_sent();
                    self.sweep_history();
                    self.sweep_registry();
                    self.sweep_keys(Utc::now().timestamp());
                }
                _ = receipts.tick() => self.request_receipts(),
                event = events.recv() => match event {
                    Some(event) => self.handle(event),
                    None => return,
                },
            }
            self.remove_overflowed();
            self.metrics.queued_events.set(events.len());
            self.metrics.registered.set(self.registered);
            let registering = self.clients.len() - self.registered;
            self.metrics.registering.set(registering);
            self.metrics.channels.set(self.channels.len());
        }
    }

    fn handle(&mut self, event: HubEvent) {
        match event {
            HubEvent::Connect(new) => {
                let id = new.id;
                let user = User::new(id, &new.peer.host);
                self.users.insert(UserId(id), user);
                self.clients.insert(id, Client::new(new));
                self.refuse_banned(id);
            }
            HubEvent::Command { id, message } => {
                // A batch is answered when it is complete.
                if !message.command.eq_ignore_ascii_case("BATCH") {
                    self.start_response(id, &message);
                }
                self.dispatch(id, message);
                self.finish_response();
            }
            HubEvent::Reject { id, reason } => match reason {
                RejectReason::TooLong => {
                    self.error(id, ERR_INPUTTOOLONG, &[], "Input line was too long");
                }
                RejectReason::InvalidUtf8 => {
                    self.server_notice(id, "Message ignored: this server accepts only UTF-8");
                }
            },
            HubEvent::Preview { url, preview } => self.preview_result(url, preview),
            HubEvent::Account { id, outcome } => self.account_result(id, outcome),
            HubEvent::Disconnect { id, reason } => self.remove(id, &reason, true),
        }
    }

    fn dispatch(&mut self, id: ClientId, message: Message) {
        // A removed client's last commands may still be in the event queue.
        let Some(user) = self.identity(id) else {
            return;
        };
        let registered = user.registered;
        self.metrics.commands.add(1);
        let command = message.command.to_ascii_uppercase();
        let args = &message.params;
        match command.as_str() {
            "CAP" => self.cap(id, args),
            "PASS" => self.pass(id, args),
            "NICK" => self.nick(id, args),
            "USER" => self.user(id, args),
            "AUTHENTICATE" => self.authenticate(id, args),
            "REGISTER" => self.register(id, args),
            "PASSWD" => self.change_password(id, args),
            "HISTORY" if registered => self.private_history(id, args),
            "PING" => self.ping(id, args),
            "PONG" => self.receipt(id, args),
            "QUIT" => {
                let reason = args.first().map_or("", String::as_str);
                self.remove(id, format!("Quit: {reason}").trim_end(), true);
            }
            // NOTICE must never cause an automatic reply.
            "NOTICE" if !registered => {}
            _ if !registered => {
                self.error(id, ERR_NOTREGISTERED, &[], "You have not registered");
            }
            "JOIN" => self.join(id, args),
            "PART" => self.part(id, args),
            "TOPIC" => self.topic(id, args),
            "MODE" => self.mode(id, args),
            "KICK" => self.kick(id, args),
            "INVITE" => self.invite(id, args),
            "OPER" => self.oper(id),
            "KILL" => self.kill(id, args),
            "KLINE" => self.ban_network(id, args),
            "UNKLINE" => self.unban_network(id, args),
            "STATS" => self.stats(id, args),
            "PRIVMSG" | "NOTICE" | "TAGMSG" => {
                if let Some(message) = self.take_line(id, &command, message) {
                    self.relay_message(id, &command, &message);
                }
            }
            "BATCH" => self.batch(id, message),
            "REDACT" => self.redact(id, args),
            "AWAY" => self.away(id, args),
            "MONITOR" => self.monitor(id, args),
            "SETNAME" => self.set_name(id, args),
            "LIST" => self.list(id, args),
            "NAMES" => self.names(id, args),
            "WHO" => self.who(id, args),
            "WHOIS" => self.whois(id, args),
            "CHATHISTORY" => self.chathistory(id, args),
            "SEARCH" => self.search(id, args),
            "ENCRYPTED" if self.keys.is_some() => self.encrypted(id, args),
            "KEYS" if self.keys.is_some() => self.keys_command(id, args),
            "PREVIEW" if self.previews.is_some() => self.preview(id, args),
            "UPLOAD" if self.images.is_some() => self.permit_upload(id),
            "USERHOST" => self.userhost(id, args),
            "MOTD" => {
                self.send_motd(id);
            }
            _ => self.error(id, ERR_UNKNOWNCOMMAND, &[&command], "Unknown command"),
        }
    }

    // --- Delivery ---------------------------------------------------------

    fn deliver(&mut self, id: ClientId, line: Bytes) {
        let Some(client) = self.clients.get_mut(&id) else {
            return;
        };
        if client.overflowed {
            return;
        }
        if let Some(response) = self.response.as_mut().filter(|r| r.id == id) {
            response.lines.extend_from_slice(&line);
            return;
        }
        self.metrics.deliveries.add(1);
        // `Closed` needs no action: the session is already ending and will say so.
        if let Err(TrySendError::Full(_)) = client.out.try_send(line) {
            client.overflowed = true;
            self.overflowed.push(id);
        }
    }

    fn relay(&mut self, targets: impl IntoIterator<Item = ClientId>, relay: &mut Relay) {
        for id in targets {
            if let Some(caps) = self.clients.get(&id).map(|c| c.caps) {
                self.deliver(id, relay.for_caps(caps));
            }
        }
    }

    /// Sends one message to several clients.
    fn broadcast(&mut self, targets: impl IntoIterator<Item = ClientId>, message: &Message) {
        if let Some(relay) = Relay::new(message, &[], None) {
            let sender = message.prefix.as_ref().filter(|p| p.user.is_some());
            let account = sender
                .and_then(|p| self.nicks.get(&irc_lower(&p.name)))
                .and_then(|user| self.users.get(user)?.account.as_deref());
            let mut relay = relay.with_account(account);
            self.relay(targets, &mut relay);
        }
    }

    fn broadcast_channel(&mut self, key: &str, message: &Message) {
        self.broadcast(self.audience(key), message);
    }

    /// Tells a channel what `by` did. A server operator may not be a member, but
    /// gets to see the result as well.
    fn announce(&mut self, by: ClientId, key: &str, message: &Message) {
        let mut audience = self.audience(key);
        if !audience.contains(&by) {
            audience.push(by);
        }
        self.broadcast(audience, message);
    }

    fn reply(&self, id: ClientId) -> Reply {
        Reply {
            server: self.config.server_name.clone(),
            nick: self.nick_of(id).into(),
            lines: String::new(),
        }
    }

    fn send(&mut self, id: ClientId, reply: Reply) {
        if !reply.lines.is_empty() {
            self.deliver(id, reply.lines.into());
        }
    }

    fn numeric(&mut self, id: ClientId, code: u16, middles: &[&str], trailing: Option<&str>) {
        let mut reply = self.reply(id);
        reply.numeric(code, middles, trailing);
        self.send(id, reply);
    }

    fn error(&mut self, id: ClientId, code: u16, middles: &[&str], text: &str) {
        self.numeric(id, code, middles, Some(text));
    }

    fn need_more_params(&mut self, id: ClientId, command: &str) {
        self.error(id, ERR_NEEDMOREPARAMS, &[command], "Not enough parameters");
    }

    fn server_notice(&mut self, id: ClientId, text: &str) {
        let mut reply = self.reply(id);
        let notice = Message::new("NOTICE")
            .from(Prefix::server(&reply.server))
            .param(&reply.nick)
            .trailing(text);
        reply.message(&notice);
        self.send(id, reply);
    }

    // --- Lookups and shared rules -----------------------------------------

    /// Who is behind a connection.
    fn identity(&self, id: ClientId) -> Option<&User> {
        self.users.get(&self.clients.get(&id)?.user)
    }

    fn identity_mut(&mut self, id: ClientId) -> Option<&mut User> {
        self.users.get_mut(&self.clients.get(&id)?.user)
    }

    fn user_id(&self, id: ClientId) -> Option<UserId> {
        self.clients.get(&id).map(|client| client.user)
    }

    fn nick_of(&self, id: ClientId) -> &str {
        self.identity(id).map_or("*", User::nick)
    }

    /// The connections of some users.
    fn devices<'a>(&self, users: impl IntoIterator<Item = &'a UserId>) -> Vec<ClientId> {
        users
            .into_iter()
            .filter_map(|user| self.users.get(user))
            .flat_map(|user| user.devices.iter().copied())
            .collect()
    }

    /// The connections of a channel's members.
    fn audience(&self, key: &str) -> Vec<ClientId> {
        let channel = self.channels.get(key);
        self.devices(channel.into_iter().flat_map(|c| c.members.keys()))
    }

    /// Everyone sharing a channel with a user, without that user.
    fn peers(&self, user: UserId) -> HashSet<UserId> {
        let mut peers: HashSet<UserId> = self
            .users
            .get(&user)
            .into_iter()
            .flat_map(|user| &user.channels)
            .filter_map(|key| self.channels.get(key))
            .flat_map(|channel| channel.members.keys().copied())
            .collect();
        peers.remove(&user);
        peers
    }

    fn hostmask(&self, id: ClientId) -> String {
        self.identity(id)
            .map(|u| u.prefix().to_string())
            .unwrap_or_default()
    }

    fn prefix(&self, id: ClientId) -> Prefix {
        self.identity(id)
            .map_or_else(|| Prefix::server(&self.config.server_name), User::prefix)
    }

    /// A registered user by nickname. Those still connecting are not visible.
    fn find_user(&self, nick: &str) -> Option<UserId> {
        self.nicks
            .get(&irc_lower(nick))
            .copied()
            .filter(|user| self.users.get(user).is_some_and(|u| u.registered))
    }

    /// Whether a client may know that a channel exists.
    fn can_see(&self, id: ClientId, channel: &Channel) -> bool {
        !channel.modes.secret
            || self
                .user_id(id)
                .is_some_and(|user| channel.members.contains_key(&user))
            || self.is_server_operator(id)
    }

    /// Checks that the channel exists, as far as the client may know, sending
    /// 403 if not.
    fn require_channel(&mut self, id: ClientId, name: &str) -> Option<String> {
        let key = irc_lower(name);
        if self.channels.get(&key).is_some_and(|c| self.can_see(id, c)) {
            Some(key)
        } else {
            self.error(id, ERR_NOSUCHCHANNEL, &[name], "No such channel");
            None
        }
    }

    /// Checks channel membership, sending 403 or 442 if absent.
    fn require_member(&mut self, id: ClientId, name: &str) -> Option<String> {
        let key = self.require_channel(id, name)?;
        let user = self.user_id(id)?;
        if self.channels[&key].members.contains_key(&user) {
            Some(key)
        } else {
            self.error(id, ERR_NOTONCHANNEL, &[name], "You're not on that channel");
            None
        }
    }

    /// Like `require_member`, but server operators need not be members.
    fn require_presence(&mut self, id: ClientId, name: &str) -> Option<String> {
        if self.is_server_operator(id) {
            self.require_channel(id, name)
        } else {
            self.require_member(id, name)
        }
    }

    /// The authorization check behind every privileged channel action. Returns
    /// the channel key only for a current operator of the channel or the
    /// server, and otherwise sends 403, 442 or 482.
    fn require_operator(&mut self, id: ClientId, name: &str) -> Option<String> {
        let key = self.require_presence(id, name)?;
        if self.channels[&key].is_op(self.user_id(id)?) || self.has_standing(id, &key) {
            Some(key)
        } else if self.is_server_operator(id) {
            info!(
                by = self.hostmask(id),
                channel = key,
                "server operator steps in"
            );
            Some(key)
        } else {
            self.error(
                id,
                ERR_CHANOPRIVSNEEDED,
                &[name],
                "You're not channel operator",
            );
            None
        }
    }

    // --- Removal ----------------------------------------------------------

    /// Takes a user out of one channel, deleting the channel once empty.
    fn leave_channel(&mut self, user: UserId, key: &str) {
        if let Some(user) = self.users.get_mut(&user) {
            user.channels.remove(key);
        }
        let Some(channel) = self.channels.get_mut(key) else {
            return;
        };
        channel.members.remove(&user);
        if channel.members.is_empty()
            && let Some(channel) = self.channels.remove(key)
        {
            for invitee in channel.invited {
                if let Some(user) = self.users.get_mut(&invitee) {
                    user.invites.remove(key);
                }
            }
        }
    }

    /// Closes a connection. With a user's last one, the user is gone.
    fn remove(&mut self, id: ClientId, reason: &str, drain: bool) {
        if self.response.as_ref().is_some_and(|r| r.id == id) {
            self.finish_response();
        }
        self.save_position(id);
        self.clear_monitoring(id);
        let Some(client) = self.clients.remove(&id) else {
            return;
        };
        debug!(id, reason, "client removed");
        self.metrics.disconnected(reason);
        if let Some(user) = self.users.get_mut(&client.user) {
            self.registered -= usize::from(user.registered);
            user.devices.retain(|&device| device != id);
            if user.devices.is_empty() {
                self.remove_user(client.user, reason);
            } else {
                self.update_away(client.user, None);
            }
        }
        client.close.send_replace(Some(Close {
            reason: reason.into(),
            drain,
        }));
    }

    /// Forgets a user without connections, and tells those who knew them.
    fn remove_user(&mut self, id: UserId, reason: &str) {
        let peers = self.peers(id);
        let Some(user) = self.users.remove(&id) else {
            return;
        };
        if let Some(nick) = &user.nick {
            self.release_nick(id, nick);
        }
        if let Some(account) = &user.account
            && self.online_as(account) == Some(id)
        {
            self.online.remove(&irc_lower(account));
        }
        for key in &user.invites {
            if let Some(channel) = self.channels.get_mut(key) {
                channel.invited.remove(&id);
            }
        }
        for key in &user.channels {
            self.leave_channel(id, key);
        }
        if user.registered {
            let quit = Message::new("QUIT").from(user.prefix()).trailing(reason);
            self.broadcast(self.devices(&peers), &quit);
            self.notify_monitors(user.nick(), None);
        }
    }

    /// Closes all of a user's connections.
    fn disconnect_user(&mut self, id: UserId, reason: &str) {
        for device in self.devices([&id]) {
            self.remove(device, reason, true);
        }
    }

    /// Frees a nickname, if this user is the one who holds it.
    fn release_nick(&mut self, user: UserId, nick: &str) {
        let key = irc_lower(nick);
        if self.nicks.get(&key) == Some(&user) {
            self.nicks.remove(&key);
        }
    }

    /// Disconnects slow consumers. Announcing one departure can overflow
    /// another queue, so this repeats until none are left.
    fn remove_overflowed(&mut self) {
        while let Some(id) = self.overflowed.pop() {
            info!(id, "SendQ exceeded");
            self.remove(id, "Max SendQ exceeded", false);
        }
    }

    fn drop_unregistered(&mut self) {
        let limit = self.config.registration_timeout;
        let expired: Vec<ClientId> = self
            .clients
            .iter()
            .filter(|(_, c)| c.connected.elapsed() >= limit)
            .map(|(&id, _)| id)
            .filter(|&id| self.identity(id).is_some_and(|u| !u.registered))
            .collect();
        for id in expired {
            self.remove(id, "Registration timeout", true);
        }
    }

    fn shut_down(mut self) {
        info!(clients = self.clients.len(), "disconnecting clients");
        let ids: Vec<ClientId> = self.clients.keys().copied().collect();
        for id in ids {
            self.server_notice(id, "Server shutting down");
            self.save_position(id);
        }
        for client in self.clients.into_values() {
            client.close.send_replace(Some(Close {
                reason: "Server shutting down".into(),
                drain: !client.overflowed,
            }));
        }
    }
}
