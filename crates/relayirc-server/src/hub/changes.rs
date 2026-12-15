//! Changing messages after they were sent.
//!
//! Whether someone may do that depends on who wrote the message. The history
//! knows, but not every message is in one, so the hub remembers for a while
//! who has sent what to where, though not the text.

use std::collections::BTreeSet;

use relayirc_proto::truncate_utf8;

use super::*;
use crate::history::{EDIT, conversation, micros};
use crate::images::mentioned;

/// Messages remembered, for all channels and conversations.
const MAX_SENT: usize = 50_000;
/// How long they are.
const SENT_LIFETIME: Duration = Duration::from_secs(24 * 3600);
/// In bytes, so that the command fits a line.
const MAX_REASON: usize = 200;

/// Where a message was sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Place {
    /// By key.
    Channel(String),
    Person {
        user: Option<UserId>,
        /// Case-folded.
        account: Option<String>,
    },
}

impl Place {
    /// People may have changed their names or connections since.
    fn is(&self, other: &Self) -> bool {
        let same = |a: &Option<String>, b| a.is_some() && a == b;
        match (self, other) {
            (Self::Channel(a), Self::Channel(b)) => a == b,
            (
                Self::Person { user, account },
                Self::Person {
                    user: other,
                    account: name,
                },
            ) => user.is_some() && user == other || same(account, name),
            _ => false,
        }
    }
}

#[derive(Debug)]
pub(super) struct Sent {
    author: UserId,
    /// Case-folded.
    account: Option<String>,
    place: Place,
    /// If this is a new text for a message, the ID of that message.
    edits: Option<MessageId>,
    /// The IDs of images it refers to.
    images: Vec<String>,
}

/// A code and a text for `FAIL`.
type Refusal = (&'static str, &'static str);

const UNKNOWN: Refusal = ("UNKNOWN_MSGID", "This message does not exist or is too old");

impl Hub {
    pub(super) fn remember_sent(
        &mut self,
        id: ClientId,
        message: MessageId,
        place: Place,
        edits: Option<MessageId>,
        text: &str,
    ) {
        let Some(author) = self.user_id(id) else {
            return;
        };
        let account = self.account_of(id).map(irc_lower);
        let sent = Sent {
            author,
            account,
            place,
            edits,
            images: if self.images.is_some() {
                mentioned(text)
            } else {
                Vec::new()
            },
        };
        self.sent.insert(message, sent);
        if self.sent.len() > MAX_SENT {
            self.sent.pop_first();
        }
    }

    pub(super) fn forget_sent(&mut self) {
        let limit = Utc::now().timestamp_micros() - micros(SENT_LIFETIME);
        while self
            .sent
            .first_key_value()
            .is_some_and(|(&id, _)| id < limit)
        {
            self.sent.pop_first();
        }
    }

    /// Someone that a client talks to, and the name to call them by.
    fn person(&self, id: ClientId, name: &str) -> Option<(Place, String)> {
        let user = self.find_user(name);
        let account = match user {
            Some(user) => self.users.get(&user)?.account.as_deref().map(irc_lower),
            None => Some(self.stored_for(id, name)?),
        };
        // Perhaps online, but under another name.
        let user = user.or_else(|| self.online_as(account.as_deref()?));
        let nick = user.and_then(|user| self.users.get(&user)).map(User::nick);
        let nick = nick.unwrap_or(name).to_owned();
        Some((Place::Person { user, account }, nick))
    }

    /// Where the history keeps the messages of a place.
    fn history_key(&self, id: ClientId, place: &Place) -> Option<String> {
        match place {
            Place::Channel(key) => Some(key.clone()),
            Place::Person { account, .. } => {
                let own = irc_lower(self.account_of(id)?);
                Some(conversation(&own, account.as_deref()?))
            }
        }
    }

    /// The ID of a message named by a client, who may mean a later text of it.
    fn message_id(&self, text: &str) -> Option<MessageId> {
        let id = text.parse().ok()?;
        Some(self.sent.get(&id).and_then(|sent| sent.edits).unwrap_or(id))
    }

