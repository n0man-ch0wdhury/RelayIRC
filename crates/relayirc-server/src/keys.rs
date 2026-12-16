//! Public keys of people's devices, with which others encrypt messages to them.
//!
//! The server cannot check these keys and does not try: whoever uses them has
//! to. It only keeps them apart, and gives out each one-time key once.
//!
//! As with the registry, the hub works from memory and a thread of its own
//! writes the changes to SQLite.

use std::collections::{HashMap, VecDeque};

use anyhow::Result;
use rusqlite::{Connection, Transaction, params};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::warn;

use crate::database;
use crate::metrics::LOST_WRITES;

/// Per account. As many as can be connected at once.
pub const MAX_DEVICES: usize = crate::hub::MAX_DEVICES;
/// Per device.
pub const MAX_ONE_TIME_KEYS: usize = 50;
/// Devices that have not been seen for this long are forgotten. They publish
/// their keys again when they return.
const LIFETIME: i64 = 90 * 24 * 3600;
const SAVE_QUEUE: usize = 4096;

/// A key and the device's signature of it.
pub type SignedKey = (String, String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// Its identity key, which is also its name.
    pub key: String,
    /// The key that its signatures are checked with.
    pub signing: String,
    /// Given out when there are no one-time keys.
    pub fallback: SignedKey,
    pub one_time: VecDeque<SignedKey>,
    /// Unix seconds.
    used: i64,
}

#[derive(Debug)]
enum Save {
    /// Replaces a device, without its one-time keys.
    Device(String, Box<Device>),
    Drop(String, String),
    Add(String, String, Vec<SignedKey>),
    Take(String, String, String),
}

pub struct Keys {
    /// By case-folded account.
    devices: HashMap<String, Vec<Device>>,
    saves: mpsc::Sender<Save>,
}

impl Keys {
    /// Loads everything and starts the writer, which ends once this is dropped
    /// and everything is written.
    pub fn start(db: Connection) -> Result<(Self, JoinHandle<()>)> {
        let mut devices: HashMap<String, Vec<Device>> = HashMap::new();
        load(&db, &mut devices)?;
        let (saves, writer) = database::start_writer(db, SAVE_QUEUE, write);
        Ok((Self { devices, saves }, writer))
    }

    fn save(&self, save: Save) {
        if self.saves.try_send(save).is_err() {
            LOST_WRITES.add(1);
            warn!("the disk is too slow; a change of keys will not survive a restart");
        }
    }

    /// Adds a device or renews it, and returns how many one-time keys it has.
    /// If there are too many, the one not seen for longest makes room.
    pub fn publish(
        &mut self,
        account: &str,
        key: &str,
        signing: &str,
        fallback: SignedKey,
        now: i64,
    ) -> usize {
        let devices = self.devices.entry(account.to_owned()).or_default();
        let known = devices.iter().position(|device| device.key == key);
        let mut dropped = Vec::new();
        let mut one_time = VecDeque::new();
        if let Some(known) = known {
            let old = devices.remove(known);
            if old.signing == signing {
                one_time = old.one_time;
            } else {
                // Those are signed with another key.
                dropped.push(old.key);
            }
        }
        while devices.len() >= MAX_DEVICES {
            dropped.push(devices.remove(0).key);
        }
        let count = one_time.len();
        let device = Device {
            key: key.into(),
            signing: signing.into(),
            fallback,
            one_time,
            used: now,
        };
        // The last one is the one seen last.
        devices.push(device.clone());
        for key in dropped {
            self.save(Save::Drop(account.into(), key));
        }
        self.save(Save::Device(account.into(), device.into()));
        count
    }

    fn device_mut(&mut self, account: &str, key: &str) -> Option<&mut Device> {
        let devices = self.devices.get_mut(account)?;
        devices.iter_mut().find(|device| device.key == key)
    }

    /// Adds one-time keys, as many as there is room for, and returns how many
    /// there are. `None` if there is no such device.
    pub fn add(&mut self, account: &str, key: &str, new: Vec<SignedKey>) -> Option<usize> {
        let device = self.device_mut(account, key)?;
        let mut added = Vec::new();
        for new in new {
            let room = device.one_time.len() < MAX_ONE_TIME_KEYS;
            if room && !device.one_time.iter().any(|(key, _)| *key == new.0) {
                device.one_time.push_back(new.clone());
                added.push(new);
            }
        }
        let count = device.one_time.len();
        if !added.is_empty() {
            self.save(Save::Add(account.into(), key.into(), added));
        }
        Some(count)
    }

    pub fn devices(&self, account: &str) -> &[Device] {
        self.devices.get(account).map_or(&[], Vec::as_slice)
    }

    /// A key to start a conversation with a device, which nobody else gets
    /// unless it has run out of them, and how many are left.
    pub fn take(&mut self, account: &str, key: &str) -> Option<(SignedKey, usize)> {
        let device = self.device_mut(account, key)?;
        let Some(taken) = device.one_time.pop_front() else {
            return Some((device.fallback.clone(), 0));
        };
        let left = device.one_time.len();
        self.save(Save::Take(account.into(), key.into(), taken.0.clone()));
        Some((taken, left))
    }

    /// Returns false if there is no such device.
    pub fn remove(&mut self, account: &str, key: &str) -> bool {
        let Some(devices) = self.devices.get_mut(account) else {
            return false;
        };
        let before = devices.len();
        devices.retain(|device| device.key != key);
        let found = devices.len() < before;
        if devices.is_empty() {
            self.devices.remove(account);
        }
        if found {
            self.save(Save::Drop(account.into(), key.into()));
        }
        found
    }

