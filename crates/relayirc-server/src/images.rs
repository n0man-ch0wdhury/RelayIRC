//! Images that people share from the web client. They are kept for a while,
//! encrypted like messages, and whoever knows the address of one can see it.
//!
//! Uploading takes a permit, which the hub gives to those who are logged in. So
//! no password is needed, and other websites cannot use a visitor's login.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Result, anyhow};
use aws_lc_rs::rand;
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::time::{Instant, interval, timeout};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error};

use crate::vault::Vault;

/// How long a permit can be used.
const PERMIT_LIFETIME: Duration = Duration::from_secs(60);
const MAX_PERMITS_PER_ACCOUNT: usize = 10;
/// The part of the space that one account may fill.
const ACCOUNT_SHARE: u64 = 10;
/// Uploads and downloads at once, as each takes up memory.
const MAX_TRANSFERS: usize = 32;
const TRANSFER_PATIENCE: Duration = Duration::from_secs(10);
const CLEANUP: Duration = Duration::from_secs(30);
/// Hexadecimal digits in an ID. It must be impossible to guess.
const ID_LEN: usize = 32;

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub lifetime: Duration,
    /// Bytes in an image.
    pub size: usize,
    /// Bytes in all images.
    pub space: u64,
}

/// Why an image was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Not an image, or not of a kind that every browser shows.
    Kind,
    /// This account has shared too many.
    Share,
    Full,
}

pub struct Image {
    pub kind: &'static str,
    pub content: Vec<u8>,
}

