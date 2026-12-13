//! Accounts: storage in SQLite and password checks.
//!
//! [`AccountStore`] blocks, on disk or on deliberately slow hashing, so it runs
//! on a thread of its own. The hub hands it jobs and gets results as events.

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::path::Path;

use anyhow::{Context, Result, anyhow, ensure};
use argon2::Argon2;
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{Error as HashError, PasswordHasher, PasswordVerifier};
use chrono::Utc;
use relayirc_proto::irc_lower;
use rusqlite::{Connection, OptionalExtension, params};
use tokio::sync::mpsc;
use tracing::error;

use crate::hub::{ClientId, HubEvent};

/// Bumped whenever the tables change.
const SCHEMA_VERSION: i64 = 1;
const MIN_PASSWORD_LEN: usize = 8;
pub const MAX_PASSWORD_LEN: usize = 300;

/// Why a new password is not acceptable, as an IRCv3 code and an explanation.
pub fn password_problem(password: &str) -> Option<(&'static str, &'static str)> {
    if password.len() < MIN_PASSWORD_LEN {
        Some(("WEAK_PASSWORD", "Use at least 8 characters"))
    } else if password.len() > MAX_PASSWORD_LEN {
        Some(("UNACCEPTABLE_PASSWORD", "Use at most 300 bytes"))
    } else {
        None
    }
}

fn hash(password: &str) -> Result<String> {
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|hash| hash.to_string())
        .map_err(|error| anyhow!("cannot hash password: {error}"))
}

pub struct AccountStore {
    db: Connection,
}

impl AccountStore {
    /// Opens the database, creating it if necessary.
    pub fn open(path: &Path) -> Result<Self> {
        // Created here rather than by SQLite, so that password hashes are never
        // readable by other users. SQLite gives its side files the same mode.
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options
            .open(path)
            .map_err(anyhow::Error::from)
            .and_then(|_| Self::initialize(Connection::open(path)?))
            .with_context(|| format!("cannot open database {}", path.display()))
    }

    fn initialize(mut db: Connection) -> Result<Self> {
        db.pragma_update(None, "journal_mode", "WAL")?;
        let tx = db.transaction()?;
        let version: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
        ensure!(
            version <= SCHEMA_VERSION,
            "it was created by a newer version of RelayIRC"
        );
        if version < 1 {
            tx.execute_batch(
                "CREATE TABLE accounts (
                    key           TEXT PRIMARY KEY, -- case-folded name
                    name          TEXT NOT NULL,
                    password_hash TEXT NOT NULL,    -- PHC string
                    created_at    INTEGER NOT NULL  -- Unix seconds
                ) STRICT;",
            )?;
        }
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        tx.commit()?;
        Ok(Self { db })
    }

    /// The case-folded names of all accounts.
    pub fn keys(&self) -> Result<HashSet<String>> {
        let mut query = self.db.prepare("SELECT key FROM accounts")?;
        let keys = query.query_map([], |row| row.get(0))?;
        Ok(keys.collect::<Result<_, _>>()?)
    }

    /// Creates an account. Returns false if the name is taken.
    pub fn register(&self, name: &str, password: &str) -> Result<bool> {
        let inserted = self.db.execute(
            "INSERT INTO accounts (key, name, password_hash, created_at)
             VALUES (?1, ?2, ?3, ?4) ON CONFLICT (key) DO NOTHING",
            params![
                irc_lower(name),
                name,
                hash(password)?,
                Utc::now().timestamp()
            ],
        )?;
        Ok(inserted == 1)
    }

    /// Replaces a password. Returns false if there is no such account.
    pub fn set_password(&self, name: &str, password: &str) -> Result<bool> {
        let updated = self.db.execute(
            "UPDATE accounts SET password_hash = ?2 WHERE key = ?1",
            params![irc_lower(name), hash(password)?],
        )?;
        Ok(updated == 1)
    }

    /// Checks a password, returning the account's name if it is right.
    ///
    /// An unknown account answers faster than a wrong password. That reveals
    /// nothing new: anyone can see which names are taken by trying to use them.
    pub fn verify(&self, name: &str, password: &str) -> Result<Option<String>> {
        let row: Option<(String, String)> = self
            .db
            .query_row(
                "SELECT name, password_hash FROM accounts WHERE key = ?1",
                [irc_lower(name)],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((name, hash)) = row else {
            return Ok(None);
        };
        let hash = PasswordHash::new(&hash)
            .map_err(|error| anyhow!("stored hash for {name} is invalid: {error}"))?;
        match Argon2::default().verify_password(password.as_bytes(), &hash) {
            Ok(()) => Ok(Some(name)),
            Err(HashError::PasswordInvalid) => Ok(None),
            Err(error) => Err(anyhow!("cannot check password: {error}")),
        }
    }
}