    /// Forgets devices that have not been seen for long. `in_use` tells which
    /// are connected.
    pub fn sweep(&mut self, now: i64, in_use: impl Fn(&str) -> bool) {
        let mut old = Vec::new();
        for (account, devices) in &self.devices {
            for device in devices {
                if device.used <= now.saturating_sub(LIFETIME) && !in_use(&device.key) {
                    old.push((account.clone(), device.key.clone()));
                }
            }
        }
        for (account, key) in old {
            self.remove(&account, &key);
        }
    }
}

fn load(db: &Connection, devices: &mut HashMap<String, Vec<Device>>) -> Result<()> {
    let mut query = db.prepare(
        "SELECT account, device, signing, fallback, signature, used FROM devices ORDER BY used",
    )?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let device = Device {
            key: row.get(1)?,
            signing: row.get(2)?,
            fallback: (row.get(3)?, row.get(4)?),
            one_time: VecDeque::new(),
            used: row.get(5)?,
        };
        devices.entry(row.get(0)?).or_default().push(device);
    }
    let mut query =
        db.prepare("SELECT account, device, key, signature FROM one_time_keys ORDER BY rowid")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let (account, key): (String, String) = (row.get(0)?, row.get(1)?);
        let mut owned = devices.get_mut(&account).into_iter().flatten();
        if let Some(device) = owned.find(|device| device.key == key) {
            device.one_time.push_back((row.get(2)?, row.get(3)?));
        }
    }
    Ok(())
}

fn write(tx: &Transaction, save: &Save) -> Result<()> {
    match save {
        Save::Device(account, device) => {
            tx.prepare_cached(
                "INSERT OR REPLACE INTO devices
                     (account, device, signing, fallback, signature, used)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?
            .execute(params![
                account,
                device.key,
                device.signing,
                device.fallback.0,
                device.fallback.1,
                device.used
            ])?;
        }
        Save::Drop(account, key) => {
            for delete in [
                "DELETE FROM devices WHERE account = ?1 AND device = ?2",
                "DELETE FROM one_time_keys WHERE account = ?1 AND device = ?2",
            ] {
                tx.prepare_cached(delete)?.execute([account, key])?;
            }
        }
        Save::Add(account, device, keys) => {
            let mut insert = tx.prepare_cached(
                "INSERT OR IGNORE INTO one_time_keys (account, device, key, signature)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            for (key, signature) in keys {
                insert.execute([account, device, key, signature])?;
            }
        }
        Save::Take(account, device, key) => {
            tx.prepare_cached(
                "DELETE FROM one_time_keys WHERE account = ?1 AND device = ?2 AND key = ?3",
            )?
            .execute([account, device, key])?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(name: &str) -> SignedKey {
        (name.into(), format!("{name} signed"))
    }

    #[tokio::test]
    async fn keys_are_given_out_once_and_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("irc.db");
        let (mut keys, writer) = Keys::start(database::open(&path).unwrap()).unwrap();
        assert_eq!(keys.publish("al", "d1", "s", pair("f"), 1), 0);
        assert_eq!(
            keys.add("al", "d1", vec![pair("a"), pair("a"), pair("b")]),
            Some(2)
        );
        assert_eq!(keys.add("al", "d2", vec![pair("c")]), None);
        assert_eq!(keys.take("al", "d1"), Some((pair("a"), 1)));
        drop(keys);
        writer.await.unwrap();

        let (mut keys, writer) = Keys::start(database::open(&path).unwrap()).unwrap();
        assert_eq!(keys.publish("al", "d1", "s", pair("f2"), 2), 1);
        assert_eq!(keys.take("al", "d1"), Some((pair("b"), 0)));
        for _ in 0..2 {
            assert_eq!(keys.take("al", "d1"), Some((pair("f2"), 0)));
        }
        keys.add("al", "d1", vec![pair("x")]);
        assert_eq!(keys.publish("al", "d1", "other", pair("f3"), 3), 0);
        assert!(keys.remove("al", "d1") && !keys.remove("al", "d1"));
        drop(keys);
        writer.await.unwrap();
        let db = database::open(&path).unwrap();
        let left: i64 = db
            .query_row(
                "SELECT (SELECT count(*) FROM devices) + (SELECT count(*) FROM one_time_keys)",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(left, 0);
    }

    #[tokio::test]
    async fn old_devices_make_room() {
        let (mut keys, _writer) = Keys::start(database::in_memory()).unwrap();
        for n in 0..=MAX_DEVICES {
            keys.publish("al", &format!("d{n}"), "s", pair("f"), n as i64);
        }
        let names = |keys: &Keys| -> Vec<String> {
            keys.devices("al").iter().map(|d| d.key.clone()).collect()
        };
        assert_eq!(names(&keys).len(), MAX_DEVICES);
        assert!(!names(&keys).contains(&"d0".into()));
        let many = (0..99).map(|n| pair(&n.to_string())).collect();
        assert_eq!(keys.add("al", "d5", many), Some(MAX_ONE_TIME_KEYS));
        keys.sweep(LIFETIME + 8, |key| key == "d2");
        assert_eq!(names(&keys), ["d2", "d9", "d10"]);
    }
}
