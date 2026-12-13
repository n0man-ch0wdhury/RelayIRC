//! Message history: what logged-in channel members missed while away, and what
//! was said earlier since they joined.
//!
//! The hub answers from memory, so replayed and live messages stay in order.
//! SQLite holds a copy for restarts, written by a thread of its own.
//!
//! Messages are kept only for *readers*: accounts that joined a channel and
//! have not left it on purpose. A channel without readers has no history, as
//! there would be nobody to show it to.
//!
//! A private conversation is kept in the same way, with both accounts as its
//! readers, if both have asked for that.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use relayirc_proto::{Message, PrefixRef, Tag, irc_lower};
use rusqlite::{Connection, Transaction, params};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::warn;

use crate::database;
use crate::metrics::LOST_WRITES;
use crate::vault::Vault;

pub const MIN_RETENTION: Duration = Duration::from_secs(60);
pub const MAX_RETENTION: Duration = Duration::from_secs(7 * 24 * 3600);
/// Messages kept per channel, whatever their age.
const MAX_ENTRIES: usize = 500;
/// Channels remembered per account.
const MAX_CHANNELS_PER_READER: usize = 100;
/// Private conversations kept per account.
const MAX_CONVERSATIONS: usize = 100;
/// Channels whose settings are remembered, and as many accounts.
const MAX_SETTINGS: usize = 10_000;
/// Accounts not seen in a channel for this long are no longer its readers, and
/// the settings of a channel unused for this long are forgotten.
const LIFETIME: Duration = Duration::from_secs(30 * 24 * 3600);
const MICROS_PER_DAY: i64 = 24 * 3600 * 1_000_000;
/// Changes waiting to be written.
const SAVE_QUEUE: usize = 8192;

/// On a new text for a message: the ID of that message.
pub const EDIT: &str = "+draft/edit";
/// On a message with a new text: the ID of the last change.
const EDITED: &str = "relayirc/edited";

/// A message's identity and time in one: microseconds since the Unix epoch,
/// adjusted to be unique and increasing.
pub type MessageId = i64;

pub fn micros(duration: Duration) -> i64 {
    i64::try_from(duration.as_micros()).unwrap_or(i64::MAX)
}

/// Parses a retention such as `30m`, `12h` or `7d`, within the allowed range.
pub fn parse_retention(text: &str) -> Result<Duration> {
    let digits = text.trim_end_matches(|c: char| !c.is_ascii_digit());
    let unit = match &text[digits.len()..] {
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => bail!("use a number followed by m, h or d, such as 12h"),
    };
    let duration = digits
        .parse::<u32>()
        .ok()
        .map(|n| Duration::from_secs(u64::from(n) * unit))
        .filter(|d| (MIN_RETENTION..=MAX_RETENTION).contains(d));
    ensure!(duration.is_some(), "use a time between 1m and 7d");
    Ok(duration.unwrap_or(MAX_RETENTION))
}

/// The inverse of [`parse_retention`], in the largest unit that fits exactly.
pub fn format_retention(retention: Duration) -> String {
    let minutes = retention.as_secs() / 60;
    if minutes.is_multiple_of(1440) {
        format!("{}d", minutes / 1440)
    } else if minutes.is_multiple_of(60) {
        format!("{}h", minutes / 60)
    } else {
        format!("{minutes}m")
    }
}

/// The key of the conversation between two accounts, in place of a channel's.
/// Neither names of accounts nor of channels contain spaces.
pub fn conversation(a: &str, b: &str) -> String {
    format!("{} {}", a.min(b), a.max(b))
}

/// The accounts in a conversation, or `None` if the key is a channel's.
fn parties(key: &str) -> Option<(&str, &str)> {
    key.split_once(' ')
}

/// Whom an account is talking to in a conversation.
pub fn other_party<'a>(key: &'a str, account: &str) -> Option<&'a str> {
    let (a, b) = parties(key)?;
    Some(if a == account { b } else { a })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub id: MessageId,
    /// The sender's account. Not known for old messages in channels.
    pub account: Option<String>,
    /// The sender's `nick!user@host`.
    pub source: String,
    /// `PRIVMSG`, `NOTICE`, `TAGMSG` for reactions, or `REDACT` for deletions.
    /// The text of the last is the message's ID, a space and a reason.
    pub command: String,
    /// What the message replies or reacts to, and how.
    pub tags: Vec<Tag>,
    pub text: String,
    /// When to delete the message, on the same scale as `id`.
    pub expires: i64,
    /// Delete it earlier, once every reader has received it.
    pub until_seen: bool,
}

impl Entry {
    /// Whether it stands for itself, rather than for something done to a message.
    fn is_message(&self) -> bool {
        !matches!(&*self.command, "TAGMSG" | "REDACT") && self.edits().is_none()
    }

    /// The message that this is a new text for.
    pub fn edits(&self) -> Option<MessageId> {
        let tag = self.tags.iter().find(|tag| tag.key == EDIT)?;
        tag.value.parse().ok()
    }

    /// Whether it makes no sense without a message.
    fn belongs_to(&self, id: &str) -> bool {
        let is_reply = |tag: &Tag| tag.key.ends_with("reply") && tag.value == id;
        let reacts = self.command == "TAGMSG" && self.tags.iter().any(is_reply);
        reacts || self.edits().is_some_and(|edited| edited.to_string() == id)
    }
}

/// What a client understands besides messages.
#[derive(Debug, Clone, Copy)]
pub struct Extras {
    pub reactions: bool,
    pub deletions: bool,
    pub edits: bool,
}

