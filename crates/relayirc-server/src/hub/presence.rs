//! What others can see of a user's state: whether they are away, and the account
//! they are logged in to.

use super::*;
use relayirc_proto::truncate_utf8;

pub const MAX_AWAY_LEN: usize = 200;

impl Hub {
    /// `AWAY [reason]`. Without a reason, the user is back.
    pub(super) fn away(&mut self, id: ClientId, args: &[String]) {
        let reason = args.first().map(|r| truncate_utf8(r, MAX_AWAY_LEN));
        let reason = reason.filter(|r| !r.is_empty()).map(str::to_owned);
        let Some(user) = self.identity_mut(id) else {
            return;
        };
        let changed = user.away != reason;
        user.away = reason;
        if user.away.is_some() {
            self.error(id, RPL_NOWAWAY, &[], "You have been marked as being away");
        } else {
            let text = "You are no longer marked as being away";
            self.error(id, RPL_UNAWAY, &[], text);
        }
        if changed && let Some(user) = self.user_id(id) {
            self.notify_away(user, &self.peers(user));
        }
    }

    /// Tells those who asked for it whether a user is away.
    fn notify_away<'a>(&mut self, id: UserId, audience: impl IntoIterator<Item = &'a UserId>) {
        let Some(user) = self.users.get(&id) else {
            return;
        };
        let mut notice = Message::new("AWAY").from(user.prefix());
        if let Some(reason) = &user.away {
            notice = notice.trailing(reason);
        }
        let audience = self.with_cap(self.devices(audience), |caps| caps.away_notify);
        self.broadcast(audience, &notice);
    }

    /// Tells a channel about a new member who is away already.
    pub(super) fn announce_if_away(&mut self, id: UserId, key: &str) {
        if self.users.get(&id).is_some_and(|u| u.away.is_some())
            && let Some(channel) = self.channels.get(key)
        {
            let others: Vec<UserId> = channel.members.keys().copied().collect();
            self.notify_away(id, others.iter().filter(|&&member| member != id));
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
        let audience = self.with_cap(self.devices(&audience), |caps| caps.account_notify);
        self.broadcast(audience, &notice);
    }

    /// Those of the given clients that have a capability.
    fn with_cap(
        &self,
        ids: impl IntoIterator<Item = ClientId>,
        has: impl Fn(Caps) -> bool,
    ) -> Vec<ClientId> {
        ids.into_iter()
            .filter(|id| self.clients.get(id).is_some_and(|c| has(c.caps)))
            .collect()
    }
}
