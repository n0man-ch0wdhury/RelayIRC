//! What moderators decide, kept across restarts: server bans.
//!
//! As with history, the hub works from memory and a thread of its own writes
//! the changes to SQLite.

use std::collections::HashMap;
use std::net::IpAddr;

use anyhow::Result;
use rusqlite::{Connection, Transaction, params};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{error, warn};

use crate::database;
use crate::network::Network;

pub const MAX_SERVER_BANS: usize = 10_000;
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

#[derive(Debug)]
enum Save {
    Ban(Network, ServerBan),
    Unban(Network),
}

pub struct Registry {
    bans: HashMap<Network, ServerBan>,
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
        let (saves, writer) = database::start_writer(db, SAVE_QUEUE, write);
        Ok((Self { bans, saves }, writer))
    }

    fn save(&self, save: Save) {
        if self.saves.try_send(save).is_err() {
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
        bans.sort_by_key(|(_, ban)| ban.set_at);
        bans
    }

    /// Forgets what is out of date.
    pub fn sweep(&mut self, now: i64) {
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

fn write(tx: &Transaction, save: &Save) -> Result<()> {
    match save {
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
        registry.sweep(100);
        assert_eq!(registry.bans.len(), 1);
    }
}
