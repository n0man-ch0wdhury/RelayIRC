//! The SQLite file that holds everything meant to survive a restart.

use std::fs::OpenOptions;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, Transaction};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::error;

use crate::metrics::LOST_WRITES;

/// Changes written in one transaction.
const MAX_BATCH: usize = 500;

/// Each entry upgrades the schema by one version. Entries are never edited once
/// released, only added.
const MIGRATIONS: [&str; 11] = [
    "CREATE TABLE accounts (
        key           TEXT PRIMARY KEY, -- case-folded name
        name          TEXT NOT NULL,
        password_hash TEXT NOT NULL,    -- PHC string
        created_at    INTEGER NOT NULL  -- Unix seconds
    ) STRICT;",
    "CREATE TABLE messages (
        id         INTEGER PRIMARY KEY, -- Unix microseconds, made unique
        channel    TEXT NOT NULL,       -- case-folded name
        source     TEXT NOT NULL,       -- nick!user@host
        command    TEXT NOT NULL,       -- PRIVMSG or NOTICE
        text       TEXT NOT NULL,
        expires    INTEGER NOT NULL,    -- Unix microseconds
        until_seen INTEGER NOT NULL     -- also delete once everyone has it
    ) STRICT;
    CREATE TABLE readers (
        channel TEXT NOT NULL,
        account TEXT NOT NULL,          -- case-folded name
        seen    INTEGER NOT NULL,       -- ID of the last message received
        PRIMARY KEY (channel, account)
    ) STRICT, WITHOUT ROWID;",
    "CREATE TABLE channel_settings (
        channel    TEXT PRIMARY KEY, -- case-folded name
        retention  INTEGER,          -- seconds; NULL keeps nothing
        until_seen INTEGER NOT NULL,
        used       INTEGER NOT NULL  -- Unix microseconds, to within a day
    ) STRICT;",
    // The old table is emptied when history starts, as that takes the key.
    "ALTER TABLE messages RENAME TO plain_messages;
    CREATE TABLE messages (
        id         INTEGER PRIMARY KEY, -- Unix microseconds, made unique
        channel    TEXT NOT NULL,       -- case-folded name
        expires    INTEGER NOT NULL,    -- Unix microseconds
        until_seen INTEGER NOT NULL,    -- also delete once everyone has it
        content    BLOB NOT NULL        -- encrypted sender, command and text
    ) STRICT;",
    "CREATE TABLE server_bans (
        network TEXT PRIMARY KEY, -- address or CIDR range
        reason  TEXT NOT NULL,
        set_by  TEXT NOT NULL,    -- account
        set_at  INTEGER NOT NULL, -- Unix seconds
        expires INTEGER           -- Unix seconds; NULL is never
    ) STRICT;",
    // Registered channels. All names of accounts and times are as above.
    "CREATE TABLE channels (
        channel    TEXT PRIMARY KEY, -- case-folded name
        name       TEXT NOT NULL,
        owner      TEXT NOT NULL,
        created_at INTEGER NOT NULL,
        modes      TEXT NOT NULL,    -- letters
        topic      TEXT,
        topic_by   TEXT,
        topic_at   INTEGER,
        used       INTEGER NOT NULL  -- to within a day
    ) STRICT;
    CREATE TABLE channel_operators (
        channel TEXT NOT NULL,
        account TEXT NOT NULL,
        PRIMARY KEY (channel, account)
    ) STRICT;
    CREATE TABLE channel_bans (
        channel TEXT NOT NULL,
        mask    TEXT NOT NULL,
        set_by  TEXT NOT NULL,
        set_at  INTEGER NOT NULL,
        PRIMARY KEY (channel, mask)
    ) STRICT;",
    // When an account became a reader, as a message ID. Not known for existing
    // ones, so they get nothing from before what they have received last.
    "ALTER TABLE readers ADD COLUMN since INTEGER NOT NULL DEFAULT 0;
    UPDATE readers SET since = seen;",
    "ALTER TABLE channels ADD COLUMN password TEXT;
    ALTER TABLE channels ADD COLUMN member_limit INTEGER;",
    "CREATE TABLE channel_masks (
        channel TEXT NOT NULL,
        list    TEXT NOT NULL,    -- b, e or I
        mask    TEXT NOT NULL,
        set_by  TEXT NOT NULL,
        set_at  INTEGER NOT NULL,
        PRIMARY KEY (channel, list, mask)
    ) STRICT;
    INSERT INTO channel_masks (channel, list, mask, set_by, set_at)
        SELECT channel, 'b', mask, set_by, set_at FROM channel_bans ORDER BY rowid;
    DROP TABLE channel_bans;",
    "CREATE TABLE images (
        id      TEXT PRIMARY KEY,
        account TEXT NOT NULL,    -- case-folded name
        size    INTEGER NOT NULL, -- bytes
        expires INTEGER NOT NULL, -- Unix seconds
        content BLOB NOT NULL     -- encrypted
    ) STRICT;",
    // Public keys only. Accounts are case-folded names.
    "CREATE TABLE devices (
        account   TEXT NOT NULL,
        device    TEXT NOT NULL,    -- its identity key
        signing   TEXT NOT NULL,
        fallback  TEXT NOT NULL,
        signature TEXT NOT NULL,    -- of the fallback key
        used      INTEGER NOT NULL, -- Unix seconds
        PRIMARY KEY (account, device)
    ) STRICT;
    CREATE TABLE one_time_keys (
        account   TEXT NOT NULL,
        device    TEXT NOT NULL,
        key       TEXT NOT NULL,
        signature TEXT NOT NULL,
        PRIMARY KEY (account, device, key)
    ) STRICT;",
];