impl Extras {
    fn include(self, entry: &Entry) -> bool {
        match &*entry.command {
            "TAGMSG" => self.reactions,
            "REDACT" => self.deletions,
            // The message itself has the new text as well.
            _ => self.edits || entry.edits().is_none(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Reader {
    /// Messages up to this one are from before the account joined, and none of
    /// its business.
    since: MessageId,
    /// The last message the account has received.
    seen: MessageId,
}

#[derive(Debug, Default)]
struct Room {
    entries: VecDeque<Entry>,
    /// By account key.
    readers: HashMap<String, Reader>,
}

/// A place in the history named by a client. A time only counts milliseconds,
/// so it stands for all IDs within one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Position {
    first: MessageId,
    last: MessageId,
}

impl Position {
    pub fn message(id: MessageId) -> Self {
        Self {
            first: id,
            last: id,
        }
    }

    pub fn time(millis: i64) -> Self {
        let first = millis.saturating_mul(1000);
        Self {
            first,
            last: first.saturating_add(999),
        }
    }
}

/// Which messages a client asks for. The positions themselves are excluded,
/// except for `Around`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selection {
    Before(Position),
    After(Position),
    /// The newest ones, or the newest ones after a position.
    Latest(Option<Position>),
    Around(Position),
    /// Counted from the first position towards the second.
    Between(Position, Position),
}

impl Selection {
    /// For `Between`: whether an ID lies within.
    pub fn contains(self, id: MessageId) -> bool {
        match self {
            Self::Between(a, b) if a.first <= b.first => a.last < id && id < b.first,
            Self::Between(a, b) => b.last < id && id < a.first,
            _ => true,
        }
    }

    /// For `Between`: whether it counts from newer to older.
    pub fn is_backwards(self) -> bool {
        matches!(self, Self::Between(a, b) if a.first > b.first)
    }
}

/// Messages in order, and whether there are no more where they came from.
#[derive(Debug)]
pub struct Page<'a> {
    pub entries: Vec<&'a Entry>,
    pub end: bool,
}

/// What to look for in messages. All of it must fit.
#[derive(Debug, Default)]
pub struct Query {
    /// In lower case. Each may be part of a word in the message.
    pub words: Vec<String>,
    /// Names and accounts of the sender, case-folded. Any will do.
    pub from: Vec<String>,
    /// Both inclusive. With `after`, the oldest messages are found first.
    pub after: Option<Position>,
    pub before: Option<Position>,
    pub limit: usize,
}

impl Query {
    fn matches(&self, entry: &Entry) -> bool {
        let is_sender = |name: &String| {
            entry.account.as_ref() == Some(name)
                || irc_lower(PrefixRef::parse(&entry.source).name) == *name
        };
        if !entry.is_message()
            || self.after.is_some_and(|at| entry.id < at.first)
            || self.before.is_some_and(|at| entry.id > at.last)
            || !self.from.is_empty() && !self.from.iter().any(is_sender)
        {
            return false;
        }
        if self.words.is_empty() {
            return true;
        }
        let text = entry.text.strip_prefix("\u{1}ACTION ");
        let text = text.unwrap_or(&entry.text).to_lowercase();
        self.words.iter().all(|word| text.contains(word))
    }
}

/// What channel operators have chosen with `+H` and `+D`, or an account for its
/// private messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub retention: Option<Duration>,
    pub until_seen: bool,
}

#[derive(Debug)]
enum Save {
    Settings {
        channel: String,
        settings: Settings,
        used: i64,
    },
    ForgetSettings(String),
    Message {
        channel: String,
        entry: Entry,
    },
    Delete(Vec<MessageId>),
    Reader {
        channel: String,
        account: String,
        reader: Reader,
    },
    RemoveReader {
        channel: String,
        account: String,
    },
}

pub struct History {
    /// By case-folded channel name.
    rooms: HashMap<String, Room>,
    /// The keys of each account's conversations.
    conversations: HashMap<String, HashSet<String>>,
    /// Settings and when they were last in use, by channel or account.
    settings: HashMap<String, (Settings, i64)>,
    saves: mpsc::Sender<Save>,
}