pub struct Job {
    pub id: ClientId,
    pub action: Action,
    pub name: String,
    pub password: String,
}

#[derive(Clone, Copy)]
pub enum Action {
    Login,
    Register,
    ChangePassword,
}

#[derive(Debug)]
pub enum Outcome {
    /// Holds the account name as it was registered.
    LoggedIn(String),
    WrongPassword,
    Registered(String),
    NameTaken(String),
    /// Something went wrong on our side.
    LoginFailed,
    RegisterFailed(String),
    PasswordChanged(String),
    PasswordChangeFailed(String),
}

/// The hub's view of the accounts.
pub struct Accounts {
    pub jobs: mpsc::Sender<Job>,
    /// Case-folded names of all accounts, so that the hub never has to wait for
    /// the database.
    pub keys: HashSet<String>,
}

/// Jobs that may wait for the worker. More than this are refused.
const JOB_QUEUE: usize = 64;

impl Accounts {
    /// Starts the worker thread. It ends when `jobs` is dropped.
    pub fn start(store: AccountStore, keys: HashSet<String>, hub: mpsc::Sender<HubEvent>) -> Self {
        let (jobs, mut queue) = mpsc::channel::<Job>(JOB_QUEUE);
        tokio::task::spawn_blocking(move || {
            while let Some(job) = queue.blocking_recv() {
                let id = job.id;
                let outcome = store.run(job);
                if hub
                    .blocking_send(HubEvent::Account { id, outcome })
                    .is_err()
                {
                    return;
                }
            }
        });
        Self { jobs, keys }
    }
}

impl AccountStore {
    fn run(&self, job: Job) -> Outcome {
        let Job { name, password, .. } = job;
        match job.action {
            Action::Login => match self.verify(&name, &password) {
                Ok(Some(name)) => Outcome::LoggedIn(name),
                Ok(None) => Outcome::WrongPassword,
                Err(error) => {
                    error!(%error, "login failed");
                    Outcome::LoginFailed
                }
            },
            Action::ChangePassword => match self.set_password(&name, &password) {
                Ok(true) => Outcome::PasswordChanged(name),
                Ok(false) => Outcome::PasswordChangeFailed(name),
                Err(error) => {
                    error!(%error, "password change failed");
                    Outcome::PasswordChangeFailed(name)
                }
            },
            Action::Register => match self.register(&name, &password) {
                Ok(true) => Outcome::Registered(name),
                Ok(false) => Outcome::NameTaken(name),
                Err(error) => {
                    error!(%error, "account registration failed");
                    Outcome::RegisterFailed(name)
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> AccountStore {
        AccountStore::initialize(Connection::open_in_memory().unwrap()).unwrap()
    }

    #[test]
    fn register_and_verify() {
        let store = store();
        assert!(store.register("Alice[1]", "correct horse").unwrap());
        assert!(!store.register("aLICE{1}", "other").unwrap());
        let check = |name, password| store.verify(name, password).unwrap();
        assert_eq!(check("ALICE[1]", "correct horse").unwrap(), "Alice[1]");
        assert_eq!(check("alice[1]", "other"), None);
        assert_eq!(check("alice[1]", ""), None);
        assert_eq!(check("bob", "correct horse"), None);
        assert_eq!(
            store.keys().unwrap(),
            HashSet::from(["alice{1}".to_owned()])
        );
    }

    #[test]
    fn changing_a_password() {
        let store = store();
        assert!(!store.set_password("alice", "new password").unwrap());
        store.register("Alice", "old password").unwrap();
        assert!(store.set_password("ALICE", "new password").unwrap());
        assert!(store.verify("alice", "old password").unwrap().is_none());
        assert!(store.verify("alice", "new password").unwrap().is_some());
    }

    #[test]
    fn passwords_are_stored_as_salted_argon2id() {
        let store = store();
        store.register("a", "same").unwrap();
        store.register("b", "same").unwrap();
        let hash = |key: &str| -> String {
            let sql = "SELECT password_hash FROM accounts WHERE key = ?1";
            store.db.query_row(sql, [key], |row| row.get(0)).unwrap()
        };
        assert!(hash("a").starts_with("$argon2id$"));
        assert_ne!(hash("a"), hash("b"));
    }

    #[test]
    fn database_file_is_private_and_persistent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("irc.db");
        AccountStore::open(&path)
            .unwrap()
            .register("a", "pw")
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let store = AccountStore::open(&path).unwrap();
        assert!(store.verify("a", "pw").unwrap().is_some());

        store.db.pragma_update(None, "user_version", 99).unwrap();
        drop(store);
        assert!(
            AccountStore::open(&path).is_err(),
            "newer schemas are refused"
        );
    }
}
