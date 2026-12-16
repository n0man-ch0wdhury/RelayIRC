//! The keys of this device, kept in a file, and proof that others belong to
//! theirs.
//!
//! Secrets are always saved before anyone learns of their public halves.
//! Otherwise a crash could leave others with keys that open nothing.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use relayirc_proto::irc_lower;
use serde::{Deserialize, Serialize};
use vodozemac::olm::{Account, AccountPickle};

/// A key and the device's signature of it.
pub type SignedKey = (String, String);

/// The fallback key is used more than once, so it is replaced now and then.
const FALLBACK_LIFETIME: u64 = 7 * 24 * 3600;
const VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
struct Stored {
    version: u32,
    account: AccountPickle,
    fallback: String,
    /// Unix seconds.
    fallback_since: u64,
}

pub struct Device {
    /// Case-folded name of the account that this device belongs to.
    owner: String,
    account: Account,
    fallback: String,
    fallback_since: u64,
    path: PathBuf,
    /// Held for as long as this is in use. Two programs going on from the same
    /// state would use keys twice.
    _lock: File,
}

impl Device {
    /// Reads the keys for an account on a server, or creates them.
    pub fn open(directory: &Path, server: &str, owner: &str) -> Result<Self> {
        create_private_directory(directory)
            .with_context(|| format!("cannot create {}", directory.display()))?;
        let owner = irc_lower(owner);
        let name = format!(
            "{}@{}",
            file_name(&owner),
            file_name(&server.to_lowercase())
        );
        let path = directory.join(format!("{name}.keys"));
        let lock_path = directory.join(format!("{name}.lock"));
        let lock = private_file()
            .open(&lock_path)
            .with_context(|| format!("cannot open {}", lock_path.display()))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                bail!("another client on this machine is using the keys of this account")
            }
            Err(TryLockError::Error(error)) => {
                return Err(error).with_context(|| format!("cannot lock {}", lock_path.display()));
            }
        }
        let (account, fallback, fallback_since) = match std::fs::read(&path) {
            Ok(content) => {
                // The file is left alone if it cannot be read: it may be all
                // there is to read messages with.
                let stored: Stored = serde_json::from_slice(&content)
                    .with_context(|| format!("{} is damaged", path.display()))?;
                ensure!(
                    stored.version == VERSION,
                    "{} is from a newer version",
                    path.display()
                );
                let account = Account::from_pickle(stored.account);
                (account, stored.fallback, stored.fallback_since)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                (Account::new(), String::new(), 0)
            }
            Err(error) => {
                return Err(error).with_context(|| format!("cannot read {}", path.display()));
            }
        };
        Ok(Self {
            owner,
            account,
            fallback,
            fallback_since,
            path,
            _lock: lock,
        })
    }

    pub fn belongs_to(&self, account: &str) -> bool {
        self.owner == irc_lower(account)
    }

    /// The identity key, which is also the name of this device.
    pub fn name(&self) -> String {
        self.account.curve25519_key().to_base64()
    }

    /// What the server is to be told about this device: its identity key, the
    /// key to check signatures with, and the signed fallback key.
    pub fn publish(&mut self) -> Result<[String; 4]> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        // Also if the clock has been set back.
        let fresh = now
            .checked_sub(self.fallback_since)
            .is_some_and(|age| age < FALLBACK_LIFETIME);
        if self.fallback.is_empty() || !fresh {
            // The one before still works, for messages that are on their way.
            self.account.generate_fallback_key();
            let key = self.account.fallback_key().into_values().next();
            self.fallback = key.context("no key was created")?.to_base64();
            self.fallback_since = now;
            self.account.mark_keys_as_published();
            self.save()?;
        }
        let (fallback, signature) = self.sign(self.fallback.clone());
        let signing = self.account.ed25519_key().to_base64();
        Ok([self.name(), signing, fallback, signature])
    }

    /// New keys that the server gives out once each.
    pub fn one_time_keys(&mut self, count: usize) -> Result<Vec<SignedKey>> {
        self.account.generate_one_time_keys(count);
        let keys: Vec<String> = self
            .account
            .one_time_keys()
            .into_values()
            .map(|key| key.to_base64())
            .collect();
        self.account.mark_keys_as_published();
        self.save()?;
        Ok(keys.into_iter().map(|key| self.sign(key)).collect())
    }

    fn sign(&self, key: String) -> SignedKey {
        let text = signed_text(&self.owner, &self.name(), &key);
        let signature = self.account.sign(text).to_base64();
        (key, signature)
    }

    fn save(&self) -> Result<()> {
        let stored = Stored {
            version: VERSION,
            account: self.account.pickle(),
            fallback: self.fallback.clone(),
            fallback_since: self.fallback_since,
        };
        let content = serde_json::to_vec(&stored)?;
        // Replaced as a whole, so that a crash leaves the old or the new one.
        let new = self.path.with_extension("new");
        let write = || {
            let mut file = private_file().truncate(true).open(&new)?;
            file.write_all(&content)?;
            file.sync_all()?;
            std::fs::rename(&new, &self.path)
        };
        write().with_context(|| format!("cannot write {}", self.path.display()))
    }
}

