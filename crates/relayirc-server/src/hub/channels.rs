//! Channel membership and management: `JOIN`, `PART`, `TOPIC`, `MODE`, `KICK`,
//! `INVITE`.

use super::*;
use crate::channel::{
    JoinDenied, List, MAX_MASK_LEN, MAX_MASKS, Mask, Member, Topic, is_valid_key, normalize_mask,
};
use crate::history::{format_retention, parse_retention};
use relayirc_proto::{is_valid_channel, truncate_utf8};

pub const MAX_CHANNELS_PER_CLIENT: usize = 50;
pub const MAX_TOPIC_LEN: usize = 300;
pub const MAX_KICK_LEN: usize = 200;
/// Mode changes with a parameter allowed in one command.
pub const MAX_MODE_PARAMS: usize = 3;

impl Hub {
    pub(super) fn join(&mut self, id: ClientId, args: &[String]) {
        let Some(names) = args.first() else {
            return self.need_more_params(id, "JOIN");
        };
        if names == "0" {
            let keys: Vec<String> = self
                .identity(id)
                .map(|u| u.channels.iter().cloned().collect())
                .unwrap_or_default();
            for key in keys {
                self.part_one(id, &key, None);
            }
            return;
        }
        // Passwords belong to the channels at the same places.
        let mut passwords = args.get(1).map_or("", String::as_str).split(',');
        for name in names.split(',').filter(|n| !n.is_empty()) {
            self.join_one(id, name, passwords.next());
        }
    }

    fn join_one(&mut self, id: ClientId, name: &str, password: Option<&str>) {
        if !is_valid_channel(name) {
            return self.error(id, ERR_NOSUCHCHANNEL, &[name], "No such channel");
        }
        let key = irc_lower(name);
        let hostmask = self.hostmask(id);
        let (Some(own), Some(user)) = (self.user_id(id), self.identity(id)) else {
            return;
        };
        if user.channels.contains(&key) {
            return;
        }
        if user.channels.len() >= MAX_CHANNELS_PER_CLIENT {
            let text = "You have joined too many channels";
            return self.error(id, ERR_TOOMANYCHANNELS, &[name], text);
        }
        // A registered channel has its rules even while nobody is in it.
        if !self.channels.contains_key(&key) {
            let mut channel = Channel::new(name, Utc::now().timestamp());
            self.apply_settings(&key, &mut channel);
            if let Some(registry) = &self.registry {
                registry.restore(&key, &mut channel);
            }
            self.channels.insert(key.clone(), channel);
        }
        let standing = self.has_standing(id, &key);
        let exempt = standing || self.is_server_operator(id);
        let (Some(channel), Some(user)) = (self.channels.get_mut(&key), self.users.get_mut(&own))
        else {
            return;
        };
        let empty = channel.members.is_empty();
        if let Err(denied) = channel.check_join(own, &hostmask, password)
            && !exempt
        {
            if empty {
                self.channels.remove(&key);
            }
            let (code, text) = match denied {
                JoinDenied::InviteOnly => (ERR_INVITEONLYCHAN, "Cannot join channel (+i)"),
                JoinDenied::Banned => (ERR_BANNEDFROMCHAN, "Cannot join channel (+b)"),
                JoinDenied::WrongKey => (ERR_BADCHANNELKEY, "Cannot join channel (+k)"),
                JoinDenied::Full => (ERR_CHANNELISFULL, "Cannot join channel (+l)"),
            };
            return self.error(id, code, &[name], text);
        }

        user.channels.insert(key.clone());
        user.invites.remove(&key);
        let member = Member {
            op: standing || empty && channel.ownership.is_none(),
            voice: false,
        };
        channel.members.insert(own, member);
        channel.invited.remove(&own);

        self.announce_join(own, &key);
        self.announce_if_away(own, &key);
        for device in self.devices([&own]) {
            let mut reply = self.reply(device);
            self.add_channel_state(&mut reply, device, &key);
            self.send(device, reply);
            self.replay_missed(device, &key);
        }
    }

    /// Appends what comes after a `JOIN`: the topic, if any, and the members.
    pub(super) fn add_channel_state(&self, reply: &mut Reply, id: ClientId, key: &str) {
        if let Some(channel) = self.channels.get(key) {
            if channel.topic.is_some() {
                self.add_topic(reply, key);
            }
            let wanted = |c: &Client| !c.caps.no_implicit_names;
            if self.clients.get(&id).is_some_and(wanted) {
                self.add_names(reply, id, &channel.name);
            }
        }
    }

