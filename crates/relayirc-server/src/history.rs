//! Message history: what logged-in channel members missed while away.
//!
//! The hub answers from memory, so replayed and live messages stay in order.
//! SQLite holds a copy for restarts, written by a thread of its own.
//!
//! Messages are kept only for *readers*: accounts that joined a channel and
//! have not left it on purpose. A channel without readers has no history, as
//! there would be nobody to show it to.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use rusqlite::{Connection, Transaction, params};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{error, warn};

use crate::vault::Vault;

pub const MIN_RETENTION: Duration = Duration::from_secs(60);
pub const MAX_RETENTION: Duration = Duration::from_secs(7 * 24 * 3600);
/// Messages kept per channel, whatever their age.
const MAX_ENTRIES: usize = 500;
/// Channels remembered per account.
const MAX_CHANNELS_PER_READER: usize = 100;
/// Channels whose settings are remembered.
const MAX_SETTINGS: usize = 10_000;
/// Accounts not seen in a channel for this long are no longer its readers, and
/// the settings of a channel unused for this long are forgotten.
const LIFETIME: Duration = Duration::from_secs(30 * 24 * 3600);
const MICROS_PER_DAY: i64 = 24 * 3600 * 1_000_000;
/// Changes waiting to be written.
const SAVE_QUEUE: usize = 8192;
/// Changes written in one transaction.
const SAVE_BATCH: usize = 500;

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub id: MessageId,
    /// The sender's `nick!user@host`.
    pub source: String,
    /// `PRIVMSG` or `NOTICE`.
    pub command: String,
    pub text: String,
    /// When to delete the message, on the same scale as `id`.
    pub expires: i64,
    /// Delete it earlier, once every reader has received it.
    pub until_seen: bool,
}

#[derive(Debug, Default)]
struct Room {
    entries: VecDeque<Entry>,
    /// Account key to the last message the account has received.
    readers: HashMap<String, MessageId>,
}

/// What channel operators have chosen with `+H` and `+D`.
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
        seen: MessageId,
    },
    RemoveReader {
        channel: String,
        account: String,
    },
}