    /// The message that a client wants to give a new text.
    pub(super) fn message_to_edit(
        &self,
        id: ClientId,
        place: &Place,
        message: &str,
    ) -> Result<MessageId, Refusal> {
        let message = self.message_id(message).ok_or(UNKNOWN)?;
        match self.is_own(id, place, message) {
            Some(true) => Ok(message),
            Some(false) => Err(("EDIT_FORBIDDEN", "You can only edit your own messages")),
            None => Err(UNKNOWN),
        }
    }

    /// Changes a message in the history. The change is recorded like a message.
    pub(super) fn edit_stored(
        &mut self,
        id: ClientId,
        place: &Place,
        message: MessageId,
        text: &str,
        change: MessageId,
    ) {
        let key = self.history_key(id, place);
        if let (Some(history), Some(key)) = (&mut self.history, key) {
            history.edit(&key, message, text, change);
        }
    }

    /// Whether a message is this client's own, or `None` if there is no such
    /// message in this place. Those that others sent to the client do not count,
    /// as nothing can be done about them.
    fn is_own(&self, id: ClientId, place: &Place, message: MessageId) -> Option<bool> {
        let account = self.account_of(id).map(irc_lower);
        let same = |other: &Option<String>| other.is_some() && *other == account;
        let own = if let Some(sent) = self.sent.get(&message) {
            let own = Some(sent.author) == self.user_id(id) || same(&sent.account);
            sent.place.is(place).then_some(own)?
        } else {
            let key = self.history_key(id, place)?;
            same(&self.history.as_ref()?.message(&key, message)?.account)
        };
        (own || matches!(place, Place::Channel(_))).then_some(own)
    }

    /// `REDACT <target> <msgid> [<reason>]`, following the draft IRCv3
    /// specification.
    pub(super) fn redact(&mut self, id: ClientId, args: &[String]) {
        if !self.clients.get(&id).is_some_and(|c| c.caps.redaction) {
            let text = "Request the draft/message-redaction capability first";
            return self.error(id, ERR_UNKNOWNCOMMAND, &["REDACT"], text);
        }
        let [target, message, reason @ ..] = args else {
            return self.need_more_params(id, "REDACT");
        };
        let reason = reason.first().map_or("", String::as_str);
        if let Err((code, text)) = self.delete_message(id, target, message, reason) {
            let context = [target.as_str(), message];
            let known = if code == "INVALID_TARGET" { 1 } else { 2 };
            self.fail(id, "REDACT", code, &context[..known], text);
        }
    }

