//! `ENCRYPTED`: private messages that the server cannot read. It gets a copy for
//! each device, and passes on to each only its own.

use std::collections::{BTreeMap, BTreeSet};

use super::changes::Place;
use super::*;

/// Of one copy, in base64.
const MAX_COPY: usize = 12_000;
/// Both people's devices.
const MAX_COPIES: usize = 2 * MAX_DEVICES;
/// Of a copy, in one line to a client. Commands are in ASCII, so bytes are
/// characters.
const PART: usize = 350;
const MAX_REFERENCE: usize = 30;
/// For clients that cannot read it.
const NOTICE: &str = "(Encrypted message. Open it in RelayIRC's terminal client)";

/// What a client has sent of a message so far.
#[derive(Default)]
pub(super) struct Copies {
    /// By device.
    copies: BTreeMap<String, String>,
    too_long: bool,
}

impl Copies {
    fn add(&mut self, device: &str, part: &str) {
        if self.copies.len() >= MAX_COPIES && !self.copies.contains_key(device) {
            self.too_long = true;
        }
        if self.too_long {
            return;
        }
        let copy = self.copies.entry(device.to_owned()).or_default();
        copy.push_str(part);
        self.too_long = copy.len() > MAX_COPY;
    }
}

impl Hub {
    pub(super) fn encrypted(&mut self, id: ClientId, args: &[String]) {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let known = |b: u8| b.is_ascii_alphanumeric() || b == b'+' || b == b'/';
        match *args.as_slice() {
            ["PART", device, part] if device.len() == 43 && part.bytes().all(known) => {
                // Before that, there is no limit on who takes up memory.
                if self.account_of(id).is_some()
                    && let Some(client) = self.clients.get_mut(&id)
                {
                    client.copies.add(device, part);
                }
            }
            ["SEND", reference, to]
                if !reference.is_empty()
                    && reference.len() <= MAX_REFERENCE
                    && !reference.starts_with(':')
                    && !reference.contains(' ') =>
            {
                if let Err((code, text)) = self.send_encrypted(id, reference, to) {
                    self.fail(id, "ENCRYPTED", code, &[reference], text);
                }
            }
            _ => {
                let text = "See ENCRYPTED in the protocol";
                self.fail(id, "ENCRYPTED", "INVALID_PARAMS", &["*"], text);
            }
        }
    }

    fn send_encrypted(
        &mut self,
        id: ClientId,
        reference: &str,
        to: &str,
    ) -> Result<(), (&'static str, &'static str)> {
        let Some(client) = self.clients.get_mut(&id) else {
            return Ok(());
        };
        let Copies { copies, too_long } = std::mem::take(&mut client.copies);
        let own_device = client.device.clone();
        let (Some(sender), Some(from)) = (self.user_id(id), self.account_of(id)) else {
            return Err(("ACCOUNT_REQUIRED", "Log in to send encrypted messages"));
        };
        let from = from.to_owned();
        let Some(own_device) = own_device else {
            return Err(("UNKNOWN_DEVICE", "Publish the keys of this device first"));
        };
        if too_long {
            return Err(("TOO_LONG", "This message is too long"));
        }
        let (own_key, to_key) = (irc_lower(&from), irc_lower(to));
        if own_key == to_key {
            return Err(("INVALID_PARAMS", "Messages to oneself cannot be encrypted"));
        }
        let Some(keys) = &self.keys else {
            return Ok(());
        };
        if keys.devices(&to_key).is_empty() {
            let text = "They have no device that can read encrypted messages";
            return Err(("NO_DEVICES", text));
        }
        // Otherwise someone would miss it without anyone noticing.
        let devices = keys.devices(&to_key).iter().chain(keys.devices(&own_key));
        let devices: BTreeSet<&str> = devices
            .map(|device| device.key.as_str())
            .filter(|device| *device != own_device)
            .collect();
        if !copies.keys().map(String::as_str).eq(devices) {
            let text = "Their devices or yours have changed. Get the keys again";
            return Err(("DEVICES_CHANGED", text));
        }
        let Some(recipient) = self.online_as(&to_key) else {
            let text = "They are offline, and encrypted messages are not stored yet";
            return Err(("OFFLINE", text));
        };
        let Some(user) = self.users.get(&recipient) else {
            return Ok(());
        };
        let (nick, away) = (user.nick().to_owned(), user.away.clone());
        let to = user.account.clone().unwrap_or(to_key.clone());
        if let Some(reason) = away {
            self.error(id, RPL_AWAY, &[&nick], &reason);
        }
        if let Some(user) = self.identity_mut(id) {
            user.last_spoke = Instant::now();
        }
        let message = self.next_message_id();
        self.metrics.messages.add(1);
        let place = Place::Person {
            user: Some(recipient),
            account: Some(to_key),
        };
        self.remember_sent(id, message, place, None, "");

        let prefix = self.prefix(id);
        let ending = Message::new("ENCRYPTED")
            .from(prefix.clone())
            .param("MESSAGE")
            .param(to)
            .param(&from)
            .param(own_device);
        let notice = Message::new("PRIVMSG").from(prefix).param(nick);
        let notice = notice.trailing(NOTICE);
        let relay = |outgoing| Relay::new(outgoing, &[], Some(message));
        let (Some(ending), Some(notice)) = (relay(&ending), relay(&notice)) else {
            return Ok(());
        };
        let mut ending = ending.with_account(Some(&from));
        let mut notice = notice.with_account(Some(&from));
        for device in self.devices([&recipient, &sender]) {
            let Some(client) = self.clients.get(&device).filter(|_| device != id) else {
                continue;
            };
            let caps = client.caps;
            let copy = client.device.as_ref().and_then(|key| copies.get(key));
            let Some(copy) = copy else {
                self.deliver(device, notice.for_caps(caps));
                continue;
            };
            let mut lines = self.reply(device);
            for part in copy.as_bytes().chunks(PART) {
                let part = String::from_utf8_lossy(part);
                let server = Prefix::server(&self.config.server_name);
                let line = Message::new("ENCRYPTED").from(server).param("PART");
                lines.message(&line.param(part));
            }
            lines
                .lines
                .push_str(&String::from_utf8_lossy(&ending.for_caps(caps)));
            self.send(device, lines);
        }
        let mut reply = self.reply(id);
        let server = Prefix::server(&self.config.server_name);
        let sent = Message::new("ENCRYPTED").from(server).param("SENT");
        reply.message(&sent.param(reference).param(message.to_string()));
        self.send(id, reply);
        Ok(())
    }
}
