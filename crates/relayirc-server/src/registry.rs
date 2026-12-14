//! What moderators decide, kept across restarts: server bans and registered
//! channels.
//!
//! As with history, the hub works from memory and a thread of its own writes
//! the changes to SQLite.

use std::collections::HashMap;
use std::net::IpAddr;
use std::time::Duration;

use anyhow::Result;
use relayirc_proto::irc_lower;
use rusqlite::{Connection, Transaction, params};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{error, warn};

use crate::channel::{Channel, List, Mask, Ownership, Topic};
use crate::database;
use crate::metrics::LOST_WRITES;
use crate::network::Network;

pub const MAX_SERVER_BANS: usize = 10_000;
/// Channels one account may own.
pub const MAX_CHANNELS_PER_OWNER: usize = 20;
/// Registered channels that nobody has used for this long are released.
const CHANNEL_LIFETIME: Duration = Duration::from_secs(90 * 24 * 3600);
const SECONDS_PER_DAY: i64 = 24 * 3600;
/// Changes waiting to be written.
const SAVE_QUEUE: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerBan {
    pub reason: String,
    pub set_by: String,
    /// Unix seconds, as is `expires`.
    pub set_at: i64,
    /// `None` is forever.
    pub expires: Option<i64>,
}

impl ServerBan {
    fn is_current(&self, now: i64) -> bool {
        self.expires.is_none_or(|expires| expires > now)
    }
}

/// A registered channel as it is when nobody is in it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Registered {
    name: String,
    ownership: Ownership,
    created_at: i64,
    /// The simple modes as letters.
    modes: String,
    password: Option<String>,
    limit: Option<u32>,
    topic: Option<Topic>,
    masks: Vec<Mask>,
    used: i64,
}

#[derive(Debug)]
enum Save {
    Channel(String, Box<Registered>),
    Used(String, i64),
    DropChannel(String),
    Ban(Network, ServerBan),
    Unban(Network),
}

pub struct Registry {
    bans: HashMap<Network, ServerBan>,
    /// By case-folded name.
    channels: HashMap<String, Registered>,
    saves: mpsc::Sender<Save>,
}