    pub(super) fn part(&mut self, id: ClientId, args: &[String]) {
        let Some(names) = args.first() else {
            return self.need_more_params(id, "PART");
        };
        for name in names.split(',').filter(|n| !n.is_empty()) {
            if let Some(key) = self.require_member(id, name) {
                self.part_one(id, &key, args.get(1).map(String::as_str));
            }
        }
    }

    fn part_one(&mut self, id: ClientId, key: &str, reason: Option<&str>) {
        let (Some(user), Some(channel)) = (self.user_id(id), self.channels.get(key)) else {
            return;
        };
        let mut part = Message::new("PART")
            .from(self.prefix(id))
            .param(&channel.name);
        if let Some(reason) = reason {
            part = part.trailing(reason);
        }
        self.broadcast_channel(key, &part);
        self.stop_reading(user, key);
        self.leave_channel(user, key);
    }

    fn add_topic(&self, reply: &mut Reply, key: &str) {
        let Some(channel) = self.channels.get(key) else {
            return;
        };
        match &channel.topic {
            Some(topic) => {
                reply.numeric(RPL_TOPIC, &[&channel.name], Some(&topic.text));
                let at = topic.set_at.to_string();
                reply.numeric(RPL_TOPICWHOTIME, &[&channel.name, &topic.set_by, &at], None);
            }
            None => reply.numeric(RPL_NOTOPIC, &[&channel.name], Some("No topic is set")),
        }
    }

    pub(super) fn topic(&mut self, id: ClientId, args: &[String]) {
        let Some(name) = args.first() else {
            return self.need_more_params(id, "TOPIC");
        };
        let Some(text) = args.get(1) else {
            if let Some(key) = self.require_channel(id, name) {
                let mut reply = self.reply(id);
                self.add_topic(&mut reply, &key);
                self.send(id, reply);
            }
            return;
        };

        let Some(key) = self.require_presence(id, name) else {
            return;
        };
        if self.channels[&key].modes.topic_lock && self.require_operator(id, name).is_none() {
            return;
        }
        let text = truncate_utf8(text, MAX_TOPIC_LEN).to_owned();
        let set_by = self.hostmask(id);
        let Some(channel) = self.channels.get_mut(&key) else {
            return;
        };
        let change = Message::new("TOPIC").param(&channel.name).trailing(&text);
        channel.topic = (!text.is_empty()).then(|| Topic {
            text,
            set_by,
            set_at: Utc::now().timestamp(),
        });
        let change = change.from(self.prefix(id));
        self.announce(id, &key, &change);
        self.save_channel(&key);
    }

    pub(super) fn kick(&mut self, id: ClientId, args: &[String]) {
        let (Some(name), Some(nicks)) = (args.first(), args.get(1)) else {
            return self.need_more_params(id, "KICK");
        };
        for nick in nicks.split(',').filter(|n| !n.is_empty()) {
            // Checked per victim: an operator may kick themselves midway.
            let Some(key) = self.require_operator(id, name) else {
                return;
            };
            let Some(victim) = self.require_target(id, &key, nick) else {
                continue;
            };
            let reason = args.get(2).filter(|r| !r.is_empty());
            let reason = reason.map_or(self.nick_of(id), String::as_str);
            let kick = Message::new("KICK")
                .from(self.prefix(id))
                .param(&self.channels[&key].name)
                .param(self.users.get(&victim).map_or("*", User::nick))
                .trailing(truncate_utf8(reason, MAX_KICK_LEN));
            self.announce(id, &key, &kick);
            self.stop_reading(victim, &key);
            self.leave_channel(victim, &key);
        }
    }

    /// Resolves the nickname of a channel member, sending 401 or 441 if there
    /// is none.
    fn require_target(&mut self, id: ClientId, key: &str, nick: &str) -> Option<UserId> {
        let Some(target) = self.find_user(nick) else {
            self.error(id, ERR_NOSUCHNICK, &[nick], "No such nick/channel");
            return None;
        };
        let channel = self.channels.get(key)?;
        if channel.members.contains_key(&target) {
            return Some(target);
        }
        let name = channel.name.clone();
        let text = "They aren't on that channel";
        self.error(id, ERR_USERNOTINCHANNEL, &[nick, &name], text);
        None
    }

