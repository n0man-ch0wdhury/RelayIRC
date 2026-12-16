//! `KEYS`: publishing the public keys of devices, and asking for those of
//! others.

use super::*;
use crate::keys::{Keys, SignedKey};
use relayirc_proto::is_valid_nick;

/// A device is told to send more one-time keys once it has fewer.
const FEW: usize = 10;

/// Whether this is a key of 32 bytes, in base64 without padding.
fn is_key(text: &str) -> bool {
    is_base64(text, 43)
}

fn is_signature(text: &str) -> bool {
    is_base64(text, 86)
}

fn is_base64(text: &str, length: usize) -> bool {
    let known = |b: u8| b.is_ascii_alphanumeric() || b == b'+' || b == b'/';
    text.len() == length && text.bytes().all(known)
}

impl Hub {
    pub fn use_keys(&mut self, keys: Keys) {
        self.keys = Some(keys);
    }

    pub(super) fn sweep_keys(&mut self, now: i64) {
        if let Some(keys) = &mut self.keys {
            let clients = &self.clients;
            let connected = |key: &str| {
                let mut devices = clients.values().filter_map(|c| c.device.as_deref());
                devices.any(|device| device == key)
            };
            keys.sweep(now, connected);
        }
    }

    pub(super) fn keys_command(&mut self, id: ClientId, args: &[String]) {
        let Some(account) = self.account_of(id).map(irc_lower) else {
            let text = "Log in to an account to use keys";
            return self.fail(id, "KEYS", "ACCOUNT_REQUIRED", &[], text);
        };
        let Some((action, rest)) = args.split_first() else {
            return self.need_more_params(id, "KEYS");
        };
        let action = action.to_ascii_uppercase();
        let rest: Vec<&str> = rest.iter().map(String::as_str).collect();
        match (action.as_str(), rest.as_slice()) {
            ("PUBLISH", &[key, signing, fallback, signature])
                if is_key(key)
                    && is_key(signing)
                    && is_key(fallback)
                    && is_signature(signature) =>
            {
                let fallback = (fallback.to_owned(), signature.to_owned());
                let now = Utc::now().timestamp();
                let Some(keys) = &mut self.keys else { return };
                let count = keys.publish(&account, key, signing, fallback, now);
                if let Some(client) = self.clients.get_mut(&id) {
                    client.device = Some(key.to_owned());
                }
                self.send_key_count(id, "COUNT", key, count);
            }
            ("ADD", pairs)
                if !pairs.is_empty()
                    && pairs.len().is_multiple_of(2)
                    && pairs
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .all(|pair| is_key(pair[0]) && is_signature(pair[1])) =>
            {
                let new: Vec<SignedKey> = pairs
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| (pair[0].to_owned(), pair[1].to_owned()))
                    .collect();
                let device = self.clients.get(&id).and_then(|c| c.device.clone());
                let count = device.as_ref().and_then(|device| {
                    let keys = self.keys.as_mut()?;
                    keys.add(&account, device, new)
                });
                match (device, count) {
                    (Some(device), Some(count)) => self.send_key_count(id, "ADDED", &device, count),
                    _ => {
                        let text = "Publish the keys of this device first";
                        self.fail(id, "KEYS", "UNKNOWN_DEVICE", &["ADD"], text);
                    }
                }
            }
            ("GET", &[of]) => self.give_keys(id, of, true),
            ("LIST", &[of]) => self.give_keys(id, of, false),
            ("REMOVE", &[device]) => {
                let keys = self.keys.as_mut();
                if !keys.is_some_and(|keys| keys.remove(&account, device)) {
                    let text = "You have no such device";
                    return self.fail(id, "KEYS", "UNKNOWN_DEVICE", &["REMOVE"], text);
                }
                let mut reply = self.reply(id);
                let server = Prefix::server(&self.config.server_name);
                let removed = Message::new("KEYS").from(server).param("REMOVED");
                reply.message(&removed.param(device));
                self.send(id, reply);
            }
            _ => {
                let text = "See KEYS in the protocol";
                self.fail(id, "KEYS", "INVALID_PARAMS", &[&action], text);
            }
        }
    }

    /// `COUNT` lets a device decide whether to send more. `ADDED` is not that, as
    /// more may be on their way already.
    fn send_key_count(&mut self, id: ClientId, what: &str, device: &str, count: usize) {
        let mut reply = self.reply(id);
        let server = Prefix::server(&self.config.server_name);
        let message = Message::new("KEYS").from(server).param(what);
        reply.message(&message.param(device).param(count.to_string()));
        self.send(id, reply);
    }

    /// Lists the devices of an account. With `take`, includes a key to start a
    /// conversation with each, except the one that asks.
    fn give_keys(&mut self, id: ClientId, of: &str, take: bool) {
        let mut reply = self.reply(id);
        let server = Prefix::server(&self.config.server_name);
        let own = self.clients.get(&id).and_then(|c| c.device.clone());
        let key = irc_lower(of);
        let Some(keys) = &mut self.keys else { return };
        let devices: Vec<(String, String)> = keys
            .devices(&key)
            .iter()
            .map(|device| (device.key.clone(), device.signing.clone()))
            .collect();
        let mut running_out = Vec::new();
        for (device, signing) in devices {
            if take && own.as_ref() == Some(&device) {
                continue;
            }
            let mut message = Message::new("KEYS")
                .from(server.clone())
                .param("DEVICE")
                .param(of)
                .param(&device)
                .param(signing);
            if take && let Some(((start, signature), left)) = keys.take(&key, &device) {
                message = message.param(start).param(signature);
                // Not each time, as more may be on their way.
                if left + 1 == FEW || left == 0 {
                    running_out.push((device, left));
                }
            }
            reply.message(&message);
        }
        let end = Message::new("KEYS").from(server).param("END");
        // It is only repeated if it can be.
        let name = if is_valid_nick(of) { of } else { "*" };
        reply.message(&end.param(name));
        self.send(id, reply);
        for (device, left) in running_out {
            let clients = self.clients.iter();
            let client = clients
                .filter(|(_, client)| client.device.as_ref() == Some(&device))
                .map(|(id, _)| *id)
                .next();
            if let Some(client) = client {
                self.send_key_count(client, "COUNT", &device, left);
            }
        }
    }
}