impl Registry {
    /// Loads everything and starts the writer, which ends once the registry is
    /// dropped and everything is written.
    pub fn start(db: Connection) -> Result<(Self, JoinHandle<()>)> {
        let mut bans = HashMap::new();
        let mut query =
            db.prepare("SELECT network, reason, set_by, set_at, expires FROM server_bans")?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let network: String = row.get(0)?;
            let ban = ServerBan {
                reason: row.get(1)?,
                set_by: row.get(2)?,
                set_at: row.get(3)?,
                expires: row.get(4)?,
            };
            match Network::parse(&network) {
                Ok(network) => drop(bans.insert(network, ban)),
                Err(error) => error!(network, %error, "ignored an unreadable ban"),
            }
        }
        drop(rows);
        drop(query);
        let channels = load_channels(&db)?;
        let (saves, writer) = database::start_writer(db, SAVE_QUEUE, write);
        let registry = Self {
            bans,
            channels,
            saves,
        };
        Ok((registry, writer))
    }

    fn save(&self, save: Save) {
        if self.saves.try_send(save).is_err() {
            LOST_WRITES.add(1);
            warn!("the disk is too slow; a moderation change will not survive a restart");
        }
    }

    /// The ban that applies to an address, if any.
    pub fn banned(&self, address: IpAddr, now: i64) -> Option<&ServerBan> {
        self.bans
            .iter()
            .find(|(network, ban)| ban.is_current(now) && network.contains(address))
            .map(|(_, ban)| ban)
    }

    /// Adds or replaces a ban. False if there are too many.
    pub fn ban(&mut self, network: Network, ban: ServerBan) -> bool {
        if self.bans.len() >= MAX_SERVER_BANS && !self.bans.contains_key(&network) {
            return false;
        }
        self.bans.insert(network, ban.clone());
        self.save(Save::Ban(network, ban));
        true
    }

    /// False if there was no such ban.
    pub fn unban(&mut self, network: Network) -> bool {
        let found = self.bans.remove(&network).is_some();
        if found {
            self.save(Save::Unban(network));
        }
        found
    }

    /// Current bans, oldest first.
    pub fn bans(&self, now: i64) -> Vec<(Network, &ServerBan)> {
        let current = self.bans.iter().filter(|(_, ban)| ban.is_current(now));
        let mut bans: Vec<_> = current.map(|(network, ban)| (*network, ban)).collect();
        bans.sort_by_key(|(network, ban)| (ban.set_at, network.to_string()));
        bans
    }

    pub fn is_registered(&self, key: &str) -> bool {
        self.channels.contains_key(key)
    }

    /// How many channels an account owns.
    pub fn owned_by(&self, account: &str) -> usize {
        self.channels
            .values()
            .filter(|channel| channel.ownership.is_owner(account))
            .count()
    }

    /// Restores a registered channel's state into a new, empty one.
    pub fn restore(&self, key: &str, channel: &mut Channel) {
        let Some(saved) = self.channels.get(key) else {
            return;
        };
        channel.name.clone_from(&saved.name);
        channel.created_at = saved.created_at;
        channel.ownership = Some(saved.ownership.clone());
        channel.key.clone_from(&saved.password);
        channel.limit = saved.limit;
        channel.topic.clone_from(&saved.topic);
        channel.masks.clone_from(&saved.masks);
        for letter in SAVED_MODES {
            if let Some(flag) = channel.modes.flag_mut(letter) {
                *flag = saved.modes.contains(letter);
            }
        }
    }

    /// Stores the state of a channel, or forgets it if it is not registered.
    pub fn store(&mut self, channel: &Channel, now: i64) {
        let key = irc_lower(&channel.name);
        let Some(ownership) = channel.ownership.clone() else {
            if self.channels.remove(&key).is_some() {
                self.save(Save::DropChannel(key));
            }
            return;
        };
        let mut modes = channel.modes;
        let saved = Registered {
            name: channel.name.clone(),
            ownership,
            created_at: channel.created_at,
            modes: SAVED_MODES
                .into_iter()
                .filter(|&letter| modes.flag_mut(letter).is_some_and(|on| *on))
                .collect(),
            password: channel.key.clone(),
            limit: channel.limit,
            topic: channel.topic.clone(),
            masks: channel.masks.clone(),
            used: now,
        };
        self.channels.insert(key.clone(), saved.clone());
        self.save(Save::Channel(key, saved.into()));
    }

    /// Forgets what is out of date. `in_use` tells which channels exist.
    pub fn sweep(&mut self, now: i64, in_use: impl Fn(&str) -> bool) {
        let mut saves = Vec::new();
        self.channels.retain(|key, channel| {
            if in_use(key) {
                if channel.used / SECONDS_PER_DAY != now / SECONDS_PER_DAY {
                    channel.used = now;
                    saves.push(Save::Used(key.clone(), now));
                }
                return true;
            }
            let keep = channel.used > now.saturating_sub(CHANNEL_LIFETIME.as_secs() as i64);
            if !keep {
                saves.push(Save::DropChannel(key.clone()));
            }
            keep
        });
        for save in saves {
            self.save(save);
        }
        let expired: Vec<Network> = self
            .bans
            .iter()
            .filter(|(_, ban)| !ban.is_current(now))
            .map(|(network, _)| *network)
            .collect();
        for network in expired {
            self.unban(network);
        }
    }
}

/// The simple modes kept here. `D` belongs to the history settings.
const SAVED_MODES: [char; 5] = ['i', 'm', 'n', 's', 't'];

