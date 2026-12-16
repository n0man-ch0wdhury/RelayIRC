//! Client state and behaviour, with no I/O: messages and keys go in, and
//! messages to send come out through [`App::take_outgoing`].

mod encryption;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::{DateTime, Local, NaiveDate};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use relayirc_proto::numerics::*;
use relayirc_proto::{Message, Tag, irc_eq, irc_lower, is_valid_nick, truncate_utf8};
use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};

use crate::format::{self, Span};
use crate::keys;
use crate::presence::Presence;
use crate::upload::{self, Upload};

/// This many lines about who comes and goes become one.
const FOLD: usize = 3;
const MAX_LINES: usize = 5000;
const MAX_HISTORY: usize = 500;
/// Message IDs remembered to recognize duplicates.
const MAX_IDS: usize = 5000;
/// While typing, others are told this often, and believe it for twice as long.
const TYPING_EVERY: Duration = Duration::from_secs(3);
/// Graphemes of a message shown where another refers to it.
const QUOTE_LEN: usize = 30;
/// Messages shown by `/search`.
const MAX_FOUND: usize = 20;
/// One-time keys for the server to give out: how many it should have, and when
/// to send more.
const ONE_TIME_KEYS: usize = 20;
const FEW_KEYS: usize = 10;
/// Sent in one line.
const KEYS_PER_LINE: usize = 3;
/// Made during one connection, in case the server asks for ever more.
const MAX_NEW_KEYS: usize = 2000;
const SEARCH: &str = "soju.im/search";
/// Messages of several lines, and the mark of lines that continue others.
const MULTILINE: &str = "draft/multiline";
const CONCAT: &str = "draft/multiline-concat";
const WANTED_CAPS: [&str; 14] = [
    "message-tags",
    "server-time",
    "echo-message",
    "multi-prefix",
    "batch",
    "away-notify",
    "account-notify",
    "extended-join",
    "invite-notify",
    "setname",
    "draft/message-redaction",
    "relayirc/edit",
    SEARCH,
    MULTILINE,
];
/// Command, usage and summary, for `/help` and completion.
const COMMANDS: [(&str, &str, &str); 46] = [
    (
        "/bell",
        "<on|off>",
        "ring for mentions and private messages",
    ),
    (
        "/alert",
        "[word]",
        "be alerted to messages with this word or phrase, or list such words",
    ),
    ("/away", "[reason]", "mark yourself as away, or as back"),
    ("/color", "<colour> <text>", "say something in a colour"),
    (
        "/connect",
        "<address> [password]",
        "open another server, such as ircs://irc.example.org/channel",
    ),
    (
        "/delete",
        "[nick]",
        "delete your latest message, or as an operator that of someone else",
    ),
    (
        "/devices",
        "[remove <name>]",
        "list your devices that can read encrypted messages, or remove one",
    ),
    (
        "/disconnect",
        "[reason]",
        "leave this server and close its conversations",
    ),
    ("/edit", "<text>", "change your latest message"),
    (
        "/encrypt",
        "[off]",
        "hide what you write in this private conversation from the server",
    ),
    (
        "/fold",
        "",
        "show each time that someone comes or goes here, or sum it up again",
    ),
    ("/help", "", "show this list"),
    (
        "/history",
        "[on|off|time] [seen]",
        "store private messages on the server, if the other person does too",
    ),
    (
        "/ignore",
        "[nick]",
        "hide what someone writes, or list who is ignored",
    ),
    (
        "/image",
        "<file>",
        "share an image here; Tab completes its name, or drop it on the terminal",
    ),
    ("/invite", "<nick> [#channel]", "invite someone"),
    ("/join", "<#channel> [password]", "join a channel"),
    ("/kick", "[#channel] <nick> [reason]", "remove someone"),
    (
        "/kill",
        "<nick> [reason]",
        "disconnect someone from the server",
    ),
    (
        "/kline",
        "[[time] <nick|address> [reason]]",
        "ban from the server, or list such bans",
    ),
    ("/list", "", "list channels"),
    ("/me", "<action>", "describe an action"),
    ("/mode", "[target] [modes] [params]", "show or change modes"),
    (
        "/monitor",
        "[nick]",
        "be told when someone comes and goes, or list them",
    ),
    ("/msg", "<target> [text]", "send or open a private message"),
    (
        "/mute",
        "[conversation]",
        "not be alerted to anything in a conversation; in the first window, list those",
    ),
    ("/names", "[#channel]", "refresh the member list"),
    ("/nick", "<nick>", "change your nickname"),
    (
        "/part",
        "[#channel] [reason]",
        "leave a channel or close a conversation",
    ),
    (
        "/passwd",
        "<password>",
        "change your password: first enter the current one, then the new one",
    ),
    ("/quit", "[reason]", "disconnect and exit"),
    ("/reconnect", "", "connect again now"),
    (
        "/reveal",
        "",
        "show the spoilers in this conversation, or hide them again",
    ),
    (
        "/react",
        "<emoji> [nick]",
        "react to the latest message, or take it back",
    ),
    (
        "/register",
        "<password>",
        "create an account for your nickname",
    ),
    (
        "/reply",
        "<nick> <text>",
        "answer the latest message of someone",
    ),
    (
        "/search",
        "<words>",
        "find messages here; add from:nick for those of one person",
    ),
    ("/setname", "<name>", "change your real name"),
    ("/topic", "[#channel] [text]", "show or change the topic"),
    (
        "/typing",
        "<on|off>",
        "whether others see that you are typing",
    ),
    ("/unalert", "<word>", "no longer be alerted to this word"),
    ("/unignore", "<nick>", "show again what someone writes"),
    ("/unkline", "<address>", "lift a server ban"),
    ("/unmonitor", "<nick>", "no longer be told"),
    (
        "/unmute",
        "[conversation]",
        "be alerted to a conversation again",
    ),
    ("/whois", "<nick>", "look someone up"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    Message,
    Action,
    Notice,
    /// Joins, parts, mode changes and other bookkeeping.
    Event,
    Info,
    Error,
}

#[derive(Debug, Clone)]
pub struct Line {
    pub time: DateTime<Local>,
    pub kind: LineKind,
    /// The speaker, for messages, actions and notices.
    pub from: String,
    pub text: String,
    /// Formatting of parts of the text.
    pub spans: Vec<Span>,
    /// Who came, went or changed names.
    pub presence: Option<Presence>,
    /// The line mentions the user.
    pub highlight: bool,
    /// The message ID, if it has one.
    id: String,
    /// It is from the user, perhaps under an earlier name.
    own: bool,
    /// How much of the text is about the message it answers, in bytes.
    quote: usize,
    /// The ID of the last change, or 0.
    edited: i64,
    pub deleted: bool,
}

impl Line {
    pub fn is_edited(&self) -> bool {
        self.edited > 0 && !self.deleted
    }

    /// Someone has said it, even if it has no ID.
    fn is_said(&self) -> bool {
        matches!(
            self.kind,
            LineKind::Message | LineKind::Action | LineKind::Notice
        )
    }

    /// The message without spoilers, and without what it answers.
    fn preview(&self) -> String {
        let text = format::veiled(&self.text, &self.spans);
        // Nothing before that is hidden.
        text.get(self.quote..).unwrap_or_default().into()
    }

    fn is_text(&self) -> bool {
        !self.id.is_empty() && !self.deleted
    }
}

/// A message as it arrives.
struct Incoming<'a> {
    time: DateTime<Local>,
    from: &'a str,
    text: &'a str,
    notice: bool,
    id: &'a str,
    /// The ID of the message it answers.
    reply: &'a str,
    /// The ID of the last change to it, or 0.
    edited: i64,
    /// Not from the server's history.
    live: bool,
}

/// What `/search` was asked for, and what it has found so far.
#[derive(Debug)]
struct Search {
    input: String,
    /// By ID, or position here if they have none.
    found: HashMap<String, Found>,
}

#[derive(Debug)]
struct Found {
    time: DateTime<Local>,
    /// Where it was said.
    place: String,
    from: String,
    text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferKind {
    Server,
    Channel,
    Query,
}

#[derive(Debug, Clone)]
pub struct Member {
    pub nick: String,
    /// Status symbols held, such as `@+`.
    pub status: String,
}

#[derive(Debug)]
pub struct Buffer {
    pub name: String,
    pub kind: BufferKind,
    pub lines: VecDeque<Line>,
    /// Lines between the bottom of the view and the newest line.
    pub scroll: usize,
    pub unread: usize,
    /// Lines since the user last looked: the first new message and all after
    /// it. 0 if there is none.
    pub new_lines: usize,
    /// The user has seen all lines there are.
    looked: bool,
    /// Show spoilers.
    pub reveal: bool,
    /// Show each line about who comes and goes.
    pub unfolded: bool,
    /// Unread lines include a mention or private message.
    pub highlight: bool,
    pub topic: String,
    pub joined: bool,
    /// Who is typing, by key, and when to stop believing it.
    typing: BTreeMap<String, (String, Instant)>,
    /// When we last said that we are typing.
    told_typing: Option<Instant>,
    /// For a conversation, the away message last shown.
    away: String,
    members: BTreeMap<String, Member>,
    /// The day of the last message, to mark where a new one starts.
    day: NaiveDate,
    /// The next `RPL_NAMREPLY` starts a new list.
    names_complete: bool,
}

impl Buffer {
    fn new(name: &str, kind: BufferKind) -> Self {
        Self {
            name: name.into(),
            kind,
            lines: VecDeque::new(),
            scroll: 0,
            unread: 0,
            new_lines: 0,
            looked: true,
            reveal: false,
            unfolded: false,
            highlight: false,
            topic: String::new(),
            joined: false,
            typing: BTreeMap::new(),
            told_typing: None,
            away: String::new(),
            members: BTreeMap::new(),
            day: Local::now().date_naive(),
            names_complete: true,
        }
    }

    fn push(&mut self, line: Line) {
        self.lines.push_back(line);
        if self.lines.len() > MAX_LINES {
            self.lines.pop_front();
        }
        // Keep a scrolled-back view where it is.
        if self.scroll > 0 {
            self.scroll = (self.scroll + 1).min(self.lines.len() - 1);
        }
    }

    /// How many of the first `end` lines are shown as one, at their end.
    pub fn folded(&self, end: usize) -> usize {
        if self.unfolded {
            return end.min(1);
        }
        let lines = self.lines.iter().rev().skip(self.lines.len() - end);
        let run = lines.take_while(|line| line.presence.is_some()).count();
        if run < FOLD { end.min(1) } else { run }
    }

    fn scroll_up(&mut self, rows: usize) {
        for _ in 0..rows {
            let end = self.lines.len() - self.scroll;
            let next = self.scroll + self.folded(end);
            if next >= self.lines.len() {
                break;
            }
            self.scroll = next;
        }
    }

    fn scroll_down(&mut self, rows: usize) {
        for _ in 0..rows.min(self.scroll) {
            let newer = self.lines.iter().skip(self.lines.len() - self.scroll);
            let run = newer.take_while(|line| line.presence.is_some()).count();
            let folds = run >= FOLD && !self.unfolded;
            self.scroll = self.scroll.saturating_sub(if folds { run } else { 1 });
        }
    }

    /// The latest message of someone, or else of anyone but `own`.
    fn latest(&self, nick: &str, own: &str) -> Option<&Line> {
        self.lines.iter().rev().find(|line| {
            let fits = if nick.is_empty() {
                !irc_eq(&line.from, own)
            } else {
                irc_eq(&line.from, nick)
            };
            fits && line.is_text()
        })
    }

    fn line_mut(&mut self, id: &str) -> Option<&mut Line> {
        let mut lines = self.lines.iter_mut().rev();
        lines.find(|line| !id.is_empty() && line.id == id)
    }

    fn line(&self, id: &str) -> Option<&Line> {
        let mut lines = self.lines.iter().rev();
        lines.find(|line| !id.is_empty() && line.id == id)
    }

    /// The latest message that the user can change.
    fn latest_own(&self) -> Option<&Line> {
        let mut lines = self.lines.iter().rev();
        lines.find(|line| line.own && line.is_text() && line.kind != LineKind::Notice)
    }

    pub fn has_members(&self) -> bool {
        !self.members.is_empty()
    }
}

/// Server parameters that affect how messages are read (`RPL_ISUPPORT`).
#[derive(Debug)]
struct Support {
    /// Member status as `(mode letter, symbol)`, highest first.
    status: Vec<(char, char)>,
    /// Channel mode letters that always take a parameter.
    always_param: String,
    /// Channel mode letters that take one only when set.
    set_param: String,
    monitor: bool,
    /// The server passes on the keys of devices.
    keys: bool,
    /// Bytes in an image, if the server takes images.
    images: Option<usize>,
    /// Where its web client is, to send them to.
    web: Option<String>,
}

impl Default for Support {
    fn default() -> Self {
        Self {
            status: vec![('o', '@'), ('v', '+')],
            always_param: "bk".into(),
            set_param: "l".into(),
            monitor: false,
            keys: false,
            images: None,
            web: None,
        }
    }
}

impl Support {
    fn learn(&mut self, token: &str) {
        if let Some((letters, symbols)) = token
            .strip_prefix("PREFIX=(")
            .and_then(|rest| rest.split_once(')'))
        {
            self.status = letters.chars().zip(symbols.chars()).collect();
        } else if token.starts_with("MONITOR") {
            self.monitor = true;
        } else if token == "relayirc/KEYS" {
            self.keys = true;
        } else if let Some(most) = token.strip_prefix("relayirc/IMAGES=") {
            self.images = most.parse().ok();
        } else if let Some(url) = token.strip_prefix("relayirc/WEB=") {
            self.web = Some(url.into());
        } else if let Some(modes) = token.strip_prefix("CHANMODES=") {
            let mut groups = modes.split(',');
            let mut next = || groups.next().unwrap_or_default();
            self.always_param = format!("{}{}", next(), next());
            self.set_param = next().into();
        }
    }

    fn rank(&self, symbol: Option<char>) -> usize {
        self.status
            .iter()
            .position(|&(_, s)| Some(s) == symbol)
            .unwrap_or(self.status.len())
    }
}

/// The input line. `cursor` is always on a grapheme boundary.
#[derive(Debug, Default)]
pub struct Input {
    pub text: String,
    pub cursor: usize,
}

impl Input {
    fn set(&mut self, text: String) {
        self.cursor = text.len();
        self.text = text;
    }

    fn insert(&mut self, s: &str) {
        self.text.insert_str(self.cursor, s);
        self.cursor += s.len();
    }

    fn previous(&self) -> usize {
        GraphemeCursor::new(self.cursor, self.text.len(), true)
            .prev_boundary(&self.text, 0)
            .ok()
            .flatten()
            .unwrap_or(0)
    }

    fn next(&self) -> usize {
        GraphemeCursor::new(self.cursor, self.text.len(), true)
            .next_boundary(&self.text, 0)
            .ok()
            .flatten()
            .unwrap_or(self.text.len())
    }

    fn delete_back_to(&mut self, start: usize) {
        self.text.drain(start..self.cursor);
        self.cursor = start;
    }

    /// The text to display and the cursor's place in it, with any password hidden.
    pub fn displayed(&self) -> (String, usize) {
        let visible = secret_start(&self.text).unwrap_or(self.text.len());
        let mask = |s: &str| -> String {
            s.char_indices()
                .map(|(i, c)| match c {
                    _ if i >= visible => '*',
                    '\n' => '↵',
                    c => c,
                })
                .collect()
        };
        (mask(&self.text), mask(&self.text[..self.cursor]).len())
    }

    /// Start of the word before the cursor, skipping spaces next to it.
    fn word_start(&self) -> usize {
        let before = self.text[..self.cursor].trim_end();
        before.rfind([' ', '\n']).map_or(0, |i| i + 1)
    }
}

/// An ongoing Tab completion, cycled by repeated presses.
#[derive(Debug)]
struct Completion {
    start: usize,
    candidates: Vec<String>,
    index: usize,
}

/// An account to log in to.
#[derive(Clone)]
pub struct Login {
    pub account: String,
    pub password: String,
}

impl std::fmt::Debug for Login {
    /// Leaves out the password.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Login({})", self.account)
    }
}

/// Spans of a text that is put behind another one of this length.
fn shifted(mut spans: Vec<Span>, by: usize) -> Vec<Span> {
    for span in &mut spans {
        span.range = span.range.start + by..span.range.end + by;
    }
    spans
}

/// When a message was sent, or else now.
fn time_of(message: &Message) -> DateTime<Local> {
    let tag = message.tags.iter().find(|tag| tag.key == "time");
    tag.and_then(|tag| DateTime::parse_from_rfc3339(&tag.value).ok())
        .map_or_else(Local::now, |time| time.with_timezone(&Local))
}

/// The content of a message with this text.
fn body(text: &str, action: bool) -> String {
    if action {
        format!("\u{1}ACTION {text}\u{1}")
    } else {
        text.into()
    }
}

/// The inverse for actions.
fn action(body: &str) -> Option<&str> {
    let text = body.strip_prefix("\u{1}ACTION ")?;
    Some(text.trim_end_matches('\u{1}'))
}

/// Enough of a device's name to tell it from the user's others.
fn short_name(device: &str) -> &str {
    truncate_utf8(device, 8)
}

/// The start of a message, to show what another one is about.
fn shorten(text: &str) -> String {
    let start: String = text.graphemes(true).take(QUOTE_LEN).collect();
    if start.len() < text.len() {
        start + "…"
    } else {
        start
    }
}

/// What to register with.
#[derive(Debug, Clone)]
pub struct Identity {
    pub nick: String,
    pub user: String,
    pub password: Option<String>,
    pub login: Option<Login>,
    /// Whether passwords can be sent without being overheard.
    pub private: bool,
    pub channels: Vec<String>,
    /// Nicknames of people whose messages are hidden.
    pub ignored: Vec<String>,
    /// Words to be alerted to, as to the nickname.
    pub alerts: Vec<String>,
    /// Names of channels and conversations that never alert.
    pub muted: Vec<String>,
    /// Nicknames of people to be told about when they come and go.
    pub monitored: Vec<String>,
    /// Where to keep keys, if anywhere.
    pub data_dir: Option<PathBuf>,
    /// Of the server, with its port.
    pub address: String,
}

/// An image that is being shared.
struct Sharing {
    id: u64,
    /// The conversation it is for.
    target: String,
    path: String,
    /// The server allowed it, and it is on its way.
    permitted: bool,
}

/// What concerns more than one server.
#[derive(Debug)]
pub enum Request {
    /// An address, and perhaps a password.
    Connect(String, String),
    /// From this server, with this reason.
    Disconnect(String),
    /// With this reason, from all.
    Quit(String),
}

/// What the user wants everywhere.
#[derive(Clone)]
pub struct Preferences {
    bell: bool,
    tell_typing: bool,
    alerts: BTreeMap<String, String>,
}

pub struct App {
    pub nick: String,
    pub server: String,
    pub buffers: Vec<Buffer>,
    pub active: usize,
    pub input: Input,
    pub connected: bool,
    pub should_quit: bool,
    /// Reconnecting would be pointless, as after a wrong password.
    pub refused: bool,
    registered: bool,
    user: String,
    password: Option<String>,
    login: Option<Login>,
    private: bool,
    /// The password of an account being created or changed.
    new_password: Option<String>,
    /// The account this session is logged in to.
    account: Option<String>,
    /// The nickname asked for at startup.
    first_nick: String,
    /// The nickname held when the connection was lost, until it is back. The
    /// server may not have noticed yet that the old session is dead.
    reclaim: Option<String>,
    /// Channels to be in, joined again after every reconnection.
    channels: Vec<String>,
    /// Keys of channels being joined again, which must not take the focus.
    rejoining: HashSet<String>,
    /// Passwords of channels by key, for joining again.
    passwords: HashMap<String, String>,
    /// While the server may still tell us about channels that our other devices
    /// are in: the keys of the channels we want.
    starting: Option<HashSet<String>>,
    /// We have been in our channels before.
    returning: bool,
    reconnect: bool,
    /// There has been a connection.
    was_connected: bool,
    request: Option<Request>,
    /// In the order that they were asked for, and how many there have been.
    sharing: Vec<Sharing>,
    shared: u64,
    uploads: Vec<Upload>,
    /// Where keys are kept, if anywhere, and the address they are for.
    data_dir: Option<PathBuf>,
    address: String,
    /// The keys of this device, once logged in.
    device: Option<keys::Device>,
    /// The server has been told about them, or they cannot be used.
    keys_offered: bool,
    /// One-time keys made during this connection.
    new_keys: usize,
    encryption: encryption::Encryption,
    /// Names of our devices, as far as they have been listed.
    devices: Vec<String>,
    /// IDs of recent messages, also in order of arrival.
    ids: HashSet<String>,
    id_order: VecDeque<String>,
    /// The buffer that missed messages are being replayed to.
    replaying: Option<usize>,
    echo: bool,
    /// The server passes on client-only tags.
    tags: bool,
    /// The server lets people change messages, and checks who does.
    edits: bool,
    /// Bytes and lines in a message, if it can have several lines.
    multiline: Option<(usize, usize)>,
    /// The same, as offered by the server.
    limits: (usize, usize),
    /// Messages of several lines sent, to name them.
    batches: u64,
    /// One being received: the name of its batch, and what came so far.
    gathering: Option<(String, Message)>,
    /// What was entered could not be sent.
    returned: bool,
    /// The server can search what it has stored.
    searches: bool,
    /// Searches that the server has yet to answer, in order.
    searching: VecDeque<Search>,
    /// The answer being received: the name of its batch.
    finding: Option<String>,
    /// Our reactions, as message ID and emoji, to take them back.
    reactions: HashSet<(String, String)>,
    pub tell_typing: bool,
    /// Whether to ring the terminal's bell.
    pub bell: bool,
    ringing: bool,
    /// This server is the one on screen.
    shown: bool,
    /// It is, and the terminal has the focus, as far as it tells.
    pub focused: bool,
    /// Why we are away, if we are. Sent again after reconnecting.
    pub away: Option<String>,
    /// The server reports who is away.
    away_notify: bool,
    /// Keys of nicknames known to be away.
    absent: HashSet<String>,
    /// People whose messages are hidden, by key.
    ignored: BTreeMap<String, String>,
    /// Words to be alerted to, by their lower case.
    alerts: BTreeMap<String, String>,
    /// Conversations that never alert, by key.
    muted: BTreeMap<String, String>,
    /// People we want to hear about, by key, and whether they are online.
    monitored: BTreeMap<String, (String, Option<bool>)>,
    /// Keys of other names that ignored people have taken, and of the name
    /// ignored.
    aliases: HashMap<String, String>,
    /// Keys of channels whose members we asked about, to find who is away.
    asked_who: HashSet<String>,
    /// A `WHOIS` answer is being received.
    in_whois: bool,
    /// Entries received of a list of bans or exceptions.
    masks: usize,
    offered_caps: Vec<String>,
    support: Support,
    history: VecDeque<String>,
    /// Position while browsing history, and the draft to come back to.
    browsing: Option<(usize, String)>,
    completion: Option<Completion>,
    outgoing: Vec<Message>,
}