/// What a device signs to say that a key is its own. With the account, so that
/// the server cannot pass off one person's device as that of another.
fn signed_text(owner: &str, device: &str, key: &str) -> String {
    format!("relayirc key 1\n{owner}\n{device}\n{key}")
}

/// Readable only by the user, from the moment it is created.
fn private_file() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.create(true).write(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

fn create_private_directory(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

/// Where keys are kept unless the user says otherwise.
pub fn default_directory() -> Option<PathBuf> {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute());
    let data = data.or_else(|| Some(std::env::home_dir()?.join(".local/share")))?;
    Some(data.join("relayirc"))
}

/// Writes anything unusual as `%` and its code, so that no two names are the
/// same and none leads elsewhere.
fn file_name(text: &str) -> String {
    let mut name = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.') {
            name.push(char::from(byte));
        } else {
            name.push_str(&format!("%{byte:02x}"));
        }
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;
    use vodozemac::olm::{OlmMessage, SessionConfig};
    use vodozemac::{Curve25519PublicKey, Ed25519PublicKey, Ed25519Signature};

    fn open(directory: &Path) -> Result<Device> {
        Device::open(directory, "irc.test:6697", "Al|ce")
    }

    #[test]
    fn keys_outlive_the_program() {
        let directory = tempfile::tempdir().unwrap();
        let place = directory.path().join("deep/relayirc");
        let mut device = open(&place).unwrap();
        let published = device.publish().unwrap();
        let keys = device.one_time_keys(3).unwrap();
        assert_eq!(keys.len(), 3);
        assert!(open(&place).is_err(), "only one program at a time");
        drop(device);

        let mut device = open(&place).unwrap();
        assert_eq!(device.publish().unwrap(), published);
        assert!(device.belongs_to("AL|CE") && !device.belongs_to("bob"));

        // Someone else can write to this device with what it has published.
        let key = |text: &str| Curve25519PublicKey::from_base64(text).unwrap();
        let other = Account::new();
        for start in [&keys[1].0, &published[2]] {
            let mut session = other
                .create_outbound_session(SessionConfig::version_1(), key(&published[0]), key(start))
                .unwrap();
            let OlmMessage::PreKey(message) = session.encrypt("hello").unwrap() else {
                panic!("not the start of a conversation");
            };
            let received = device
                .account
                .create_inbound_session(
                    SessionConfig::version_1(),
                    other.curve25519_key(),
                    &message,
                )
                .unwrap();
            assert_eq!(received.plaintext, b"hello");
        }
    }

    #[test]
    fn signatures_name_the_account_and_the_device() {
        let directory = tempfile::tempdir().unwrap();
        let mut device = open(directory.path()).unwrap();
        let [name, signing, fallback, signature] = device.publish().unwrap();
        let signing = Ed25519PublicKey::from_base64(&signing).unwrap();
        let signature = Ed25519Signature::from_base64(&signature).unwrap();
        let check = |owner: &str, device: &str, key: &str| {
            let text = signed_text(owner, device, key);
            signing.verify(text.as_bytes(), &signature).is_ok()
        };
        assert!(check("al|ce", &name, &fallback));
        assert!(!check("bob", &name, &fallback));
        assert!(!check("al|ce", &fallback, &fallback));
        assert!(!check("al|ce", &name, &name));
    }

    #[test]
    fn the_fallback_key_is_replaced() {
        let directory = tempfile::tempdir().unwrap();
        let mut device = open(directory.path()).unwrap();
        let first = device.publish().unwrap()[2].clone();
        device.fallback_since -= FALLBACK_LIFETIME + 1;
        let second = device.publish().unwrap()[2].clone();
        assert_ne!(first, second);
        device.fallback_since += 1_000_000;
        assert_ne!(device.publish().unwrap()[2], second);
    }

    #[test]
    fn files_are_private_and_never_overwritten_when_damaged() {
        let directory = tempfile::tempdir().unwrap();
        let place = directory.path().join("keys");
        let mut device = open(&place).unwrap();
        device.publish().unwrap();
        let path = device.path.clone();
        drop(device);
        assert!(path.ends_with("al%7cce@irc.test%3a6697.keys"), "{path:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!((mode(&place), mode(&path)), (0o700, 0o600));
        }
        std::fs::write(&path, "{").unwrap();
        assert!(open(&place).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{");
        assert_eq!(file_name("../a b"), "..%2fa%20b");
    }
}
