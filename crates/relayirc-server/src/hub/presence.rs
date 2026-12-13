//! What others can see of a user's state: whether they are away, and the account
//! they are logged in to.

use super::*;
use crate::hub::registration::MAX_REALNAME_LEN;
use relayirc_proto::truncate_utf8;

pub const MAX_AWAY_LEN: usize = 200;

impl Hub {
    /// `AWAY [reason]`. Without a reason, the user is back.
    pub(super) fn away(&mut self, id: ClientId, args: &[String]) {
        let reason = args.first().map(|r| truncate_utf8(r, MAX_AWAY_LEN));
        let reason = reason.filter(|r| !r.is_empty()).map(str::to_owned);
        let Some(client) = self.clients.get_mut(&id) else {
            return;
        };
        let user = client.user;
        client.away.clone_from(&reason);
        let leaving = reason.is_some();
        self.update_away(user, reason);
        let away = self.users.get(&user).is_some_and(|u| u.away.is_some());
        let (code, text) = match (leaving, away) {
            (false, _) => (RPL_UNAWAY, "You are no longer marked as being away"),
            (true, true) => (RPL_NOWAWAY, "You have been marked as being away"),
            (true, false) => (
                RPL_NOWAWAY,
                "You will be marked as being away once your other devices are",
            ),
        };
        self.error(id, code, &[], text);
    }

    /// Works out whether a user is away, after one of their devices came, went
    /// or changed. They are if all devices are, for the reason given last.
    pub(super) fn update_away(&mut self, id: UserId, latest: Option<String>) {
        let Some(user) = self.users.get(&id) else {
            return;
        };
        let mut reasons: Vec<Option<&String>> = user
            .devices
            .iter()
            .filter_map(|device| self.clients.get(device))
            .map(|client| client.away.as_ref())
            .collect();
        // With several to choose from, the current one stays.
        reasons.sort_by_key(|reason| *reason != user.away.as_ref());
        let away = if reasons.iter().all(Option::is_some) {
            latest.or_else(|| reasons.first().copied().flatten().cloned())
        } else {
            None
        };
        if away != user.away
            && let Some(user) = self.users.get_mut(&id)
        {
            user.away = away;
            if user.registered {
                let audience = self.with_monitors(id, self.devices(&self.peers(id)));
                self.notify_away(id, audience);
            }
        }
    }

    /// Tells those who asked for it whether a user is away.
    fn notify_away(&mut self, id: UserId, audience: Vec<ClientId>) {
        let Some(user) = self.users.get(&id) else {
            return;
        };
        let mut notice = Message::new("AWAY").from(user.prefix());
        if let Some(reason) = &user.away {
            notice = notice.trailing(reason);
        }
        let audience = self.with_cap(audience, |caps| caps.away_notify);
        self.broadcast(audience, &notice);
    }

    /// Tells a channel about a new member who is away already.
    pub(super) fn announce_if_away(&mut self, id: UserId, key: &str) {
        if self.users.get(&id).is_some_and(|u| u.away.is_some())
            && let Some(channel) = self.channels.get(key)
        {
            let others: Vec<UserId> = channel.members.keys().copied().collect();
            let others = others.iter().filter(|&&member| member != id);
            self.notify_away(id, self.devices(others));
        }
    }

    /// Announces a new member. With `extended-join`, that includes the account
    /// and the real name.
    pub(super) fn announce_join(&mut self, id: UserId, key: &str) {
        let Some((join, extended)) = self.join_messages(id, key) else {
            return;
        };
        let members = self.audience(key);
        let audience = self.with_cap(members.iter().copied(), |caps| !caps.extended_join);
        self.broadcast(audience, &join);
        let audience = self.with_cap(members, |caps| caps.extended_join);
        self.broadcast(audience, &extended);
    }

    /// A user's `JOIN`, without and with `extended-join`.
    pub(super) fn join_messages(&self, id: UserId, key: &str) -> Option<(Message, Message)> {
        let (user, channel) = (self.users.get(&id)?, self.channels.get(key)?);
        let join = Message::new("JOIN")
            .from(user.prefix())
            .param(&channel.name);
        let account = user.account.as_deref().unwrap_or("*");
        let extended = join.clone().param(account).trailing(&user.realname);
        Some((join, extended))
    }

    /// Tells those who asked for it that a user has logged in.
    pub(super) fn announce_login(&mut self, id: ClientId) {
        let (Some(id), Some(user)) = (self.user_id(id), self.identity(id)) else {
            return;
        };
        if !user.registered {
            return;
        }
        let account = user.account.as_deref().unwrap_or("*");
        let notice = Message::new("ACCOUNT").from(user.prefix()).param(account);
        let mut audience = self.peers(id);
        audience.insert(id);
        let audience = self.with_monitors(id, self.devices(&audience));
        let audience = self.with_cap(audience, |caps| caps.account_notify);
        self.broadcast(audience, &notice);
    }

    /// `SETNAME <realname>`. Answered only with the capability, as older clients
    /// expect silence.
    pub(super) fn set_name(&mut self, id: ClientId, args: &[String]) {
        let name = args.first().map_or("", |name| name.trim());
        let answer = self.clients.get(&id).is_some_and(|c| c.caps.setname);
        if name.is_empty() || name.len() > MAX_REALNAME_LEN {
            if answer {
                let fail = Message::new("FAIL")
                    .from(Prefix::server(&self.config.server_name))
                    .param("SETNAME")
                    .param("INVALID_REALNAME")
                    .trailing(format!("Your name must have 1 to {MAX_REALNAME_LEN} bytes"));
                let mut reply = self.reply(id);
                reply.message(&fail);
                self.send(id, reply);
            }
            return;
        }
        let (Some(own), Some(user)) = (self.user_id(id), self.identity_mut(id)) else {
            return;
        };
        user.realname = name.into();
        let notice = Message::new("SETNAME").from(user.prefix()).trailing(name);
        let mut audience = self.peers(own);
        audience.insert(own);
        let audience = self.with_monitors(own, self.devices(&audience));
        let audience = self.with_cap(audience, |caps| caps.setname);
        self.broadcast(audience, &notice);
    }

    /// Those of the given clients that have a capability.
    pub(super) fn with_cap(
        &self,
        ids: impl IntoIterator<Item = ClientId>,
        has: impl Fn(Caps) -> bool,
    ) -> Vec<ClientId> {
        ids.into_iter()
            .filter(|id| self.clients.get(id).is_some_and(|c| has(c.caps)))
            .collect()
    }
}