impl History {
    /// Loads what is still current and starts the writer, which ends once the
    /// history is dropped and everything is written. Also returns the highest
    /// ID in use.
    pub fn start(
        mut db: Connection,
        vault: Vault,
        now: i64,
    ) -> Result<(Self, JoinHandle<()>, MessageId)> {
        // A crash may lose the last moments, which is fine for chat and saves
        // waiting for the disk on every message.
        db.pragma_update(None, "synchronous", "NORMAL")?;
        // Overwrite deleted messages rather than leave them in the file.
        db.pragma_update(None, "secure_delete", true)?;
        encrypt_old(&mut db, &vault)?;
        db.execute("DELETE FROM messages WHERE expires <= ?1", [now])?;

        let mut rooms: HashMap<String, Room> = HashMap::new();
        let mut newest = 0;
        let mut query = db.prepare("SELECT channel, account, seen, since FROM readers")?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let room = rooms.entry(row.get(0)?).or_default();
            let reader = Reader {
                seen: row.get(2)?,
                since: row.get(3)?,
            };
            room.readers.insert(row.get(1)?, reader);
            newest = newest.max(reader.seen);
        }
        drop(rows);
        drop(query);
        let mut query = db.prepare(
            "SELECT channel, id, expires, until_seen, content FROM messages ORDER BY id",
        )?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let channel: String = row.get(0)?;
            let id = row.get(1)?;
            let entry = unseal(&vault, &channel, id, row.get(4)?)
                .map(|(source, command, text)| {
                    // As written by `write_message`.
                    let (account, source) = match source.split_once(' ') {
                        Some((account, source)) => (Some(account.into()), source.into()),
                        None => (None, source),
                    };
                    let (command, tags) = match command.split_once(' ') {
                        Some((command, tags)) => (command.into(), parse_tags(tags)),
                        None => (command, Vec::new()),
                    };
                    Ok::<_, rusqlite::Error>(Entry {
                        id,
                        account,
                        source,
                        command,
                        tags,
                        text,
                        expires: row.get(2)?,
                        until_seen: row.get(3)?,
                    })
                })
                .context("cannot decrypt stored messages")??;
            newest = newest.max(id);
            let room = rooms.entry(channel).or_default();
            room.entries.push_back(entry);
        }
        drop(rows);
        drop(query);

        let mut settings = HashMap::new();
        let mut query =
            db.prepare("SELECT channel, retention, until_seen, used FROM channel_settings")?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let seconds: Option<u32> = row.get(1)?;
            let chosen = Settings {
                retention: seconds.map(|s| Duration::from_secs(s.into())),
                until_seen: row.get(2)?,
            };
            settings.insert(row.get(0)?, (chosen, row.get(3)?));
        }
        drop(rows);
        drop(query);

        let (saves, writer) =
            database::start_writer(db, SAVE_QUEUE, move |tx, save| write(tx, &vault, save));
        let mut conversations: HashMap<String, HashSet<String>> = HashMap::new();
        for key in rooms.keys() {
            for account in parties(key).into_iter().flat_map(|(a, b)| [a, b]) {
                let keys = conversations.entry(account.into()).or_default();
                keys.insert(key.clone());
            }
        }
        let history = Self {
            rooms,
            conversations,
            settings,
            saves,
        };
        Ok((history, writer, newest))
    }

    fn save(&self, save: Save) {
        // Memory stays right either way; only a restart would notice.
        if self.saves.try_send(save).is_err() {
            LOST_WRITES.add(1);
            warn!("the disk is too slow; some history will not survive a restart");
        }
    }

    /// The number of messages kept, for all channels.
    pub fn len(&self) -> usize {
        self.rooms.values().map(|room| room.entries.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// What was chosen for a channel, if anything was.
    pub fn settings(&self, channel: &str) -> Option<Settings> {
        self.settings.get(channel).map(|(settings, _)| *settings)
    }

    /// Remembers what was chosen for a channel. False if there is no room,
    /// since dropping another channel's choice could undo its `-H`.
    pub fn set_settings(&mut self, channel: &str, settings: Settings, now: i64) -> bool {
        // Counted separately, so that accounts cannot use up the room.
        let is_channel = |key: &str| key.starts_with('#');
        let kind = is_channel(channel);
        if !self.settings.contains_key(channel)
            && self
                .settings
                .keys()
                .filter(|k| is_channel(k) == kind)
                .count()
                >= MAX_SETTINGS
        {
            return false;
        }
        self.settings.insert(channel.into(), (settings, now));
        self.save(Save::Settings {
            channel: channel.into(),
            settings,
            used: now,
        });
        true
    }

    /// Keeps the settings of channels in use, and forgets those long unused.
    fn sweep_settings(&mut self, now: i64, in_use: impl Fn(&str) -> bool) {
        let mut saves = Vec::new();
        self.settings.retain(|channel, (settings, used)| {
            if in_use(channel) {
                if *used / MICROS_PER_DAY != now / MICROS_PER_DAY {
                    *used = now;
                    saves.push(Save::Settings {
                        channel: channel.clone(),
                        settings: *settings,
                        used: now,
                    });
                }
                return true;
            }
            let keep = *used > now.saturating_sub(micros(LIFETIME));
            if !keep {
                saves.push(Save::ForgetSettings(channel.clone()));
            }
            keep
        });
        for save in saves {
            self.save(save);
        }
    }

    /// How an account wants its private messages to be kept, if at all.
    pub fn private(&self, account: &str) -> Option<(Duration, bool)> {
        let settings = self.settings(account)?;
        Some((settings.retention?, settings.until_seen))
    }

    /// How messages between two accounts are kept: only if both want that, and
    /// in the way that leaves less.
    pub fn between(&self, a: &str, b: &str) -> Option<(Duration, bool)> {
        let ((time_a, seen_a), (time_b, seen_b)) = (self.private(a)?, self.private(b)?);
        Some((time_a.min(time_b), seen_a || seen_b))
    }

    /// The keys of an account's conversations, in order.
    pub fn conversations(&self, account: &str) -> Vec<String> {
        let keys = self.conversations.get(account);
        let mut keys: Vec<String> = keys.into_iter().flatten().cloned().collect();
        keys.sort_unstable();
        keys
    }

    /// Keeps a private message, whose `account` is the sender. False if either
    /// account has too many conversations.
    pub fn record_private(&mut self, from: &str, to: &str, entry: Entry) -> bool {
        let key = conversation(from, to);
        let before = entry.id - 1;
        if !self.rooms.contains_key(&key) {
            let full = |account| {
                let keys = self.conversations.get(account);
                keys.is_some_and(|keys| keys.len() >= MAX_CONVERSATIONS)
            };
            if full(from) || full(to) {
                return false;
            }
            for account in [from, to] {
                let keys = self.conversations.entry(account.into()).or_default();
                keys.insert(key.clone());
                self.insert_reader(&key, account, before);
            }
        }
        // Senders know what they wrote, unless they have missed an answer.
        let newest = self.newest(&key);
        let up_to_date = self.rooms.get(&key).and_then(|room| room.readers.get(from));
        let up_to_date = up_to_date.is_some_and(|reader| reader.seen >= newest);
        let id = entry.id;
        self.record(&key, entry);
        if up_to_date {
            self.mark_seen(&key, from, id);
        }
        true
    }

    /// Deletes a conversation.
    fn drop_conversation(&mut self, key: &str) {
        for account in parties(key).into_iter().flat_map(|(a, b)| [a, b]) {
            if let Some(keys) = self.conversations.get_mut(account) {
                keys.remove(key);
                if keys.is_empty() {
                    self.conversations.remove(account);
                }
            }
            self.remove_reader(key, account);
        }
    }

    /// Deletes all of an account's conversations.
    pub fn drop_conversations(&mut self, account: &str) {
        for key in self.conversations(account) {
            self.drop_conversation(&key);
        }
    }

    /// Keeps a message, if the channel has anyone to keep it for.
    pub fn record(&mut self, channel: &str, entry: Entry) {
        let Some(room) = self.rooms.get_mut(channel) else {
            return;
        };
        room.entries.push_back(entry.clone());
        let dropped = if room.entries.len() > MAX_ENTRIES {
            room.entries.pop_front()
        } else {
            None
        };
        self.save(Save::Message {
            channel: channel.into(),
            entry,
        });
        if let Some(old) = dropped {
            self.save(Save::Delete(vec![old.id]));
        }
    }

    /// Makes an account a reader from message `now` on, if it is not one yet.
    pub fn add_reader(&mut self, channel: &str, account: &str, now: MessageId) {
        let known = |room: &Room| room.readers.contains_key(account);
        if self.rooms.get(channel).is_some_and(known)
            || self
                .rooms
                .iter()
                .filter(|(key, room)| parties(key).is_none() && known(room))
                .count()
                >= MAX_CHANNELS_PER_READER
        {
            return;
        }
        self.insert_reader(channel, account, now);
    }

    fn insert_reader(&mut self, channel: &str, account: &str, now: MessageId) {
        let room = self.rooms.entry(channel.into()).or_default();
        let reader = Reader {
            since: now,
            seen: now,
        };
        room.readers.insert(account.into(), reader);
        self.save(Save::Reader {
            channel: channel.into(),
            account: account.into(),
            reader,
        });
    }

    /// Forgets an account that has left for good. The last one takes the
    /// messages with it.
    pub fn remove_reader(&mut self, channel: &str, account: &str) {
        let Some(room) = self.rooms.get_mut(channel) else {
            return;
        };
        if room.readers.remove(account).is_none() {
            return;
        }
        self.save(Save::RemoveReader {
            channel: channel.into(),
            account: account.into(),
        });
        self.drop_if_unread(channel);
    }

    fn drop_if_unread(&mut self, channel: &str) {
        if self
            .rooms
            .get(channel)
            .is_some_and(|room| room.readers.is_empty())
            && let Some(room) = self.rooms.remove(channel)
            && !room.entries.is_empty()
        {
            let ids = room.entries.iter().map(|entry| entry.id).collect();
            self.save(Save::Delete(ids));
        }
    }

    /// Notes that an account has received everything up to `id`.
    pub fn mark_seen(&mut self, channel: &str, account: &str, id: MessageId) {
        let Some(room) = self.rooms.get_mut(channel) else {
            return;
        };
        let Some(reader) = room.readers.get_mut(account) else {
            return;
        };
        let before = reader.seen;
        if id <= before {
            return;
        }
        reader.seen = id;
        let reader = *reader;
        // Without a message in between, the old position on disk is as good,
        // except that it must not grow so old that the reader is forgotten.
        let newest = room.entries.partition_point(|entry| entry.id <= id);
        let new_day = id / MICROS_PER_DAY != before / MICROS_PER_DAY;
        if new_day || newest > 0 && room.entries[newest - 1].id > before {
            self.save(Save::Reader {
                channel: channel.into(),
                account: account.into(),
                reader,
            });
        }
    }

    /// The ID of the newest message kept for a channel, or 0.
    pub fn newest(&self, channel: &str) -> MessageId {
        let newest = self.rooms.get(channel).and_then(|r| r.entries.back());
        newest.map_or(0, |entry| entry.id)
    }

    /// Whether something is still kept.
    pub fn contains(&self, channel: &str, id: MessageId) -> bool {
        self.entry(channel, id).is_some()
    }

    /// A message, if it is still kept.
    pub fn message(&self, channel: &str, id: MessageId) -> Option<&Entry> {
        self.entry(channel, id).filter(|entry| entry.is_message())
    }

    fn entry(&self, channel: &str, id: MessageId) -> Option<&Entry> {
        let entries = &self.rooms.get(channel)?.entries;
        let index = entries.binary_search_by_key(&id, |entry| entry.id).ok()?;
        entries.get(index)
    }

    /// Deletes a message, and the reactions to it.
    pub fn delete(&mut self, channel: &str, id: MessageId) {
        let Some(room) = self.rooms.get_mut(channel) else {
            return;
        };
        let name = id.to_string();
        let mut deleted = Vec::new();
        room.entries.retain(|entry| {
            let keep = entry.id != id && !entry.belongs_to(&name);
            if !keep {
                deleted.push(entry.id);
            }
            keep
        });
        if !deleted.is_empty() {
            self.save(Save::Delete(deleted));
        }
    }

    /// Gives a message a new text. Earlier ones are deleted.
    pub fn edit(&mut self, channel: &str, id: MessageId, text: &str, change: MessageId) {
        let Some(room) = self.rooms.get_mut(channel) else {
            return;
        };
        let mut deleted = Vec::new();
        room.entries.retain(|entry| {
            let keep = entry.edits() != Some(id);
            if !keep {
                deleted.push(entry.id);
            }
            keep
        });
        let mut edited = None;
        if let Some(entry) = room.entries.iter_mut().find(|entry| entry.id == id) {
            entry.text = text.into();
            entry.tags.retain(|tag| tag.key != EDITED);
            entry.tags.push(Tag::new(EDITED, change.to_string()));
            edited = Some(entry.clone());
        }
        if !deleted.is_empty() {
            self.save(Save::Delete(deleted));
        }
        if let Some(entry) = edited {
            self.save(Save::Message {
                channel: channel.into(),
                entry,
            });
        }
    }

    /// What an account has not received yet, oldest first.
    pub fn missed(&self, channel: &str, account: &str, extras: Extras, now: i64) -> Vec<&Entry> {
        let Some(room) = self.rooms.get(channel) else {
            return Vec::new();
        };
        let Some(&Reader { seen, .. }) = room.readers.get(account) else {
            return Vec::new();
        };
        room.entries
            .iter()
            .filter(|entry| entry.id > seen && entry.expires > now)
            .filter(|entry| {
                // Others are only told what is new to them.
                let known = entry.edits().is_some_and(|id| id <= seen);
                extras.include(entry) || known
            })
            .collect()
    }

    /// Up to `limit` messages that an account may see, or `None` if it is not a
    /// reader of the channel.
    pub fn page(
        &self,
        channel: &str,
        account: &str,
        selection: Selection,
        limit: usize,
        extras: Extras,
        now: i64,
    ) -> Option<Page<'_>> {
        let room = self.rooms.get(channel)?;
        let since = room.readers.get(account)?.since;
        let visible: Vec<&Entry> = room
            .entries
            .iter()
            .filter(|entry| entry.id > since && entry.expires > now)
            .filter(|entry| extras.include(entry))
            .collect();
        let before = |at: Position| visible.partition_point(|entry| entry.id < at.first);
        let after = |at: Position| visible.partition_point(|entry| entry.id <= at.last);
        // The range asked for, and the part of it within the limit.
        let (from, to, newest_first) = match selection {
            Selection::Before(at) => (0, before(at), true),
            Selection::After(at) => (after(at), visible.len(), false),
            Selection::Latest(at) => (at.map_or(0, after), visible.len(), true),
            Selection::Between(a, b) if a.first <= b.first => (after(a), before(b), false),
            Selection::Between(a, b) => (after(b), before(a), true),
            Selection::Around(at) => {
                let start = before(at).saturating_sub(limit / 2);
                let end = (start + limit).min(visible.len());
                // Near the newest message, there is room for more older ones.
                let start = end.saturating_sub(limit);
                return Some(Page {
                    entries: visible[start..end].to_vec(),
                    end: end - start == visible.len(),
                });
            }
        };
        let range = visible.get(from..to).unwrap_or_default();
        let skipped = range.len().saturating_sub(limit);
        let entries = if newest_first {
            &range[skipped..]
        } else {
            &range[..range.len() - skipped]
        };
        Some(Page {
            entries: entries.to_vec(),
            end: skipped == 0,
        })
    }

    /// Messages that an account may see and that fit, oldest first.
    pub fn search(&self, channel: &str, account: &str, query: &Query, now: i64) -> Vec<&Entry> {
        let room = self.rooms.get(channel);
        let Some((room, reader)) = room.and_then(|r| Some((r, r.readers.get(account)?))) else {
            return Vec::new();
        };
        let visible = |entry: &&Entry| entry.id > reader.since && entry.expires > now;
        let entries = room.entries.iter().filter(visible);
        let matches = |entry: &&Entry| query.matches(entry);
        if query.after.is_some() {
            return entries.filter(matches).take(query.limit).collect();
        }
        let mut found: Vec<&Entry> = entries.rev().filter(matches).take(query.limit).collect();
        found.reverse();
        found
    }

    /// Deletes messages that have expired or have been seen by everyone, and
    /// whatever else is out of date. `in_use` tells which channels exist.
    pub fn sweep(&mut self, now: i64, in_use: impl Fn(&str) -> bool) {
        self.sweep_settings(now, in_use);
        let mut deleted = Vec::new();
        let mut gone = Vec::new();
        let mut emptied = Vec::new();
        let mut over = Vec::new();
        for (channel, room) in &mut self.rooms {
            let forgotten = now.saturating_sub(micros(LIFETIME));
            let private = parties(channel).is_some();
            room.readers.retain(|account, reader| {
                let keep = private || reader.seen > forgotten;
                if !keep {
                    gone.push((channel.clone(), account.clone()));
                }
                keep
            });
            let everyone = room.readers.values().map(|reader| reader.seen).min();
            let everyone = everyone.unwrap_or(i64::MAX);
            room.entries.retain(|entry| {
                let keep = entry.expires > now && !(entry.until_seen && entry.id <= everyone);
                if !keep {
                    deleted.push(entry.id);
                }
                keep
            });
            if private && room.entries.is_empty() {
                over.push(channel.clone());
            } else if room.readers.is_empty() {
                emptied.push(channel.clone());
            }
        }
        for (channel, account) in gone {
            self.save(Save::RemoveReader { channel, account });
        }
        for channel in emptied {
            self.drop_if_unread(&channel);
        }
        for key in over {
            self.drop_conversation(&key);
        }
        if !deleted.is_empty() {
            self.save(Save::Delete(deleted));
        }
    }
}

