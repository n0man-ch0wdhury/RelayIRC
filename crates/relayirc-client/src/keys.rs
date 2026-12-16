//! The keys of this device, kept in a file, and the encryption of private
//! messages with them.
//!
//! Secrets are always saved before anyone learns of their public halves.
//! Otherwise a crash could leave others with keys that open nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD as BASE64;
use relayirc_proto::irc_lower;
use serde::{Deserialize, Serialize};
use vodozemac::olm::{Account, AccountPickle, OlmMessage, Session, SessionConfig, SessionPickle};
use vodozemac::{Curve25519PublicKey, Ed25519PublicKey, Ed25519Signature};

/// A key and the device's signature of it.
pub type SignedKey = (String, String);

/// The fallback key is used more than once, so it is replaced now and then.
const FALLBACK_LIFETIME: u64 = 7 * 24 * 3600;
const VERSION: u32 = 1;
/// Kept for each device. There can be several when two start to write to each
/// other at the same time.
const MAX_SESSIONS: usize = 5;
/// Encrypted messages are filled up to a multiple of this many bytes, to say
/// less about their length.
const FILL: usize = 64;
/// With room for text of the longest messages there are.
const MAX_CONTENT: usize = 8000;

#[derive(Serialize, Deserialize)]
struct Stored {
    version: u32,
    account: AccountPickle,
    fallback: String,
    /// Unix seconds.
    fallback_since: u64,
    #[serde(default)]
    people: BTreeMap<String, BTreeMap<String, StoredPeer>>,
    #[serde(default)]
    encrypted: BTreeSet<String>,
}

#[derive(Serialize, Deserialize)]
struct StoredPeer {
    signing: Option<String>,
    sessions: Vec<SessionPickle>,
}

/// Another device that we know.
#[derive(Default)]
struct Peer {
    /// The key to check its signatures with, once it has proved to be its own.
    signing: Option<String>,
    /// The one to use comes first.
    sessions: Vec<Session>,
    /// It sent something that cannot be read, so the sessions may be out of step.
    renew: bool,
}

/// What an encrypted message says. It repeats who it is from and for, because
/// the server could claim something else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Content {
    /// Case-folded accounts.
    pub from: String,
    pub to: String,
    /// The device that this copy is for.
    #[serde(default)]
    pub device: String,
    /// As in a message that is not encrypted.
    pub text: String,
    /// The ID of the message that this one answers, if any.
    #[serde(default)]
    pub reply: String,
}

/// A message that has been decrypted.
pub struct Received {
    pub content: Content,
    /// We have not heard from this device before.
    pub new_device: bool,
    /// The keys could not be saved.
    pub problem: Option<anyhow::Error>,
}

pub struct Device {
    /// Case-folded name of the account that this device belongs to.
    owner: String,
    account: Account,
    fallback: String,
    fallback_since: u64,
    /// Devices that we know, by case-folded account and by name.
    people: BTreeMap<String, BTreeMap<String, Peer>>,
    /// Accounts to which nothing is sent unencrypted, case-folded.
    encrypted: BTreeSet<String>,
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
        let path = path_of(directory, server, owner);
        let owner = irc_lower(owner);
        let lock_path = path.with_extension("lock");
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
        let mut device = Self {
            owner,
            account: Account::new(),
            fallback: String::new(),
            fallback_since: 0,
            people: BTreeMap::new(),
            encrypted: BTreeSet::new(),
            path,
            _lock: lock,
        };
        // The file is left alone if it cannot be read: it may be all there is to
        // read messages with.
        if let Some(stored) = read(&device.path)? {
            device.account = Account::from_pickle(stored.account);
            device.fallback = stored.fallback;
            device.fallback_since = stored.fallback_since;
            device.encrypted = stored.encrypted;
            for (owner, peers) in stored.people {
                let peers = peers.into_iter().map(|(name, peer)| {
                    let sessions = peer.sessions.into_iter().map(Session::from_pickle);
                    let peer = Peer {
                        signing: peer.signing,
                        sessions: sessions.collect(),
                        renew: false,
                    };
                    (name, peer)
                });
                device.people.insert(owner, peers.collect());
            }
        }
        Ok(device)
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