impl App {
    pub fn new(server: &str, identity: &Identity) -> Self {
        let mut app = Self {
            nick: identity.nick.clone(),
            server: server.into(),
            buffers: vec![Buffer::new(server, BufferKind::Server)],
            active: 0,
            input: Input::default(),
            connected: true,
            should_quit: false,
            refused: false,
            registered: false,
            user: identity.user.clone(),
            password: identity.password.clone(),
            login: identity.login.clone(),
            private: identity.private,
            new_password: None,
            account: None,
            first_nick: identity.nick.clone(),
            reclaim: None,
            channels: identity.channels.clone(),
            rejoining: HashSet::new(),
            passwords: HashMap::new(),
            starting: None,
            returning: false,
            reconnect: false,
            was_connected: true,
            request: None,
            sharing: Vec::new(),
            shared: 0,
            uploads: Vec::new(),
            data_dir: identity.data_dir.clone(),
            address: identity.address.clone(),
            device: None,
            keys_offered: false,
            new_keys: 0,
            encryption: encryption::Encryption::default(),
            devices: Vec::new(),
            ids: HashSet::new(),
            id_order: VecDeque::new(),
            replaying: None,
            echo: false,
            tags: false,
            edits: false,
            multiline: None,
            limits: (usize::MAX, usize::MAX),
            batches: 0,
            gathering: None,
            returned: false,
            searches: false,
            searching: VecDeque::new(),
            finding: None,
            reactions: HashSet::new(),
            tell_typing: true,
            bell: false,
            ringing: false,
            shown: true,
            focused: true,
            away: None,
            away_notify: false,
            absent: HashSet::new(),
            ignored: identity
                .ignored
                .iter()
                .map(|nick| (irc_lower(nick), nick.clone()))
                .collect(),
            alerts: identity
                .alerts
                .iter()
                .map(|word| word.trim())
                .filter(|word| !word.is_empty())
                .map(|word| (word.to_lowercase(), word.to_owned()))
                .collect(),
            muted: identity
                .muted
                .iter()
                .map(|name| (irc_lower(name), name.clone()))
                .collect(),
            aliases: HashMap::new(),
            monitored: identity
                .monitored
                .iter()
                .map(|nick| (irc_lower(nick), (nick.clone(), None)))
                .collect(),
            asked_who: HashSet::new(),
            in_whois: false,
            masks: 0,
            offered_caps: Vec::new(),
            support: Support::default(),
            history: VecDeque::new(),
            browsing: None,
            completion: None,
            outgoing: Vec::new(),
        };
        app.info(0, "Connected. Type /help for commands.");
        app.register();
        app
    }

    /// The same, before there is a connection.
    pub fn offline(server: &str, identity: &Identity) -> Self {
        let mut app = Self::new(server, identity);
        app.outgoing.clear();
        app.connected = false;
        app.was_connected = false;
        app.buffers[0].lines.clear();
        app.info(0, format!("Connecting to {server}"));
        app
    }

    fn register(&mut self) {
        self.send(Message::new("CAP").param("LS").param("302"));
        if let Some(password) = self.password.clone() {
            self.send(Message::new("PASS").trailing(password));
        }
        self.send(Message::new("NICK").param(&self.nick));
        self.send(
            Message::new("USER")
                .param(&self.user)
                .param("0")
                .param("*")
                .trailing(&self.user),
        );
    }

    pub fn take_outgoing(&mut self) -> Vec<Message> {
        std::mem::take(&mut self.outgoing)
    }

    pub fn active_buffer(&self) -> &Buffer {
        // `active` is clamped whenever a buffer is removed, and the server
        // buffer is never removed.
        &self.buffers[self.active]
    }

    /// Members of the active channel, by rank and then name.
    pub fn is_absent(&self, nick: &str) -> bool {
        self.absent.contains(&irc_lower(nick))
    }

    pub fn sorted_members(&self) -> Vec<&Member> {
        let mut members: Vec<(&String, &Member)> = self.active_buffer().members.iter().collect();
        members.sort_by_key(|(key, m)| (self.support.rank(m.status.chars().next()), *key));
        members.into_iter().map(|(_, m)| m).collect()
    }

    fn send(&mut self, message: Message) {
        self.outgoing.push(message);
    }

    // --- Buffers ----------------------------------------------------------

    fn find(&self, name: &str) -> Option<usize> {
        // The server buffer is never addressed by name.
        (1..self.buffers.len()).find(|&i| irc_eq(&self.buffers[i].name, name))
    }

    fn open(&mut self, name: &str, kind: BufferKind) -> usize {
        self.find(name).unwrap_or_else(|| {
            self.buffers.push(Buffer::new(name, kind));
            self.buffers.len() - 1
        })
    }

    fn switch(&mut self, index: usize) {
        if index != self.active
            && let Some(left) = self.buffers.get_mut(self.active).filter(|b| b.looked)
        {
            left.new_lines = 0;
        }
        self.active = index;
        let focused = self.focused;
        let buffer = &mut self.buffers[index];
        buffer.looked |= focused;
        buffer.unread = 0;
        buffer.highlight = false;
    }

    fn close(&mut self, index: usize) {
        if index == 0 {
            return;
        }
        let buffer = self.buffers.remove(index);
        self.want_channel(&buffer.name, false);
        if self.active >= index {
            self.switch(self.active - 1);
        }
    }

    fn push(&mut self, index: usize, line: Line) {
        // Our own may come from another device.
        let own = irc_eq(&line.from, &self.nick);
        let seen = index == self.active && self.focused;
        let muted = self.is_muted(&self.buffers[index].name);
        let buffer = &mut self.buffers[index];
        if buffer.looked && !seen && !own && line.is_said() {
            buffer.looked = false;
            buffer.new_lines = 1;
        } else if buffer.new_lines > 0 {
            buffer.new_lines += 1;
        }
        let hidden = index != self.active || !self.shown;
        if hidden && !own && !matches!(line.kind, LineKind::Event | LineKind::Info) {
            buffer.unread += 1;
            buffer.highlight |= line.highlight && !muted;
        }
        buffer.push(line);
    }

    fn note(&mut self, index: usize, kind: LineKind, text: impl AsRef<str>) {
        let line = Line {
            time: Local::now(),
            kind,
            from: String::new(),
            text: sanitize(text.as_ref()),
            spans: Vec::new(),
            presence: None,
            highlight: false,
            id: String::new(),
            own: false,
            quote: 0,
            edited: 0,
            deleted: false,
        };
        self.push(index, line);
    }

    fn info(&mut self, index: usize, text: impl AsRef<str>) {
        self.note(index, LineKind::Info, text);
    }

    fn event(&mut self, index: usize, text: impl AsRef<str>) {
        self.note(index, LineKind::Event, text);
    }

    /// An event about someone else who comes or goes.
    fn presence(&mut self, index: usize, text: &str, presence: Presence) {
        self.event(index, text);
        if let Some(line) = self.buffers[index].lines.back_mut() {
            line.presence = Some(presence);
        }
    }

    /// Another server is shown instead.
    pub fn leave(&mut self) {
        self.shown = false;
        self.focused = false;
        self.completion = None;
        let buffer = &mut self.buffers[self.active];
        if buffer.looked {
            buffer.new_lines = 0;
        }
    }

    /// This server is shown again, at this conversation.
    pub fn enter(&mut self, index: usize, focused: bool) {
        self.shown = true;
        self.focused = focused;
        self.switch(index);
    }

    pub fn preferences(&self) -> Preferences {
        Preferences {
            bell: self.bell,
            tell_typing: self.tell_typing,
            alerts: self.alerts.clone(),
        }
    }

    pub fn set_preferences(&mut self, preferences: Preferences) {
        self.bell = preferences.bell;
        self.tell_typing = preferences.tell_typing;
        self.alerts = preferences.alerts;
    }

    /// The terminal has got or lost the focus.
    pub fn focus(&mut self, focused: bool) {
        self.focused = focused;
        self.buffers[self.active].looked |= focused;
    }

    /// Reports a problem where the user is looking.
    pub fn error(&mut self, text: impl AsRef<str>) {
        self.note(self.active, LineKind::Error, text);
    }

    // --- Incoming messages ------------------------------------------------

    pub fn on_closed(&mut self, reason: &str) {
        self.connected = false;
        self.tags = false;
        // The server will not answer these any more.
        while self.allow_image(None) {
            self.error("Disconnected before an image could be shared");
        }
        self.stop_encrypting();
        if std::mem::take(&mut self.registered) {
            self.reclaim.get_or_insert_with(|| self.nick.clone());
        }
        for index in 0..self.buffers.len() {
            let buffer = &mut self.buffers[index];
            buffer.members.clear();
            buffer.typing.clear();
            buffer.told_typing = None;
            let was_joined = std::mem::take(&mut buffer.joined);
            if index == self.active && self.shown {
                self.error(format!("Disconnected: {reason}"));
            } else if index == 0 || was_joined {
                // An event, so that losing the link does not mark everything unread.
                self.event(index, format!("Disconnected: {reason}"));
            }
        }
    }

    /// Reports progress in reconnecting, out of the way of conversations.
    pub fn on_link(&mut self, text: impl AsRef<str>) {
        self.event(0, text);
    }

    /// Starts a new session on a new connection, keeping buffers and history.
    pub fn on_connected(&mut self) {
        self.connected = true;
        self.refused = false;
        self.echo = false;
        self.tags = false;
        self.edits = false;
        self.multiline = None;
        self.gathering = None;
        self.searches = false;
        self.searching.clear();
        self.finding = None;
        self.away_notify = false;
        self.absent.clear();
        self.aliases.clear();
        self.asked_who.clear();
        self.in_whois = false;
        self.account = None;
        self.offered_caps.clear();
        self.support = Support::default();
        self.keys_offered = false;
        self.new_keys = 0;
        // Anything still queued was meant for the old session.
        self.outgoing.clear();
        self.replaying = None;
        self.starting = None;
        self.nick = self.reclaim.as_ref().unwrap_or(&self.first_nick).clone();
        if std::mem::replace(&mut self.was_connected, true) {
            self.event(0, "Reconnected");
        } else {
            self.info(0, "Connected. Type /help for commands.");
        }
        self.register();
    }

    /// Whether the user asked to reconnect since the last call.
    pub fn take_reconnect(&mut self) -> bool {
        std::mem::take(&mut self.reconnect)
    }

    /// What the last key asked for, beyond this server.
    pub fn take_request(&mut self) -> Option<Request> {
        self.request.take()
    }

    /// Adds or removes a channel from those to join on connecting.
    fn want_channel(&mut self, name: &str, wanted: bool) {
        self.channels.retain(|c| !irc_eq(c, name));
        if wanted {
            self.channels.push(name.into());
        }
    }

    /// Joins the wanted channels, except those that our other devices have left,
    /// with as few messages as possible.
    fn join_channels(&mut self) {
        let restored = self.buffers.iter().position(|b| b.joined);
        let is_joined = |name: &String| self.find(name).is_some_and(|i| self.buffers[i].joined);
        let mut missing = self.channels.clone();
        missing.retain(|name| !is_joined(name));
        if self.returning && restored.is_some() {
            for name in std::mem::take(&mut missing) {
                self.want_channel(&name, false);
                self.rejoining.remove(&irc_lower(&name));
                if let Some(index) = self.find(&name) {
                    self.event(index, "You left this channel on another device");
                }
            }
        }
        if let Some(index) = restored.filter(|_| !self.returning && self.active == 0) {
            self.switch(index);
        }
        self.returning = true;

        // Those with a password each get a message of their own.
        let (locked, open): (Vec<String>, Vec<String>) = missing
            .into_iter()
            .partition(|name| self.passwords.contains_key(&irc_lower(name)));
        let mut batches: Vec<String> = Vec::new();
        for channel in open {
            match batches.last_mut() {
                Some(batch) if batch.len() + channel.len() < 400 => {
                    batch.push(',');
                    batch.push_str(&channel);
                }
                _ => batches.push(channel),
            }
        }
        for names in batches.into_iter().chain(locked) {
            let join = self.join_message(names);
            self.send(join);
        }
    }

    fn ignores(&self, nick: &str) -> bool {
        let key = irc_lower(nick);
        !irc_eq(nick, &self.nick)
            && (self.ignored.contains_key(&key) || self.aliases.contains_key(&key))
    }

    pub fn is_muted(&self, name: &str) -> bool {
        self.muted.contains_key(&irc_lower(name))
    }

    /// `/mute` and `/unmute`.
    fn mute(&mut self, name: &str, wanted: bool) {
        if name.is_empty() && self.active == 0 {
            let names: Vec<&str> = self.muted.values().map(String::as_str).collect();
            let text = if names.is_empty() {
                "No conversation is muted".into()
            } else {
                format!("Muted: {}", names.join(" "))
            };
            return self.info(self.active, text);
        }
        let name = if name.is_empty() {
            self.active_buffer().name.clone()
        } else {
            name.to_owned()
        };
        if self.is_muted(&name) == wanted {
            let state = if wanted { "already" } else { "not" };
            return self.error(format!("{name} is {state} muted"));
        }
        let text = if wanted {
            if let Some(index) = self.find(&name) {
                self.buffers[index].highlight = false;
            }
            self.muted.insert(irc_lower(&name), name.clone());
            format!("Nothing in {name} alerts you any more. /unmute {name} to undo this")
        } else {
            self.muted.remove(&irc_lower(&name));
            format!("You are alerted to {name} again")
        };
        self.info(self.active, text);
    }

    /// `/alert` and `/unalert`.
    fn change_alerts(&mut self, words: &str, wanted: bool) {
        if words.is_empty() {
            let all: Vec<&str> = self.alerts.values().map(String::as_str).collect();
            let text = if all.is_empty() {
                "You are alerted to your name only".into()
            } else {
                format!("You are alerted to: {}", all.join(", "))
            };
            return self.info(self.active, text);
        }
        let key = words.to_lowercase();
        if self.alerts.contains_key(&key) == wanted {
            let state = if wanted { "already" } else { "not" };
            return self.error(format!("'{words}' is {state} on the list"));
        }
        let text = if wanted {
            self.alerts.insert(key, words.into());
            format!("You will be alerted to '{words}'")
        } else {
            self.alerts.remove(&key);
            format!("You are no longer alerted to '{words}'")
        };
        self.info(self.active, text);
    }

    /// Whether a text has our name in it, or a word that we look out for.
    fn concerns(&self, text: &str) -> bool {
        mentions(text, &self.nick) || self.alerts.keys().any(|words| contains(text, words))
    }

    /// Once we cannot see them any more, anyone might take the other name of
    /// someone ignored.
    fn forget_alias(&mut self, nick: &str) {
        let key = irc_lower(nick);
        if !self.buffers.iter().any(|b| b.members.contains_key(&key)) {
            self.aliases.remove(&key);
        }
    }

    /// Adds (`+`) or removes (`-`) names on the server.
    fn monitor(&mut self, action: &str, names: &[String]) {
        if !self.support.monitor {
            return;
        }
        // As many as certainly fit a line.
        for names in names.chunks(10) {
            let message = Message::new("MONITOR").param(action);
            self.send(message.param(names.join(",")));
        }
    }

    fn on_monitored(&mut self, names: &str, online: bool) {
        for name in names.split(',') {
            let nick = name.split('!').next().unwrap_or_default();
            let Some((_, known)) = self.monitored.get_mut(&irc_lower(nick)) else {
                continue;
            };
            let before = known.replace(online);
            // That someone is not there yet is no news.
            if before == Some(online) || (before.is_none() && !online) {
                continue;
            }
            let state = if online { "online" } else { "offline" };
            self.info(self.active, format!("{nick} is {state}"));
        }
    }

    /// `/monitor` and `/unmonitor`.
    fn change_monitored(&mut self, nick: &str, wanted: bool) {
        if nick.is_empty() {
            let mut names = Vec::new();
            for (nick, online) in self.monitored.values() {
                let state = if *online == Some(true) {
                    " (online)"
                } else {
                    ""
                };
                names.push(format!("{nick}{state}"));
            }
            let text = if names.is_empty() {
                "You are not told about anyone".into()
            } else {
                format!("You are told about {}", names.join(", "))
            };
            return self.info(self.active, text);
        }
        if !is_valid_nick(nick) {
            return self.error(format!("'{nick}' is not a valid nickname"));
        }
        if !self.support.monitor {
            return self.error("This server does not offer that");
        }
        let key = irc_lower(nick);
        let names = [nick.to_owned()];
        if wanted && !self.monitored.contains_key(&key) {
            self.monitored.insert(key, (nick.into(), None));
            let text = format!("You will be told when {nick} comes and goes");
            self.info(self.active, text);
            self.monitor("+", &names);
        } else if !wanted && self.monitored.remove(&key).is_some() {
            self.info(self.active, format!("You are no longer told about {nick}"));
            self.monitor("-", &names);
        } else {
            let state = if wanted { "already" } else { "not" };
            self.error(format!("{nick} is {state} on the list"));
        }
    }

    fn ignore(&mut self, nick: &str) {
        if nick.is_empty() {
            let names: Vec<&str> = self.ignored.values().map(String::as_str).collect();
            let text = match names.join(" ") {
                names if names.is_empty() => "You ignore nobody".into(),
                names => format!("Ignored: {names}"),
            };
            return self.info(self.active, text);
        }
        if irc_eq(nick, &self.nick) {
            return self.error("You cannot ignore yourself");
        }
        self.ignored.insert(irc_lower(nick), nick.into());
        let text = format!("You no longer see what {nick} writes. /unignore {nick} to undo this");
        self.info(self.active, text);
    }

    fn unignore(&mut self, nick: &str) {
        if !self.ignores(nick) {
            return self.error(format!("{nick} is not ignored"));
        }
        let key = irc_lower(nick);
        let name = self.aliases.remove(&key).unwrap_or(key);
        self.ignored.remove(&name);
        self.info(self.active, format!("You see what {nick} writes again"));
    }

    fn join_message(&self, names: String) -> Message {
        let password = self.passwords.get(&irc_lower(&names)).cloned();
        let message = Message::new("JOIN").param(names);
        match password {
            Some(password) => message.param(password),
            None => message,
        }
    }