    pub(super) fn invite(&mut self, id: ClientId, args: &[String]) {
        let (Some(nick), Some(name)) = (args.first(), args.get(1)) else {
            return self.need_more_params(id, "INVITE");
        };
        let Some(key) = self.require_presence(id, name) else {
            return;
        };
        if self.channels[&key].modes.invite_only && self.require_operator(id, name).is_none() {
            return;
        }
        let Some(target) = self.find_user(nick) else {
            return self.error(id, ERR_NOSUCHNICK, &[nick], "No such nick/channel");
        };
        let (Some(channel), Some(invitee)) =
            (self.channels.get_mut(&key), self.users.get_mut(&target))
        else {
            return;
        };
        if channel.members.contains_key(&target) {
            let text = "is already on channel";
            return self.error(id, ERR_USERONCHANNEL, &[nick, name], text);
        }
        channel.invited.insert(target);
        invitee.invites.insert(key.clone());
        let (nick, name) = (invitee.nick().to_owned(), channel.name.clone());
        self.numeric(id, RPL_INVITING, &[&nick, &name], None);
        let invite = Message::new("INVITE")
            .from(self.prefix(id))
            .param(nick)
            .param(name);
        let mut audience = self.with_cap(self.audience(&key), |caps| caps.invite_notify);
        audience.retain(|&device| device != id);
        audience.extend(self.devices([&target]));
        self.broadcast(audience, &invite);
    }

    pub(super) fn mode(&mut self, id: ClientId, args: &[String]) {
        match args.split_first() {
            None => self.need_more_params(id, "MODE"),
            Some((name, rest)) if name.starts_with('#') => self.channel_mode(id, name, rest),
            Some((nick, rest)) => self.user_mode(id, nick, rest),
        }
    }

    fn user_mode(&mut self, id: ClientId, nick: &str, args: &[String]) {
        match self.find_user(nick) {
            Some(target) if Some(target) == self.user_id(id) => {}
            Some(_) => {
                let text = "Can't change mode for other users";
                return self.error(id, ERR_USERSDONTMATCH, &[], text);
            }
            None => return self.error(id, ERR_NOSUCHNICK, &[nick], "No such nick/channel"),
        }
        let Some(user) = self.identity_mut(id) else {
            return;
        };
        let Some(changes) = args.first() else {
            let invisible = if user.invisible { "i" } else { "" };
            let operator = if user.operator { "o" } else { "" };
            let modes = format!("+{invisible}{operator}");
            return self.numeric(id, RPL_UMODEIS, &[&modes], None);
        };
        let before = [(user.invisible, 'i'), (user.operator, 'o')];
        let (mut adding, mut unknown) = (true, false);
        for letter in changes.chars() {
            match letter {
                '+' | '-' => adding = letter == '+',
                'i' => user.invisible = adding,
                // Can be given up, but not taken.
                'o' => user.operator &= adding,
                _ => unknown = true,
            }
        }
        let mut changed = String::new();
        for ((was, letter), is) in before.into_iter().zip([user.invisible, user.operator]) {
            if is != was {
                changed.push(if is { '+' } else { '-' });
                changed.push(letter);
            }
        }
        if !changed.is_empty() {
            let change = Message::new("MODE")
                .from(user.prefix())
                .param(user.nick())
                .trailing(changed);
            let devices = user.devices.clone();
            self.broadcast(devices, &change);
        }
        if unknown {
            self.error(id, ERR_UMODEUNKNOWNFLAG, &[], "Unknown MODE flag");
        }
    }