pub struct Images {
    db: Mutex<Connection>,
    vault: Vault,
    /// The account, and until when it can be used.
    permits: Mutex<HashMap<String, (String, Instant)>>,
    transfers: Semaphore,
    pub limits: Limits,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A name that nobody can guess.
fn secret() -> Result<String> {
    let mut bytes = [0; ID_LEN / 2];
    rand::fill(&mut bytes).map_err(|_| anyhow!("no random numbers available"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

pub fn is_id(text: &str) -> bool {
    text.len() == ID_LEN && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The IDs of images that a message may refer to.
pub fn mentioned(text: &str) -> Vec<String> {
    let ids = text.split("/images/").skip(1);
    let ids = ids.filter_map(|rest| rest.get(..ID_LEN));
    ids.filter(|id| is_id(id)).map(str::to_owned).collect()
}

/// What the content is, whatever it was said to be. Only kinds that cannot
/// contain scripts, so SVG is none of them.
fn recognize(content: &[u8]) -> Option<&'static str> {
    match content {
        [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', ..] => Some("image/png"),
        [0xff, 0xd8, 0xff, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => Some("image/gif"),
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => Some("image/webp"),
        _ => None,
    }
}

/// Whether there are images that only an existing key can open.
pub fn has_any(db: &Connection) -> Result<bool> {
    let query = "SELECT EXISTS (SELECT id FROM images)";
    Ok(db.query_row(query, [], |row| row.get(0))?)
}

pub fn erase(db: &Connection) -> Result<()> {
    db.pragma_update(None, "secure_delete", true)?;
    db.execute("DELETE FROM images", [])?;
    Ok(())
}

impl Images {
    pub fn new(db: Connection, vault: Vault, limits: Limits) -> Result<Self> {
        db.pragma_update(None, "synchronous", "NORMAL")?;
        // Overwrite deleted images rather than leave them in the file.
        db.pragma_update(None, "secure_delete", true)?;
        Ok(Self {
            db: Mutex::new(db),
            vault,
            permits: Mutex::default(),
            transfers: Semaphore::new(MAX_TRANSFERS),
            limits,
        })
    }

    /// Allows an account to upload one image soon. `None` if it has enough
    /// permits already.
    pub fn permit(&self, account: &str) -> Option<String> {
        let now = Instant::now();
        let mut permits = lock(&self.permits);
        permits.retain(|_, (_, until)| *until > now);
        let held = permits.values().filter(|(holder, _)| holder == account);
        if held.count() >= MAX_PERMITS_PER_ACCOUNT {
            return None;
        }
        let permit = secret().ok()?;
        permits.insert(permit.clone(), (account.into(), now + PERMIT_LIFETIME));
        Some(permit)
    }

    /// Takes a permit, and returns whose it was.
    pub fn redeem(&self, permit: &str) -> Option<String> {
        let (account, until) = lock(&self.permits).remove(permit)?;
        (until > Instant::now()).then_some(account)
    }

    /// Waits until there is room for another image in memory.
    pub async fn transfer(&self) -> Option<SemaphorePermit<'_>> {
        timeout(TRANSFER_PATIENCE, self.transfers.acquire())
            .await
            .ok()?
            .ok()
    }

    /// Keeps an image and returns its ID.
    pub async fn store(
        self: &Arc<Self>,
        account: String,
        content: Vec<u8>,
    ) -> Result<Result<String, Refusal>> {
        let images = self.clone();
        let now = Utc::now().timestamp();
        tokio::task::spawn_blocking(move || images.insert(&account, &content, now)).await?
    }

    fn insert(&self, account: &str, content: &[u8], now: i64) -> Result<Result<String, Refusal>> {
        if recognize(content).is_none() {
            return Ok(Err(Refusal::Kind));
        }
        let id = secret()?;
        let sealed = self.vault.seal(&id, content)?;
        let size = i64::try_from(sealed.len())?;
        let lifetime = i64::try_from(self.limits.lifetime.as_secs())?;

        let db = lock(&self.db);
        db.execute("DELETE FROM images WHERE expires <= ?1", [now])?;
        let used = "SELECT coalesce(sum(size), 0), \
             coalesce(sum(size) FILTER (WHERE account = ?1), 0) FROM images";
        let (all, own): (i64, i64) =
            db.query_row(used, [account], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let space = i64::try_from(self.limits.space).unwrap_or(i64::MAX);
        // One image always fits, however little space there is for each.
        if own > 0 && own.saturating_add(size) > space / ACCOUNT_SHARE as i64 {
            return Ok(Err(Refusal::Share));
        }
        if all.saturating_add(size) > space {
            return Ok(Err(Refusal::Full));
        }
        db.execute(
            "INSERT INTO images (id, account, size, expires, content)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, account, size, now + lifetime, sealed],
        )?;
        Ok(Ok(id))
    }

    pub async fn load(self: &Arc<Self>, id: &str) -> Result<Option<Image>> {
        let (images, id) = (self.clone(), id.to_owned());
        let now = Utc::now().timestamp();
        tokio::task::spawn_blocking(move || images.select(&id, now)).await?
    }

    fn select(&self, id: &str, now: i64) -> Result<Option<Image>> {
        let query = "SELECT content FROM images WHERE id = ?1 AND expires > ?2";
        let sealed: Option<Vec<u8>> = lock(&self.db)
            .query_row(query, params![id, now], |row| row.get(0))
            .optional()?;
        let Some(sealed) = sealed else {
            return Ok(None);
        };
        let content = self.vault.unseal_bytes(id, sealed)?;
        Ok(recognize(&content).map(|kind| Image { kind, content }))
    }

    /// Deletes images, if the account has shared them, without waiting for it.
    pub fn remove(self: &Arc<Self>, account: String, ids: Vec<String>) {
        let images = self.clone();
        tokio::task::spawn_blocking(move || {
            for id in ids {
                let query = "DELETE FROM images WHERE id = ?1 AND account = ?2";
                if let Err(error) = lock(&images.db).execute(query, [&id, &account]) {
                    error!(%error, "cannot delete an image");
                }
            }
        });
    }

    /// Deletes images whose time is over, until told to stop.
    pub async fn tidy(self: Arc<Self>, shutdown: CancellationToken) {
        let mut rounds = interval(CLEANUP);
        loop {
            tokio::select! {
                () = shutdown.cancelled() => return,
                _ = rounds.tick() => {}
            }
            let images = self.clone();
            let deleted = tokio::task::spawn_blocking(move || {
                let now = Utc::now().timestamp();
                lock(&images.db).execute("DELETE FROM images WHERE expires <= ?1", [now])
            });
            match deleted.await {
                Ok(Ok(0)) | Err(_) => {}
                Ok(Ok(count)) => debug!(count, "deleted old images"),
                Ok(Err(error)) => error!(%error, "cannot delete old images"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database;
    use crate::vault::test_vault;

    const GIF: &[u8] = b"GIF89a and so on";

    fn images(space: u64) -> Arc<Images> {
        let limits = Limits {
            lifetime: Duration::from_secs(60),
            size: 100,
            space,
        };
        Arc::new(Images::new(database::in_memory(), test_vault(), limits).unwrap())
    }

    #[test]
    fn images_are_encrypted_and_expire() {
        let images = images(10_000);
        let id = images.insert("alice", GIF, 100).unwrap().unwrap();
        assert!(is_id(&id));
        let image = images.select(&id, 159).unwrap().unwrap();
        assert_eq!((image.kind, &*image.content), ("image/gif", GIF));
        assert!(images.select(&id, 160).unwrap().is_none());
        let stored: Vec<u8> = lock(&images.db)
            .query_row("SELECT content FROM images", [], |row| row.get(0))
            .unwrap();
        assert!(!stored.windows(3).any(|part| part == b"GIF"));
        images.insert("alice", GIF, 160).unwrap().unwrap();
        let count = |query| -> i64 { lock(&images.db).query_row(query, [], |r| r.get(0)).unwrap() };
        assert_eq!(
            count("SELECT count(*) FROM images"),
            1,
            "the old one is gone"
        );
    }

    #[test]
    fn space_is_limited() {
        // Each takes 44 bytes, so an account may have two of them.
        let images = images(1_000);
        let share = |account: &str| images.insert(account, GIF, 0).unwrap();
        assert!(share("alice").is_ok() && share("alice").is_ok());
        assert_eq!(share("alice"), Err(Refusal::Share));
        for n in 0..10 {
            let account = format!("b{n}");
            assert!(share(&account).is_ok() && share(&account).is_ok());
        }
        assert_eq!(share("carol"), Err(Refusal::Full));
    }

    #[test]
    fn only_images_are_accepted() {
        let images = images(10_000);
        for other in [
            &b"<svg xmlns='http://www.w3.org/2000/svg'/>"[..],
            b"<html>GIF89a",
            b"",
            b"RIFF1234WAVE",
        ] {
            let refused = images.insert("alice", other, 0).unwrap();
            assert_eq!(refused, Err(Refusal::Kind));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn permits_work_once_and_not_for_long() {
        let images = images(0);
        let permit = images.permit("alice").unwrap();
        assert_eq!(images.redeem(&permit).as_deref(), Some("alice"));
        assert_eq!(images.redeem(&permit), None);
        let permit = images.permit("alice").unwrap();
        tokio::time::advance(PERMIT_LIFETIME).await;
        assert_eq!(images.redeem(&permit), None);
        for _ in 0..MAX_PERMITS_PER_ACCOUNT {
            assert!(images.permit("alice").is_some());
        }
        assert!(images.permit("alice").is_none() && images.permit("bob").is_some());
    }

    #[test]
    fn finding_images_in_text() {
        let id = "0123456789abcdef0123456789abcdef";
        let text = format!("look: https://a.b/c/images/{id}, /images/x é/images/ééé");
        assert_eq!(mentioned(&text), [id]);
        assert!(mentioned(&format!("/images/{}", id.to_uppercase())).is_empty());
    }
}
