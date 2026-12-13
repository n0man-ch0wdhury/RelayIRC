//! What others can see of a user's state: whether they are away.

use super::*;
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
        let changed = client.away != reason;
        client.away = reason;
        if client.away.is_some() {
            self.error(id, RPL_NOWAWAY, &[], "You have been marked as being away");
        } else {
            let text = "You are no longer marked as being away";
            self.error(id, RPL_UNAWAY, &[], text);
        }
        if changed {
            let peers = self.peers(id);
            self.notify_away(id, peers);
        }
    }

    /// Tells those who asked for it whether a user is away.
    fn notify_away(&mut self, id: ClientId, audience: impl IntoIterator<Item = ClientId>) {
        let Some(client) = self.clients.get(&id) else {
            return;
        };
        let mut notice = Message::new("AWAY").from(client.prefix());
        if let Some(reason) = &client.away {
            notice = notice.trailing(reason);
        }
        let audience = self.with_cap(audience, |caps| caps.away_notify);
        self.broadcast(audience, &notice);
    }

    /// Tells a channel about a new member who is away already.
    pub(super) fn announce_if_away(&mut self, id: ClientId, key: &str) {
        if self.clients.get(&id).is_some_and(|c| c.away.is_some()) {
            let mut members = self.member_ids(key);
            members.retain(|&member| member != id);
            self.notify_away(id, members);
        }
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