    fn channel_mode(&mut self, id: ClientId, name: &str, args: &[String]) {
        let Some((letters, params)) = args.split_first() else {
            if let Some(key) = self.require_channel(id, name) {
                let channel = &self.channels[&key];
                let mut reply = self.reply(id);
                let member = self.user_id(id);
                let member = member.is_some_and(|user| channel.members.contains_key(&user));
                let modes = channel.mode_params(member || self.is_server_operator(id));
                let mut row = vec![channel.name.as_str()];
                row.extend(modes.iter().map(String::as_str));
                reply.numeric(RPL_CHANNELMODEIS, &row, None);
                let created = channel.created_at.to_string();
                reply.numeric(RPL_CREATIONTIME, &[&channel.name, &created], None);
                self.send(id, reply);
            }
            return;
        };
        // Anyone may read the lists.
        if params.is_empty() && matches!(letters.as_str(), "a" | "+a") && self.registry.is_some() {
            if let Some(key) = self.require_channel(id, name) {
                self.send_permanent_operators(id, &key);
            }
            return;
        }
        let mut asked = letters.strip_prefix('+').unwrap_or(letters).chars();
        if params.is_empty()
            && let (Some(letter), None) = (asked.next(), asked.next())
            && let Some(list) = List::from_letter(letter)
        {
            if let Some(key) = self.require_channel(id, name) {
                self.send_masks(id, &key, list);
            }
            return;
        }
        let Some(key) = self.require_operator(id, name) else {
            return;
        };

        let mut applied: Vec<(bool, char, Option<String>)> = Vec::new();
        let mut adding = true;
        let mut params = params.iter().take(MAX_MODE_PARAMS);
        for letter in letters.chars() {
            let change = match letter {
                '+' | '-' => {
                    adding = letter == '+';
                    None
                }
                'o' | 'v' => match params.next() {
                    Some(nick) => self.set_member_mode(id, &key, letter, adding, nick),
                    None => {
                        self.need_more_params(id, "MODE");
                        None
                    }
                },
                // Not modes at all on a server without accounts, or history.
                'a' | 'r' if self.registry.is_none() => self.unknown_mode(id, letter),
                'r' => self.set_registered(id, &key, adding),
                'a' => match params.next() {
                    Some(account) => self.set_permanent_operator(id, &key, adding, account),
                    None => {
                        self.send_permanent_operators(id, &key);
                        None
                    }
                },
                'H' | 'D' if self.history.is_none() => self.unknown_mode(id, letter),
                'H' if !adding => self
                    .channels
                    .get_mut(&key)
                    .and_then(|c| c.retention.take())
                    .map(|_| None),
                'H' => match params.next() {
                    Some(time) => self.set_retention(id, &key, time),
                    None => {
                        self.need_more_params(id, "MODE");
                        None
                    }
                },
                'k' if !adding => {
                    // Clients always send a parameter, but it need not be right.
                    params.next();
                    let channel = self.channels.get_mut(&key);
                    let password = channel.and_then(|c| c.key.take());
                    password.map(|_| Some("*".into()))
                }
                'k' => match params.next() {
                    Some(password) => self.set_key(id, &key, password),
                    None => {
                        self.need_more_params(id, "MODE");
                        None
                    }
                },
                'l' if !adding => self
                    .channels
                    .get_mut(&key)
                    .and_then(|c| c.limit.take())
                    .map(|_| None),
                'l' => match params.next() {
                    Some(limit) => self.set_limit(id, &key, limit),
                    None => {
                        self.need_more_params(id, "MODE");
                        None
                    }
                },
                _ if let Some(list) = List::from_letter(letter) => match params.next() {
                    Some(mask) => self.set_mask(id, &key, list, adding, mask),
                    None => {
                        self.send_masks(id, &key, list);
                        None
                    }
                },
                _ => {
                    let channel = self.channels.get_mut(&key);
                    match channel.and_then(|c| c.modes.flag_mut(letter)) {
                        Some(flag) if *flag != adding => {
                            *flag = adding;
                            Some(None)
                        }
                        Some(_) => None,
                        None => self.unknown_mode(id, letter),
                    }
                }
            };
            if let Some(param) = change {
                applied.push((adding, letter, param));
            }
        }
        if applied.is_empty() {
            return;
        }

        let keeps = applied
            .iter()
            .any(|(_, letter, _)| matches!(letter, 'H' | 'D'));
        let mut letters = String::new();
        let mut sign = None;
        for (adding, letter, _) in &applied {
            if sign != Some(*adding) {
                letters.push(if *adding { '+' } else { '-' });
                sign = Some(*adding);
            }
            letters.push(*letter);
        }
        let mut change = Message::new("MODE")
            .from(self.prefix(id))
            .param(&self.channels[&key].name)
            .param(letters);
        for param in applied.into_iter().filter_map(|(_, _, param)| param) {
            change = change.param(param);
        }
        self.announce(id, &key, &change);
        self.save_channel(&key);
        if keeps {
            self.save_settings(id, &key);
        }
    }

    /// Sends 472. Always returns `None`, as nothing changed.
    fn unknown_mode(&mut self, id: ClientId, letter: char) -> Option<Option<String>> {
        let letter = letter.to_string();
        let text = "is unknown mode char to me";
        self.error(id, ERR_UNKNOWNMODE, &[&letter], text);
        None
    }