    pub fn on_message(&mut self, message: &Message) {
        if let Some(code) = message.numeric() {
            return self.on_numeric(code, message);
        }
        let from = message.prefix.as_ref().map_or("", |p| p.name.as_str());
        let is_me = irc_eq(from, &self.nick);
        let arg = |i| message.arg(i).unwrap_or_default();
        match message.command.to_ascii_uppercase().as_str() {
            "PING" => self.send(Message::new("PONG").trailing(arg(0))),
            "PONG" => {}
            "TAGMSG" => self.on_tags(message),
            "REDACT" => self.on_deleted(from, message),
            "BATCH" if arg(1) == MULTILINE => {
                if let Some(name) = arg(0).strip_prefix('+') {
                    let mut whole = Message::new("PRIVMSG").param(arg(2));
                    whole.prefix.clone_from(&message.prefix);
                    whole.tags.clone_from(&message.tags);
                    self.gathering = Some((name.into(), whole));
                }
            }
            "BATCH"
                if let Some((_, whole)) = self
                    .gathering
                    .take_if(|(name, _)| arg(0).strip_prefix('-') == Some(name)) =>
            {
                self.on_text(&whole);
            }
            "BATCH" if arg(1) == SEARCH => {
                self.finding = arg(0).strip_prefix('+').map(Into::into);
            }
            "BATCH"
                if self.finding.is_some()
                    && arg(0).strip_prefix('-') == self.finding.as_deref() =>
            {
                self.finding = None;
                self.show_found();
            }
            "BATCH" if arg(0).starts_with('-') => {
                if let Some(index) = self.replaying.take().filter(|&i| i < self.buffers.len()) {
                    self.event(index, "End of earlier messages");
                }
            }
            "BATCH" => {}
            "CAP" => self.on_cap(message),
            "AUTHENTICATE" => self.send_credentials(),
            "PRIVMSG" | "NOTICE" => {
                if !self.gather(message) {
                    self.on_text(message);
                }
            }
            "JOIN" => {
                let index = if is_me {
                    let index = self.open(arg(0), BufferKind::Channel);
                    self.buffers[index].joined = true;
                    self.buffers[index].members.clear();
                    self.want_channel(arg(0), true);
                    let key = irc_lower(arg(0));
                    let unasked = self.starting.as_ref().is_some_and(|s| !s.contains(&key));
                    if !self.rejoining.remove(&key) && !unasked {
                        self.switch(index);
                    }
                    index
                } else if let Some(index) = self.find(arg(0)) {
                    index
                } else {
                    return;
                };
                // If they are away, the server says so next.
                self.absent.remove(&irc_lower(from));
                self.add_member(index, from, "");
                let account = match arg(1) {
                    "" | "*" => String::new(),
                    account if irc_eq(account, from) => String::new(),
                    account => format!(" (logged in as {account})"),
                };
                let text = format!("{from} joined{account}");
                if is_me {
                    self.event(index, text);
                } else {
                    self.presence(index, &text, Presence::Joined(sanitize(from)));
                }
                if is_me && self.away_notify {
                    self.asked_who.insert(irc_lower(arg(0)));
                    self.send(Message::new("WHO").param(arg(0)));
                }
            }
            "PART" => {
                let Some(index) = self.find(arg(0)) else {
                    return;
                };
                if is_me {
                    return self.close(index);
                }
                self.buffers[index].members.remove(&irc_lower(from));
                self.forget_alias(from);
                let text = format!("{from} left{}", parenthesized(arg(1)));
                self.presence(index, &text, Presence::Left(sanitize(from)));
            }
            "KICK" => {
                let Some(index) = self.find(arg(0)) else {
                    return;
                };
                let victim = arg(1);
                let reason = parenthesized(arg(2));
                if irc_eq(victim, &self.nick) {
                    self.buffers[index].members.clear();
                    self.buffers[index].joined = false;
                    self.want_channel(arg(0), false);
                    let text = format!("You were kicked by {from}{reason}. /join to return");
                    self.note(index, LineKind::Error, text);
                } else {
                    self.buffers[index].members.remove(&irc_lower(victim));
                    self.forget_alias(victim);
                    self.event(index, format!("{victim} was kicked by {from}{reason}"));
                }
            }
            "AWAY" => self.set_absent(from, !arg(0).is_empty()),
            "ACCOUNT" => {
                let text = match arg(0) {
                    "*" => format!("{from} logged out"),
                    account => format!("{from} is now logged in as {account}"),
                };
                // The numerics have told us about our own login.
                for index in (1..self.buffers.len()).filter(|_| !is_me) {
                    if self.buffers[index].members.contains_key(&irc_lower(from)) {
                        self.event(index, &text);
                    }
                }
            }
            "QUIT" => {
                self.absent.remove(&irc_lower(from));
                let text = format!("{from} quit{}", parenthesized(arg(0)));
                for index in 0..self.buffers.len() {
                    if self.buffers[index]
                        .members
                        .remove(&irc_lower(from))
                        .is_some()
                    {
                        self.presence(index, &text, Presence::Left(sanitize(from)));
                    }
                }
                self.forget_alias(from);
                // The old session has finally timed out.
                if let Some(nick) = self.reclaim.clone().filter(|n| irc_eq(n, from)) {
                    self.send(Message::new("NICK").param(nick));
                }
            }
            "NICK" => self.on_nick(from, arg(0), is_me),
            "TOPIC" => {
                let Some(index) = self.find(arg(0)) else {
                    return;
                };
                self.buffers[index].topic = sanitize(arg(1));
                let text = if arg(1).is_empty() {
                    format!("{from} cleared the topic")
                } else {
                    format!("{from} changed the topic to: {}", arg(1))
                };
                self.event(index, text);
            }
            "MODE" => {
                let modes = message.params.get(1..).unwrap_or_default();
                match self.find(arg(0)) {
                    Some(index) => {
                        self.apply_modes(index, modes);
                        self.event(index, format!("{from} set mode {}", modes.join(" ")));
                    }
                    None => self.event(0, format!("Your mode is now {}", modes.join(" "))),
                }
            }
            "INVITE" if self.ignores(from) => {}
            "INVITE" if !irc_eq(arg(0), &self.nick) => {
                let index = self.find(arg(1)).unwrap_or(0);
                self.event(index, format!("{from} invited {}", arg(0)));
            }
            "SETNAME" if is_me => {
                let text = format!("Your real name is now {}", arg(0));
                self.info(self.active, text);
            }
            "SETNAME" => {}
            "INVITE" => {
                let text = format!("{from} invited you to {0}. /join {0} to accept", arg(1));
                self.info(self.active, text);
            }
            "REGISTER" if arg(0) == "SUCCESS" => {
                let account = arg(1);
                let text =
                    format!("Account {account} created. Next time, start with --account {account}");
                self.info(self.active, text);
                // From now on, log in when reconnecting.
                self.login = self.new_password.take().map(|password| Login {
                    account: account.into(),
                    password,
                });
            }
            "PASSWD" if arg(0) == "CONTINUE" => {
                // That was the current password.
                self.new_password = None;
                self.info(self.active, "Now enter /passwd with your new password");
            }
            "PASSWD" if arg(0) == "SUCCESS" => {
                self.info(self.active, "Password changed");
                if let (Some(login), Some(password)) = (&mut self.login, self.new_password.take()) {
                    login.password = password;
                }
            }
            "NOTE" => {
                let text = message.params.last().map_or("", String::as_str);
                self.info(self.active, text);
            }
            "KEYS" => self.on_keys(message),
            "ENCRYPTED" => self.on_encrypted(message),
            "FAIL" if arg(0) == "ENCRYPTED" => {
                let text = message.params.last().map_or("", String::as_str);
                self.on_encrypted_refused(arg(1), arg(2), text);
            }
            "FAIL" if arg(0) == "KEYS" && matches!(arg(2), "LIST" | "GET") => {
                let text = message.params.last().map_or("", String::as_str);
                self.on_keys_refused(text);
            }
            "UPLOAD" => {
                self.allow_image(Some(arg(0)));
            }
            "FAIL" if arg(0) == "SEARCH" => {
                let text = message.params.last().map_or("", String::as_str);
                self.error(format!("The server did not search: {text}"));
                self.show_found();
            }
            "FAIL" => {
                if matches!(arg(0), "REGISTER" | "PASSWD") {
                    self.new_password = None;
                }
                if arg(0) == "UPLOAD" {
                    self.allow_image(None);
                }
                self.error(message.params.last().map_or("", String::as_str));
            }
            "ERROR" => {
                // Another of our own clients has taken over. Coming back would
                // replace it in turn, and so on without end.
                self.refused |= arg(0).starts_with("Replaced by");
                // The password we have is no longer right.
                self.refused |= arg(0) == "Password changed";
                // A moderator's decision is not to be undone by a timer.
                self.refused |= ["Killed by", "Banned"]
                    .iter()
                    .any(|r| arg(0).starts_with(r));
                self.note(0, LineKind::Error, arg(0));
            }
            _ => self.info(
                0,
                format!("{} {}", message.command, message.params.join(" ")),
            ),
        }
    }

    fn on_cap(&mut self, message: &Message) {
        let arg = |i| message.arg(i).unwrap_or_default();
        match arg(1).to_ascii_uppercase().as_str() {
            "LS" => {
                // `CAP * LS * :...` means more lines follow.
                let more = arg(2) == "*" && message.params.len() > 3;
                let list = if more { arg(3) } else { arg(2) };
                for limit in list
                    .split([' ', '=', ','])
                    .zip(list.split([' ', '=', ',']).skip(1))
                {
                    match (limit.0, limit.1.parse()) {
                        ("max-bytes", Ok(bytes)) => self.limits.0 = bytes,
                        ("max-lines", Ok(lines)) => self.limits.1 = lines,
                        _ => {}
                    }
                }
                // Drop values, as in `sasl=PLAIN`.
                let names = list.split_whitespace().filter_map(|c| c.split('=').next());
                self.offered_caps.extend(names.map(str::to_owned));
                if more {
                    return;
                }
                if list.split_whitespace().any(|c| c.starts_with("sts=")) && !self.private {
                    self.info(
                        0,
                        "This server asks for encrypted connections: start with --tls",
                    );
                }
                let offered = |cap: &&str| self.offered_caps.iter().any(|o| o == cap);
                let sasl = self.login.as_ref().map(|_| "sasl");
                let wanted: Vec<&str> = WANTED_CAPS
                    .into_iter()
                    .chain(sasl)
                    .filter(offered)
                    .collect();
                if sasl.is_some() && !wanted.contains(&"sasl") {
                    self.error("Not logged in: the server does not offer logins here");
                }
                if wanted.is_empty() {
                    self.send(Message::new("CAP").param("END"));
                } else {
                    let request = Message::new("CAP").param("REQ").trailing(wanted.join(" "));
                    self.send(request);
                }
            }
            verdict @ ("ACK" | "NAK") => {
                let granted = |cap| verdict == "ACK" && arg(2).split_whitespace().any(|c| c == cap);
                self.echo |= granted("echo-message");
                self.tags |= granted("message-tags");
                self.edits |= granted("relayirc/edit");
                if [MULTILINE, "batch", "message-tags"]
                    .into_iter()
                    .all(granted)
                {
                    self.multiline = Some(self.limits);
                }
                self.searches |= granted(SEARCH);
                self.away_notify |= granted("away-notify");
                if granted("sasl") {
                    self.send(Message::new("AUTHENTICATE").param("PLAIN"));
                } else {
                    self.end_negotiation();
                }
            }
            _ => {}
        }
    }

    fn end_negotiation(&mut self) {
        if !self.registered {
            self.send(Message::new("CAP").param("END"));
        }
    }

    /// Answers the server's `AUTHENTICATE +` with the credentials.
    fn send_credentials(&mut self) {
        let Some(Login { account, password }) = &self.login else {
            return;
        };
        let response = BASE64.encode(format!("\0{account}\0{password}"));
        let mut rest = response.as_str();
        // Sent in pieces of 400. The first shorter one, if need be empty, marks
        // the end.
        loop {
            let (chunk, tail) = rest.split_at(rest.len().min(400));
            let data = if chunk.is_empty() { "+" } else { chunk };
            self.outgoing.push(Message::new("AUTHENTICATE").param(data));
            if chunk.len() < 400 {
                return;
            }
            rest = tail;
        }
    }

    /// Adds a line to the message being received, if it belongs to that.
    fn gather(&mut self, message: &Message) -> bool {
        let tag = |key| message.tags.iter().find(|tag| tag.key == key);
        let Some((name, whole)) = &mut self.gathering else {
            return false;
        };
        if tag("batch").is_none_or(|tag| tag.value != *name) {
            return false;
        }
        whole.command.clone_from(&message.command);
        let text = message.arg(1).unwrap_or_default();
        match whole.params.get_mut(1) {
            Some(before) => {
                if tag(CONCAT).is_none() {
                    before.push('\n');
                }
                before.push_str(text);
            }
            None => whole.params.push(text.into()),
        }
        true
    }

    fn on_text(&mut self, message: &Message) {
        let (Some(target), Some(text)) = (message.arg(0), message.arg(1)) else {
            return;
        };
        let tag = |key| {
            let tag = message.tags.iter().find(|tag| tag.key == key);
            tag.map(|tag| tag.value.as_str())
        };
        if self.finding.is_some() && tag("batch") == self.finding.as_deref() {
            return self.on_found(message, target, text);
        }
        // After a lost connection the server repeats what may not have arrived.
        if tag("msgid").is_some_and(|id| !self.is_new(id)) {
            return;
        }
        let notice = message.command.eq_ignore_ascii_case("NOTICE");
        let time = time_of(message);
        let from = match &message.prefix {
            Some(prefix) => prefix.name.clone(),
            None => self.server.clone(),
        };
        let from_server = message.prefix.as_ref().is_none_or(|p| p.user.is_none());
        let is_me = irc_eq(&from, &self.nick);
        if !from_server && self.ignores(&from) {
            return;
        }

        let changed = tag("+draft/edit").filter(|_| self.edits);
        let live = tag("batch").is_none();
        let mut edited = tag("relayirc/edited").and_then(|id| id.parse().ok());
        if let Some(id) = changed {
            let change = tag("msgid").and_then(|id| id.parse().ok()).unwrap_or(1);
            let talk = if is_me || target.starts_with(['#', '&']) {
                target
            } else {
                &from
            };
            let index = self.find(talk);
            // If the user has been told the old text before this program was
            // started, the new one is shown like a message.
            if index.is_some_and(|index| self.edit_line(index, id, text, change)) || live {
                return;
            }
            edited = Some(change);
        }

        let index = if target.starts_with(['#', '&']) {
            self.open(target, BufferKind::Channel)
        } else if notice && from_server {
            0
        } else if is_me {
            self.open(target, BufferKind::Query)
        } else if notice {
            // A notice is not worth opening a conversation for.
            self.find(&from).unwrap_or(self.active)
        } else {
            self.open(&from, BufferKind::Query)
        };
        if tag("batch").is_some() && self.replaying.is_none() {
            self.replaying = Some(index);
            self.event(index, "Earlier messages:");
        }
        self.buffers[index].typing.remove(&irc_lower(&from));
        let incoming = Incoming {
            time,
            from: &from,
            text,
            notice,
            id: changed.or(tag("msgid")).unwrap_or_default(),
            // The second is the name from before the standard was final.
            reply: tag("+reply").or(tag("+draft/reply")).unwrap_or_default(),
            edited: edited.unwrap_or(0),
            live,
        };
        self.show_text(index, &incoming);
        let private = !target.starts_with(['#', '&']) && !notice && live;
        let other = if is_me { target } else { &from };
        if private && self.device.is_some() && self.must_encrypt(other) {
            let text = "The message above was not encrypted. The server could read or change it";
            self.note(index, LineKind::Error, text);
        }
    }

    /// Gives a message a new text. False if it is not here.
    fn edit_line(&mut self, index: usize, id: &str, text: &str, change: i64) -> bool {
        let Some(line) = self.buffers[index].line_mut(id) else {
            return false;
        };
        // Stored changes may arrive after newer ones.
        if !line.deleted && line.edited < change {
            let action = action(text);
            line.kind = match action {
                Some(_) => LineKind::Action,
                None => LineKind::Message,
            };
            line.text.truncate(line.quote);
            let (text, spans) = format::read(action.unwrap_or(text));
            line.spans = shifted(spans, line.quote);
            line.text.push_str(&text);
            line.edited = change;
        }
        true
    }

    fn on_deleted(&mut self, from: &str, message: &Message) {
        let arg = |i| message.arg(i).unwrap_or_default();
        let target = arg(0);
        let name = if irc_eq(from, &self.nick) || target.starts_with(['#', '&']) {
            target
        } else {
            from
        };
        let Some(index) = self.find(name) else {
            return;
        };
        if let Some(line) = self.buffers[index].line_mut(arg(1)) {
            let by = if irc_eq(from, &line.from) {
                String::new()
            } else {
                format!(" by {from}")
            };
            line.text = sanitize(&format!("Deleted{by}{}", parenthesized(arg(2))));
            line.quote = 0;
            line.spans.clear();
            line.highlight = false;
            line.deleted = true;
        }
    }

    /// Handles a message without text: a reaction, or that someone is typing.
    fn on_tags(&mut self, message: &Message) {
        let tag = |key| {
            let tag = message.tags.iter().rfind(|tag| tag.key == key);
            tag.map(|tag| tag.value.as_str())
        };
        let (Some(target), Some(prefix)) = (message.arg(0), &message.prefix) else {
            return;
        };
        let from = prefix.name.as_str();
        let is_me = irc_eq(from, &self.nick);
        let name = if is_me || target.starts_with(['#', '&']) {
            target
        } else {
            from
        };
        // Neither is worth opening a conversation for.
        let Some(index) = self.find(name).filter(|_| !self.ignores(from)) else {
            return;
        };
        if let Some(state) = tag("+typing").filter(|_| !is_me) {
            let typing = &mut self.buffers[index].typing;
            if state == "active" {
                let until = Instant::now() + 2 * TYPING_EVERY;
                typing.insert(irc_lower(from), (sanitize(from), until));
            } else {
                typing.remove(&irc_lower(from));
            }
        }
        let Some(id) = tag("+reply").or(tag("+draft/reply")) else {
            return;
        };
        let (emoji, added) = match (tag("+draft/react"), tag("+draft/unreact")) {
            (Some(emoji), _) => (emoji, true),
            (None, Some(emoji)) => (emoji, false),
            (None, None) => return,
        };
        if is_me {
            let reaction = (id.to_owned(), emoji.to_owned());
            if added {
                self.reactions.insert(reaction);
            } else {
                self.reactions.remove(&reaction);
            }
        }
        let emoji: String = emoji.graphemes(true).take(16).collect();
        let about = self.buffers[index].line(id).map_or_else(
            || "an earlier message".into(),
            |line| format!("{}: {}", line.from, shorten(&line.preview())),
        );
        let text = if added {
            format!("{from} reacted {emoji} to {about}")
        } else {
            format!("{from} took back {emoji} from {about}")
        };
        self.event(index, text);
    }

    /// Who is typing in the active buffer.
    pub fn typing(&self) -> Vec<&str> {
        let now = Instant::now();
        let typing = self.active_buffer().typing.values();
        typing
            .filter(|(_, until)| *until > now)
            .map(|(nick, _)| nick.as_str())
            .collect()
    }

    /// Tells others that the user is typing, or has stopped.
    fn tell_typing(&mut self) {
        let index = self.active;
        let buffer = &self.buffers[index];
        if !self.tags || !(buffer.joined || buffer.kind == BufferKind::Query) {
            return;
        }
        let text = self.input.text.trim_start();
        // Commands are nobody's business.
        let command = text.starts_with('/') && !text.starts_with("//");
        let active = self.tell_typing && !text.is_empty() && !command;
        let state = match buffer.told_typing {
            Some(told) if active && told.elapsed() < TYPING_EVERY => return,
            None if !active => return,
            _ if active => "active",
            _ => "done",
        };
        let mut message = Message::new("TAGMSG").param(buffer.name.clone());
        message.tags.push(Tag::new("+typing", state));
        self.buffers[index].told_typing = active.then(Instant::now);
        self.send(message);
    }

    /// Whether to ring the bell, once.
    pub fn take_bell(&mut self) -> bool {
        std::mem::take(&mut self.ringing)
    }

    fn react(&mut self, emoji: &str, nick: &str) {
        let buffer = self.active_buffer();
        let Some(line) = buffer.latest(nick, &self.nick).filter(|_| self.tags) else {
            return self.error("There is no message to react to");
        };
        let reaction = (line.id.clone(), emoji.to_owned());
        let key = if self.reactions.contains(&reaction) {
            "+draft/unreact"
        } else {
            "+draft/react"
        };
        let mut message = Message::new("TAGMSG").param(buffer.name.clone());
        message.tags.push(Tag::new("+reply", reaction.0));
        message.tags.push(Tag::new(key, reaction.1));
        self.send(message);
    }

    fn reply(&mut self, nick: &str, text: &str) {
        let line = self.active_buffer().latest(nick, &self.nick);
        match line.filter(|_| self.tags).map(|line| line.id.clone()) {
            Some(id) => self.say_here(text, false, &id),
            None => self.error(format!("There is no message of {nick} to answer")),
        }
    }

    /// Looks for words in the conversation in view, or everywhere: here, and on
    /// the server.
    fn search(&mut self, input: &str) {
        let mut nick = "";
        let mut words = Vec::new();
        for word in input.split_whitespace() {
            match word.strip_prefix("from:").filter(|nick| !nick.is_empty()) {
                Some(name) => nick = name,
                None => words.push(word),
            }
        }
        let wanted: Vec<String> = words.iter().map(|word| word.to_lowercase()).collect();
        let buffer = self.active_buffer();
        let everywhere = buffer.kind == BufferKind::Server;
        let mut found = HashMap::new();
        for buffer in self
            .buffers
            .iter()
            .filter(|b| everywhere || b.name == buffer.name)
        {
            for (index, line) in buffer.lines.iter().enumerate() {
                let text = &line.text[line.quote..];
                let lower = text.to_lowercase();
                if line.from.is_empty()
                    || line.deleted
                    || !nick.is_empty() && !irc_eq(&line.from, nick)
                    || !wanted.iter().all(|word| lower.contains(word))
                {
                    continue;
                }
                let key = if line.id.is_empty() {
                    format!("{} {index}", buffer.name)
                } else {
                    line.id.clone()
                };
                let message = Found {
                    time: line.time,
                    place: buffer.name.clone(),
                    from: line.from.clone(),
                    text: line.preview(),
                };
                found.insert(key, message);
            }
        }
        let mut query = Vec::new();
        for (key, value) in [("from", nick), ("text", &words.join(" "))] {
            if !value.is_empty() {
                query.push(Tag::new(key, value));
            }
        }
        if !everywhere {
            query.push(Tag::new("in", buffer.name.clone()));
        }
        let kept = everywhere || buffer.joined || buffer.kind == BufferKind::Query;
        query.push(Tag::new("limit", MAX_FOUND.to_string()));
        self.searching.push_back(Search {
            input: input.into(),
            found,
        });
        let mut attributes = String::new();
        for tag in query {
            if !attributes.is_empty() {
                attributes.push(';');
            }
            if tag.encode(&mut attributes).is_err() {
                self.searching.pop_back();
                return self.error("This cannot be searched for");
            }
        }
        // The server must not learn the words either.
        let secret = !everywhere && self.must_encrypt(&self.active_buffer().name);
        if self.searches && self.account.is_some() && kept && !secret {
            self.send(Message::new("SEARCH").param(attributes));
        } else {
            self.show_found();
        }
    }