/// Opens the database, creating or upgrading it if necessary.
pub fn open(path: &Path) -> Result<Connection> {
    // Created here rather than by SQLite, so that its contents are never
    // readable by other users. SQLite gives its side files the same mode.
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
        .open(path)
        .map_err(anyhow::Error::from)
        .and_then(|_| prepare(Connection::open(path)?))
        .with_context(|| format!("cannot open database {}", path.display()))
}

fn prepare(mut db: Connection) -> Result<Connection> {
    db.pragma_update(None, "journal_mode", "WAL")?;
    let tx = db.transaction()?;
    let version: u32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let current = MIGRATIONS.len() as u32;
    ensure!(
        version <= current,
        "it was created by a newer version of RelayIRC"
    );
    for migration in MIGRATIONS.iter().skip(version as usize) {
        tx.execute_batch(migration)?;
    }
    tx.pragma_update(None, "user_version", current)?;
    tx.commit()?;
    Ok(db)
}

/// Starts a thread that applies queued changes, several per transaction. It
/// ends once the sender is dropped and everything is written.
pub fn start_writer<S: Send + 'static>(
    mut db: Connection,
    capacity: usize,
    write: impl Fn(&Transaction, &S) -> Result<()> + Send + 'static,
) -> (mpsc::Sender<S>, JoinHandle<()>) {
    let (changes, mut queue) = mpsc::channel(capacity);
    let writer = tokio::task::spawn_blocking(move || {
        while let Some(first) = queue.blocking_recv() {
            let mut batch = vec![first];
            while batch.len() < MAX_BATCH
                && let Ok(change) = queue.try_recv()
            {
                batch.push(change);
            }
            if let Err(error) = write_batch(&mut db, &batch, &write) {
                LOST_WRITES.add(batch.len() as u64);
                error!(%error, "cannot save to the database");
            }
        }
    });
    (changes, writer)
}

fn write_batch<S>(
    db: &mut Connection,
    batch: &[S],
    write: impl Fn(&Transaction, &S) -> Result<()>,
) -> Result<()> {
    let tx = db.transaction()?;
    for change in batch {
        write(&tx, change)?;
    }
    Ok(tx.commit()?)
}

#[cfg(test)]
pub fn in_memory() -> Connection {
    prepare(Connection::open_in_memory().unwrap()).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_is_private_and_newer_versions_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("irc.db");
        let db = open(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        open(&path).expect("opening twice is fine");
        db.pragma_update(None, "user_version", 99).unwrap();
        assert!(open(&path).is_err());
    }

    #[test]
    fn channel_bans_survive_the_change_of_their_table() {
        let db = Connection::open_in_memory().unwrap();
        for migration in &MIGRATIONS[..8] {
            db.execute_batch(migration).unwrap();
        }
        db.pragma_update(None, "user_version", 8).unwrap();
        db.execute_batch(
            "INSERT INTO channel_bans VALUES ('#c', 'z!*@*', 'op', 1), ('#c', 'a!*@*', 'op', 2)",
        )
        .unwrap();
        let db = prepare(db).unwrap();
        let mut query = db
            .prepare("SELECT list || mask || set_at FROM channel_masks ORDER BY rowid")
            .unwrap();
        let rows = query.query_map([], |row| row.get::<_, String>(0)).unwrap();
        let rows: Vec<String> = rows.map(Result::unwrap).collect();
        assert_eq!(rows, ["bz!*@*1", "ba!*@*2"]);
    }
}