pub struct History {
    /// By case-folded channel name.
    rooms: HashMap<String, Room>,
    /// Settings and when they were last in use, also by channel.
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
        let mut query = db.prepare("SELECT channel, account, seen FROM readers")?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let room = rooms.entry(row.get(0)?).or_default();
            let seen = row.get(2)?;
            room.readers.insert(row.get(1)?, seen);
            newest = newest.max(seen);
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
                    Ok::<_, rusqlite::Error>(Entry {
                        id,
                        source,
                        command,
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

        let (saves, queue) = mpsc::channel(SAVE_QUEUE);
        let writer = tokio::task::spawn_blocking(move || write_saves(db, &vault, queue));
        let history = Self {
            rooms,
            settings,
            saves,
        };
        Ok((history, writer, newest))
    }

    fn save(&self, save: Save) {
        // Memory stays right either way; only a restart would notice.
        if self.saves.try_send(save).is_err() {
            warn!("the disk is too slow; some history will not survive a restart");
        }
    }

    /// What was chosen for a channel, if anything was.
    pub fn settings(&self, channel: &str) -> Option<Settings> {
        self.settings.get(channel).map(|(settings, _)| *settings)
    }

    /// Remembers what was chosen for a channel. False if there is no room,
    /// since dropping another channel's choice could undo its `-H`.
    pub fn set_settings(&mut self, channel: &str, settings: Settings, now: i64) -> bool {
        if self.settings.len() >= MAX_SETTINGS && !self.settings.contains_key(channel) {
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
            || self.rooms.values().filter(|room| known(room)).count() >= MAX_CHANNELS_PER_READER
        {
            return;
        }
        let room = self.rooms.entry(channel.into()).or_default();
        room.readers.insert(account.into(), now);
        self.save(Save::Reader {
            channel: channel.into(),
            account: account.into(),
            seen: now,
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
        let Some(seen) = room.readers.get_mut(account) else {
            return;
        };
        let before = *seen;
        if id <= before {
            return;
        }
        *seen = id;
        // Without a message in between, the old position on disk is as good,
        // except that it must not grow so old that the reader is forgotten.
        let newest = room.entries.partition_point(|entry| entry.id <= id);
        let new_day = id / MICROS_PER_DAY != before / MICROS_PER_DAY;
        if new_day || newest > 0 && room.entries[newest - 1].id > before {
            self.save(Save::Reader {
                channel: channel.into(),
                account: account.into(),
                seen: id,
            });
        }
    }

    /// The ID of the newest message kept for a channel, or 0.
    pub fn newest(&self, channel: &str) -> MessageId {
        let newest = self.rooms.get(channel).and_then(|r| r.entries.back());
        newest.map_or(0, |entry| entry.id)
    }

    /// What an account has not received yet, oldest first.
    pub fn missed(&self, channel: &str, account: &str, now: i64) -> Vec<&Entry> {
        let Some(room) = self.rooms.get(channel) else {
            return Vec::new();
        };
        let Some(&seen) = room.readers.get(account) else {
            return Vec::new();
        };
        room.entries
            .iter()
            .filter(|entry| entry.id > seen && entry.expires > now)
            .collect()
    }

    /// Deletes messages that have expired or have been seen by everyone, and
    /// whatever else is out of date. `in_use` tells which channels exist.
    pub fn sweep(&mut self, now: i64, in_use: impl Fn(&str) -> bool) {
        self.sweep_settings(now, in_use);
        let mut deleted = Vec::new();
        let mut gone = Vec::new();
        let mut emptied = Vec::new();
        for (channel, room) in &mut self.rooms {
            let forgotten = now.saturating_sub(micros(LIFETIME));
            room.readers.retain(|account, seen| {
                let keep = *seen > forgotten;
                if !keep {
                    gone.push((channel.clone(), account.clone()));
                }
                keep
            });
            let everyone = room.readers.values().min().copied().unwrap_or(i64::MAX);
            room.entries.retain(|entry| {
                let keep = entry.expires > now && !(entry.until_seen && entry.id <= everyone);
                if !keep {
                    deleted.push(entry.id);
                }
                keep
            });
            if room.readers.is_empty() {
                emptied.push(channel.clone());
            }
        }
        for (channel, account) in gone {
            self.save(Save::RemoveReader { channel, account });
        }
        for channel in emptied {
            self.drop_if_unread(&channel);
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
            source: row.get(2)?,
            command: row.get(3)?,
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
    let content = [&*entry.source, &*entry.command, &*entry.text].join("\0");
    let content = vault.seal(&seal_context(channel, entry.id), &content)?;
    tx.prepare_cached(
        "INSERT INTO messages (id, channel, expires, until_seen, content)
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

fn write_saves(mut db: Connection, vault: &Vault, mut queue: mpsc::Receiver<Save>) {
    while let Some(first) = queue.blocking_recv() {
        let mut batch = vec![first];
        while batch.len() < SAVE_BATCH
            && let Ok(save) = queue.try_recv()
        {
            batch.push(save);
        }
        if let Err(error) = write_batch(&mut db, vault, &batch) {
            error!(%error, "cannot save history");
        }
    }
}

fn write_batch(db: &mut Connection, vault: &Vault, batch: &[Save]) -> Result<()> {
    let tx = db.transaction()?;
    for save in batch {
        write(&tx, vault, save)?;
    }
    Ok(tx.commit()?)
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
            seen,
        } => {
            tx.prepare_cached("REPLACE INTO readers (channel, account, seen) VALUES (?1, ?2, ?3)")?
                .execute(params![channel, account, seen])?;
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
    use crate::database;
    use crate::vault::test_vault;

    fn entry(id: MessageId, expires: i64, until_seen: bool) -> Entry {
        Entry {
            id,
            source: "a!b@c".into(),
            command: "PRIVMSG".into(),
            text: format!("message {id}"),
            expires,
            until_seen,
        }
    }

    fn missed(history: &History, account: &str, now: i64) -> Vec<MessageId> {
        let entries = history.missed("#c", account, now);
        entries.iter().map(|entry| entry.id).collect()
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
        assert_eq!(history.missed("#c", "bob", 20)[1], &entry(3, 100, true));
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
                 INSERT INTO readers VALUES ('#c', 'alice', 0);",
            )
            .unwrap();
        for id in [2, 3] {
            let (mut history, writer, _) = History::start(open(), test_vault(), 0).unwrap();
            assert_eq!(history.missed("#c", "alice", 0)[0], &entry(1, 100, false));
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