    fn on_found(&mut self, message: &Message, target: &str, text: &str) {
        let from = message.prefix.as_ref().map_or("", |p| p.name.as_str());
        let id = message.tags.iter().find(|tag| tag.key == "msgid");
        let Some(id) = id.filter(|_| !self.ignores(from)) else {
            return;
        };
        let private = !target.starts_with(['#', '&']) && !irc_eq(from, &self.nick);
        let (text, spans) = format::read(action(text).unwrap_or(text));
        let found = Found {
            time: time_of(message),
            place: sanitize(if private { from } else { target }),
            from: sanitize(from),
            text: format::veiled(&text, &spans),
        };
        if let Some(search) = self.searching.front_mut() {
            search.found.entry(id.value.clone()).or_insert(found);
        }
    }

    /// Shows the result of the search that was asked for first.
    fn show_found(&mut self) {
        let Some(Search { input, found }) = self.searching.pop_front() else {
            return;
        };
        let mut found: Vec<Found> = found.into_values().collect();
        found.sort_by_key(|message| message.time);
        let skipped = found.len().saturating_sub(MAX_FOUND);
        let count = match found.len() - skipped {
            0 => "No messages".into(),
            1 => "1 message".into(),
            count if count == MAX_FOUND => format!("The latest {count} messages"),
            count => format!("{count} messages"),
        };
        self.info(self.active, format!("{count} for \"{input}\""));
        for message in &found[skipped..] {
            let time = message.time.format("%m-%d %H:%M");
            let Found {
                place, from, text, ..
            } = message;
            self.info(self.active, format!("  {time} {place} <{from}> {text}"));
        }
    }

    /// Gives the user's latest message in view a new text.
    fn edit(&mut self, text: &str) {
        let buffer = self.active_buffer();
        let Some(line) = buffer.latest_own().filter(|_| self.edits) else {
            return self.error("There is no message that you can change");
        };
        let action = line.kind == LineKind::Action;
        let (target, tag) = (buffer.name.clone(), Tag::new("+draft/edit", &line.id));
        let text = trim_lines(text);
        let text = if action {
            text.replace('\n', " ")
        } else {
            text.to_owned()
        };
        self.post(&target, &format::write(&text), action, Some(tag));
    }

    /// Deletes the latest message in view of the user, or of someone else if the
    /// server allows that.
    fn delete(&mut self, nick: &str) {
        let buffer = self.active_buffer();
        let line = if nick.is_empty() {
            buffer.latest_own()
        } else {
            buffer.latest(nick, &self.nick)
        };
        let deletes = |cap: &String| cap == "draft/message-redaction";
        let Some(line) = line.filter(|_| self.offered_caps.iter().any(deletes)) else {
            return self.error("There is no message that you can delete");
        };
        let message = Message::new("REDACT").param(buffer.name.clone());
        let message = message.param(line.id.clone());
        self.send(message);
    }

    /// Remembers a message ID. False if it was known already.
    fn is_new(&mut self, id: &str) -> bool {
        if !self.ids.insert(id.into()) {
            return false;
        }
        self.id_order.push_back(id.into());
        if self.id_order.len() > MAX_IDS
            && let Some(oldest) = self.id_order.pop_front()
        {
            self.ids.remove(&oldest);
        }
        true
    }

    fn show_text(
        &mut self,
        index: usize,
        &Incoming {
            time,
            from,
            text,
            notice,
            id,
            reply,
            edited,
            live,
        }: &Incoming,
    ) {
        let (kind, text) = match action(text) {
            Some(text) => (LineKind::Action, text),
            None if notice => (LineKind::Notice, text),
            None => (LineKind::Message, text),
        };
        let (text, spans) = format::read(text);
        let day = time.date_naive();
        if std::mem::replace(&mut self.buffers[index].day, day) != day {
            self.event(index, day.format("%A, %-d %B %Y").to_string());
        }
        let private = self.buffers[index].kind == BufferKind::Query;
        let original = self.buffers[index].line(reply);
        let to_us = original.is_some_and(|line| irc_eq(&line.from, &self.nick));
        let highlight =
            !irc_eq(from, &self.nick) && !notice && (private || to_us || self.concerns(&text));
        let about = match original {
            Some(line) => format!("[re {}: {}] ", line.from, shorten(&line.preview())),
            None => String::new(),
        };
        let watched = self.focused && index == self.active;
        let muted = self.is_muted(&self.buffers[index].name);
        if highlight && live && self.bell && !watched && !muted {
            self.ringing = true;
        }
        let line = Line {
            time,
            kind,
            from: sanitize(from),
            quote: about.len(),
            spans: shifted(spans, about.len()),
            text: about + &text,
            presence: None,
            highlight,
            id: id.into(),
            own: irc_eq(from, &self.nick),
            edited,
            deleted: false,
        };
        self.push(index, line);
    }

    fn on_nick(&mut self, from: &str, to: &str, is_me: bool) {
        let text = if is_me {
            self.nick = to.into();
            // Either this is the one, or the user has chosen another.
            self.reclaim = None;
            format!("You are now known as {to}")
        } else {
            format!("{from} is now known as {to}")
        };
        if is_me {
            self.event(0, &text);
        }
        if !is_me && self.ignores(from) {
            let key = irc_lower(from);
            let name = self.aliases.remove(&key).unwrap_or(key);
            if !self.ignored.contains_key(&irc_lower(to)) {
                self.aliases.insert(irc_lower(to), name);
            }
        }
        if self.absent.remove(&irc_lower(from)) {
            self.absent.insert(irc_lower(to));
        }
        // These stay with the account, whatever name it uses.
        let encrypted = !is_me && self.must_encrypt(from);
        if encrypted && let Some(index) = self.find(from) {
            self.event(index, format!("{text}. This conversation stays here"));
        }
        for image in self.sharing.iter_mut().filter(|_| !encrypted) {
            // Not to whoever takes the old name.
            if irc_eq(&image.target, from) {
                image.target = to.into();
            }
        }
        for index in 1..self.buffers.len() {
            let buffer = &mut self.buffers[index];
            let member = buffer.members.remove(&irc_lower(from));
            let conversation =
                buffer.kind == BufferKind::Query && irc_eq(&buffer.name, from) && !encrypted;
            if conversation {
                buffer.name = to.into();
                if self.muted.remove(&irc_lower(from)).is_some() {
                    self.muted.insert(irc_lower(to), to.into());
                }
            }
            if let Some(member) = &member {
                self.add_member(index, to, &member.status);
            }
            if is_me && member.is_some() {
                self.event(index, &text);
            } else if member.is_some() || conversation {
                let presence = Presence::Renamed(sanitize(from), sanitize(to));
                self.presence(index, &text, presence);
            }
        }
    }

    fn set_absent(&mut self, nick: &str, absent: bool) {
        let key = irc_lower(nick);
        if absent {
            self.absent.insert(key);
        } else {
            self.absent.remove(&key);
            // Show the next away message even if it is the same.
            if let Some(index) = self.find(nick) {
                self.buffers[index].away.clear();
            }
        }
    }

    fn add_member(&mut self, index: usize, nick: &str, status: &str) {
        let member = Member {
            nick: sanitize(nick),
            status: status.into(),
        };
        self.buffers[index].members.insert(irc_lower(nick), member);
    }

    /// Tracks operator and voice changes in the member list.
    fn apply_modes(&mut self, index: usize, modes: &[String]) {
        let Some((letters, params)) = modes.split_first() else {
            return;
        };
        let mut params = params.iter();
        let mut adding = true;
        for letter in letters.chars() {
            if matches!(letter, '+' | '-') {
                adding = letter == '+';
                continue;
            }
            let status = self
                .support
                .status
                .iter()
                .find(|(l, _)| *l == letter)
                .copied();
            let Some((_, symbol)) = status else {
                if self.support.always_param.contains(letter)
                    || (adding && self.support.set_param.contains(letter))
                {
                    let param = params.next();
                    let key = irc_lower(&self.buffers[index].name);
                    if letter == 'k' && !adding {
                        self.passwords.remove(&key);
                    } else if letter == 'k'
                        && let Some(password) = param.filter(|p| *p != "*")
                    {
                        self.passwords.insert(key, password.clone());
                    }
                }
                continue;
            };
            let Some(member) = params
                .next()
                .and_then(|nick| self.buffers[index].members.get_mut(&irc_lower(nick)))
            else {
                continue;
            };
            let mut held: Vec<char> = member.status.chars().filter(|&c| c != symbol).collect();
            if adding {
                held.push(symbol);
            }
            held.sort_by_key(|&c| self.support.rank(Some(c)));
            member.status = held.into_iter().collect();
        }
    }

    fn on_numeric(&mut self, code: u16, message: &Message) {
        let arg = |i| message.arg(i).unwrap_or_default();
        // The first parameter of every numeric is our own nickname.
        let rest = message.params.get(1..).unwrap_or_default();
        match code {
            RPL_WELCOME => {
                self.registered = true;
                // Not what we asked for: it is the name our other devices use.
                let given = !irc_eq(&self.nick, arg(0));
                self.nick = arg(0).into();
                self.info(0, arg(1));
                self.reclaim
                    .take_if(|nick| given || irc_eq(nick, &self.nick));
                let nick = self.reclaim.as_ref().unwrap_or(&self.first_nick).clone();
                // Owning the nickname, we need not wait for it to be free.
                if !given
                    && !irc_eq(&nick, &self.nick)
                    && self.account.as_ref().is_some_and(|a| irc_eq(a, &nick))
                {
                    self.send(Message::new("NICK").param(nick));
                }
                if let Some(reason) = &self.away {
                    self.send(Message::new("AWAY").trailing(reason.clone()));
                }
                let keys = |names: &[String]| names.iter().map(|c| irc_lower(c)).collect();
                let mut known = self.channels.clone();
                known.retain(|name| self.find(name).is_some());
                self.rejoining = keys(&known);
                if self.account.is_some() {
                    self.starting = Some(keys(&self.channels));
                } else {
                    self.join_channels();
                }
            }
            RPL_ENDOFMOTD | ERR_NOMOTD => {
                let names: Vec<String> = self.monitored.values().map(|(n, _)| n.clone()).collect();
                self.monitor("+", &names);
                if self.starting.is_some() {
                    self.join_channels();
                    self.starting = None;
                }
            }
            RPL_CHANNELMODEIS => {
                if let Some(index) = self.find(arg(1)) {
                    self.apply_modes(index, message.params.get(2..).unwrap_or_default());
                }
                self.info(self.active, rest.join(" "));
            }
            ERR_BADCHANNELKEY => {
                let name = arg(1);
                self.passwords.remove(&irc_lower(name));
                let index = self.find(name).unwrap_or(self.active);
                let text = format!("{name} needs the right password: /join {name} <password>");
                self.note(index, LineKind::Error, text);
            }
            RPL_MONONLINE | RPL_MONOFFLINE => {
                self.on_monitored(arg(1), code == RPL_MONONLINE);
            }
            RPL_ISUPPORT => {
                rest.iter().for_each(|token| self.support.learn(token));
                self.offer_keys();
            }
            RPL_NAMREPLY => {
                let Some(index) = self.find(arg(2)) else {
                    return;
                };
                if std::mem::take(&mut self.buffers[index].names_complete) {
                    self.buffers[index].members.clear();
                }
                for name in arg(3).split_whitespace() {
                    let symbol = |c| self.support.status.iter().any(|&(_, s)| s == c);
                    let nick = name.trim_start_matches(symbol);
                    let status = &name[..name.len() - nick.len()];
                    self.add_member(index, nick, status);
                }
            }
            RPL_ENDOFNAMES => {
                if let Some(index) = self.find(arg(1)) {
                    self.buffers[index].names_complete = true;
                }
            }
            RPL_TOPIC => match self.find(arg(1)) {
                Some(index) => {
                    self.buffers[index].topic = sanitize(arg(2));
                    self.event(index, format!("Topic: {}", arg(2)));
                }
                None => self.info(self.active, format!("Topic of {}: {}", arg(1), arg(2))),
            },
            RPL_TOPICWHOTIME | RPL_CREATIONTIME | RPL_ENDOFSTATS | RPL_ENDOFAUTOOPLIST
            | RPL_LISTSTART | RPL_LISTEND => {}
            RPL_INVITELIST | RPL_EXCEPTLIST | RPL_BANLIST => {
                self.masks += 1;
                let what = match code {
                    RPL_INVITELIST => "may join uninvited",
                    RPL_EXCEPTLIST => "is exempt from bans",
                    _ => "is banned",
                };
                let by = match arg(3).split('!').next().unwrap_or_default() {
                    "" => String::new(),
                    nick => format!(" (set by {nick})"),
                };
                let index = self.find(arg(1)).unwrap_or(self.active);
                self.info(index, format!("{} {what}{by}", arg(2)));
            }
            RPL_ENDOFINVITELIST | RPL_ENDOFEXCEPTLIST | RPL_ENDOFBANLIST => {
                if std::mem::take(&mut self.masks) == 0 {
                    let index = self.find(arg(1)).unwrap_or(self.active);
                    self.info(index, format!("This list of {} is empty", arg(1)));
                }
            }
            RPL_WHOREPLY if self.asked_who.contains(&irc_lower(arg(1))) => {
                self.set_absent(arg(5), arg(6).starts_with('G'));
            }
            RPL_ENDOFWHO => {
                self.asked_who.remove(&irc_lower(arg(1)));
            }
            // In reply to a private message. Once is enough for each reason.
            RPL_AWAY if !self.in_whois => {
                self.absent.insert(irc_lower(arg(1)));
                let text = format!("{} is away: {}", arg(1), arg(2));
                match self.find(arg(1)) {
                    Some(index) if self.buffers[index].away == arg(2) => {}
                    Some(index) => {
                        self.buffers[index].away = arg(2).into();
                        self.event(index, text);
                    }
                    None => self.info(self.active, text),
                }
            }
            RPL_AWAY => self.info(self.active, format!("{} is away: {}", arg(1), arg(2))),
            RPL_WHOISUSER => {
                self.in_whois = true;
                self.info(self.active, rest.join(" "));
            }
            RPL_ENDOFWHOIS => self.in_whois = false,
            RPL_WHOISACCOUNT => {
                let text = format!("{} is logged in as {}", arg(1), arg(2));
                self.info(self.active, text);
            }
            RPL_LIST => {
                let text = format!("{} ({} users) {}", arg(1), arg(2), arg(3));
                self.info(self.active, text);
            }
            RPL_LOGGEDIN => {
                self.account = Some(arg(2).into());
                self.info(0, arg(3));
                self.offer_keys();
            }
            RPL_SASLSUCCESS => self.end_negotiation(),
            ERR_SASLFAIL | ERR_SASLTOOLONG | ERR_SASLABORTED => {
                self.error(format!("Not logged in: {}", arg(1)));
                self.end_negotiation();
            }
            ERR_PASSWDMISMATCH => {
                self.refused = true;
                self.error(rest.join(" "));
            }
            ERR_NICKNAMEINUSE if !self.registered => {
                let taken = arg(1).to_owned();
                let next = format!("{}_", truncate_utf8(&taken, 25));
                // A name this long cannot grow any further.
                if next.len() <= taken.len() {
                    return self.error("Nickname is in use. Choose another with /nick");
                }
                self.info(0, format!("{taken} is in use, trying {next}"));
                self.nick.clone_from(&next);
                self.send(Message::new("NICK").param(next));
            }
            ERR_UNKNOWNCOMMAND if !self.registered => {} // a server without CAP
            400..=599 => {
                let index = rest
                    .iter()
                    .find_map(|param| self.find(param))
                    .unwrap_or(self.active);
                self.note(index, LineKind::Error, rest.join(" "));
            }
            // The welcome banner, until a channel or command is in view.
            0..=99 | 250..=269 | 372 | 375 => self.info(0, rest.join(" ")),
            _ => self.info(self.active, rest.join(" ")),
        }
    }

    // --- Keyboard ---------------------------------------------------------

    pub fn on_paste(&mut self, text: &str) {
        // A paste never sends by itself. Terminals send newlines as returns.
        self.completion = None;
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        self.input
            .insert(format::read(&text).0.trim_end_matches('\n'));
    }

