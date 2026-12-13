//! Several connections of one user: whoever logs in to an account that is
//! online already joins the user who is there.

use super::*;

/// Connections per user. Accounts must not be a way to fill up the server.
pub const MAX_DEVICES: usize = 10;

impl Hub {
    /// The registered user of an account. There is never more than one.
    pub(super) fn online_as(&self, account: &str) -> Option<UserId> {
        self.online.get(&irc_lower(account)).copied()
    }

    /// Completes the registration of another device.
    pub(super) fn attach(&mut self, id: ClientId, user: UserId) {
        let Some(own) = self.user_id(id) else {
            return;
        };
        if !self.has_room(id, user) {
            return;
        }
        if let Some(User {
            nick: Some(nick), ..
        }) = self.users.remove(&own)
        {
            self.release_nick(own, &nick);
        }
        self.add_device(id, user);
        info!(id, client = self.hostmask(id), "registered another device");
        self.welcome(id);
        self.show_state(id);
        self.send_motd(id);
        self.replay_private(id, true);
    }

    /// Turns a guest, who has just logged in, into another device of the user
    /// who is online with that account already.
    pub(super) fn merge(&mut self, id: ClientId, user: UserId) {
        if !self.has_room(id, user) {
            return;
        }
        let (Some(guest_id), Some(guest)) = (self.user_id(id), self.identity(id)) else {
            return;
        };
        let old_prefix = guest.prefix();
        let mut channels: Vec<(String, Option<String>)> = guest
            .channels
            .iter()
            .filter_map(|key| self.channels.get(key))
            .map(|channel| (channel.name.clone(), channel.key.clone()))
            .collect();
        channels.sort_unstable();

        let mut reply = self.reply(id);
        for (channel, _) in &channels {
            reply.message(&Message::new("PART").from(old_prefix.clone()).param(channel));
        }
        if let Some(nick) = self.users.get(&user).map(User::nick)
            && nick != reply.nick
        {
            reply.message(&Message::new("NICK").from(old_prefix).trailing(nick));
        }
        self.send(id, reply);

        if let Some(guest) = self.users.get_mut(&guest_id) {
            guest.devices.clear();
        }
        self.registered -= 1;
        self.remove_user(guest_id, "Logged in");
        self.add_device(id, user);
        self.show_state(id);
        // Under the rules for the user, who may be banned there, for example.
        for (channel, key) in channels {
            let args: Vec<String> = [channel].into_iter().chain(key).collect();
            self.join(id, &args);
        }
        self.replay_private(id, true);
    }

    /// Refuses a device if the user has too many.
    fn has_room(&mut self, id: ClientId, user: UserId) -> bool {
        let count = self.users.get(&user).map_or(0, |u| u.devices.len());
        if count >= MAX_DEVICES {
            self.remove(id, "Too many devices", true);
        }
        count < MAX_DEVICES
    }

    fn add_device(&mut self, id: ClientId, user: UserId) {
        if let Some(client) = self.clients.get_mut(&id)
            && let Some(user_state) = self.users.get_mut(&user)
        {
            client.user = user;
            user_state.devices.push(id);
            self.registered += 1;
            self.update_away(user, None);
        }
    }

    /// Tells a new device about the user's modes and channels.
    fn show_state(&mut self, id: ClientId) {
        let Some(user) = self.identity(id) else {
            return;
        };
        let mut reply = self.reply(id);
        if user.invisible || user.operator {
            let invisible = if user.invisible { "i" } else { "" };
            let operator = if user.operator { "o" } else { "" };
            let modes = Message::new("MODE")
                .from(user.prefix())
                .param(user.nick())
                .trailing(format!("+{invisible}{operator}"));
            reply.message(&modes);
        }
        let mut keys: Vec<String> = user.channels.iter().cloned().collect();
        keys.sort_unstable();
        let devices = user.devices.clone();
        self.send(id, reply);
        // What these have received has not been missed.
        for device in devices {
            self.save_position(device);
        }
        for key in keys {
            // One reply per channel, as there can be as many as 50.
            let mut reply = self.reply(id);
            if let Some(join) = self.join_message(id, &key) {
                reply.message(&join);
            }
            self.add_channel_state(&mut reply, id, &key);
            self.send(id, reply);
            self.replay_recent(id, &key);
        }
    }

    /// The `JOIN` of a client's own user, in the form that the client expects.
    fn join_message(&self, id: ClientId, key: &str) -> Option<Message> {
        let (plain, extended) = self.join_messages(self.user_id(id)?, key)?;
        let client = self.clients.get(&id)?;
        Some(if client.caps.extended_join {
            extended
        } else {
            plain
        })
    }
}