    /// Whether messages to this account are only sent encrypted.
    pub fn is_encrypted(&self, account: &str) -> bool {
        self.encrypted.contains(&irc_lower(account))
    }

    pub fn set_encrypted(&mut self, account: &str, wanted: bool) -> Result<()> {
        let changed = if wanted {
            self.encrypted.insert(irc_lower(account))
        } else {
            self.encrypted.remove(&irc_lower(account))
        };
        if changed { self.save() } else { Ok(()) }
    }

    /// Whether we have heard of any device of this account before.
    pub fn knows(&self, account: &str) -> bool {
        self.people.contains_key(&irc_lower(account))
    }

    /// Whether a key is needed to write to this device.
    pub fn needs_key(&self, account: &str, device: &str) -> bool {
        let peer = self.people.get(&irc_lower(account));
        peer.and_then(|peers| peers.get(device))
            .is_none_or(|peer| peer.sessions.is_empty() || peer.renew)
    }

    /// Remembers another device. With a key from it, prepares to write to it.
    /// Returns whether it is new.
    pub fn meet(
        &mut self,
        account: &str,
        device: &str,
        signing: &str,
        start: Option<(&str, &str)>,
    ) -> Result<bool> {
        let account = irc_lower(account);
        let identity = Curve25519PublicKey::from_base64(device)?;
        let known = self.people.get(&account).and_then(|p| p.get(device));
        let new = known.is_none();
        let mut session = None;
        if let Some((key, signature)) = start {
            let other = known.and_then(|peer| peer.signing.as_ref());
            ensure!(
                other.is_none_or(|other| other == signing),
                "the server gave other keys for a device than before"
            );
            let text = signed_text(&account, device, key);
            Ed25519PublicKey::from_base64(signing)?
                .verify(text.as_bytes(), &Ed25519Signature::from_base64(signature)?)
                .map_err(|_| anyhow!("the server gave keys that the device has not signed"))?;
            if self.needs_key(&account, device) {
                let key = Curve25519PublicKey::from_base64(key)?;
                let config = SessionConfig::version_1();
                session = Some(
                    self.account
                        .create_outbound_session(config, identity, key)?,
                );
            }
        }
        let peers = self.people.entry(account).or_default();
        let peer = peers.entry(device.to_owned()).or_default();
        if start.is_some() {
            peer.signing = Some(signing.into());
        }
        if let Some(session) = session {
            peer.add(session);
            peer.renew = false;
        }
        self.save()?;
        Ok(new)
    }

    /// Encrypts a copy for each of these devices, given with their accounts.
    pub fn encrypt(
        &mut self,
        content: &Content,
        devices: &[(String, String)],
    ) -> Result<Vec<(String, String)>> {
        let mut copies = Vec::new();
        for (account, device) in devices {
            let content = Content {
                device: device.clone(),
                ..content.clone()
            };
            let mut text = serde_json::to_string(&content)?;
            ensure!(text.len() <= MAX_CONTENT, "it is too long");
            // Spaces at the end mean nothing here.
            let filled = text.len().next_multiple_of(FILL);
            text.extend(std::iter::repeat_n(' ', filled - text.len()));
            let peers = self.people.get_mut(&irc_lower(account));
            let session = peers
                .and_then(|peers| peers.get_mut(device)?.sessions.first_mut())
                .context("there is no key for one of the devices")?;
            let (kind, bytes) = session.encrypt(text)?.to_parts();
            copies.push((device.clone(), format!("{kind}{}", BASE64.encode(bytes))));
        }
        // Before they are sent: a key must never be used for two messages.
        self.save()?;
        Ok(copies)
    }