    /// `page` is the number of lines PageUp and PageDown move by.
    pub fn on_key(&mut self, key: KeyEvent, page: usize) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code != KeyCode::Tab {
            self.completion = None;
        }
        let before = self.input.text.clone();
        match key.code {
            KeyCode::Char('c') if ctrl => self.quit(""),
            KeyCode::Char('n') if ctrl => self.switch((self.active + 1) % self.buffers.len()),
            KeyCode::Char('p') if ctrl => {
                self.switch((self.active + self.buffers.len() - 1) % self.buffers.len());
            }
            KeyCode::Char('a') if ctrl => self.input.cursor = 0,
            KeyCode::Char('e') if ctrl => self.input.cursor = self.input.text.len(),
            KeyCode::Char('u') if ctrl => self.input.delete_back_to(0),
            KeyCode::Char('w') if ctrl => self.input.delete_back_to(self.input.word_start()),
            KeyCode::Char(c) if !ctrl && !c.is_control() => {
                self.input.insert(c.encode_utf8(&mut [0; 4]));
            }
            KeyCode::Backspace => self.input.delete_back_to(self.input.previous()),
            KeyCode::Delete => {
                let end = self.input.next();
                self.input.text.drain(self.input.cursor..end);
            }
            KeyCode::Left => self.input.cursor = self.input.previous(),
            KeyCode::Right => self.input.cursor = self.input.next(),
            KeyCode::Home => self.input.cursor = 0,
            KeyCode::End => self.input.cursor = self.input.text.len(),
            KeyCode::Up => self.browse_history(true),
            KeyCode::Down => self.browse_history(false),
            KeyCode::PageUp => {
                self.buffers[self.active].scroll_up(page);
            }
            KeyCode::PageDown => {
                self.buffers[self.active].scroll_down(page);
            }
            KeyCode::Tab => self.complete(),
            KeyCode::Enter
                if key
                    .modifiers
                    .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) =>
            {
                self.input.insert("\n");
            }
            // What terminals make of Ctrl+Enter, if anything.
            KeyCode::Char('j') if ctrl => self.input.insert("\n"),
            KeyCode::Enter => self.submit(),
            _ => {}
        }
        if self.input.text != before {
            self.tell_typing();
        }
    }

    fn browse_history(&mut self, older: bool) {
        let position = self.browsing.as_ref().map(|(position, _)| *position);
        let target = match (position, older) {
            (None, true) => self.history.len().checked_sub(1),
            (Some(position), true) => Some(position.saturating_sub(1)),
            (Some(position), false) => Some(position + 1),
            (None, false) => None,
        };
        let Some(target) = target else { return };
        match self.history.get(target) {
            Some(entry) => {
                let entry = entry.clone();
                match &mut self.browsing {
                    Some((position, _)) => *position = target,
                    None => self.browsing = Some((target, self.input.text.clone())),
                }
                self.input.set(entry);
            }
            // Past the newest entry: back to what was being typed.
            None => {
                if let Some((_, draft)) = self.browsing.take() {
                    self.input.set(draft);
                }
            }
        }
    }

    fn complete(&mut self) {
        match &mut self.completion {
            Some(completion) => {
                completion.index = (completion.index + 1) % completion.candidates.len();
            }
            None => {
                let before = &self.input.text[..self.input.cursor];
                if let Some(path) = before.strip_prefix("/image ") {
                    let start = before.len() - path.len();
                    return self.complete_path(start, upload::matching(path));
                }
                let start = before.rfind(' ').map_or(0, |i| i + 1);
                let word = irc_lower(&before[start..]);
                if word.is_empty() {
                    return;
                }
                let buffer = self.active_buffer();
                let names: Vec<String> = if start == 0 && word.starts_with('/') {
                    COMMANDS.iter().map(|c| c.0.to_owned()).collect()
                } else if word.starts_with('#') {
                    self.buffers.iter().map(|b| b.name.clone()).collect()
                } else if buffer.kind == BufferKind::Query {
                    vec![buffer.name.clone()]
                } else {
                    buffer.members.values().map(|m| m.nick.clone()).collect()
                };
                // A nickname that opens a line addresses that person.
                let suffix = if start == 0 && !word.starts_with(['/', '#']) {
                    ": "
                } else {
                    " "
                };
                let candidates: Vec<String> = names
                    .into_iter()
                    .filter(|name| irc_lower(name).starts_with(&word))
                    .map(|name| name + suffix)
                    .collect();
                if candidates.is_empty() {
                    return;
                }
                self.completion = Some(Completion {
                    start,
                    candidates,
                    index: 0,
                });
            }
        }
        if let Some(completion) = &self.completion {
            self.input.delete_back_to(completion.start);
            self.input.insert(&completion.candidates[completion.index]);
        }
    }

    fn complete_path(&mut self, start: usize, candidates: Vec<String>) {
        let Some(first) = candidates.first() else {
            return;
        };
        self.input.delete_back_to(start);
        self.input.insert(first);
        // The next Tab looks into the only directory, or goes on to the next.
        if candidates.len() > 1 {
            self.completion = Some(Completion {
                start,
                candidates,
                index: 0,
            });
        }
    }

    // --- Keys -------------------------------------------------------------

    /// Tells the server about the keys of this device, once per connection.
    fn offer_keys(&mut self) {
        let (Some(account), Some(directory)) = (&self.account, &self.data_dir) else {
            return;
        };
        if self.keys_offered || !self.support.keys {
            return;
        }
        self.keys_offered = true;
        if !self.device.as_ref().is_some_and(|d| d.belongs_to(account)) {
            // First, as it may be the same file.
            self.device = None;
            match keys::Device::open(directory, &self.address, account) {
                Ok(device) => self.device = Some(device),
                Err(error) => return self.event(0, format!("No encryption keys: {error:#}")),
            }
        }
        let published = self.device.as_mut().map(keys::Device::publish);
        match published {
            Some(Ok(keys)) => {
                let message = Message::new("KEYS").param("PUBLISH");
                self.send(keys.into_iter().fold(message, Message::param));
            }
            Some(Err(error)) => {
                // Keys that cannot be saved must not be used.
                self.device = None;
                self.event(0, format!("No encryption keys: {error:#}"));
            }
            None => {}
        }
    }

    fn on_keys(&mut self, message: &Message) {
        let arg = |n: usize| message.params.get(n).map_or("", String::as_str);
        match arg(0) {
            "COUNT" => {
                let count = arg(2).parse().unwrap_or(ONE_TIME_KEYS);
                let Some(device) = self.device.as_mut().filter(|d| d.name() == arg(1)) else {
                    return;
                };
                if count >= FEW_KEYS || self.new_keys >= MAX_NEW_KEYS {
                    return;
                }
                let missing = ONE_TIME_KEYS - count;
                self.new_keys += missing;
                match device.one_time_keys(missing) {
                    Ok(keys) => {
                        for keys in keys.chunks(KEYS_PER_LINE) {
                            let mut message = Message::new("KEYS").param("ADD");
                            for (key, signature) in keys {
                                message = message.param(key).param(signature);
                            }
                            self.send(message);
                        }
                    }
                    Err(error) => {
                        self.device = None;
                        self.event(0, format!("No encryption keys: {error:#}"));
                    }
                }
            }
            "DEVICE" => self.on_listed(message),
            "END" => self.on_list_end(),
            "REMOVED" => {
                let text = format!(
                    "Removed {}. If someone else has it, change your password too, or it can return",
                    short_name(arg(1))
                );
                self.info(self.active, text);
            }
            _ => {}
        }
    }

    fn is_own_account(&self, name: &str) -> bool {
        self.account.as_ref().is_some_and(|own| irc_eq(own, name))
    }

    fn list_devices(&mut self) {
        match &self.account {
            _ if !self.support.keys => self.error("This server does not pass on keys"),
            None => self.error("Log in first, by starting with --account"),
            Some(account) => {
                let account = account.clone();
                self.ask_for_own_devices(&account);
            }
        }
    }

    fn show_devices(&mut self) {
        let own = self.device.as_ref().map(keys::Device::name);
        let mut names: Vec<String> = Vec::new();
        for device in &self.devices {
            let here = own.as_ref() == Some(device);
            let here = if here { " (this one)" } else { "" };
            names.push(format!("{}{here}", short_name(device)));
        }
        let text = if names.is_empty() {
            "None of your devices has published keys".into()
        } else {
            format!("Your devices with keys: {}", names.join(", "))
        };
        self.info(self.active, text);
    }

    fn remove_device(&mut self, start: &str) {
        let mut found = self.devices.iter().filter(|name| name.starts_with(start));
        let (Some(name), None) = (found.next().cloned(), found.next()) else {
            return self.error("Give the name of one device, as shown by /devices");
        };
        if self.device.as_ref().is_some_and(|own| own.name() == name) {
            return self.error("This is the device that you are using");
        }
        self.devices.retain(|device| *device != name);
        self.send(Message::new("KEYS").param("REMOVE").param(name));
    }

    // --- Images -----------------------------------------------------------

    /// Asks the server whether an image can be sent to it.
    fn share(&mut self, path: &str) {
        let buffer = self.active_buffer();
        let problem = match buffer.kind {
            BufferKind::Server => "Join a channel first, for example /join #lobby",
            BufferKind::Channel if !buffer.joined => "You are not in this channel. /join to return",
            _ if self.support.images.is_none() => "This server does not take images",
            _ if self.support.web.is_none() => {
                "This server takes images in its web client only. Its operator can change that with --web-url"
            }
            _ if self.account.is_none() => "Log in first, by starting with --account",
            _ => "",
        };
        if !problem.is_empty() {
            return self.error(problem);
        }
        let target = buffer.name.clone();
        self.shared += 1;
        self.sharing.push(Sharing {
            id: self.shared,
            target,
            path: path.into(),
            permitted: false,
        });
        self.send(Message::new("UPLOAD"));
        if self.must_encrypt(&self.active_buffer().name) {
            let text = "The link is sent encrypted, but the server stores the image and can see it";
            self.info(self.active, text);
        }
    }

    /// The server has answered about the image asked about first: with a permit,
    /// or not. Returns whether there was one.
    fn allow_image(&mut self, permit: Option<&str>) -> bool {
        let Some(index) = self.sharing.iter().position(|image| !image.permitted) else {
            return false;
        };
        let (Some(permit), Some(web), Some(most)) =
            (permit, &self.support.web, self.support.images)
        else {
            self.sharing.remove(index);
            return true;
        };
        let image = &mut self.sharing[index];
        image.permitted = true;
        self.uploads.push(Upload {
            id: image.id,
            path: image.path.clone(),
            web: web.clone(),
            permit: permit.into(),
            most,
        });
        let text = format!("Sending {}", image.path);
        self.info(self.active, text);
        true
    }

    /// Images to be sent to the server's web address.
    pub fn take_uploads(&mut self) -> Vec<Upload> {
        std::mem::take(&mut self.uploads)
    }

    /// An image has been uploaded to this address, or not for this reason.
    pub fn on_uploaded(&mut self, id: u64, result: Result<String, String>) {
        let Some(index) = self.sharing.iter().position(|image| image.id == id) else {
            return;
        };
        let Sharing { target, path, .. } = self.sharing.remove(index);
        let url = match result {
            Ok(url) => url,
            Err(reason) => return self.error(format!("Cannot share {path}: {reason}")),
        };
        // The user may have left meanwhile.
        let there = self.find(&target).is_some_and(|index| {
            let buffer = &self.buffers[index];
            buffer.joined || buffer.kind == BufferKind::Query
        });
        if there && self.registered {
            self.say(&target, &url, false, "");
        } else {
            self.error(format!(
                "The image is at {url}, but was not sent to {target}"
            ));
        }
    }

    // --- Commands ---------------------------------------------------------

    fn submit(&mut self) {
        let text = std::mem::take(&mut self.input).text;
        self.browsing = None;
        self.returned = false;
        if text.trim().is_empty() {
            return;
        }
        if secret_start(&text).is_none() && self.history.back() != Some(&text) {
            self.history.push_back(text.clone());
            if self.history.len() > MAX_HISTORY {
                self.history.pop_front();
            }
        }
        self.buffers[self.active].scroll = 0;
        match text.strip_prefix('/') {
            // `//text` sends a message that starts with a slash.
            Some(rest) if !rest.starts_with('/') => self.command(rest),
            Some(literal) => self.say_here(literal, false, ""),
            None => self.say_here(&text, false, ""),
        }
        if std::mem::take(&mut self.returned) {
            self.input.insert(&text);
        }
    }

    /// Leaves the server, and the program.
    pub fn quit(&mut self, reason: &str) {
        self.say_goodbye(reason);
        self.request = Some(Request::Quit(reason.into()));
        self.should_quit = true;
    }

    pub fn say_goodbye(&mut self, reason: &str) {
        let mut quit = Message::new("QUIT");
        if !reason.is_empty() {
            quit = quit.trailing(reason);
        }
        self.send(quit);
    }

    fn command(&mut self, line: &str) {
        let (name, args) = split_word(line);
        let name = format!("/{}", name.to_ascii_lowercase());
        // Only messages can have several lines.
        let flat = args.replace('\n', " ");
        let lines = matches!(&*name, "/color" | "/edit" | "/msg" | "/reply");
        let args = if lines { args } else { &flat };
        let (first, after_first) = split_word(args);
        let here = self.active_buffer();
        let (here_name, here_kind) = (here.name.clone(), here.kind);
        // For commands with an optional leading channel: the channel named, or
        // else the one on screen, and the remaining arguments.
        let scoped = || {
            if first.starts_with('#') {
                Some((first.to_owned(), after_first))
            } else {
                (here_kind == BufferKind::Channel).then(|| (here_name.clone(), args))
            }
        };

        match name.as_str() {
            "/alert" => return self.change_alerts(args.trim_end(), true),
            "/unalert" if !args.is_empty() => {
                return self.change_alerts(args.trim_end(), false);
            }
            "/mute" | "/unmute" => return self.mute(first, name == "/mute"),
            "/ignore" => return self.ignore(first),
            "/bell" | "/typing" if matches!(first, "on" | "off") => {
                let on = first == "on";
                let text = match (name.as_str(), on) {
                    ("/bell", true) => "The bell rings for mentions and private messages",
                    ("/bell", false) => "The bell is off",
                    (_, true) => "Others see when you are typing",
                    (_, false) => "Others no longer see that you are typing",
                };
                if name == "/bell" {
                    self.bell = on;
                } else {
                    self.tell_typing = on;
                }
                return self.info(self.active, text);
            }
            "/unignore" if !first.is_empty() => return self.unignore(first),
            "/connect" if !first.is_empty() => {
                self.request = Some(Request::Connect(first.into(), after_first.into()));
                return;
            }
            "/connect" => return self.usage("/connect"),
            "/disconnect" => {
                self.request = Some(Request::Disconnect(args.into()));
                return;
            }
            "/fold" => {
                let buffer = &mut self.buffers[self.active];
                buffer.unfolded = !buffer.unfolded;
                let text = if buffer.unfolded {
                    "You see each time that someone comes or goes here. /fold to sum it up again"
                } else {
                    "Coming and going is summed up"
                };
                return self.info(self.active, text);
            }
            "/reveal" => {
                let buffer = &mut self.buffers[self.active];
                buffer.reveal = !buffer.reveal;
                let text = if buffer.reveal {
                    "Spoilers are shown here. /reveal to hide them again"
                } else {
                    "Spoilers are hidden"
                };
                return self.info(self.active, text);
            }
            _ => {}
        }
        if !self.connected && !matches!(name.as_str(), "/quit" | "/help" | "/part" | "/reconnect") {
            return self.error("Not connected. /reconnect to try now");
        }
        let message = match name.as_str() {
            "/help" => {
                for (name, usage, summary) in COMMANDS {
                    self.info(self.active, format!("{name} {usage} - {summary}"));
                }
                let keys = "Tab completes, Up/Down recall, Ctrl+N/Ctrl+P switch, PgUp/PgDn scroll";
                return self.info(self.active, keys);
            }
            "/quit" => return self.quit(args),
            "/reconnect" if self.connected => return self.error("Already connected"),
            "/reconnect" => {
                self.reconnect = true;
                return;
            }
            "/join" if !first.is_empty() => {
                let channel = if first.starts_with('#') {
                    first.to_owned()
                } else {
                    format!("#{first}")
                };
                // Asked for by hand, so it may take the focus.
                self.rejoining.remove(&irc_lower(&channel));
                let password = split_word(after_first).0;
                if !password.is_empty() {
                    let key = irc_lower(&channel);
                    self.passwords.insert(key, password.into());
                }
                self.join_message(channel)
            }
            "/part" => {
                if !first.starts_with('#') && here_kind == BufferKind::Query {
                    return self.close(self.active);
                }
                let Some((channel, reason)) = scoped() else {
                    return self.usage("/part");
                };
                // There is nothing to leave on the server after a kick.
                if let Some(index) = self.find(&channel)
                    && !self.buffers[index].joined
                {
                    return self.close(index);
                }
                let message = Message::new("PART").param(channel);
                if reason.is_empty() {
                    message
                } else {
                    message.trailing(reason)
                }
            }
            "/msg" if !first.is_empty() => {
                if !first.starts_with('#') {
                    let index = self.open(first, BufferKind::Query);
                    self.switch(index);
                }
                if !after_first.is_empty() {
                    self.say(first, &format::write(after_first), false, "");
                }
                return;
            }
            "/away" => {
                self.away = (!args.is_empty()).then(|| args.to_owned());
                match &self.away {
                    Some(reason) => Message::new("AWAY").trailing(reason.clone()),
                    None => Message::new("AWAY"),
                }
            }
            "/me" if !args.is_empty() => return self.say_here(args, true, ""),
            "/nick" if !first.is_empty() => Message::new("NICK").param(first),
            "/topic" => match scoped() {
                Some((channel, "")) => Message::new("TOPIC").param(channel),
                Some((channel, text)) => Message::new("TOPIC").param(channel).trailing(text),
                None => return self.usage("/topic"),
            },
            "/kick" => match scoped() {
                Some((channel, rest)) if !rest.is_empty() => {
                    let (nick, reason) = split_word(rest);
                    let message = Message::new("KICK").param(channel).param(nick);
                    if reason.is_empty() {
                        message
                    } else {
                        message.trailing(reason)
                    }
                }
                _ => return self.usage("/kick"),
            },
            "/mode" => {
                let mut message = Message::new("MODE");
                if first.is_empty() || first.starts_with(['+', '-']) {
                    let target = if here_kind == BufferKind::Channel {
                        here_name
                    } else {
                        self.nick.clone()
                    };
                    message = message.param(target);
                }
                args.split_whitespace().fold(message, Message::param)
            }
            "/invite" if !first.is_empty() => {
                let channel = split_word(after_first).0;
                let channel = match channel {
                    "" if here_kind == BufferKind::Channel => here_name,
                    "" => return self.usage("/invite"),
                    named => named.into(),
                };
                Message::new("INVITE").param(first).param(channel)
            }
            "/names" => match scoped() {
                Some((channel, _)) => Message::new("NAMES").param(channel),
                None => return self.usage("/names"),
            },
            "/register" if !args.is_empty() => {
                let offered = |cap| self.offered_caps.iter().any(|o| o == cap);
                if !self.private {
                    let text = "Connect with --tls first, or your password could be overheard";
                    return self.error(text);
                }
                if !offered("draft/account-registration") {
                    return self.error("This server does not offer accounts");
                }
                self.new_password = Some(args.into());
                Message::new("REGISTER")
                    .param("*")
                    .param("*")
                    .trailing(args)
            }
            "/passwd" if !args.is_empty() => {
                if self.account.is_none() {
                    return self.error("Log in first, by starting with --account");
                }
                self.new_password = Some(args.into());
                Message::new("PASSWD").trailing(args)
            }
            "/whois" if !first.is_empty() => Message::new("WHOIS").param(first),
            "/kill" if !first.is_empty() => Message::new("KILL").param(first).trailing(after_first),
            "/kline" if first.is_empty() => Message::new("STATS").param("k"),
            "/kline" => {
                // A nickname cannot start with a digit, and an address has
                // more than digits and a unit.
                let number = first.trim_end_matches(['m', 'h', 'd']);
                let timed = !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit());
                let mut message = Message::new("KLINE");
                let mut rest = args;
                if timed {
                    message = message.param(first);
                    rest = after_first;
                }
                let (target, reason) = split_word(rest);
                if target.is_empty() {
                    return self.usage("/kline");
                }
                message.param(target).trailing(reason)
            }
            "/monitor" => return self.change_monitored(first, true),
            "/unmonitor" if !first.is_empty() => return self.change_monitored(first, false),
            "/setname" if !args.is_empty() => Message::new("SETNAME").trailing(args),
            "/encrypt" => return self.encrypt(args),
            "/devices" if args.is_empty() => return self.list_devices(),
            "/devices" if first == "remove" && !after_first.is_empty() => {
                return self.remove_device(after_first);
            }
            "/image" if !args.is_empty() => return self.share(args),
            "/search" if !args.is_empty() => return self.search(args),
            "/color" if !after_first.is_empty() => return self.colour(first, after_first),
            "/edit" if !args.is_empty() => return self.edit(args),
            "/delete" => return self.delete(first),
            "/react" if !first.is_empty() => return self.react(first, after_first),
            "/reply" if !after_first.is_empty() => return self.reply(first, after_first),
            "/history" => {
                let mut message = Message::new("HISTORY");
                message.params = args.split_whitespace().map(Into::into).collect();
                message
            }
            "/unkline" if !first.is_empty() => Message::new("UNKLINE").param(first),
            "/list" => Message::new("LIST"),
            known if COMMANDS.iter().any(|c| c.0 == known) => return self.usage(known),
            unknown => {
                return self.error(format!("Unknown command {unknown}. Try /help"));
            }
        };
        if message.encode().is_err() {
            return self.error(format!(
                "{name}: names cannot contain spaces or start with ':'"
            ));
        }
        self.send(message);
    }

    fn usage(&mut self, name: &str) {
        if let Some((name, usage, _)) = COMMANDS.iter().find(|c| c.0 == name) {
            self.error(format!("Usage: {name} {usage}"));
        }
    }

    /// `reply` is the ID of the message to answer, if any.
    fn say_here(&mut self, text: &str, action: bool, reply: &str) {
        self.say_coded_here(&format::write(text), action, reply);
    }

    /// The same for text that has formatting codes already.
    fn say_coded_here(&mut self, text: &str, action: bool, reply: &str) {
        let buffer = self.active_buffer();
        match buffer.kind {
            _ if !self.connected => {
                self.error("Not connected. /reconnect to try now");
            }
            BufferKind::Server => self.error("Join a channel first, for example /join #lobby"),
            BufferKind::Channel if !buffer.joined => {
                self.error("You are not in this channel. /join to return");
            }
            BufferKind::Channel | BufferKind::Query => {
                let target = buffer.name.clone();
                self.say(&target, text, action, reply);
            }
        }
    }

    fn colour(&mut self, name: &str, text: &str) {
        match format::coloured(name, text) {
            Some(text) => self.say_coded_here(&text, false, ""),
            None => self.error(format!("Colours are {}", format::COLOURS.join(", "))),
        }
    }

    /// How many bytes of text fit a message.
    fn room(&self, target: &str, action: bool) -> usize {
        // The relayed line gains ":nick!user@host ", of which we know only the
        // nickname, so allow for the longest usual user and host.
        let overhead = ":!@ PRIVMSG  :\r\n".len() + self.nick.len() + 11 + 63 + target.len();
        let framing = if action { body("", true).len() } else { 0 };
        512_usize.saturating_sub(overhead + framing).max(64)
    }

    /// Sends text, divided into messages that the server can relay. `reply` is
    /// the ID of the message to answer, if any.
    fn say(&mut self, target: &str, text: &str, action: bool, mut reply: &str) {
        let encrypted = self.must_encrypt(target);
        let flat;
        let text = if action {
            flat = text.replace('\n', " ");
            &flat
        } else {
            trim_lines(text)
        };
        if encrypted {
            return self.say_encrypted(target, text, action, reply);
        }
        let messages = if self.multiline.is_some() && !action {
            vec![text.to_owned()]
        } else {
            self.divided(target, text, action)
        };
        for text in messages {
            // Only the first part is the answer.
            let reply = std::mem::take(&mut reply);
            let tag = (!reply.is_empty()).then(|| Tag::new("+reply", reply));
            if !self.post(target, &text, action, tag) {
                return;
            }
            // With echo-message the server sends our own messages back, which
            // shows them in the order everyone else sees.
            if !self.echo {
                let index = self.find(target).unwrap_or(self.active);
                let nick = self.nick.clone();
                let incoming = Incoming {
                    time: Local::now(),
                    from: &nick,
                    text: &body(&text, action),
                    notice: false,
                    id: "",
                    reply,
                    edited: 0,
                    live: true,
                };
                self.show_text(index, &incoming);
            }
        }
        if let Some(index) = self.find(target) {
            // The message itself says that we are done.
            self.buffers[index].told_typing = None;
            self.buffers[index].new_lines = 0;
        }
    }

    /// A message for each line, and more for long ones.
    fn divided(&self, target: &str, text: &str, action: bool) -> Vec<String> {
        // Formatting goes on in the next part, which takes some room.
        let formatted = text.contains(|c: char| c.is_control() && c != '\n');
        let room = self.room(target, action) - if formatted { 12 } else { 0 };
        let mut carried = String::new();
        let lines = text.split('\n').filter(|line| !line.trim().is_empty());
        let mut parts = Vec::new();
        for part in lines.flat_map(|line| split_text(line, room)) {
            let part = carried + part;
            carried = if formatted {
                format::unfinished(&part)
            } else {
                String::new()
            };
            parts.push(part);
        }
        parts
    }

    /// Sends a text as one message. If it is too long for that, the user gets
    /// it back, and the answer is false.
    fn post(&mut self, target: &str, text: &str, action: bool, tag: Option<Tag>) -> bool {
        if self.must_encrypt(target) {
            self.error("Encrypted messages cannot be changed. /delete it and write it again");
            return false;
        }
        let room = self.room(target, action);
        let mut lines = Vec::new();
        for mut line in text.split('\n') {
            let mut continues = false;
            while line.len() > room {
                let head = truncate_utf8(line, room);
                let cut = head.rfind(' ').map_or(head.len(), |space| space + 1);
                lines.push((&line[..cut], continues));
                line = &line[cut..];
                continues = true;
            }
            lines.push((line, continues));
        }
        let message = |text: &str| Message::new("PRIVMSG").param(target).trailing(text);
        if message("").encode().is_err() {
            self.error(format!("Cannot send to '{target}'"));
            return false;
        }
        if lines.len() == 1 {
            let mut message = message(&body(text, action));
            message.tags.extend(tag);
            self.send(message);
            return true;
        }
        let problem = match self.multiline {
            Some((bytes, _)) if text.len() > bytes => {
                format!("This is too long: a message can have {bytes} bytes")
            }
            Some((_, most)) if lines.len() > most => {
                let count = lines.len();
                format!("A message can have {most} lines, and this needs {count}")
            }
            Some(_) if !action => {
                self.batches += 1;
                let name = format!("m{}", self.batches);
                let start = Message::new("BATCH").param(format!("+{name}"));
                let mut start = start.param(MULTILINE).param(target);
                start.tags.extend(tag);
                self.send(start);
                for (line, continues) in lines {
                    let mut message = message(line);
                    message.tags.push(Tag::new("batch", &name));
                    if continues {
                        message.tags.push(Tag::new(CONCAT, ""));
                    }
                    self.send(message);
                }
                self.send(Message::new("BATCH").param(format!("-{name}")));
                return true;
            }
            _ => "This is too long for one message".into(),
        };
        self.error(problem);
        self.returned = true;
        false
    }

    /// Buffers with unread activity, for the status bar.
    pub fn activity(&self) -> Vec<&Buffer> {
        let unread = self.buffers.iter().filter(|b| b.unread > 0);
        unread.filter(|b| !self.is_muted(&b.name)).collect()
    }
}

