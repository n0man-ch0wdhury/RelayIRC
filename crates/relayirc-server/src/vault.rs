//! Encryption of stored messages, with a key kept outside the database.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use aws_lc_rs::aead::{AES_256_GCM, Aad, NONCE_LEN, Nonce, RandomizedNonceKey};
use aws_lc_rs::rand;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;

const KEY_LEN: usize = 32;

/// Seals and opens byte strings with AES-256-GCM.
pub struct Vault(RandomizedNonceKey);

impl Vault {
    /// Reads the key file. `None` if there is none.
    pub fn open(path: &Path) -> Result<Option<Self>> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("cannot read key {}", path.display()));
            }
        };
        match BASE64.decode(text.trim()) {
            Ok(key) if key.len() == KEY_LEN => Self::new(&key).map(Some),
            _ => bail!("{} is not a history key", path.display()),
        }
    }

    /// Writes a new key file, readable only by its owner.
    pub fn create(path: &Path) -> Result<Self> {
        let mut key = [0; KEY_LEN];
        rand::fill(&mut key).map_err(|_| anyhow!("no random numbers available"))?;
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options
            .open(path)
            .and_then(|mut file| {
                writeln!(file, "{}", BASE64.encode(key))?;
                file.sync_all()
            })
            .with_context(|| format!("cannot create key {}", path.display()))?;
        Self::new(&key)
    }

    fn new(key: &[u8]) -> Result<Self> {
        RandomizedNonceKey::new(&AES_256_GCM, key)
            .map(Self)
            .map_err(|_| anyhow!("unusable key"))
    }

    /// Encrypts `text`. Opening it requires the same `context`, so that sealed
    /// texts cannot be swapped.
    pub fn seal(&self, context: &str, text: impl AsRef<[u8]>) -> Result<Vec<u8>> {
        let mut sealed = text.as_ref().to_vec();
        let nonce = self
            .0
            .seal_in_place_append_tag(Aad::from(context), &mut sealed)
            .map_err(|_| anyhow!("encryption failed"))?;
        sealed.extend_from_slice(nonce.as_ref());
        Ok(sealed)
    }

    pub fn unseal(&self, context: &str, sealed: Vec<u8>) -> Result<String> {
        Ok(String::from_utf8(self.unseal_bytes(context, sealed)?)?)
    }

    pub fn unseal_bytes(&self, context: &str, mut sealed: Vec<u8>) -> Result<Vec<u8>> {
        let wrong = || anyhow!("wrong key or damaged data");
        let split = sealed.len().checked_sub(NONCE_LEN).ok_or_else(wrong)?;
        let (text, nonce) = sealed.split_at_mut(split);
        let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| wrong())?;
        let length = self
            .0
            .open_in_place(nonce, Aad::from(context), text)
            .map_err(|_| wrong())?
            .len();
        sealed.truncate(length);
        Ok(sealed)
    }
}

#[cfg(test)]
pub fn test_vault() -> Vault {
    Vault::new(&[7; KEY_LEN]).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealed_text_needs_the_same_key_and_context() {
        let vault = test_vault();
        let sealed = vault.seal("1 #c", "héllo").unwrap();
        assert_ne!(sealed, vault.seal("1 #c", "héllo").unwrap());
        assert_eq!(vault.unseal("1 #c", sealed.clone()).unwrap(), "héllo");
        assert!(vault.unseal("2 #c", sealed.clone()).is_err());
        let other = Vault::new(&[8; KEY_LEN]).unwrap();
        assert!(other.unseal("1 #c", sealed.clone()).is_err());
        let mut damaged = sealed;
        damaged[0] ^= 1;
        assert!(vault.unseal("1 #c", damaged).is_err());
        assert!(vault.unseal("1 #c", vec![0; 3]).is_err());
    }

    #[test]
    fn key_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        assert!(Vault::open(&path).unwrap().is_none());
        let sealed = Vault::create(&path).unwrap().seal("", "x").unwrap();
        let vault = Vault::open(&path).unwrap().unwrap();
        assert_eq!(vault.unseal("", sealed).unwrap(), "x");
        assert!(Vault::create(&path).is_err(), "never overwritten");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        fs::write(&path, "c2hvcnQ=\n").unwrap();
        assert!(Vault::open(&path).is_err());
    }
}
