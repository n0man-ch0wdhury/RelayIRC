//! History of private messages: the choice to have one, and what it means for
//! messages to someone who is offline.

use super::*;
use crate::history::{Entry, Settings, conversation, format_retention, micros, parse_retention};

impl Hub {
    /// `HISTORY [<time>|ON|OFF] [SEEN]`, our own command. Without parameters, it
    /// shows what has been chosen.
    pub(super) fn private_history(&mut self, id: ClientId, args: &[String]) {
        let Some(account) = self.account_of(id).map(str::to_owned) else {
            let text = "Log in first";
            return self.account_command_failed(id, "HISTORY", "NOT_LOGGED_IN", "*", text);
        };
        let Some(history) = &mut self.history else {
            let text = "This server keeps no messages";
            let code = "TEMPORARILY_UNAVAILABLE";
            return self.account_command_failed(id, "HISTORY", code, &account, text);
        };
        let key = irc_lower(&account);
        let Some(choice) = args.first() else {
            let now = history.private(&key);
            return self.confirm_private_history(vec![id], &account, now);
        };
        let seen = match args.get(1) {
            None => Some(self.config.history_until_seen),
            Some(word) => word.eq_ignore_ascii_case("seen").then_some(true),
        };
        let chosen = match (choice.to_ascii_lowercase().as_str(), seen) {
            ("off", _) => Ok(None),
            (_, None) => Err("The second word can only be \"seen\"".to_owned()),
            ("on", Some(seen)) => Ok(self.config.history.map(|time| (time, seen))),
            (time, Some(seen)) => parse_retention(time)
                .map(|time| Some((time, seen)))
                .map_err(|error| error.to_string()),
        };
        let chosen = match chosen {
            Ok(chosen) => chosen,
            Err(text) => {
                let code = "INVALID_PARAMS";
                return self.account_command_failed(id, "HISTORY", code, &account, &text);
            }
        };
        let settings = Settings {
            retention: chosen.map(|(time, _)| time),
            until_seen: chosen.is_some_and(|(_, seen)| seen),
        };
        if !history.set_settings(&key, settings, Utc::now().timestamp_micros()) {
            let text = "Try again later";
            let code = "TEMPORARILY_UNAVAILABLE";
            return self.account_command_failed(id, "HISTORY", code, &account, text);
        }
        if chosen.is_none() {
            history.drop_conversations(&key);
        }
        let devices = self.user_id(id).map(|user| self.devices([&user]));
        self.confirm_private_history(devices.unwrap_or_default(), &account, chosen);
    }

    fn confirm_private_history(
        &mut self,
        devices: Vec<ClientId>,
        account: &str,
        chosen: Option<(Duration, bool)>,
    ) {
        let note = Message::new("NOTE")
            .from(Prefix::server(&self.config.server_name))
            .param("HISTORY");
        let note = match chosen {
            None => note
                .param("OFF")
                .param(account)
                .trailing("Your private messages are not stored on the server"),
            Some((time, seen)) => {
                let time = format_retention(time);
                let until = if seen { ", or until received" } else { "" };
                note.param("ON").param(account).param(&time).trailing(format!(
                    "Private messages are stored for {time}{until}, with people who have chosen this as well"
                ))
            }
        };
        for device in devices {
            let mut reply = self.reply(device);
            reply.message(&note);
            self.send(device, reply);
        }
    }

    /// The account that a private message would be stored for, if both sides
    /// have chosen that.
    pub(super) fn stored_for(&self, sender: ClientId, target: &str) -> Option<String> {
        let target = match self.find_user(target) {
            Some(user) => irc_lower(self.users.get(&user)?.account.as_deref()?),
            None => irc_lower(target),
        };
        let account = irc_lower(self.account_of(sender)?);
        self.history.as_ref()?.between(&account, &target)?;
        Some(target)
    }

    /// Stores a private message. False if that is not possible.
    pub(super) fn record_private(
        &mut self,
        sender: ClientId,
        to: &str,
        id: MessageId,
        command: &str,
        tags: Vec<Tag>,
        text: &str,
    ) -> bool {
        let source = self.hostmask(sender);
        let (Some(from), Some(history)) =
            (self.account_of(sender).map(irc_lower), &mut self.history)
        else {
            return false;
        };
        let Some((time, until_seen)) = history.between(&from, to) else {
            return false;
        };
        let entry = Entry {
            id,
            account: Some(from.clone()),
            source,
            command: command.into(),
            tags,
            text: text.into(),
            expires: id.saturating_add(micros(time)),
            until_seen,
        };
        history.record_private(&from, to, entry)
    }

    /// The conversation of a client with someone, by nickname or account.
    pub(super) fn conversation_with(&self, id: ClientId, name: &str) -> Option<String> {
        let account = irc_lower(self.account_of(id)?);
        let other = match self.find_user(name) {
            Some(user) => irc_lower(self.users.get(&user)?.account.as_deref()?),
            None => irc_lower(name),
        };
        Some(conversation(&account, &other))
    }

    /// The keys of everything a client can have missed messages in.
    pub(super) fn reading(&self, id: ClientId) -> Vec<String> {
        let (Some(user), Some(history)) = (self.identity(id), &self.history) else {
            return Vec::new();
        };
        let Some(account) = &user.account else {
            return Vec::new();
        };
        let mut keys: Vec<String> = user.channels.iter().cloned().collect();
        keys.extend(history.conversations(&irc_lower(account)));
        keys
    }
}