/// Deletes all messages, for a server that is told to keep none.
pub fn erase(db: &Connection) -> Result<()> {
    db.pragma_update(None, "secure_delete", true)?;
    db.execute_batch("DELETE FROM messages; DELETE FROM plain_messages;")?;
    Ok(())
}

/// Whether there are messages that only an existing key can open.
pub fn has_encrypted(db: &Connection) -> Result<bool> {
    Ok(
        db.query_row("SELECT EXISTS (SELECT * FROM messages)", [], |row| {
            row.get(0)
        })?,
    )
}

/// Takes over messages from before they were encrypted.
fn encrypt_old(db: &mut Connection, vault: &Vault) -> Result<()> {
    let tx = db.transaction()?;
    let mut query = tx.prepare(
        "SELECT channel, id, source, command, text, expires, until_seen FROM plain_messages",
    )?;
    let mut rows = query.query([])?;
    let mut moved = false;
    while let Some(row) = rows.next()? {
        let channel: String = row.get(0)?;
        let entry = Entry {
            id: row.get(1)?,
            account: None,
            source: row.get(2)?,
            command: row.get(3)?,
            tags: Vec::new(),
            text: row.get(4)?,
            expires: row.get(5)?,
            until_seen: row.get(6)?,
        };
        write_message(&tx, vault, &channel, &entry)?;
        moved = true;
    }
    drop(rows);
    drop(query);
    if moved {
        tx.execute("DELETE FROM plain_messages", [])?;
    }
    tx.commit()?;
    if moved {
        // The write-ahead log may still hold them as well.
        db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
    }
    Ok(())
}