    fn delete_message(
        &mut self,
        id: ClientId,
        target: &str,
        message: &str,
        reason: &str,
    ) -> Result<(), Refusal> {
        let nowhere = ("INVALID_TARGET", "You cannot delete messages there");
        let user = self.user_id(id).ok_or(nowhere)?;
        let mut in_charge = false;
        let (place, name, audience) = if target.starts_with('#') {
            let key = irc_lower(target);
            let channel = self.channels.get(&key).ok_or(nowhere)?;
            let steps_in = self.is_server_operator(id);
            if !channel.members.contains_key(&user) && !steps_in {
                return Err(nowhere);
            }
            in_charge = channel.is_op(user) || self.has_standing(id, &key) || steps_in;
            let name = channel.name.clone();
            let audience = self.audience(&key);
            (Place::Channel(key), name, audience)
        } else {
            let (place, name) = self.person(id, target).ok_or(nowhere)?;
            let Place::Person { user: other, .. } = &place else {
                return Err(nowhere);
            };
            let audience = self.devices(other.iter().chain([&user]));
            (place, name, audience)
        };
        let message = self.message_id(message).ok_or(UNKNOWN)?;
        let own = self.is_own(id, &place, message).ok_or(UNKNOWN)?;
        if !own && !in_charge {
            let text = "You can only delete your own messages";
            return Err(("REDACT_FORBIDDEN", text));
        }
        if !own {
            info!(by = self.hostmask(id), target = name, "deleted a message");
        }

        // Those who cannot tell have seen each text as a message of its own.
        let edits = self.sent.range(message..);
        let edits = edits.filter(|(_, sent)| sent.edits == Some(message));
        let edits: Vec<MessageId> = edits.map(|(&id, _)| id).collect();
        let key = self.history_key(id, &place);
        self.delete_images(key.as_deref(), message);
        for id in edits.iter().chain([&message]) {
            if let Some(sent) = self.sent.remove(id) {
                self.remove_images(sent.account, sent.images);
            }
        }
        if let (Some(history), Some(key)) = (&mut self.history, &key) {
            history.delete(key, message);
        }
        let reason = truncate_utf8(reason, MAX_REASON);
        let now = self.next_message_id();
        // For those who have the message but are away.
        let note = format!("{message} {reason}");
        match &place {
            Place::Channel(key) => self.record(id, now, "REDACT", Vec::new(), key, &note),
            Place::Person { account, .. } => {
                if let Some(account) = account {
                    self.record_private(id, account, now, "REDACT", Vec::new(), &note);
                }
            }
        }
        // Once each, also if they talk to themselves.
        let mut audience: BTreeSet<ClientId> = audience.into_iter().collect();
        audience.insert(id);
        audience.retain(|id| self.clients.get(id).is_some_and(|c| c.caps.redaction));
        for deleted in [message].into_iter().chain(edits) {
            let mut notice = Message::new("REDACT")
                .from(self.prefix(id))
                .param(&name)
                .param(deleted.to_string());
            if !reason.is_empty() {
                notice = notice.trailing(reason);
            }
            if let Some(relay) = Relay::new(&notice, &[], Some(now)) {
                let mut relay = relay.with_account(self.account_of(id));
                self.relay(audience.iter().copied(), &mut relay);
            }
            audience.retain(|id| {
                let client = self.clients.get(id);
                client.is_some_and(|client| !client.caps.extras().edits)
            });
        }
        Ok(())
    }

    /// Deletes the images in a message that the history has.
    fn delete_images(&self, key: Option<&str>, message: MessageId) {
        if let (Some(history), Some(key)) = (&self.history, key)
            && let Some(entry) = history.message(key, message)
        {
            self.remove_images(entry.account.clone(), mentioned(&entry.text));
        }
    }

    /// Deletes images along with a message by their owner. Others may have
    /// referred to them as well, but that does not give them a say.
    fn remove_images(&self, account: Option<String>, ids: Vec<String>) {
        if let (Some(images), Some(account)) = (&self.images, account)
            && !ids.is_empty()
        {
            images.remove(irc_lower(&account), ids);
        }
    }

    /// `UPLOAD` asks for permission to upload an image to the web server.
    pub(super) fn permit_upload(&mut self, id: ClientId) {
        let Some(images) = self.images.clone() else {
            return;
        };
        let Some(account) = self.account_of(id).map(irc_lower) else {
            let text = "Log in to an account to share images";
            return self.fail(id, "UPLOAD", "ACCOUNT_REQUIRED", &[], text);
        };
        let Some(permit) = images.permit(&account) else {
            let text = "Wait until your other images are uploaded";
            return self.fail(id, "UPLOAD", "TRY_AGAIN", &[], text);
        };
        let mut reply = self.reply(id);
        let server = Prefix::server(&self.config.server_name);
        reply.message(&Message::new("UPLOAD").from(server).param(permit));
        self.send(id, reply);
    }

    /// The tag that names the message a new text is for.
    pub(super) fn edit_tag(message: MessageId) -> Tag {
        Tag::new(EDIT, message.to_string())
    }

    /// Reports a problem in the form of IRCv3 standard replies. The context may
    /// be anything that the client has sent.
    pub(super) fn fail(
        &mut self,
        id: ClientId,
        command: &str,
        code: &str,
        context: &[&str],
        text: &str,
    ) {
        let mut fail = Message::new("FAIL")
            .from(Prefix::server(&self.config.server_name))
            .param(command)
            .param(code);
        for part in context {
            let valid = !part.is_empty() && !part.starts_with(':') && !part.contains(' ');
            fail = fail.param(if valid { *part } else { "*" });
        }
        let mut reply = self.reply(id);
        reply.message(&fail.trailing(text));
        self.send(id, reply);
    }
}