    /// Applies `+k`, with the same return convention as `set_member_mode`.
    fn set_key(&mut self, id: ClientId, key: &str, password: &str) -> Option<Option<String>> {
        let channel = self.channels.get_mut(key)?;
        if !is_valid_key(password) {
            let name = channel.name.clone();
            let text = "Use up to 30 characters, without commas";
            self.error(id, ERR_INVALIDMODEPARAM, &[&name, "k", "*"], text);
            return None;
        }
        let old = channel.key.replace(password.into());
        (old.as_deref() != Some(password)).then(|| Some(password.into()))
    }

    /// Applies `+l`, with the same return convention.
    fn set_limit(&mut self, id: ClientId, key: &str, limit: &str) -> Option<Option<String>> {
        let channel = self.channels.get_mut(key)?;
        let Some(number) = limit.parse().ok().filter(|&n| n > 0) else {
            let name = channel.name.clone();
            let text = "Use a number from 1";
            self.error(id, ERR_INVALIDMODEPARAM, &[&name, "l", limit], text);
            return None;
        };
        let old = channel.limit.replace(number);
        (old != Some(number)).then(|| Some(number.to_string()))
    }

    /// Applies `+H`, with the same return convention as `set_member_mode`.
    fn set_retention(&mut self, id: ClientId, key: &str, time: &str) -> Option<Option<String>> {
        let channel = self.channels.get_mut(key)?;
        match parse_retention(time) {
            Ok(time) if channel.retention == Some(time) => None,
            Ok(time) => {
                channel.retention = Some(time);
                Some(Some(format_retention(time)))
            }
            Err(error) => {
                let name = channel.name.clone();
                let text = error.to_string();
                self.error(id, ERR_INVALIDMODEPARAM, &[&name, "H", time], &text);
                None
            }
        }
    }

    /// Applies `±o` or `±v`. Returns the parameter to announce, or `None` if
    /// nothing changed.
    fn set_member_mode(
        &mut self,
        id: ClientId,
        key: &str,
        letter: char,
        adding: bool,
        nick: &str,
    ) -> Option<Option<String>> {
        let target = self.require_target(id, key, nick)?;
        let member = self.channels.get_mut(key)?.members.get_mut(&target)?;
        let flag = if letter == 'o' {
            &mut member.op
        } else {
            &mut member.voice
        };
        if *flag == adding {
            return None;
        }
        *flag = adding;
        Some(self.users.get(&target).map(|u| u.nick().to_owned()))
    }

    /// Applies `±b`, `±e` or `±I`, with the same return convention as
    /// `set_member_mode`.
    fn set_mask(
        &mut self,
        id: ClientId,
        key: &str,
        list: List,
        adding: bool,
        mask: &str,
    ) -> Option<Option<String>> {
        let mask = normalize_mask(mask);
        if mask.len() > MAX_MASK_LEN || mask.contains(' ') || mask.starts_with(':') {
            return None;
        }
        let set_by = self.hostmask(id);
        let channel = self.channels.get_mut(key)?;
        let folded = irc_lower(&mask);
        let existing = channel
            .masks
            .iter()
            .position(|known| known.list == list && irc_lower(&known.mask) == folded);
        match (adding, existing) {
            (true, None) if channel.list(list).count() >= MAX_MASKS => {
                let (name, letter) = (channel.name.clone(), list.letter().to_string());
                let text = "This list is full";
                self.error(id, ERR_BANLISTFULL, &[&name, &letter], text);
                None
            }
            (true, None) => {
                channel.masks.push(Mask {
                    list,
                    mask: mask.clone(),
                    set_by,
                    set_at: Utc::now().timestamp(),
                });
                Some(Some(mask))
            }
            (false, Some(index)) => Some(Some(channel.masks.remove(index).mask)),
            _ => None,
        }
    }

    fn send_masks(&mut self, id: ClientId, key: &str, list: List) {
        let Some(channel) = self.channels.get(key) else {
            return;
        };
        let (row, end, text) = match list {
            List::Bans => (RPL_BANLIST, RPL_ENDOFBANLIST, "End of channel ban list"),
            List::Exceptions => (
                RPL_EXCEPTLIST,
                RPL_ENDOFEXCEPTLIST,
                "End of channel exception list",
            ),
            List::Invitations => (
                RPL_INVITELIST,
                RPL_ENDOFINVITELIST,
                "End of channel invite list",
            ),
        };
        let mut reply = self.reply(id);
        for mask in channel.list(list) {
            let at = mask.set_at.to_string();
            let fields = [channel.name.as_str(), &mask.mask, &mask.set_by, &at];
            reply.numeric(row, &fields, None);
        }
        reply.numeric(end, &[&channel.name], Some(text));
        self.send(id, reply);
    }
}