/// Where the password starts in a command that contains one.
fn secret_start(text: &str) -> Option<usize> {
    let command = ["/register ", "/passwd ", "/connect "]
        .into_iter()
        .find(|command| {
            text.get(..command.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(command))
        })?;
    if command != "/connect " {
        return Some(command.len());
    }
    // The address comes first.
    let after = split_word(&text[command.len()..]).1;
    (!after.is_empty()).then(|| text.len() - after.len())
}

fn split_word(s: &str) -> (&str, &str) {
    let s = s.trim_start();
    match s.split_once([' ', '\n']) {
        Some((word, rest)) => (word, rest.trim_start()),
        None => (s, ""),
    }
}

fn parenthesized(reason: &str) -> String {
    if reason.is_empty() {
        String::new()
    } else {
        format!(" ({reason})")
    }
}

/// Whether `text` contains `nick` as a whole word.
fn mentions(text: &str, nick: &str) -> bool {
    let nick_char = |c: char| c.is_alphanumeric() || "-_[]{}\\|^`".contains(c);
    text.split(|c| !nick_char(c)).any(|word| irc_eq(word, nick))
}

/// Whether `text` contains these words, which are in lower case. They may be
/// next to any sign, but not inside a longer word.
fn contains(text: &str, words: &str) -> bool {
    let text = text.to_lowercase();
    let inside = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
    text.match_indices(words).any(|(start, found)| {
        let after = &text[start + found.len()..];
        !inside(text[..start].chars().next_back()) && !inside(after.chars().next())
    })
}

/// Splits text into parts of at most `max` bytes, at spaces where possible and
/// never inside a character. `max` must be at least 4, the longest character.
fn split_text(mut text: &str, max: usize) -> Vec<&str> {
    let mut parts = Vec::new();
    while text.len() > max {
        let head = truncate_utf8(text, max);
        let cut = match head.rfind(' ') {
            Some(space) if space > 0 => space,
            _ => head.len(),
        };
        parts.push(&text[..cut]);
        text = text[cut..].trim_start_matches(' ');
    }
    if !text.is_empty() {
        parts.push(text);
    }
    parts
}

/// Makes remote text safe to display in a line, without formatting.
pub fn sanitize(text: &str) -> String {
    format::read(text).0.replace('\n', " ")
}

/// Text without blank lines around it.
fn trim_lines(text: &str) -> &str {
    let text = text.trim_end();
    let blank = text.len() - text.trim_start().len();
    // The first line keeps its indentation.
    let start = text[..blank].rfind('\n').map_or(0, |end| end + 1);
    &text[start..]
}