pub fn parse_tags(tags: &str) -> Vec<Tag> {
    Message::parse(&format!("@{tags} X")).map_or_else(|_| Vec::new(), |message| message.tags)
}

/// Ties an encrypted message to its place in the database.
fn seal_context(channel: &str, id: MessageId) -> String {
    format!("{id} {channel}")
}

fn unseal(
    vault: &Vault,
    channel: &str,
    id: MessageId,
    content: Vec<u8>,
) -> Result<(String, String, String)> {
    let content = vault.unseal(&seal_context(channel, id), content)?;
    let mut parts = content.splitn(3, '\0').map(str::to_owned);
    match (parts.next(), parts.next(), parts.next()) {
        (Some(source), Some(command), Some(text)) => Ok((source, command, text)),
        _ => Err(anyhow!("incomplete message")),
    }
}

fn write_message(tx: &Transaction, vault: &Vault, channel: &str, entry: &Entry) -> Result<()> {
    // The account goes in front of the source, as neither contains a space.
    let source = match &entry.account {
        Some(account) => format!("{account} {}", entry.source),
        None => entry.source.clone(),
    };
    // And the tags after the command, for the same reason.
    let mut command = entry.command.clone();
    for (index, tag) in entry.tags.iter().enumerate() {
        command.push(if index == 0 { ' ' } else { ';' });
        tag.encode(&mut command)?;
    }
    let content = [&*source, &*command, &*entry.text].join("\0");
    let content = vault.seal(&seal_context(channel, entry.id), &content)?;
    tx.prepare_cached(
        "REPLACE INTO messages (id, channel, expires, until_seen, content)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?
    .execute(params![
        entry.id,
        channel,
        entry.expires,
        entry.until_seen,
        content
    ])?;
    Ok(())
}

fn write(tx: &Transaction, vault: &Vault, save: &Save) -> Result<()> {
    match save {
        Save::Settings {
            channel,
            settings,
            used,
        } => {
            let seconds = settings.retention.map(|time| time.as_secs() as i64);
            tx.prepare_cached(
                "REPLACE INTO channel_settings (channel, retention, until_seen, used)
                 VALUES (?1, ?2, ?3, ?4)",
            )?
            .execute(params![channel, seconds, settings.until_seen, used])?;
        }
        Save::ForgetSettings(channel) => {
            tx.prepare_cached("DELETE FROM channel_settings WHERE channel = ?1")?
                .execute([channel])?;
        }
        Save::Message { channel, entry } => write_message(tx, vault, channel, entry)?,
        Save::Delete(ids) => {
            let mut delete = tx.prepare_cached("DELETE FROM messages WHERE id = ?1")?;
            for id in ids {
                delete.execute([id])?;
            }
        }
        Save::Reader {
            channel,
            account,
            reader,
        } => {
            tx.prepare_cached(
                "REPLACE INTO readers (channel, account, seen, since) VALUES (?1, ?2, ?3, ?4)",
            )?
            .execute(params![channel, account, reader.seen, reader.since])?;
        }
        Save::RemoveReader { channel, account } => {
            tx.prepare_cached("DELETE FROM readers WHERE channel = ?1 AND account = ?2")?
                .execute(params![channel, account])?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::test_vault;

    const ALL: Extras = Extras {
        reactions: true,
        deletions: true,
        edits: true,
    };

    fn entry(id: MessageId, expires: i64, until_seen: bool) -> Entry {
        Entry {
            id,
            account: None,
            source: "a!b@c".into(),
            command: "PRIVMSG".into(),
            tags: vec![Tag::new("+draft/reply", "a b;\\")],
            text: format!("message {id}"),
            expires,
            until_seen,
        }
    }

    fn missed(history: &History, account: &str, now: i64) -> Vec<MessageId> {
        let entries = history.missed("#c", account, ALL, now);
        entries.iter().map(|entry| entry.id).collect()
    }

    /// Run with: cargo test --release -p relayirc-server -- --ignored --nocapture
    #[test]
    #[ignore = "a measurement"]
    fn how_long_a_search_takes() {
        let mut room = Room::default();
        let reader = Reader { since: 0, seen: 0 };
        room.readers.insert("bob".into(), reader);
        for id in 1..=500 {
            let mut entry = entry(id, i64::MAX, false);
            entry.text = "Ein längerer Satz, wie ihn niemand schreibt. ".repeat(9);
            room.entries.push_back(entry);
        }
        let (saves, _queue) = mpsc::channel(1);
        let history = History {
            rooms: HashMap::from([("#c".to_owned(), room)]),
            conversations: HashMap::new(),
            settings: HashMap::new(),
            saves,
        };
        let query = Query {
            words: vec!["absent".into()],
            limit: 100,
            ..Query::default()
        };
        let start = std::time::Instant::now();
        for _ in 0..200 {
            assert!(history.search("#c", "bob", &query, 1).is_empty());
        }
        println!("200 full rooms: {:?}", start.elapsed());
    }

    #[test]
    fn retention_syntax() {
        for (text, seconds) in [("1m", 60), ("90m", 5400), ("12h", 43_200), ("7d", 604_800)] {
            let parsed = parse_retention(text).unwrap();
            assert_eq!(parsed.as_secs(), seconds);
            assert_eq!(format_retention(parsed), text);
        }
        assert_eq!(format_retention(parse_retention("48h").unwrap()), "2d");
        for bad in [
            "",
            "h",
            "0m",
            "8d",
            "169h",
            "12",
            "1w",
            "-1h",
            "1.5h",
            "99999999999h",
            "1é",
        ] {
            assert!(parse_retention(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn readers_get_what_they_missed() {
        let (mut history, _, _) = History::start(database::in_memory(), test_vault(), 0).unwrap();
        history.record("#c", entry(1, 100, false));
        history.add_reader("#c", "alice", 1);
        assert!(
            missed(&history, "alice", 10).is_empty(),
            "nothing from before"
        );
        history.record("#c", entry(2, 50, false));
        history.record("#c", entry(3, 100, false));
        assert_eq!(missed(&history, "alice", 10), [2, 3]);
        assert_eq!(missed(&history, "alice", 50), [3], "2 has expired");
        assert!(missed(&history, "bob", 10).is_empty());
        history.mark_seen("#c", "alice", 2);
        assert_eq!(missed(&history, "alice", 10), [3]);
        history.remove_reader("#c", "alice");
        history.add_reader("#c", "alice", 3);
        assert!(missed(&history, "alice", 10).is_empty());
    }

    #[tokio::test]
    async fn conversations_are_kept_if_both_want_it() {
        let dir = tempfile::tempdir().unwrap();
        let open = || database::open(&dir.path().join("test.db")).unwrap();
        let (mut history, writer, _) = History::start(open(), test_vault(), 0).unwrap();
        let choose = |history: &mut History, account: &str, minutes: Option<u64>, until_seen| {
            let retention = minutes.map(|m| Duration::from_secs(m * 60));
            let settings = Settings {
                retention,
                until_seen,
            };
            assert!(history.set_settings(account, settings, 1));
        };
        assert_eq!(history.between("alice", "bob"), None);
        choose(&mut history, "alice", Some(10), false);
        assert_eq!(history.between("alice", "bob"), None);
        choose(&mut history, "bob", Some(5), true);
        let kept = Some((Duration::from_secs(300), true));
        assert_eq!(history.between("bob", "alice"), kept);

        let private = |id, from: &str| Entry {
            account: Some(from.into()),
            ..entry(id, 100, false)
        };
        let missed = |history: &History, account: &str| -> Vec<MessageId> {
            let entries = history.missed("alice bob", account, ALL, 10);
            entries.iter().map(|entry| entry.id).collect()
        };
        assert!(history.record_private("alice", "bob", private(2, "alice")));
        assert!(history.record_private("bob", "alice", private(3, "bob")));
        assert!(history.record_private("alice", "bob", private(4, "alice")));
        assert_eq!(missed(&history, "alice"), [3, 4], "an answer is missing");
        assert_eq!(missed(&history, "bob"), [2, 3, 4]);
        drop(history);
        writer.await.unwrap();

        let (mut history, _writer, _) = History::start(open(), test_vault(), 10).unwrap();
        assert_eq!(history.between("bob", "alice"), kept);
        assert_eq!(missed(&history, "bob"), [2, 3, 4]);
        let first = history.missed("alice bob", "bob", ALL, 10)[0].clone();
        assert_eq!(first, private(2, "alice"));
        assert_eq!(history.conversations("bob"), ["alice bob"]);
        history.drop_conversations("bob");
        assert!(history.is_empty() && history.conversations("alice").is_empty());

        // Nothing is left of a conversation whose messages have expired.
        history.record_private("bob", "alice", private(5, "bob"));
        history.sweep(99, |_| true);
        assert_eq!(history.conversations("bob").len(), 1);
        history.sweep(100, |_| true);
        assert!(history.conversations("bob").is_empty() && history.rooms.is_empty());

        for n in 0..MAX_CONVERSATIONS {
            assert!(history.record_private("bob", &format!("p{n}"), private(200, "bob")));
        }
        assert!(!history.record_private("carol", "bob", private(300, "carol")));
        history.add_reader("#c", "bob", 1);
        assert!(
            history.rooms.contains_key("#c"),
            "channels count separately"
        );
    }

    #[tokio::test]
    async fn pages() {
        let (mut history, _, _) = History::start(database::in_memory(), test_vault(), 0).unwrap();
        history.add_reader("#c", "bob", 0);
        history.record("#c", entry(1000, i64::MAX, false));
        history.add_reader("#c", "alice", 1500);
        for id in [2000, 2400, 3000, 4000, 5000] {
            history.record(
                "#c",
                entry(id, if id == 4000 { 10 } else { i64::MAX }, false),
            );
        }
        let page = |account, selection, limit| {
            let page = history.page("#c", account, selection, limit, ALL, 10)?;
            let ids: Vec<i64> = page.entries.iter().map(|entry| entry.id).collect();
            Some((ids, page.end))
        };
        let (id, time) = (Position::message, Position::time);
        for (selection, limit, ids, end) in [
            (
                Selection::Latest(None),
                9,
                vec![2000, 2400, 3000, 5000],
                true,
            ),
            (Selection::Latest(None), 2, vec![3000, 5000], false),
            (Selection::Latest(Some(id(2400))), 2, vec![3000, 5000], true),
            (Selection::Before(id(3000)), 1, vec![2400], false),
            (Selection::Before(id(3000)), 2, vec![2000, 2400], true),
            (Selection::Before(id(0)), 2, vec![], true),
            (Selection::After(id(2000)), 1, vec![2400], false),
            (Selection::After(id(i64::MAX)), 1, vec![], true),
            // Both messages of that millisecond.
            (Selection::After(time(2)), 9, vec![3000, 5000], true),
            (Selection::Before(time(2)), 9, vec![], true),
            (Selection::Between(id(2000), id(5000)), 1, vec![2400], false),
            (Selection::Between(id(5000), id(2000)), 1, vec![3000], false),
            (
                Selection::Between(id(5000), id(2000)),
                9,
                vec![2400, 3000],
                true,
            ),
            (Selection::Between(id(2000), id(2000)), 9, vec![], true),
            (
                Selection::Around(id(2400)),
                3,
                vec![2000, 2400, 3000],
                false,
            ),
            (
                Selection::Around(id(9000)),
                3,
                vec![2400, 3000, 5000],
                false,
            ),
            (
                Selection::Around(id(1)),
                9,
                vec![2000, 2400, 3000, 5000],
                true,
            ),
        ] {
            let found = page("alice", selection, limit).unwrap();
            assert_eq!(found, (ids, end), "{selection:?} {limit}");
        }
        assert_eq!(page("bob", Selection::Latest(None), 9).unwrap().0.len(), 5);
        assert!(page("eve", Selection::Latest(None), 9).is_none());
    }

    #[tokio::test]
    async fn disappearing_messages_wait_for_every_reader() {
        let (mut history, _, _) = History::start(database::in_memory(), test_vault(), 0).unwrap();
        history.add_reader("#c", "alice", 0);
        history.add_reader("#c", "bob", 0);
        history.record("#c", entry(1, 100, true));
        history.record("#c", entry(2, 100, false));
        history.mark_seen("#c", "alice", 2);
        history.sweep(10, |_| true);
        assert_eq!(missed(&history, "bob", 10), [1, 2]);
        history.mark_seen("#c", "bob", 1);
        history.sweep(10, |_| true);
        assert_eq!(history.rooms["#c"].entries.len(), 1);
        history.sweep(100, |_| true);
        assert!(history.rooms["#c"].entries.is_empty());
    }

    #[tokio::test]
    async fn the_number_of_messages_is_limited() {
        let (mut history, _, _) = History::start(database::in_memory(), test_vault(), 0).unwrap();
        history.add_reader("#c", "alice", 0);
        for id in 1..=MAX_ENTRIES as i64 + 5 {
            history.record("#c", entry(id, i64::MAX, false));
        }
        let ids = missed(&history, "alice", 0);
        assert_eq!((ids.len(), ids[0]), (MAX_ENTRIES, 6));
    }

    #[tokio::test]
    async fn settings_last_while_the_channel_is_used() {
        let dir = tempfile::tempdir().unwrap();
        let open = || database::open(&dir.path().join("irc.db")).unwrap();
        let (mut history, writer, _) = History::start(open(), test_vault(), 0).unwrap();
        let nothing = Settings {
            retention: None,
            until_seen: true,
        };
        let hour = Settings {
            retention: Some(Duration::from_secs(3600)),
            until_seen: false,
        };
        assert!(history.set_settings("#used", nothing, 0));
        assert!(history.set_settings("#unused", hour, 0));
        history.sweep(micros(LIFETIME) - 1, |channel| channel == "#used");
        assert_eq!(history.settings("#unused"), Some(hour));
        drop(history);
        writer.await.unwrap();

        let (mut history, _, _) = History::start(open(), test_vault(), 0).unwrap();
        assert_eq!(history.settings("#unused"), Some(hour));
        history.sweep(micros(LIFETIME), |_| false);
        assert_eq!(history.settings("#used"), Some(nothing));
        assert_eq!(history.settings("#unused"), None);

        while history.settings.len() < MAX_SETTINGS {
            let name = format!("#{}", history.settings.len());
            history.settings.insert(name, (hour, 0));
        }
        assert!(!history.set_settings("#new", hour, 0));
        assert!(history.set_settings("#used", hour, 0));
    }

    #[tokio::test]
    async fn history_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let open = || database::open(&dir.path().join("irc.db")).unwrap();
        let (mut history, writer, newest) = History::start(open(), test_vault(), 0).unwrap();
        assert_eq!(newest, 0);
        history.add_reader("#c", "alice", 0);
        history.add_reader("#c", "bob", 0);
        history.add_reader("#gone", "bob", 0);
        for (id, expires) in [(1, 100), (2, 20), (3, 100)] {
            history.record("#c", entry(id, expires, id == 3));
        }
        history.record("#gone", entry(4, 100, false));
        history.remove_reader("#gone", "bob");
        history.mark_seen("#c", "alice", 1);
        drop(history);
        writer.await.unwrap();

        let (history, _, newest) = History::start(open(), test_vault(), 20).unwrap();
        assert_eq!(newest, 3);
        assert_eq!(missed(&history, "alice", 20), [3]);
        assert_eq!(missed(&history, "bob", 20), [1, 3]);
        assert_eq!(history.rooms["#c"].readers["alice"].since, 0);
        assert_eq!(
            history.missed("#c", "bob", ALL, 20)[1],
            &entry(3, 100, true)
        );
        assert!(!history.rooms.contains_key("#gone"));
        let count: i64 = open()
            .query_row("SELECT count(*) FROM messages", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 2, "expired and unread messages are deleted on disk");
    }

    #[tokio::test]
    async fn messages_on_disk_are_encrypted_including_old_ones() {
        let dir = tempfile::tempdir().unwrap();
        let open = || database::open(&dir.path().join("irc.db")).unwrap();
        open()
            .execute_batch(
                "INSERT INTO plain_messages VALUES
                     (1, '#c', 'a!b@c', 'PRIVMSG', 'message 1', 100, 0);
                 INSERT INTO readers VALUES ('#c', 'alice', 0, 0);",
            )
            .unwrap();
        for id in [2, 3] {
            let (mut history, writer, _) = History::start(open(), test_vault(), 0).unwrap();
            let old = Entry {
                tags: Vec::new(),
                ..entry(1, 100, false)
            };
            assert_eq!(history.missed("#c", "alice", ALL, 0)[0], &old);
            history.record("#c", entry(id, 100, false));
            drop(history);
            writer.await.unwrap();
        }
        for file in std::fs::read_dir(dir.path()).unwrap() {
            let bytes = std::fs::read(file.unwrap().path()).unwrap();
            let found = |text: &[u8]| bytes.windows(text.len()).any(|part| part == text);
            for secret in ["message 1", "message 2", "a!b@c"] {
                assert!(!found(secret.as_bytes()), "{secret}");
            }
        }

        let db = open();
        assert!(has_encrypted(&db).unwrap());
        db.execute("UPDATE messages SET content = x'00'", [])
            .unwrap();
        assert!(History::start(open(), test_vault(), 0).is_err());
        erase(&db).unwrap();
        assert!(!has_encrypted(&db).unwrap());
    }
}