fn load_channels(db: &Connection) -> Result<HashMap<String, Registered>> {
    let mut channels = HashMap::new();
    let mut query = db.prepare(
        "SELECT channel, name, owner, created_at, modes, topic, topic_by, topic_at, used,
                password, member_limit
         FROM channels",
    )?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let topic = match (row.get(5)?, row.get(6)?, row.get(7)?) {
            (Some(text), Some(set_by), Some(set_at)) => Some(Topic {
                text,
                set_by,
                set_at,
            }),
            _ => None,
        };
        let channel = Registered {
            name: row.get(1)?,
            ownership: Ownership {
                owner: row.get(2)?,
                operators: Vec::new(),
            },
            created_at: row.get(3)?,
            modes: row.get(4)?,
            password: row.get(9)?,
            limit: row.get(10)?,
            topic,
            masks: Vec::new(),
            used: row.get(8)?,
        };
        channels.insert(row.get::<_, String>(0)?, channel);
    }
    let mut query = db.prepare("SELECT channel, account FROM channel_operators ORDER BY rowid")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        if let Some(channel) = channels.get_mut(&row.get::<_, String>(0)?) {
            channel.ownership.operators.push(row.get(1)?);
        }
    }
    let mut query =
        db.prepare("SELECT channel, mask, set_by, set_at, list FROM channel_masks ORDER BY rowid")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let list = row.get::<_, String>(4)?.chars().next();
        if let Some(channel) = channels.get_mut(&row.get::<_, String>(0)?)
            && let Some(list) = list.and_then(List::from_letter)
        {
            channel.masks.push(Mask {
                list,
                mask: row.get(1)?,
                set_by: row.get(2)?,
                set_at: row.get(3)?,
            });
        }
    }
    Ok(channels)
}

fn drop_channel(tx: &Transaction, key: &str) -> Result<()> {
    for delete in [
        "DELETE FROM channels WHERE channel = ?1",
        "DELETE FROM channel_operators WHERE channel = ?1",
        "DELETE FROM channel_masks WHERE channel = ?1",
    ] {
        tx.prepare_cached(delete)?.execute([key])?;
    }
    Ok(())
}