    /// Decrypts a copy for this device. `from` and `to` are what the server says.
    pub fn decrypt(&mut self, from: &str, to: &str, device: &str, copy: &str) -> Result<Received> {
        let (from, to) = (irc_lower(from), irc_lower(to));
        let new_device = !self
            .people
            .get(&from)
            .is_some_and(|peers| peers.contains_key(device));
        let content = match self.open_copy(&from, &to, device, copy) {
            Ok(content) => content,
            Err(error) => {
                let peers = self.people.get_mut(&from);
                if let Some(peer) = peers.and_then(|peers| peers.get_mut(device)) {
                    peer.renew = true;
                }
                return Err(error);
            }
        };
        let problem = self.save().err();
        Ok(Received {
            content,
            new_device,
            problem,
        })
    }

    /// Keeps nothing of a message that is not what the server says.
    fn open_copy(&mut self, from: &str, to: &str, device: &str, copy: &str) -> Result<Content> {
        let name = self.name();
        let read = |text: &[u8]| {
            let content: Content = serde_json::from_slice(text).context("it makes no sense")?;
            ensure!(
                content.from == from && content.to == to && content.device == name,
                "the server passed it off as something else"
            );
            Ok(content)
        };
        let kind = copy.get(..1).context("it is empty")?.parse()?;
        let message = OlmMessage::from_parts(kind, &BASE64.decode(&copy[1..])?)?;
        let peers = self.people.get_mut(from);
        if let Some(peer) = peers.and_then(|peers| peers.get_mut(device)) {
            let opened = peer.sessions.iter_mut().enumerate().find_map(|(index, s)| {
                // Others would fail, and that is how a repeated message would pass
                // for a new one.
                if let OlmMessage::PreKey(start) = &message
                    && start.session_id() != s.session_id()
                {
                    return None;
                }
                Some((index, s.decrypt(&message).ok()?))
            });
            if let Some((index, text)) = opened {
                // Both sides then use the same one.
                let session = peer.sessions.remove(index);
                peer.sessions.insert(0, session);
                return read(&text);
            }
            if let OlmMessage::PreKey(start) = &message {
                let mut sessions = peer.sessions.iter();
                let repeated = sessions.any(|s| s.session_id() == start.session_id());
                ensure!(!repeated, "it has been received before, or is damaged");
            }
        }
        let OlmMessage::PreKey(start) = &message else {
            bail!("this device does not have the key. Ask for it to be sent again");
        };
        let identity = Curve25519PublicKey::from_base64(device)?;
        let config = SessionConfig::version_1();
        let before = self.account.pickle();
        let received = self
            .account
            .create_inbound_session(config, identity, start)?;
        let content = read(&received.plaintext).inspect_err(|_| {
            // Whoever it is from may still need the key that this has used up.
            self.account = Account::from_pickle(before);
        })?;
        let peers = self.people.entry(from.to_owned()).or_default();
        let peer = peers.entry(device.to_owned()).or_default();
        peer.add(received.session);
        Ok(content)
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
            people: self
                .people
                .iter()
                .map(|(owner, peers)| {
                    let peers = peers.iter().map(|(name, peer)| {
                        let peer = StoredPeer {
                            signing: peer.signing.clone(),
                            sessions: peer.sessions.iter().map(Session::pickle).collect(),
                        };
                        (name.clone(), peer)
                    });
                    (owner.clone(), peers.collect())
                })
                .collect(),
            encrypted: self.encrypted.clone(),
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

impl Peer {
    fn add(&mut self, session: Session) {
        self.sessions.insert(0, session);
        self.sessions.truncate(MAX_SESSIONS);
    }
}

fn path_of(directory: &Path, server: &str, owner: &str) -> PathBuf {
    let (owner, server) = (irc_lower(owner), server.to_lowercase());
    directory.join(format!("{}@{}.keys", file_name(&owner), file_name(&server)))
}

fn read(path: &Path) -> Result<Option<Stored>> {
    let content = match std::fs::read(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("cannot read {}", path.display()));
        }
    };
    let stored: Stored = serde_json::from_slice(&content)
        .with_context(|| format!("{} is damaged", path.display()))?;
    ensure!(
        stored.version == VERSION,
        "{} is from a newer version",
        path.display()
    );
    Ok(Some(stored))
}

