//! `PRIVMSG`, `NOTICE` and `TAGMSG`.

use super::*;

/// Targets allowed in one command.
pub const MAX_TARGETS: usize = 4;

impl Hub {
    pub(super) fn relay_message(&mut self, id: ClientId, command: &str, message: &Message) {
        // RFC 1459 forbids automatic replies to NOTICE, and TAGMSG is advisory.
        let loud = command == "PRIVMSG";
        let fail = |hub: &mut Self, code, middles: &[&str], text: &str| {
            if loud {
                hub.error(id, code, middles, text);
            }
        };
        let Some(targets) = message.arg(0).filter(|t| !t.is_empty()) else {
            let text = format!("No recipient given ({command})");
            return fail(self, ERR_NORECIPIENT, &[], &text);
        };
        let text = message.arg(1).filter(|t| !t.is_empty());
        if text.is_none() && command != "TAGMSG" {
            return fail(self, ERR_NOTEXTTOSEND, &[], "No text to send");
        }
        let client_tags: Vec<Tag> = message
            .tags
            .iter()
            .filter(|tag| tag.key.starts_with('+'))
            .cloned()
            .collect();
        if loud && let Some(user) = self.identity_mut(id) {
            user.last_spoke = Instant::now();
        }

        let Some(sender) = self.user_id(id) else {
            return;
        };
        let mut seen = HashSet::new();
        for target in targets.split(',').filter(|t| !t.is_empty()) {
            if !seen.insert(irc_lower(target)) {
                continue;
            }
            if seen.len() > MAX_TARGETS {
                return fail(self, ERR_TOOMANYTARGETS, &[target], "Too many targets");
            }
            let stored_for = text
                .filter(|_| command != "TAGMSG" && !target.starts_with('#'))
                .and_then(|_| self.stored_for(id, target));
            let mut offline = false;
            let (name, mut recipients) = if target.starts_with('#') {
                let Some(channel) = self.channels.get(&irc_lower(target)) else {
                    fail(self, ERR_NOSUCHCHANNEL, &[target], "No such channel");
                    continue;
                };
                if !channel.can_speak(sender, &self.hostmask(id)) {
                    if !self.can_see(id, channel) {
                        fail(self, ERR_NOSUCHCHANNEL, &[target], "No such channel");
                        continue;
                    }
                    fail(
                        self,
                        ERR_CANNOTSENDTOCHAN,
                        &[target],
                        "Cannot send to channel",
                    );
                    continue;
                }
                let others = channel.members.keys().filter(|&&user| user != sender);
                (channel.name.clone(), self.devices(others))
            } else if let Some(recipient) = self.find_user(target) {
                let (nick, away) = {
                    let user = &self.users[&recipient];
                    (user.nick().to_owned(), user.away.clone())
                };
                if let Some(reason) = away.filter(|_| loud) {
                    self.error(id, RPL_AWAY, &[&nick], &reason);
                }
                (nick, self.devices([&recipient]))
            } else if let Some(account) = &stored_for {
                // Perhaps online, but under another name.
                let user = self.online_as(account);
                offline = user.is_none();
                let name = user.and_then(|user| self.users.get(&user)).map(User::nick);
                let name = name.unwrap_or(target).to_owned();
                (name, self.devices(user.as_ref()))
            } else {
                fail(self, ERR_NOSUCHNICK, &[target], "No such nick/channel");
                continue;
            };
            // The sender's other devices show it as well, unless they have just
            // been found to be recipients.
            for device in self.devices([&sender]) {
                if device != id && !recipients.contains(&device) {
                    recipients.push(device);
                }
            }
            if self.clients.get(&id).is_some_and(|c| c.caps.echo_message) {
                recipients.push(id);
            }
            if command == "TAGMSG" {
                recipients.retain(|r| self.clients.get(r).is_some_and(|c| c.caps.message_tags));
            }

            let id_of_message = self.next_message_id();
            let stored = text.zip(stored_for).is_some_and(|(text, account)| {
                self.record_private(id, &account, id_of_message, command, text)
            });
            if offline && !stored {
                let text = "They are offline and cannot receive more messages";
                fail(self, ERR_NOSUCHNICK, &[target], text);
                continue;
            }
            if offline && loud {
                let text = "Offline. Your message is stored until they return";
                self.error(id, RPL_AWAY, &[target], text);
            }
            self.metrics.messages.add(1);
            let mut outgoing = Message::new(command).from(self.prefix(id)).param(name);
            if let Some(text) = text.filter(|_| command != "TAGMSG") {
                outgoing = outgoing.trailing(text);
                if target.starts_with('#') {
                    self.record(id, id_of_message, command, &irc_lower(target), text);
                }
            }
            if let Some(relay) = Relay::new(&outgoing, &client_tags, Some(id_of_message)) {
                let mut relay = relay.with_account(self.account_of(id));
                self.relay(recipients, &mut relay);
            }
        }
    }
}