fn write(tx: &Transaction, save: &Save) -> Result<()> {
    match save {
        Save::Channel(key, channel) => {
            drop_channel(tx, key)?;
            let topic = channel.topic.as_ref();
            tx.prepare_cached(
                "INSERT INTO channels (channel, name, owner, created_at, modes,
                                       topic, topic_by, topic_at, used,
                                       password, member_limit)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            )?
            .execute(params![
                key,
                channel.name,
                channel.ownership.owner,
                channel.created_at,
                channel.modes,
                topic.map(|t| &t.text),
                topic.map(|t| &t.set_by),
                topic.map(|t| t.set_at),
                channel.used,
                channel.password,
                channel.limit
            ])?;
            for account in &channel.ownership.operators {
                tx.prepare_cached(
                    "INSERT INTO channel_operators (channel, account) VALUES (?1, ?2)",
                )?
                .execute([key, account])?;
            }
            for mask in &channel.masks {
                let list = mask.list.letter().to_string();
                tx.prepare_cached(
                    "INSERT INTO channel_masks (channel, list, mask, set_by, set_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )?
                .execute(params![
                    key,
                    list,
                    mask.mask,
                    mask.set_by,
                    mask.set_at
                ])?;
            }
        }
        Save::Used(key, now) => {
            tx.prepare_cached("UPDATE channels SET used = ?2 WHERE channel = ?1")?
                .execute(params![key, now])?;
        }
        Save::DropChannel(key) => drop_channel(tx, key)?,
        Save::Ban(network, ban) => {
            tx.prepare_cached(
                "REPLACE INTO server_bans (network, reason, set_by, set_at, expires)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?
            .execute(params![
                network.to_string(),
                ban.reason,
                ban.set_by,
                ban.set_at,
                ban.expires
            ])?;
        }
        Save::Unban(network) => {
            tx.prepare_cached("DELETE FROM server_bans WHERE network = ?1")?
                .execute([network.to_string()])?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bans_expire_and_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let open = || database::open(&dir.path().join("irc.db")).unwrap();
        let network = |text: &str| Network::parse(text).unwrap();
        let ban = |set_at, expires| ServerBan {
            reason: "spam".into(),
            set_by: "root".into(),
            set_at,
            expires,
        };
        let (mut registry, writer) = Registry::start(open()).unwrap();
        assert!(registry.ban(network("192.0.2.0/24"), ban(2, None)));
        assert!(registry.ban(network("::1"), ban(1, Some(100))));
        assert!(registry.ban(network("10.0.0.1"), ban(3, None)));
        assert!(registry.unban(network("10.0.0.1")));
        assert!(!registry.unban(network("10.0.0.1")));
        drop(registry);
        writer.await.unwrap();

        let (mut registry, _) = Registry::start(open()).unwrap();
        let banned = |registry: &Registry, address: &str, now| {
            registry.banned(address.parse().unwrap(), now).cloned()
        };
        assert_eq!(banned(&registry, "192.0.2.9", 50), Some(ban(2, None)));
        assert_eq!(banned(&registry, "::1", 50), Some(ban(1, Some(100))));
        assert_eq!(banned(&registry, "::1", 100), None);
        assert_eq!(banned(&registry, "10.0.0.1", 50), None);
        assert_eq!(registry.bans(50)[0].0, network("::1"), "oldest first");
        registry.sweep(100, |_| false);
        assert_eq!(registry.bans.len(), 1);
    }

    #[tokio::test]
    async fn registered_channels_survive_until_unused_for_long() {
        let dir = tempfile::tempdir().unwrap();
        let open = || database::open(&dir.path().join("irc.db")).unwrap();
        let (mut registry, writer) = Registry::start(open()).unwrap();
        let mut channel = Channel::new("#Cool", 5);
        channel.ownership = Some(Ownership {
            owner: "Alice".into(),
            operators: vec!["zed".into(), "bob".into()],
        });
        channel.topic = Some(Topic {
            text: "hi".into(),
            set_by: "a!b@c".into(),
            set_at: 6,
        });
        channel.modes.invite_only = true;
        channel.key = Some("pass".into());
        channel.limit = Some(7);
        channel.modes.no_external = false;
        for (list, mask) in [
            (List::Bans, "z!*@*"),
            (List::Invitations, "a!*@*"),
            (List::Exceptions, "a!*@*"),
            (List::Bans, "a!*@*"),
        ] {
            channel.masks.push(Mask {
                list,
                mask: mask.into(),
                set_by: "a!b@c".into(),
                set_at: 7,
            });
        }
        registry.store(&channel, 10);
        registry.store(&channel, 10);
        assert_eq!(registry.owned_by("alice"), 1);
        drop(registry);
        writer.await.unwrap();

        let (mut registry, writer) = Registry::start(open()).unwrap();
        let mut restored = Channel::new("#cool", 99);
        registry.restore("#cool", &mut restored);
        assert_eq!(format!("{restored:?}"), format!("{channel:?}"));

        let lifetime = CHANNEL_LIFETIME.as_secs() as i64;
        registry.sweep(lifetime, |_| true);
        registry.sweep(lifetime * 2 - 1, |_| false);
        assert!(registry.is_registered("#cool"));
        registry.sweep(lifetime * 2, |_| false);
        assert!(!registry.is_registered("#cool"));
        drop(registry);
        writer.await.unwrap();
        let (registry, _) = Registry::start(open()).unwrap();
        assert!(registry.channels.is_empty());
        for table in ["channels", "channel_operators", "channel_masks"] {
            let count = format!("SELECT count(*) FROM {table}");
            let rows: i64 = open().query_row(&count, [], |row| row.get(0)).unwrap();
            assert_eq!(rows, 0, "{table}");
        }
    }
}