/// Whether messages to this account are only sent encrypted, for when the keys
/// cannot be used. If that is not known, they are.
pub fn was_encrypted(directory: &Path, server: &str, owner: &str, account: &str) -> bool {
    match read(&path_of(directory, server, owner)) {
        Ok(stored) => stored.is_some_and(|s| s.encrypted.contains(&irc_lower(account))),
        Err(_) => true,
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

    fn people(directory: &Path) -> (Device, Device) {
        let open = |name: &str| Device::open(directory, "irc.test:1", name).unwrap();
        (open("alice"), open("bob"))
    }

    /// As the server would, gives a device's keys to another.
    fn introduce(to: &mut Device, whom: &mut Device) -> bool {
        let [name, signing, ..] = whom.publish().unwrap();
        let (key, signature) = whom.one_time_keys(1).unwrap().remove(0);
        let owner = whom.owner.clone();
        to.meet(&owner, &name, &signing, Some((&key, &signature)))
            .unwrap()
    }

    fn say(from: &mut Device, to: &Device, text: &str) -> String {
        let content = Content {
            from: from.owner.clone(),
            to: to.owner.clone(),
            device: String::new(),
            text: text.into(),
            reply: String::new(),
        };
        let devices = [(to.owner.clone(), to.name())];
        from.encrypt(&content, &devices).unwrap().remove(0).1
    }

    fn hear(to: &mut Device, from: &Device, copy: &str) -> Result<String> {
        let owner = to.owner.clone();
        let received = to.decrypt(&from.owner, &owner, &from.name(), copy)?;
        Ok(received.content.text)
    }

    #[test]
    fn a_conversation() {
        let directory = tempfile::tempdir().unwrap();
        let (mut alice, mut bob) = people(directory.path());
        assert!(alice.needs_key("Bob", &bob.name()));
        assert!(introduce(&mut alice, &mut bob));
        assert!(!alice.needs_key("Bob", &bob.name()));
        let first = say(&mut alice, &bob, "first");
        let second = say(&mut alice, &bob, "second");
        let third = say(&mut alice, &bob, "third");
        assert!(!third.contains("third") && first.len() == third.len());
        assert_eq!(hear(&mut bob, &alice, &second).unwrap(), "second");
        assert_eq!(hear(&mut bob, &alice, &first).unwrap(), "first");
        assert!(hear(&mut bob, &alice, &first).is_err(), "only once");
        assert!(!bob.needs_key("alice", &alice.name()) || bob.people["alice"][&alice.name()].renew);

        // Goes on after both have been restarted.
        drop((alice, bob));
        let (mut alice, mut bob) = people(directory.path());
        assert_eq!(hear(&mut bob, &alice, &third).unwrap(), "third");
        let answer = say(&mut bob, &alice, "answer");
        assert_eq!(hear(&mut alice, &bob, &answer).unwrap(), "answer");
        for n in 0..20 {
            let text = n.to_string();
            let copy = say(&mut alice, &bob, &text);
            assert_eq!(hear(&mut bob, &alice, &copy).unwrap(), text);
        }
        assert!(hear(&mut bob, &alice, &first).is_err(), "nor later");
    }

    #[test]
    fn both_start_at_once() {
        let directory = tempfile::tempdir().unwrap();
        let (mut alice, mut bob) = people(directory.path());
        introduce(&mut alice, &mut bob);
        introduce(&mut bob, &mut alice);
        let (a, b) = (say(&mut alice, &bob, "a"), say(&mut bob, &alice, "b"));
        assert_eq!(hear(&mut bob, &alice, &a).unwrap(), "a");
        assert_eq!(hear(&mut alice, &bob, &b).unwrap(), "b");
        for _ in 0..3 {
            let (a, b) = (say(&mut alice, &bob, "a"), say(&mut bob, &alice, "b"));
            assert_eq!(hear(&mut bob, &alice, &a).unwrap(), "a");
            assert_eq!(hear(&mut alice, &bob, &b).unwrap(), "b");
        }
    }

    #[test]
    fn a_lost_session_is_replaced() {
        let directory = tempfile::tempdir().unwrap();
        let (mut alice, mut bob) = people(directory.path());
        introduce(&mut alice, &mut bob);
        let copy = say(&mut alice, &bob, "a");
        hear(&mut bob, &alice, &copy).unwrap();
        let copy = say(&mut bob, &alice, "b");
        hear(&mut alice, &bob, &copy).unwrap();
        bob.people.get_mut("alice").unwrap().clear();
        let copy = say(&mut alice, &bob, "lost");
        assert!(hear(&mut bob, &alice, &copy).is_err());
        assert!(bob.needs_key("alice", &alice.name()));
        introduce(&mut bob, &mut alice);
        let copy = say(&mut bob, &alice, "again");
        assert_eq!(hear(&mut alice, &bob, &copy).unwrap(), "again");
        let copy = say(&mut alice, &bob, "works");
        assert_eq!(hear(&mut bob, &alice, &copy).unwrap(), "works");
    }

    #[test]
    fn a_dishonest_server_is_noticed() {
        let directory = tempfile::tempdir().unwrap();
        let (mut alice, mut bob) = people(directory.path());
        let mut eve = Device::open(directory.path(), "irc.test:1", "eve").unwrap();
        let [name, signing, ..] = bob.publish().unwrap();
        let [_, eves_signing, eves_key, eves_signature] = eve.publish().unwrap();
        let (key, signature) = bob.one_time_keys(1).unwrap().remove(0);
        // Keys of one device as those of another, and of one person as another's.
        for (account, signing, start) in [
            ("bob", &signing, (&*eves_key, &*eves_signature)),
            ("bob", &eves_signing, (&*eves_key, &*eves_signature)),
            ("bob", &eves_signing, (&*key, &*signature)),
            ("carol", &signing, (&*key, &*signature)),
        ] {
            assert!(alice.meet(account, &name, signing, Some(start)).is_err());
        }
        assert!(!alice.knows("bob") && !alice.knows("carol"));
        introduce(&mut alice, &mut bob);
        let other = alice.meet("bob", &name, &eves_signing, Some((&key, &signature)));
        assert!(other.is_err());

        // A message from someone else, to someone else, or altered.
        let device = alice.name();
        let copy = say(&mut alice, &bob, "hello");
        assert!(bob.decrypt("alice", "bob", &eve.name(), &copy).is_err());
        assert!(eve.decrypt("alice", "eve", &device, &copy).is_err());
        let mut altered = copy.clone().into_bytes();
        let last = altered.len() - 5;
        altered[last] = if altered[last] == b'A' { b'B' } else { b'A' };
        let altered = String::from_utf8(altered).unwrap();
        assert!(bob.decrypt("alice", "bob", &device, &altered).is_err());
        for (from, to) in [("eve", "bob"), ("alice", "carol")] {
            let copy = say(&mut alice, &bob, "hello");
            assert!(bob.decrypt(from, to, &device, &copy).is_err());
        }
        for odd in ["", "0", "1", "é", "0AAAA", "9AAAA", "1AAAA"] {
            assert!(bob.decrypt("alice", "bob", &device, odd).is_err());
        }
        assert_eq!(hear(&mut bob, &alice, &copy).unwrap(), "hello");
    }

    #[test]
    fn what_is_encrypted_stays_so() {
        let directory = tempfile::tempdir().unwrap();
        let place = directory.path();
        let was = |account: &str| was_encrypted(place, "irc.test:1", "alice", account);
        assert!(!was("bob"));
        let (mut alice, _bob) = people(place);
        alice.publish().unwrap();
        alice.set_encrypted("Bob", true).unwrap();
        assert!(alice.is_encrypted("BOB") && was("bob") && !was("carol"));
        let path = alice.path.clone();
        drop(alice);
        let (mut alice, _) = {
            drop(_bob);
            people(place)
        };
        assert!(alice.is_encrypted("bob"));
        alice.set_encrypted("bob", false).unwrap();
        assert!(!was("bob"));
        std::fs::write(path, "damaged").unwrap();
        assert!(was("bob"), "if in doubt");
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
