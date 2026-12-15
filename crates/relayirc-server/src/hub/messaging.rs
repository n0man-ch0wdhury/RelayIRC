//! `PRIVMSG`, `NOTICE` and `TAGMSG`.

use super::changes::Place;
use super::*;
use crate::history::EDIT;

/// Targets allowed in one command.
pub const MAX_TARGETS: usize = 4;

/// Client-only tags that are stored with a message. Others, such as `+typing`,
/// only matter at the time.
const STORED_TAGS: [&str; 4] = ["+reply", "+draft/reply", "+draft/react", "+draft/unreact"];
/// Longer ones are passed on but not stored, in bytes.
const MAX_STORED_TAG: usize = 64;

fn tags_to_store(tags: &[Tag]) -> Vec<Tag> {
    STORED_TAGS
        .iter()
        .filter_map(|key| tags.iter().rfind(|tag| tag.key == *key))
        .filter(|tag| (1..=MAX_STORED_TAG).contains(&tag.value.len()))
        .cloned()
        .collect()
}

/// Whether these tags alone are worth storing: a reaction, and to what.
fn is_reaction(tags: &[Tag]) -> bool {
    let has = |suffix| tags.iter().any(|tag| tag.key.ends_with(suffix));
    has("reply") && has("react")
}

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
        let tag_only = command == "TAGMSG";
        let text = message.arg(1).filter(|t| !t.is_empty() && !tag_only);
        if text.is_none() && !tag_only {
            return fail(self, ERR_NOTEXTTOSEND, &[], "No text to send");
        }
        // Checked, and added again for each target.
        let edited = message.tags.iter().rfind(|tag| tag.key == EDIT);
        let edited = edited.filter(|_| loud).map(|tag| tag.value.as_str());
        let client_tags: Vec<Tag> = message
            .tags
            .iter()
            .filter(|tag| tag.key.starts_with('+') && tag.key != EDIT)
            .cloned()
            .collect();
        let stored_tags = tags_to_store(&client_tags);
        // What to store. Without text, only reactions are worth it, which say what
        // they are about.
        let content = text.or((tag_only && is_reaction(&stored_tags)).then_some(""));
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
            let stored_for = content
                .filter(|_| !target.starts_with('#'))
                .and_then(|_| self.stored_for(id, target));
            let mut offline = false;
            let (name, mut recipients, place) = if target.starts_with('#') {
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
                let place = Place::Channel(irc_lower(target));
                (channel.name.clone(), self.devices(others), place)
            } else if let Some(recipient) = self.find_user(target) {
                let (nick, away, account) = {
                    let user = &self.users[&recipient];
                    let account = user.account.as_deref().map(irc_lower);
                    (user.nick().to_owned(), user.away.clone(), account)
                };
                if let Some(reason) = away.filter(|_| loud) {
                    self.error(id, RPL_AWAY, &[&nick], &reason);
                }
                let user = Some(recipient);
                let place = Place::Person { user, account };
                (nick, self.devices([&recipient]), place)
            } else if let Some(account) = &stored_for {
                // Perhaps online, but under another name.
                let user = self.online_as(account);
                offline = user.is_none();
                let name = user.and_then(|user| self.users.get(&user)).map(User::nick);
                let name = name.unwrap_or(target).to_owned();
                let place = Place::Person {
                    user,
                    account: Some(account.clone()),
                };
                (name, self.devices(user.as_ref()), place)
            } else {
                fail(self, ERR_NOSUCHNICK, &[target], "No such nick/channel");
                continue;
            };
            let edited = match edited.map(|message| self.message_to_edit(id, &place, message)) {
                None => None,
                Some(Ok(message)) => Some(message),
                Some(Err((code, text))) => {
                    let context = [target, edited.unwrap_or_default()];
                    self.fail(id, command, code, &context, text);
                    continue;
                }
            };
            let mark = edited.map(Self::edit_tag);
            let with_mark = |tags: &[Tag]| mark.iter().chain(tags).cloned().collect::<Vec<_>>();
            let (client_tags, stored_tags) = (with_mark(&client_tags), with_mark(&stored_tags));
            // The sender's other devices show it as well, unless they have just
            // been found to be recipients.
            for device in self.devices([&sender]) {
                if device != id && !recipients.contains(&device) {
                    recipients.push(device);
                }
            }
            // Only the echo answers a message to oneself, not its delivery.
            let to_itself = recipients.contains(&id);
            recipients.retain(|&device| device != id);
            let echo = self.clients.get(&id).is_some_and(|c| c.caps.echo_message);
            if echo {
                recipients.push(id);
            }
            if tag_only {
                recipients.retain(|r| self.clients.get(r).is_some_and(|c| c.caps.message_tags));
            }

            let id_of_message = self.next_message_id();
            if let Some((message, text)) = edited.zip(text) {
                self.edit_stored(id, &place, message, text, id_of_message);
            }
            let stored = content.zip(stored_for).is_some_and(|(text, account)| {
                let tags = stored_tags.clone();
                self.record_private(id, &account, id_of_message, command, tags, text)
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
            if !tag_only {
                self.metrics.messages.add(1);
                self.remember_sent(id, id_of_message, place, edited, text.unwrap_or_default());
            }
            let mut outgoing = Message::new(command).from(self.prefix(id)).param(name);
            if let Some(text) = text {
                outgoing = outgoing.trailing(text);
            }
            if let Some(text) = content.filter(|_| target.starts_with('#')) {
                let (key, tags) = (irc_lower(target), stored_tags.clone());
                self.record(id, id_of_message, command, tags, &key, text);
            }
            if let Some(relay) = Relay::new(&outgoing, &client_tags, Some(id_of_message)) {
                let mut relay = relay.with_account(self.account_of(id));
                if to_itself && let Some(caps) = self.clients.get(&id).map(|c| c.caps) {
                    self.deliver_aside(id, relay.for_caps(caps));
                }
                self.relay(recipients, &mut relay);
            }
        }
    }
}
