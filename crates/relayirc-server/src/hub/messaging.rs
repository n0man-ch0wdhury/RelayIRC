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
        if loud && let Some(client) = self.clients.get_mut(&id) {
            client.last_spoke = Instant::now();
        }

        let mut seen = HashSet::new();
        for target in targets.split(',').filter(|t| !t.is_empty()) {
            if !seen.insert(irc_lower(target)) {
                continue;
            }
            if seen.len() > MAX_TARGETS {
                return fail(self, ERR_TOOMANYTARGETS, &[target], "Too many targets");
            }
            let (name, mut recipients) = if target.starts_with('#') {
                let Some(channel) = self.channels.get(&irc_lower(target)) else {
                    fail(self, ERR_NOSUCHCHANNEL, &[target], "No such channel");
                    continue;
                };
                if !channel.can_speak(id, &self.hostmask(id)) {
                    fail(
                        self,
                        ERR_CANNOTSENDTOCHAN,
                        &[target],
                        "Cannot send to channel",
                    );
                    continue;
                }
                let mut members: Vec<ClientId> = channel.members.keys().copied().collect();
                members.retain(|&member| member != id);
                (channel.name.clone(), members)
            } else {
                let Some(user) = self.find_user(target) else {
                    fail(self, ERR_NOSUCHNICK, &[target], "No such nick/channel");
                    continue;
                };
                let (nick, away) = {
                    let user = &self.clients[&user];
                    (user.nick().to_owned(), user.away.clone())
                };
                if let Some(reason) = away.filter(|_| loud) {
                    self.error(id, RPL_AWAY, &[&nick], &reason);
                }
                (nick, vec![user])
            };
            if self.clients.get(&id).is_some_and(|c| c.caps.echo_message) {
                recipients.push(id);
            }
            if command == "TAGMSG" {
                recipients.retain(|r| self.clients.get(r).is_some_and(|c| c.caps.message_tags));
            }

            self.metrics.messages.add(1);
            let id_of_message = self.next_message_id();
            let mut outgoing = Message::new(command).from(self.prefix(id)).param(name);
            if let Some(text) = text.filter(|_| command != "TAGMSG") {
                outgoing = outgoing.trailing(text);
                if target.starts_with('#') {
                    self.record(id, id_of_message, command, &irc_lower(target), text);
                }
            }
            if let Some(relay) = Relay::new(&outgoing, &client_tags, Some(id_of_message)) {
                let account = self.clients.get(&id).and_then(|c| c.account.as_deref());
                let mut relay = relay.with_account(account);
                self.relay(recipients, &mut relay);
            }
        }
    }
}