/// Breaks text into rows of at most `width` columns, preferring spaces. Returns
/// byte ranges, so the caller can style parts of the text.
pub fn wrap(text: &str, width: usize) -> Vec<std::ops::Range<usize>> {
    use unicode_width::UnicodeWidthStr;
    let width = width.max(2);
    let mut rows = Vec::new();
    let (mut start, mut columns) = (0, 0);
    let mut last_space = None;
    for (i, grapheme) in text.grapheme_indices(true) {
        if grapheme == "\n" {
            rows.push(start.min(i)..i);
            start = i + 1;
            columns = 0;
            last_space = None;
            continue;
        }
        let w = grapheme.width();
        if columns + w > width && i > start {
            let (end, next) = match last_space {
                _ if grapheme == " " => (i, i + 1),
                Some(space) if space > start => (space, space + 1),
                _ => (i, i),
            };
            rows.push(start..end);
            start = next;
            columns = text.get(start..i).map_or(0, |s| s.width());
            last_space = None;
            if start > i {
                continue;
            }
        }
        if grapheme == " " {
            last_space = Some(i);
        }
        columns += w;
    }
    if start < text.len() || rows.is_empty() {
        rows.push(start..text.len());
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> App {
        let identity = Identity {
            nick: "me".into(),
            user: "me".into(),
            password: None,
            login: None,
            private: true,
            channels: vec!["#c".into()],
            ignored: vec![],
            alerts: vec![],
            muted: vec![],
            monitored: vec![],
            data_dir: None,
            address: "irc.test:6667".into(),
        };
        let mut app = App::new("irc.test", &identity);
        app.take_outgoing();
        feed(&mut app, ":srv 001 me :Welcome");
        app
    }

    fn joined() -> App {
        let mut app = app();
        app.take_outgoing();
        feed(&mut app, ":me!u@h JOIN #c");
        feed(&mut app, ":srv 353 me = #c :@op me +vic alice albert");
        feed(&mut app, ":srv 366 me #c :End");
        app
    }

    pub(super) fn feed(app: &mut App, line: &str) {
        app.on_message(&Message::parse(line).unwrap());
    }

    fn key(app: &mut App, code: KeyCode) {
        app.on_key(KeyEvent::new(code, KeyModifiers::NONE), 10);
    }

    fn ctrl(app: &mut App, c: char) {
        app.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL), 10);
    }

    fn typed(app: &mut App, text: &str) {
        for c in text.chars() {
            if c == '\n' {
                app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT), 10);
            } else {
                key(app, KeyCode::Char(c));
            }
        }
    }

    /// Types a line, presses Enter, and returns what was sent.
    pub(super) fn enter(app: &mut App, text: &str) -> Vec<String> {
        typed(app, text);
        key(app, KeyCode::Enter);
        sent(app)
    }

    pub(super) fn sent(app: &mut App) -> Vec<String> {
        app.take_outgoing()
            .iter()
            .map(|m| m.encode().unwrap().trim_end().to_owned())
            .collect()
    }

    pub(super) fn last(app: &App, index: usize) -> &Line {
        app.buffers[index].lines.back().unwrap()
    }

    #[test]
    fn handshake() {
        let identity = Identity {
            nick: "me".into(),
            user: "u".into(),
            password: Some("pw".into()),
            login: None,
            private: true,
            channels: vec!["#c".into()],
            ignored: vec![],
            alerts: vec![],
            muted: vec![],
            monitored: vec![],
            data_dir: None,
            address: "irc.test:6667".into(),
        };
        let mut app = App::new("irc.test", &identity);
        assert_eq!(
            sent(&mut app),
            ["CAP LS 302", "PASS :pw", "NICK me", "USER u 0 * :u"]
        );
        feed(&mut app, ":s CAP * LS * :sasl=PLAIN server-time");
        assert!(sent(&mut app).is_empty());
        feed(&mut app, ":s CAP * LS :echo-message");
        assert_eq!(sent(&mut app), ["CAP REQ :server-time echo-message"]);
        feed(&mut app, ":s CAP * ACK :server-time echo-message");
        assert_eq!(sent(&mut app), ["CAP END"]);
        feed(&mut app, ":s 433 * me :in use");
        assert_eq!(sent(&mut app), ["NICK me_"]);
        feed(&mut app, ":s 001 me_ :Welcome");
        assert_eq!(app.nick, "me_");
        assert_eq!(sent(&mut app), ["JOIN #c"]);
    }

    #[test]
    fn nick_collision_fallback_terminates() {
        let mut app = app();
        app.registered = false;
        app.take_outgoing();
        let mut nick = "x".repeat(20);
        for _ in 0..20 {
            feed(&mut app, &format!(":s 433 * {nick} :in use"));
            match sent(&mut app).pop() {
                Some(line) => nick = line["NICK ".len()..].to_owned(),
                None => return,
            }
        }
        panic!("still retrying with {nick}");
    }

    #[test]
    fn member_list_follows_the_channel() {
        let mut app = joined();
        let list = |app: &App| -> Vec<String> {
            let members = app.sorted_members();
            members
                .iter()
                .map(|m| format!("{}{}", m.status, m.nick))
                .collect()
        };
        assert_eq!(list(&app), ["@op", "+vic", "albert", "alice", "me"]);
        feed(&mut app, ":op!u@h MODE #c +bo-v *!*@x alice vic");
        feed(&mut app, ":albert!u@h NICK zed");
        feed(&mut app, ":op!u@h QUIT :bye");
        feed(&mut app, ":new!u@h JOIN #c");
        feed(&mut app, ":alice!u@h KICK #c vic :out");
        assert_eq!(list(&app), ["@alice", "me", "new", "zed"]);
        // A refresh replaces the list instead of adding to it.
        feed(&mut app, ":srv 353 me = #c :me");
        feed(&mut app, ":srv 353 me = #c :alice");
        feed(&mut app, ":srv 366 me #c :End");
        assert_eq!(list(&app), ["alice", "me"]);
    }

    #[test]
    fn unread_and_highlights() {
        let mut app = joined();
        app.switch(0);
        feed(&mut app, ":op!u@h PRIVMSG #c :meow");
        assert_eq!(
            (app.buffers[1].unread, app.buffers[1].highlight),
            (1, false)
        );
        feed(&mut app, ":op!u@h PRIVMSG #C :hey ME, look");
        assert_eq!((app.buffers[1].unread, app.buffers[1].highlight), (2, true));
        feed(&mut app, ":op!u@h PRIVMSG me :psst");
        assert_eq!(
            (app.buffers[2].name.as_str(), app.buffers[2].highlight),
            ("op", true)
        );
        ctrl(&mut app, 'n');
        assert_eq!((app.active, app.buffers[1].unread), (1, 0));
        ctrl(&mut app, 'p');
        ctrl(&mut app, 'p');
        assert_eq!(app.active, 2, "switching wraps around");
    }

    #[test]
    fn what_alerts_the_user() {
        // The same as for the web client.
        assert!(contains("The Deploy-failed!", "deploy") && contains("we use C++.", "c++"));
        assert!(contains("É: a big  no", "é"));
        assert!(!contains("redeployed", "deploy") && !contains("a big no", "big n"));

        let mut app = joined();
        app.bell = true;
        app.switch(0);
        enter(&mut app, "/alert");
        assert_eq!(last(&app, 0).text, "You are alerted to your name only");
        enter(&mut app, "/alert Big release");
        enter(&mut app, "/alert big RELEASE");
        assert_eq!(last(&app, 0).text, "'big RELEASE' is already on the list");
        feed(&mut app, ":vic!u@h PRIVMSG #c :the \u{2}big\u{2} release");
        assert!(app.take_bell() && app.buffers[1].highlight);

        enter(&mut app, "/mute #C");
        assert!(!app.buffers[1].highlight && app.activity().is_empty());
        enter(&mut app, "/mute #c");
        assert_eq!(last(&app, 0).text, "#c is already muted");
        feed(&mut app, ":vic!u@h PRIVMSG #c :me: big release");
        assert!(!app.take_bell() && !app.buffers[1].highlight);
        assert!(last(&app, 1).highlight, "still marked for those who look");
        assert_eq!(app.buffers[1].unread, 2);
        enter(&mut app, "/mute");
        assert_eq!(last(&app, 0).text, "Muted: #C");
        app.switch(1);
        enter(&mut app, "/unmute");
        enter(&mut app, "/unalert BIG release");
        feed(&mut app, ":vic!u@h PRIVMSG #c :big release");
        assert!(!last(&app, 1).highlight);

        feed(&mut app, ":vic!u@h PRIVMSG me :psst");
        enter(&mut app, "/mute vic");
        feed(&mut app, ":vic!u@h NICK vicky");
        assert!(app.is_muted("vicky") && !app.is_muted("vic"));
    }

    #[test]
    fn lists_of_masks() {
        let mut app = joined();
        feed(&mut app, ":s 348 me #c bob!*@* op!u@h 1797235942");
        assert_eq!(
            last(&app, 1).text,
            "bob!*@* is exempt from bans (set by op)"
        );
        let before = app.buffers[1].lines.len();
        feed(&mut app, ":s 349 me #c :End");
        assert_eq!(app.buffers[1].lines.len(), before);
        feed(&mut app, ":s 347 me #c :End");
        assert_eq!(last(&app, 1).text, "This list of #c is empty");
    }

    #[test]
    fn who_is_away() {
        let mut app = app();
        feed(&mut app, ":s CAP * LS :away-notify extended-join");
        feed(&mut app, ":s CAP * ACK :away-notify extended-join");
        feed(&mut app, ":s 001 me :Welcome");
        app.take_outgoing();
        feed(&mut app, ":me!u@h JOIN #c * :Me");
        assert_eq!(sent(&mut app), ["WHO #c"]);
        feed(&mut app, ":s 353 me = #c :me bob eve");
        feed(&mut app, ":s 366 me #c :End");
        let lines = app.buffers[1].lines.len();
        feed(&mut app, ":s 352 me #c u h s bob G :0 Bob");
        feed(&mut app, ":s 352 me #c u h s eve H@ :0 Eve");
        feed(&mut app, ":s 315 me #c :End");
        assert!(app.is_absent("Bob") && !app.is_absent("eve"));
        feed(&mut app, ":eve!u@h AWAY :tea");
        feed(&mut app, ":eve!u@h NICK eva");
        feed(&mut app, ":bob!u@h AWAY");
        assert!(app.is_absent("eva") && !app.is_absent("eve") && !app.is_absent("bob"));
        assert_eq!(app.buffers[1].lines.len(), lines + 1, "only the new name");
        feed(&mut app, ":s 352 me #c u h s bob H :0 Bob");
        assert_eq!(last(&app, app.active).kind, LineKind::Info, "asked by hand");

        feed(&mut app, ":amy!u@h JOIN #c amelia :Amy");
        assert_eq!(last(&app, 1).text, "amy joined (logged in as amelia)");
        feed(&mut app, ":bob!u@h ACCOUNT bobby");
        assert_eq!(last(&app, 1).text, "bob is now logged in as bobby");

        // A conversation shows each away message once.
        enter(&mut app, "/msg eva hi");
        let query = app.active;
        for _ in 0..2 {
            feed(&mut app, ":s 301 me eva :tea");
        }
        let shown = app.buffers[query].lines.iter();
        assert_eq!(shown.filter(|l| l.text == "eva is away: tea").count(), 1);
        feed(&mut app, ":eva!u@h AWAY");
        feed(&mut app, ":s 301 me eva :tea");
        assert_eq!(last(&app, query).text, "eva is away: tea");

        // Our own status outlives the connection.
        enter(&mut app, "/away asleep");
        app.on_closed("gone");
        app.on_connected();
        app.take_outgoing();
        feed(&mut app, ":s 001 me :Welcome");
        assert!(sent(&mut app).contains(&"AWAY :asleep".to_owned()));
    }

    #[test]
    fn a_kill_or_ban_stops_reconnecting() {
        for (reason, refused) in [
            ("Killed by root: spam", true),
            ("Banned", true),
            ("Quit: Banned", false),
            ("Ping timeout", false),
        ] {
            let mut app = joined();
            feed(&mut app, &format!("ERROR :{reason}"));
            assert_eq!(app.refused, refused, "{reason}");
        }
    }

    #[test]
    fn slash_commands() {
        let mut app = joined();
        for (input, expected) in [
            ("/join rust", "JOIN #rust"),
            ("/JOIN #rust key", "JOIN #rust key"),
            ("/part", "PART #c"),
            ("/part #c see you", "PART #c :see you"),
            ("/nick you", "NICK you"),
            ("/topic", "TOPIC #c"),
            ("/topic new topic", "TOPIC #c :new topic"),
            ("/topic #d other", "TOPIC #d :other"),
            ("/kick bob", "KICK #c bob"),
            ("/kick #d bob go away", "KICK #d bob :go away"),
            ("/mode", "MODE #c"),
            ("/mode +o bob", "MODE #c +o bob"),
            ("/mode #d +i", "MODE #d +i"),
            ("/invite bob", "INVITE bob #c"),
            ("/away out for lunch", "AWAY :out for lunch"),
            ("/away", "AWAY"),
            ("/kill bob bad manners", "KILL bob :bad manners"),
            ("/kline", "STATS k"),
            ("/kline bob", "KLINE bob :"),
            ("/kline 2h bob go away", "KLINE 2h bob :go away"),
            ("/kline 10.0.0.0/8 x", "KLINE 10.0.0.0/8 :x"),
            ("/unkline 10.0.0.0/8", "UNKLINE 10.0.0.0/8"),
            ("/msg #d hi there", "PRIVMSG #d :hi there"),
            ("/me waves", "PRIVMSG #c :\u{1}ACTION waves\u{1}"),
            ("hello all", "PRIVMSG #c :hello all"),
            ("//not a command", "PRIVMSG #c :/not a command"),
            ("/quit bye", "QUIT :bye"),
        ] {
            assert_eq!(enter(&mut app, input), [expected], "{input}");
        }
        assert!(app.should_quit);
        for input in [
            "/bogus",
            "/join",
            "/kick",
            "/kick :x y",
            "/kill",
            "/kline 5",
        ] {
            assert!(enter(&mut app, input).is_empty(), "{input}");
            assert_eq!(last(&app, 1).kind, LineKind::Error, "{input}");
        }
    }

    /// An app that has an account, at the start of its handshake.
    fn with_login(password: &str) -> App {
        let identity = Identity {
            nick: "me".into(),
            user: "me".into(),
            password: None,
            login: Some(Login {
                account: "me".into(),
                password: password.into(),
            }),
            private: true,
            channels: vec![],
            ignored: vec![],
            alerts: vec![],
            muted: vec![],
            monitored: vec![],
            data_dir: None,
            address: "irc.test:6667".into(),
        };
        let mut app = App::new("irc.test", &identity);
        sent(&mut app);
        app
    }

    #[test]
    fn login_happens_before_registration_completes() {
        let mut app = with_login("secret");
        feed(&mut app, ":s CAP * LS :sasl=PLAIN server-time");
        assert_eq!(sent(&mut app), ["CAP REQ :server-time sasl"]);
        feed(&mut app, ":s CAP * ACK :server-time sasl");
        assert_eq!(sent(&mut app), ["AUTHENTICATE PLAIN"]);
        feed(&mut app, "AUTHENTICATE +");
        let response = BASE64.encode("\0me\0secret");
        assert_eq!(sent(&mut app), [format!("AUTHENTICATE {response}")]);
        feed(&mut app, ":s 900 * me!u@h me :You are now logged in as me");
        assert!(sent(&mut app).is_empty());
        feed(&mut app, ":s 903 * :Login successful");
        assert_eq!(sent(&mut app), ["CAP END"]);
    }

    #[test]
    fn long_credentials_are_sent_in_chunks() {
        // The response is NUL, "me", NUL, password. 300 bytes encode to 400.
        for (password, expected) in [
            (295, vec![400, 1]),
            (296, vec![400, 1]),
            (297, vec![400, 4]),
        ] {
            let mut app = with_login(&"x".repeat(password));
            feed(&mut app, "AUTHENTICATE +");
            let lengths: Vec<usize> = sent(&mut app)
                .iter()
                .map(|line| line.len() - "AUTHENTICATE ".len())
                .collect();
            assert_eq!(lengths, expected, "{password}");
        }
    }

    #[test]
    fn a_failed_login_continues_without_an_account() {
        let mut app = with_login("wrong");
        feed(&mut app, ":s 904 * :Wrong account name or password");
        assert_eq!(sent(&mut app), ["CAP END"]);
        assert_eq!(last(&app, 0).kind, LineKind::Error);
        let mut app = with_login("x");
        feed(&mut app, ":s CAP * LS :server-time");
        assert_eq!(last(&app, 0).kind, LineKind::Error);
        assert_eq!(sent(&mut app), ["CAP REQ :server-time"]);
    }

    #[test]
    fn an_owned_nickname_is_taken_back_at_once() {
        let mut app = with_login("secret");
        feed(&mut app, ":s 433 * me :in use");
        feed(&mut app, ":s 900 * me_!u@h me :You are now logged in as me");
        sent(&mut app);
        feed(&mut app, ":s 001 me_ :Welcome");
        assert_eq!(sent(&mut app), ["NICK me"]);
    }

    #[test]
    fn registering_an_account() {
        let mut app = joined();
        enter(&mut app, "/register pass phrase");
        assert!(last(&app, 1).text.contains("does not offer accounts"));
        feed(&mut app, ":s CAP me LS :draft/account-registration");
        sent(&mut app);
        app.private = false;
        assert!(enter(&mut app, "/register pass phrase").is_empty());
        app.private = true;

        typed(&mut app, "/register pass é");
        assert_eq!(app.input.displayed(), ("/register ******".into(), 16));
        ctrl(&mut app, 'u');
        let line = "REGISTER * * :pass phrase";
        assert_eq!(enter(&mut app, "/register pass phrase"), [line]);
        key(&mut app, KeyCode::Up);
        assert_eq!(app.input.text, "", "passwords stay out of the history");

        feed(&mut app, ":s FAIL REGISTER WEAK_PASSWORD me :Too short");
        assert_eq!(last(&app, 1).text, "Too short");
        enter(&mut app, "/register pass phrase");
        feed(&mut app, ":s REGISTER SUCCESS me :Account created");
        assert_eq!(app.login.unwrap().password, "pass phrase");
    }

    #[test]
    fn changing_the_password() {
        let mut app = with_login("old password");
        assert!(enter(&mut app, "/passwd new password").is_empty());
        feed(&mut app, ":s 900 me me!u@h me :You are now logged in as me");
        typed(&mut app, "/passwd abc");
        assert_eq!(app.input.displayed().0, "/passwd ***");
        ctrl(&mut app, 'u');
        let line = "PASSWD :old password";
        assert_eq!(enter(&mut app, "/passwd old password"), [line]);
        feed(&mut app, ":s PASSWD CONTINUE me :Next");
        assert!(app.new_password.is_none());
        let line = "PASSWD :new password";
        assert_eq!(enter(&mut app, "/passwd new password"), [line]);
        feed(&mut app, ":s FAIL PASSWD WEAK_PASSWORD me :No");
        assert_eq!(app.login.as_ref().unwrap().password, "old password");
        enter(&mut app, "/passwd new password");
        feed(&mut app, ":s PASSWD SUCCESS me :Password changed");
        assert_eq!(app.login.as_ref().unwrap().password, "new password");
        feed(&mut app, "ERROR :Password changed");
        assert!(app.refused);
    }

    #[test]
    fn hearing_about_people() {
        let mut app = joined();
        assert!(enter(&mut app, "/monitor bob").is_empty());
        assert_eq!(last(&app, 1).kind, LineKind::Error);
        feed(&mut app, ":s 005 me MONITOR=100 :are supported");
        assert_eq!(enter(&mut app, "/monitor Bob"), ["MONITOR + Bob"]);
        feed(&mut app, ":s 731 me :Bob");
        assert!(last(&app, 1).text.starts_with("You will be told"));
        feed(&mut app, ":s 730 me :bob!u@h,other!u@h");
        assert_eq!(last(&app, 1).text, "bob is online");
        enter(&mut app, "/monitor");
        assert_eq!(last(&app, 1).text, "You are told about Bob (online)");
        // Only changes are news, also after a lost connection.
        let lines = app.buffers[1].lines.len();
        feed(&mut app, ":s 376 me :End");
        assert_eq!(sent(&mut app), ["MONITOR + Bob"]);
        feed(&mut app, ":s 730 me :bob!u@h");
        assert_eq!(app.buffers[1].lines.len(), lines);
        feed(&mut app, ":s 731 me :bob");
        assert_eq!(last(&app, 1).text, "bob is offline");
        assert_eq!(enter(&mut app, "/unmonitor bob"), ["MONITOR - bob"]);

        feed(&mut app, ":op!u@h INVITE bob #c");
        assert_eq!(last(&app, 1).text, "op invited bob");
        assert_eq!(enter(&mut app, "/setname A B"), ["SETNAME :A B"]);
    }

    #[test]
    fn replies_reactions_and_typing() {
        let mut app = joined();
        assert!(enter(&mut app, "/react x").is_empty(), "no tags");
        app.tags = true;
        app.echo = true;
        feed(&mut app, "@msgid=1 :me!u@h PRIVMSG #c :first");
        feed(&mut app, "@msgid=2 :alice!u@h PRIVMSG #c :second");
        app.tell_typing = false;
        let react = "@+reply=2;+draft/react=👍 TAGMSG #c";
        assert_eq!(enter(&mut app, "/react 👍"), [react]);
        feed(&mut app, &react.replace(" TAG", " :me!u@h TAG"));
        assert_eq!(last(&app, 1).text, "me reacted 👍 to alice: second");
        let undo = react.replace("react", "unreact");
        assert_eq!(enter(&mut app, "/react 👍 alice"), [undo]);
        let sent = enter(&mut app, &format!("/reply alice {}", "y ".repeat(300)));
        assert!(sent[0].starts_with("@+reply=2 PRIVMSG #c :y"));
        assert!(sent[1].starts_with("PRIVMSG #c :y"));
        assert!(enter(&mut app, "/reply nobody hm").is_empty());

        app.bell = true;
        feed(&mut app, "@+draft/reply=1;msgid=3 :vic!u@h PRIVMSG #c :ok");
        assert_eq!(last(&app, 1).text, "[re me: first] ok");
        assert!(last(&app, 1).highlight);
        assert!(!app.take_bell(), "we are looking at it");
        feed(&mut app, ":vic!u@h PRIVMSG me :psst");
        assert!(app.take_bell() && !app.take_bell());
        app.focused = false;
        feed(&mut app, "@batch=h :vic!u@h PRIVMSG #c :me: old");
        assert!(!app.take_bell());
        feed(&mut app, ":vic!u@h PRIVMSG #c :me: new");
        assert!(app.take_bell());

        enter(&mut app, "/typing on");
        typed(&mut app, "/nick");
        assert!(super::tests::sent(&mut app).is_empty(), "a command");
        ctrl(&mut app, 'u');
        typed(&mut app, "hi");
        let sent = |app: &mut App| super::tests::sent(app);
        assert_eq!(sent(&mut app), ["@+typing=active TAGMSG #c"], "once");
        ctrl(&mut app, 'u');
        assert_eq!(sent(&mut app), ["@+typing=done TAGMSG #c"]);
        feed(&mut app, "@+typing=active :alice!u@h TAGMSG #c");
        feed(&mut app, "@+typing=active :vic!u@h TAGMSG #c");
        feed(&mut app, "@+typing=active :op!u@h TAGMSG me");
        assert_eq!(app.typing(), ["alice", "vic"]);
        feed(&mut app, "@+typing=done :alice!u@h TAGMSG #c");
        feed(&mut app, ":vic!u@h PRIVMSG #c :done");
        assert!(app.typing().is_empty());
    }

    #[test]
    fn editing_and_deleting() {
        let mut app = joined();
        app.tags = true;
        app.echo = true;
        let say = |app: &mut App, tags: &str, nick: &str, text: &str| {
            feed(app, &format!("@{tags} :{nick}!u@h PRIVMSG #c :{text}"));
        };
        let shown = |app: &App| -> Vec<(String, bool)> {
            let lines = app.buffers[1].lines.iter().filter(|l| !l.id.is_empty());
            lines.map(|l| (l.text.clone(), l.is_edited())).collect()
        };
        let line = |text: &str, edited| (text.to_owned(), edited);
        say(&mut app, "msgid=1", "alice", "helo");
        say(&mut app, "msgid=2;+reply=1", "me", "frist");
        say(&mut app, "msgid=3;+draft/edit=1", "vic", "unchecked");
        assert_eq!(last(&app, 1).text, "unchecked");
        assert!(enter(&mut app, "/edit x").is_empty());
        assert!(enter(&mut app, "/delete").is_empty());

        app.edits = true;
        app.offered_caps.push("draft/message-redaction".into());
        feed(&mut app, ":me!u@h NICK myself");
        let edit = "@+draft/edit=2 PRIVMSG #c :first one";
        assert_eq!(enter(&mut app, "/edit first one"), [edit]);
        assert!(enter(&mut app, &format!("/edit {}", "x".repeat(500))).is_empty());
        assert!(app.input.text.starts_with("/edit x"), "not lost");
        ctrl(&mut app, 'u');
        assert_eq!(enter(&mut app, "/delete"), ["REDACT #c 2"]);
        assert_eq!(enter(&mut app, "/delete alice"), ["REDACT #c 1"]);
        assert!(enter(&mut app, "/delete nobody").is_empty());

        say(&mut app, "msgid=9;+draft/edit=2", "myself", "first");
        say(&mut app, "msgid=8;+draft/edit=2", "myself", "older");
        say(&mut app, "msgid=10;+draft/edit=77", "vic", "unknown");
        assert_eq!(shown(&app)[1], line("[re alice: helo] first", true));
        assert_eq!(shown(&app).len(), 3);
        feed(&mut app, ":op!u@h REDACT #c 2 :off topic");
        feed(&mut app, ":alice!u@h REDACT #c 1");
        feed(&mut app, ":alice!u@h REDACT #c 55");
        say(&mut app, "msgid=11;+draft/edit=1", "alice", "back");
        assert_eq!(shown(&app)[0], line("Deleted", false));
        assert_eq!(shown(&app)[1], line("Deleted by op (off topic)", false));
        assert!(enter(&mut app, "/edit x").is_empty());

        // Missed changes, to a message that was shown and to one that was not.
        say(&mut app, "batch=h;msgid=12;+draft/edit=3", "vic", "known");
        say(
            &mut app,
            "batch=h;msgid=13;+draft/edit=4",
            "vic",
            "new to us",
        );
        assert_eq!(
            shown(&app)[2..],
            [line("known", true), line("new to us", true)]
        );
        say(&mut app, "batch=h;msgid=5;relayirc/edited=14", "vic", "x");
        assert!(last(&app, 1).is_edited());
        feed(
            &mut app,
            "@msgid=20 :myself!u@h PRIVMSG #c :\u{1}ACTION waves\u{1}",
        );
        let waves = "@+draft/edit=20 PRIVMSG #c :\u{1}ACTION nods\u{1}";
        assert_eq!(enter(&mut app, "/edit nods"), [waves]);
        feed(
            &mut app,
            &waves.replace(" PRIV", ";msgid=21 :myself!u@h PRIV"),
        );
        assert_eq!(
            (last(&app, 1).kind, &*last(&app, 1).text),
            (LineKind::Action, "nods")
        );
    }

    #[test]
    fn searching() {
        let mut app = joined();
        let texts = |app: &mut App| -> Vec<String> {
            let lines = std::mem::take(&mut app.buffers[app.active].lines);
            let shown = lines.iter().filter(|line| line.kind == LineKind::Info);
            // Without the time, which depends on where the test runs.
            shown
                .map(|line| line.text.get(14..).unwrap_or_default().to_owned())
                .collect()
        };
        feed(&mut app, "@msgid=1 :alice!u@h PRIVMSG #c :Lunch at ten");
        feed(&mut app, "@msgid=2 :vic!u@h PRIVMSG #c :lunch?");
        feed(&mut app, "@msgid=3 :vic!u@h PRIVMSG me :a secret lunch");
        assert!(enter(&mut app, "/search LUNCH").is_empty(), "a guest");
        let lines = app.buffers[1].lines.len();
        assert_eq!(
            app.buffers[1].lines[lines - 3].text,
            "2 messages for \"LUNCH\""
        );
        app.buffers[1].lines.truncate(lines - 3);

        app.searches = true;
        app.account = Some("me".into());
        assert_eq!(
            enter(&mut app, "/search from:alice a;b lunch"),
            ["SEARCH from=alice;text=a\\:b\\slunch;in=#c;limit=20"]
        );
        assert_eq!(
            enter(&mut app, "/search lunch")[0],
            "SEARCH text=lunch;in=#c;limit=20"
        );
        feed(&mut app, "BATCH +h chathistory #c");
        assert_eq!(app.searching.len(), 2, "that was something else");
        for line in [
            "BATCH +a soju.im/search",
            "BATCH -a",
            "BATCH +b soju.im/search",
            "@batch=b;msgid=0;time=2026-01-01T00:00:00.000Z :me!u@h PRIVMSG #c :early lunch",
            "@batch=b;msgid=1;time=2026-01-01T00:00:00.000Z :alice!u@h PRIVMSG #c :Lunch at ten",
            "BATCH -b",
        ] {
            feed(&mut app, line);
        }
        let shown = texts(&mut app);
        assert_eq!(
            shown[2..],
            [
                "#c <me> early lunch",
                "#c <alice> Lunch at ten",
                "#c <vic> lunch?"
            ]
        );

        enter(&mut app, "/search x");
        feed(&mut app, ":s FAIL SEARCH INTERNAL_ERROR * :Wait");
        let errors = app.buffers[1]
            .lines
            .iter()
            .filter(|l| l.kind == LineKind::Error);
        assert_eq!(errors.count(), 1);
        assert!(app.searching.is_empty());
        app.active = 0;
        assert_eq!(
            enter(&mut app, "/search lunch"),
            ["SEARCH text=lunch;limit=20"]
        );
        feed(&mut app, "BATCH +c soju.im/search");
        feed(&mut app, "BATCH -c");
        assert_eq!(texts(&mut app).last().unwrap(), "vic <vic> a secret lunch");
    }

    #[test]
    fn publishing_keys() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = joined();
        app.data_dir = Some(directory.path().into());
        feed(
            &mut app,
            ":srv 900 me me!u@h me :You are now logged in as me",
        );
        assert!(
            sent(&mut app).is_empty(),
            "not to servers that do not know this"
        );
        feed(&mut app, ":srv 005 me relayirc/KEYS :are supported");
        feed(&mut app, ":srv 005 me MONITOR=100 :are supported");
        let published = sent(&mut app);
        assert!(published.len() == 1 && published[0].starts_with("KEYS PUBLISH "));
        let name = app.device.as_ref().unwrap().name();
        feed(&mut app, ":srv KEYS COUNT other 0");
        feed(&mut app, &format!(":srv KEYS COUNT {name} 10"));
        assert!(sent(&mut app).is_empty());
        feed(&mut app, &format!(":srv KEYS COUNT {name} 4"));
        let added = sent(&mut app);
        assert_eq!(added.len(), 6);
        let keys = |line: &String| (line.split(' ').count() - 2) / 2;
        assert_eq!(added.iter().map(keys).sum::<usize>(), 16);
        assert!(added.iter().all(|line| line.len() <= 510));
        feed(&mut app, &format!(":srv KEYS ADDED {name} 7"));
        assert!(sent(&mut app).is_empty(), "the rest is on its way");

        // Only one program can use them.
        let mut second = joined();
        second.data_dir = Some(directory.path().into());
        feed(&mut second, ":srv 005 me relayirc/KEYS :are supported");
        feed(
            &mut second,
            ":srv 900 me me!u@h me :You are now logged in as me",
        );
        assert!(sent(&mut second).is_empty());
        assert!(last(&second, 0).text.contains("another client"));
        for _ in 0..1000 {
            feed(&mut app, &format!(":srv KEYS COUNT {name} 0"));
            if sent(&mut app).is_empty() {
                break;
            }
        }
        assert!(app.new_keys < MAX_NEW_KEYS + ONE_TIME_KEYS);

        // The same device after reconnecting.
        app.on_closed("gone");
        app.on_connected();
        sent(&mut app);
        feed(
            &mut app,
            ":srv 900 * me!u@h me :You are now logged in as me",
        );
        feed(&mut app, ":srv 005 me relayirc/KEYS :are supported");
        assert_eq!(sent(&mut app), published);

        assert_eq!(enter(&mut app, "/devices"), ["KEYS LIST me"]);
        feed(&mut app, &format!(":srv KEYS DEVICE me {name} signing"));
        feed(&mut app, ":srv KEYS DEVICE me phone12345 signing");
        feed(&mut app, ":srv KEYS END me");
        let text = &last(&app, app.active).text;
        let start = &name[..8];
        let expected = format!("Your devices with keys: {start} (this one), phone123");
        assert_eq!(*text, expected);
        assert!(enter(&mut app, &format!("/devices remove {start}")).is_empty());
        assert!(enter(&mut app, "/devices remove x").is_empty());
        let removed = enter(&mut app, "/devices remove phone123");
        assert_eq!(removed, ["KEYS REMOVE phone12345"]);
    }

    #[test]
    fn sharing_images() {
        let mut app = joined();
        let problem = |app: &mut App, text: &str| {
            assert!(enter(app, "/image a b.png").is_empty());
            let line = last(app, app.active);
            assert!(
                line.kind == LineKind::Error && line.text.contains(text),
                "{}",
                line.text
            );
        };
        problem(&mut app, "does not take images");
        feed(&mut app, ":srv 005 me relayirc/IMAGES=5000 :are supported");
        problem(&mut app, "web client only");
        feed(
            &mut app,
            ":srv 005 me relayirc/WEB=https://a.b/?x=1 :are supported",
        );
        problem(&mut app, "Log in first");
        feed(
            &mut app,
            ":srv 900 me me!u@h me :You are now logged in as me",
        );
        app.switch(0);
        problem(&mut app, "Join a channel first");
        app.switch(1);

        assert_eq!(enter(&mut app, "/image a b.png"), ["UPLOAD"]);
        enter(&mut app, "/msg alice");
        assert_eq!(enter(&mut app, "/image second.png"), ["UPLOAD"]);
        assert_eq!(enter(&mut app, "/image third.png"), ["UPLOAD"]);
        feed(&mut app, ":srv UPLOAD permit1");
        feed(&mut app, ":srv UPLOAD permit2");
        feed(&mut app, ":srv FAIL UPLOAD TRY_AGAIN :Too many");
        let uploads = app.take_uploads();
        let about: Vec<_> = uploads.iter().map(|u| (&*u.path, &*u.permit)).collect();
        assert_eq!(about, [("a b.png", "permit1"), ("second.png", "permit2")]);
        assert_eq!(
            (&*uploads[0].web, uploads[0].most),
            ("https://a.b/?x=1", 5000)
        );
        assert_eq!(app.sharing.len(), 2);

        // Each goes where it was meant to, whatever is on screen now.
        feed(&mut app, ":alice!u@h NICK alicia");
        app.on_uploaded(uploads[1].id, Ok("https://a.b/images/2".into()));
        assert_eq!(sent(&mut app), ["PRIVMSG alicia :https://a.b/images/2"]);
        feed(&mut app, ":op!u@h KICK #c me");
        app.on_uploaded(uploads[0].id, Ok("https://a.b/images/1".into()));
        assert!(sent(&mut app).is_empty());
        assert!(last(&app, app.active).text.contains("https://a.b/images/1"));

        assert_eq!(enter(&mut app, "/image x.png"), ["UPLOAD"]);
        feed(&mut app, ":srv UPLOAD permit3");
        let id = app.take_uploads()[0].id;
        app.on_uploaded(id, Err("it is a cat".into()));
        assert_eq!(
            last(&app, app.active).text,
            "Cannot share x.png: it is a cat"
        );
        enter(&mut app, "/image x.png");
        app.on_closed("gone");
        assert!(app.sharing.is_empty());
        feed(&mut app, ":srv UPLOAD unasked");
        assert!(app.take_uploads().is_empty());
    }

    #[test]
    fn completing_files() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap();
        std::fs::create_dir(directory.path().join("my pictures")).unwrap();
        for name in ["a.png", "b.jpg", "c.txt"] {
            std::fs::write(directory.path().join("my pictures").join(name), "").unwrap();
        }
        let mut app = joined();
        typed(&mut app, &format!("/image {root}/my"));
        for expected in ["", "a.png", "b.jpg", "a.png"] {
            key(&mut app, KeyCode::Tab);
            let expected = format!("/image {root}/my pictures/{expected}");
            assert_eq!(app.input.text, expected);
        }
    }

    #[test]
    fn formatting() {
        let mut app = joined();
        app.echo = true;
        app.edits = true;
        app.tags = true;
        app.tell_typing = false;
        assert_eq!(enter(&mut app, "a *b*"), ["PRIVMSG #c :a \u{1d}b\u{1d}"]);
        let red = "PRIVMSG #c :\u{3}04so \u{2}angry\u{2}";
        assert_eq!(enter(&mut app, "/color red so **angry**"), [red]);
        assert!(enter(&mut app, "/color reddish x").is_empty());
        let sent = enter(
            &mut app,
            &format!("/msg bob **{}end**", "word ".repeat(150)),
        );
        assert_eq!(sent.len(), 2);
        assert!(sent[1].starts_with("PRIVMSG bob :\u{2}word"), "still bold");

        app.switch(1);
        feed(
            &mut app,
            "@msgid=1 :vic!u@h PRIVMSG #c :he \u{3}1,1dies\u{3} \u{2}me",
        );
        assert_eq!(last(&app, 1).text, "he dies me");
        assert!(last(&app, 1).highlight);
        feed(&mut app, "@msgid=2;+reply=1 :vic!u@h PRIVMSG #c :\u{2}yes");
        let line = last(&app, 1);
        assert_eq!(line.text, "[re vic: he ▒▒▒ me] yes");
        assert_eq!(&line.text[line.spans[0].range.clone()], "yes");
        feed(
            &mut app,
            "@msgid=3;+draft/edit=2 :vic!u@h PRIVMSG #c :no \u{2}way",
        );
        let line = last(&app, 1);
        assert_eq!(&line.text[line.spans[0].range.clone()], "way");
        enter(&mut app, "/search dies");
        assert!(last(&app, 1).text.ends_with("he ▒▒▒ me"));
        feed(&mut app, ":op!u@h REDACT #c 2");
        assert!(app.buffers[1].line("2").unwrap().spans.is_empty());
    }

    #[test]
    fn messages_of_several_lines() {
        let mut app = joined();
        app.tell_typing = false;
        // Without the capability, each is a message.
        app.on_paste("a\r\rb\r");
        assert_eq!(enter(&mut app, ""), ["PRIVMSG #c :a", "PRIVMSG #c :b"]);
        feed(
            &mut app,
            ":s CAP * LS :batch draft/multiline=max-bytes=600,max-lines=4",
        );
        feed(
            &mut app,
            ":s CAP * ACK :batch message-tags echo-message relayirc/edit draft/multiline",
        );
        sent(&mut app);

        let start = "@msgid=1;+reply=0 :vic!u@h BATCH +a draft/multiline #c";
        for line in [
            start,
            "@batch=a :vic!u@h PRIVMSG #c :one \u{2}me",
            "@batch=a :vic!u@h PRIVMSG #c :",
            "@batch=a :vic!u@h PRIVMSG #c :tw",
            "@batch=a;draft/multiline-concat :vic!u@h PRIVMSG #c :o",
            ":vic!u@h BATCH -a",
        ] {
            feed(&mut app, line);
        }
        let line = last(&app, 1);
        assert_eq!((&*line.text, &*line.from), ("one me\n\ntwo", "vic"));
        assert!(line.highlight);
        assert_eq!(line.preview(), "one me  two");
        assert_eq!(wrap("ab cd\n\ne", 3), [0..2, 3..5, 6..6, 7..8]);

        let expected = [
            "BATCH +m1 draft/multiline #c",
            "@batch=m1 PRIVMSG #c :  a",
            "@batch=m1 PRIVMSG #c :",
            "@batch=m1 PRIVMSG #c :\u{2}b\u{2}",
            "BATCH -m1",
        ];
        assert_eq!(enter(&mut app, "\n  a\n\n**b**\n "), expected);
        let long = enter(&mut app, &"x".repeat(500));
        assert!(long[2].starts_with("@batch=m2;draft/multiline-concat PRIVMSG #c :x"));
        assert_eq!(long.len(), 4);
        for text in ["1\n2\n3\n4\n5".to_owned(), "x".repeat(601)] {
            assert!(enter(&mut app, &text).is_empty());
            assert_eq!(std::mem::take(&mut app.input).text, text, "not lost");
        }
        let action = "PRIVMSG #c :\u{1}ACTION waves slowly\u{1}";
        assert_eq!(enter(&mut app, "/me waves\nslowly"), [action]);

        feed(&mut app, "@msgid=2 :me!u@h PRIVMSG #c :short");
        let sent = enter(&mut app, "/edit now\nlong");
        assert_eq!(sent[0], "@+draft/edit=2 BATCH +m3 draft/multiline #c");
        for line in [
            "@msgid=3;+draft/edit=2 :me!u@h BATCH +b draft/multiline #c",
            "@batch=b :me!u@h PRIVMSG #c :now",
            "@batch=b :me!u@h PRIVMSG #c :long",
            ":me!u@h BATCH -b",
        ] {
            feed(&mut app, line);
        }
        assert_eq!(last(&app, 1).text, "now\nlong");
        assert!(last(&app, 1).is_edited());
    }

    #[test]
    fn where_new_messages_begin() {
        let mut app = joined();
        let say = |app: &mut App| feed(app, ":vic!u@h PRIVMSG #c :hi");
        let new = |app: &App| app.buffers[1].new_lines;
        say(&mut app);
        assert_eq!(new(&app), 0, "we are looking");
        app.focus(false);
        feed(&mut app, ":vic!u@h TOPIC #c :t");
        say(&mut app);
        say(&mut app);
        assert_eq!(new(&app), 2);
        app.focus(true);
        say(&mut app);
        assert_eq!(new(&app), 3, "it stays in its place while we read");
        app.focus(false);
        say(&mut app);
        assert_eq!(new(&app), 1);
        app.focus(true);
        app.switch(0);
        assert_eq!(new(&app), 0);
        say(&mut app);
        app.switch(1);
        assert_eq!(new(&app), 1);
        enter(&mut app, "answer");
        assert_eq!(new(&app), 0);
    }

    #[test]
    fn ignoring_people() {
        let mut app = joined();
        enter(&mut app, "/ignore ME");
        assert_eq!(last(&app, 1).text, "You cannot ignore yourself");
        assert!(enter(&mut app, "/ignore Alice").is_empty());
        let shown = |app: &mut App, nick: &str| {
            let before = app.buffers[1].lines.len();
            feed(app, &format!(":{nick}!u@h PRIVMSG #c :me: hi"));
            app.buffers[1].lines.len() > before
        };
        assert!(!shown(&mut app, "alice"));
        feed(&mut app, ":alice!u@h PRIVMSG me :psst");
        feed(&mut app, ":alice!u@h INVITE me #x");
        assert_eq!(app.buffers.len(), 2, "no conversation");
        assert!(shown(&mut app, "albert"));

        // Another name does not help, but whoever has it next is not to blame.
        feed(&mut app, ":alice!u@h NICK carol");
        assert!(!shown(&mut app, "carol"));
        feed(&mut app, ":carol!u@h QUIT :bye");
        assert!(shown(&mut app, "carol"));
        assert!(!shown(&mut app, "alice"));
        enter(&mut app, "/ignore");
        assert_eq!(last(&app, 1).text, "Ignored: Alice");
        enter(&mut app, "/unignore alice");
        assert!(shown(&mut app, "alice"));
        enter(&mut app, "/unignore alice");
        assert_eq!(last(&app, 1).text, "alice is not ignored");
    }

    #[test]
    fn channel_passwords_are_remembered() {
        let mut app = joined();
        assert_eq!(enter(&mut app, "/join #k wrong"), ["JOIN #k wrong"]);
        feed(&mut app, ":s 475 me #k :Cannot join channel (+k)");
        assert!(last(&app, 1).text.contains("/join #k <password>"));
        assert_eq!(enter(&mut app, "/join #k"), ["JOIN #k"], "forgotten");
        assert_eq!(enter(&mut app, "/join #k pass"), ["JOIN #k pass"]);
        feed(&mut app, ":me!u@h JOIN #k");
        feed(&mut app, ":op!u@h MODE #c +lk 5 new");
        let mut again = |expected: &[&str]| {
            app.on_closed("gone");
            app.on_connected();
            app.take_outgoing();
            feed(&mut app, ":s 001 me :Welcome");
            assert_eq!(sent(&mut app), expected);
            feed(&mut app, ":me!u@h JOIN #c");
            feed(&mut app, ":me!u@h JOIN #k");
            feed(&mut app, ":op!u@h MODE #c -k *");
            feed(&mut app, ":s 324 me #k +ntk changed");
        };
        again(&["JOIN #c new", "JOIN #k pass"]);
        again(&["JOIN #c", "JOIN #k changed"]);
    }

    #[test]
    fn private_history() {
        let mut app = joined();
        assert_eq!(enter(&mut app, "/history"), ["HISTORY"]);
        assert_eq!(enter(&mut app, "/history 2h  seen"), ["HISTORY 2h seen"]);
        feed(&mut app, ":s NOTE HISTORY ON me 2h :Stored for 2h");
        assert_eq!(last(&app, 1).text, "Stored for 2h");
        // Messages from while we were away, and what we said ourselves.
        feed(&mut app, ":s BATCH +h chathistory bob");
        feed(&mut app, "@batch=h;msgid=1 :bob!u@h PRIVMSG me :hello?");
        feed(&mut app, "@batch=h;msgid=2 :me!u@h PRIVMSG bob :yes");
        feed(&mut app, ":s BATCH -h");
        let bob = app.find("bob").unwrap();
        assert_eq!(app.buffers.len(), 3);
        assert_eq!(app.buffers[bob].unread, 1);
        assert_eq!(last(&app, bob).text, "End of earlier messages");
    }

    #[test]
    fn a_replaced_session_does_not_come_back() {
        let mut app = with_login("secret");
        feed(&mut app, "ERROR :Connection reset");
        assert!(!app.refused);
        feed(&mut app, "ERROR :Replaced by the account owner");
        assert!(app.refused);
    }

    #[test]
    fn reconnecting_restores_the_session() {
        let mut app = joined();
        feed(&mut app, ":me!u@h JOIN #d");
        feed(&mut app, ":me!u@h JOIN #left");
        feed(&mut app, ":me!u@h PART #left");
        feed(&mut app, ":me!u@h JOIN #kicked");
        feed(&mut app, ":op!u@h KICK #kicked me");
        feed(&mut app, ":me!u@h NICK newme");
        app.switch(1);
        sent(&mut app);
        app.on_closed("gone");
        assert_eq!(last(&app, 1).text, "Disconnected: gone");
        assert!(app.buffers.iter().all(|b| b.unread == 0));
        assert!(enter(&mut app, "lost?").is_empty());
        assert!(enter(&mut app, "/reconnect").is_empty());
        assert!(app.take_reconnect() && !app.take_reconnect());

        app.on_connected();
        assert_eq!(
            sent(&mut app),
            ["CAP LS 302", "NICK newme", "USER me 0 * :me"]
        );
        // Dropped again before rejoining: nothing may be forgotten.
        feed(&mut app, ":s 001 newme :Welcome");
        assert_eq!(sent(&mut app), ["JOIN #c,#d"]);
        app.on_closed("again");
        app.on_connected();
        feed(&mut app, ":s 001 newme :Welcome");
        assert_eq!(sent(&mut app).last().unwrap(), "JOIN #c,#d");
        feed(&mut app, ":newme!u@h JOIN #c");
        feed(&mut app, ":newme!u@h JOIN #d");
        assert_eq!(app.active, 1, "rejoining leaves the focus alone");
        assert_eq!(enter(&mut app, "back"), ["PRIVMSG #c :back"]);
    }

    #[test]
    fn channels_are_shared_with_other_devices() {
        let mut app = with_login("secret");
        app.channels = vec!["#b".into(), "#new".into()];
        let connect = |app: &mut App, channels: &[&str]| {
            feed(app, ":s 900 * * me :in");
            feed(app, ":s 001 name :Welcome");
            for channel in channels {
                feed(app, &format!(":name!u@h JOIN {channel}"));
            }
            sent(app);
            feed(app, ":s 376 name :End");
        };
        app.on_closed("gone");
        app.on_connected();
        app.returning = false;
        connect(&mut app, &["#a", "#b", "#z"]);
        assert_eq!(sent(&mut app), ["JOIN #new"], "and no NICK");
        assert_eq!(app.active_buffer().name, "#b", "one that was asked for");
        feed(&mut app, ":name!u@h JOIN #new");
        assert_eq!(app.active_buffer().name, "#new");

        // Meanwhile, another device leaves one and joins one.
        app.on_closed("gone");
        app.on_connected();
        connect(&mut app, &["#a", "#b", "#new", "#other"]);
        assert!(sent(&mut app).is_empty());
        let left = app.find("#z").unwrap();
        assert!(last(&app, left).text.ends_with("on another device"));
        assert_eq!(app.channels, ["#a", "#b", "#new", "#other"]);
        assert_eq!(app.active_buffer().name, "#new");

        // After a restart of the server, nobody is in any channel.
        app.on_closed("gone");
        app.on_connected();
        connect(&mut app, &[]);
        assert_eq!(sent(&mut app), ["JOIN #a,#b,#new,#other"]);

        feed(&mut app, ":name!u@h PRIVMSG bob :from my phone");
        let bob = app.find("bob").unwrap();
        assert_eq!(last(&app, bob).text, "from my phone");
        assert_eq!(app.buffers[bob].unread, 0);
    }

    #[test]
    fn nickname_is_reclaimed_from_a_dead_session() {
        let mut app = joined();
        for _ in 0..2 {
            app.on_closed("gone");
            app.on_connected();
            assert!(sent(&mut app).contains(&"NICK me".to_owned()));
            feed(&mut app, ":s 433 * me :in use");
            feed(&mut app, ":s 001 me_ :Welcome");
            feed(&mut app, ":me_!u@h JOIN #c");
            sent(&mut app);
        }
        feed(&mut app, ":op!u@h QUIT :bye");
        assert!(sent(&mut app).is_empty());
        feed(&mut app, ":me!u@h QUIT :Ping timeout");
        assert_eq!(sent(&mut app), ["NICK me"]);
        feed(&mut app, ":me_!u@h NICK me");
        assert!(app.reclaim.is_none());
    }

    #[test]
    fn channels_closed_while_offline_stay_closed() {
        let mut app = joined();
        app.on_closed("gone");
        enter(&mut app, "/part");
        app.on_connected();
        sent(&mut app);
        feed(&mut app, ":s 001 me :Welcome");
        assert!(sent(&mut app).is_empty());
    }

    #[test]
    fn a_wrong_password_is_final_until_the_next_attempt() {
        let mut app = app();
        app.on_closed("gone");
        app.on_connected();
        feed(&mut app, ":s 464 me :Password incorrect");
        assert!(app.refused);
        app.on_connected();
        assert!(!app.refused);
    }

    #[test]
    fn private_conversations() {
        let mut app = joined();
        assert_eq!(enter(&mut app, "/msg bob hi"), ["PRIVMSG bob :hi"]);
        assert_eq!(app.active_buffer().name, "bob");
        assert_eq!(last(&app, 2).text, "hi");
        feed(&mut app, ":bob!u@h NICK robert");
        assert_eq!(app.active_buffer().name, "robert");
        assert!(enter(&mut app, "/part").is_empty());
        assert_eq!((app.buffers.len(), app.active), (2, 1));
    }

    #[test]
    fn echo_message_is_not_shown_twice() {
        let mut app = joined();
        feed(&mut app, ":s CAP me ACK :echo-message");
        let before = app.buffers[1].lines.len();
        enter(&mut app, "hello");
        assert_eq!(app.buffers[1].lines.len(), before);
        feed(&mut app, ":me!u@h PRIVMSG #c :hello");
        assert_eq!(last(&app, 1).text, "hello");
        feed(&mut app, ":me!u@h PRIVMSG bob :yo");
        assert_eq!(app.buffers[2].name, "bob");
    }

    #[test]
    fn missed_messages_are_marked_and_not_repeated() {
        let mut app = joined();
        feed(&mut app, "@msgid=1 :op!u@h PRIVMSG #c :live");
        let before = app.buffers[1].lines.len();
        feed(&mut app, ":s BATCH +h chathistory #c");
        feed(&mut app, "@batch=h;msgid=1 :op!u@h PRIVMSG #c :live");
        feed(&mut app, ":s BATCH -h");
        assert_eq!(app.buffers[1].lines.len(), before, "nothing new to show");

        feed(&mut app, ":s BATCH +h chathistory #c");
        for id in [1, 2, 3] {
            let time = "2020-02-03T12:00:00.000Z";
            let tags = format!("@batch=h;msgid={id};time={time}");
            feed(&mut app, &format!("{tags} :op!u@h PRIVMSG #c :m{id}"));
        }
        feed(&mut app, ":s BATCH -h");
        feed(&mut app, "@msgid=4 :op!u@h PRIVMSG #c :now");
        let lines: Vec<&str> = app.buffers[1]
            .lines
            .iter()
            .skip(before)
            .map(|line| line.text.as_str())
            .collect();
        assert_eq!(lines[0], "Earlier messages:");
        assert!(lines[1].ends_with("February 2020"), "{lines:?}");
        assert_eq!(lines[2..5], ["m2", "m3", "End of earlier messages"]);
        assert_eq!(
            (lines.len(), lines[6]),
            (7, "now"),
            "today is marked as well"
        );
    }

    #[test]
    fn kicked_then_parted() {
        let mut app = joined();
        feed(&mut app, ":op!u@h KICK #c me :bad");
        assert!(enter(&mut app, "hello?").is_empty());
        assert!(enter(&mut app, "/part").is_empty());
        assert_eq!(app.buffers.len(), 1);
    }

    #[test]
    fn completion_cycles_and_addresses() {
        let mut app = joined();
        typed(&mut app, "al");
        key(&mut app, KeyCode::Tab);
        assert_eq!(app.input.text, "albert: ");
        key(&mut app, KeyCode::Tab);
        assert_eq!(app.input.text, "alice: ");
        typed(&mut app, "ask VI");
        key(&mut app, KeyCode::Tab);
        assert_eq!(app.input.text, "alice: ask vic ");
        ctrl(&mut app, 'u');
        typed(&mut app, "/jo");
        key(&mut app, KeyCode::Tab);
        assert_eq!(app.input.text, "/join ");
        typed(&mut app, "zzz");
        key(&mut app, KeyCode::Tab);
        assert_eq!(app.input.text, "/join zzz");
    }

    #[test]
    fn history_restores_the_draft() {
        let mut app = joined();
        enter(&mut app, "one");
        enter(&mut app, "two");
        typed(&mut app, "draft");
        let mut seen = Vec::new();
        for code in [
            KeyCode::Up,
            KeyCode::Up,
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::Down,
        ] {
            key(&mut app, code);
            seen.push(app.input.text.clone());
        }
        assert_eq!(seen, ["two", "one", "one", "two", "draft"]);
    }

    #[test]
    fn editing_respects_graphemes() {
        let mut app = joined();
        typed(&mut app, "ae\u{301}b");
        key(&mut app, KeyCode::Left);
        key(&mut app, KeyCode::Backspace);
        assert_eq!(app.input.text, "ab");
        key(&mut app, KeyCode::Delete);
        key(&mut app, KeyCode::Delete);
        assert_eq!(app.input.text, "a");
        ctrl(&mut app, 'w');
        app.on_paste("x\r\n/quit\n");
        assert_eq!(app.input.text, "x\n/quit");
        assert_eq!(app.input.displayed(), ("x↵/quit".into(), 9));
        assert!(sent(&mut app).is_empty(), "pasting never submits");
    }

    #[test]
    fn scrolling_past_folded_lines() {
        let mut app = joined();
        for n in 0..30 {
            feed(&mut app, &format!(":op!u@h PRIVMSG #c :{n}"));
        }
        for n in 0..50 {
            feed(&mut app, &format!(":a{n}!u@h JOIN #c"));
        }
        feed(&mut app, ":op!u@h PRIVMSG #c :end");
        let buffer = &mut app.buffers[1];
        let len = buffer.lines.len();
        assert_eq!((buffer.folded(len), buffer.folded(len - 1)), (1, 50));
        buffer.scroll_up(3);
        assert_eq!(buffer.scroll, 52);
        buffer.scroll_down(2);
        assert_eq!(buffer.scroll, 1);
        buffer.scroll_up(1000);
        assert!(buffer.scroll < len);
        buffer.unfolded = true;
        assert_eq!(buffer.folded(len - 1), 1);
        buffer.scroll_down(1000);
        assert_eq!((buffer.scroll, buffer.folded(0)), (0, 0));
    }

    #[test]
    fn scrolled_view_stays_put() {
        let mut app = joined();
        for n in 0..50 {
            feed(&mut app, &format!(":op!u@h PRIVMSG #c :{n}"));
        }
        key(&mut app, KeyCode::PageUp);
        feed(&mut app, ":op!u@h PRIVMSG #c :new");
        assert_eq!(app.buffers[1].scroll, 11);
        key(&mut app, KeyCode::PageDown);
        key(&mut app, KeyCode::PageDown);
        assert_eq!(app.buffers[1].scroll, 0);
    }

    #[test]
    fn sanitizing() {
        assert_eq!(sanitize("\u{3}04,12red\u{3} \u{2}bold\u{f}"), "red bold");
        assert_eq!(sanitize("\u{3}4,x"), ",x");
        assert_eq!(sanitize("\u{1b}]0;pwned\u{7}\u{9b}31m"), "]0;pwned31m");
        assert_eq!(sanitize("a\u{202e}b\tc"), "ab c");
    }

    #[test]
    fn long_messages_are_split_without_loss() {
        assert_eq!(split_text("aaa bbb ccc", 7), ["aaa", "bbb ccc"]);
        assert_eq!(split_text("ééééé", 4), ["éé", "éé", "é"]);
        let mut app = joined();
        let parts = enter(&mut app, &"word ".repeat(300));
        assert!(parts.len() > 2);
        let words: usize = parts.iter().map(|p| p.matches("word").count()).sum();
        assert_eq!(words, 300);
        // Must still fit once the server has prefixed our hostmask.
        assert!(parts.iter().all(|p| p.len() + 80 <= 510));
    }

    #[test]
    fn wrapping() {
        let rows = |text: &str, width| -> Vec<String> {
            wrap(text, width)
                .into_iter()
                .map(|r| text[r].to_owned())
                .collect()
        };
        assert_eq!(rows("", 5), [""]);
        assert_eq!(rows("hello world", 5), ["hello", "world"]);
        assert_eq!(rows("hello world", 8), ["hello", "world"]);
        assert_eq!(rows("abcdefgh", 3), ["abc", "def", "gh"]);
        assert_eq!(rows("日本語", 4), ["日本", "語"]);
        assert_eq!(rows("a b c d", 3), ["a b", "c d"]);
    }

    #[test]
    fn odd_messages_do_not_panic() {
        let mut app = joined();
        for command in [
            "JOIN", "PART", "KICK", "QUIT", "NICK", "TOPIC", "MODE", "INVITE", "PRIVMSG", "CAP",
            "001", "005", "332", "353", "366", "433", "999", "WAT",
        ] {
            for args in ["", " #c", " #c :", " me #c", " #c +o-+vb", " :", " a b c d"] {
                feed(&mut app, &format!("{command}{args}"));
                feed(&mut app, &format!(":me!u@h {command}{args}"));
                feed(&mut app, &format!(":op {command}{args}"));
                let _ = (app.active_buffer(), app.sorted_members());
            }
        }
        app.on_closed("gone");
    }
}
