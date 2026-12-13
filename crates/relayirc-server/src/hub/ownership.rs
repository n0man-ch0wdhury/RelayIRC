//! Registered channels: `MODE +r` and the list of permanent operators, `+a`.

use super::*;
use crate::channel::Ownership;
use crate::registry::MAX_CHANNELS_PER_OWNER;

pub const MAX_PERMANENT_OPERATORS: usize = 20;

impl Hub {
    /// Whether the client's account is the channel's owner or a permanent
    /// operator.
    pub(super) fn has_standing(&self, id: ClientId, key: &str) -> bool {
        let account = self.clients.get(&id).and_then(|c| c.account.as_deref());
        let ownership = self.channels.get(key).and_then(|c| c.ownership.as_ref());
        match (account, ownership) {
            (Some(account), Some(ownership)) => ownership.is_operator(account),
            _ => false,
        }
    }

    /// Gives operator status to a member who has just logged in, if due.
    pub(super) fn restore_standing(&mut self, id: ClientId, key: &str) {
        if !self.has_standing(id, key) {
            return;
        }
        let nick = self.clients.get(&id).map_or("*", Client::nick).to_owned();
        let Some(channel) = self.channels.get_mut(key) else {
            return;
        };
        if let Some(member) = channel.members.get_mut(&id)
            && !std::mem::replace(&mut member.op, true)
        {
            let change = Message::new("MODE")
                .from(Prefix::server(&self.config.server_name))
                .param(&channel.name)
                .param("+o")
                .param(nick);
            self.broadcast_channel(key, &change);
        }
    }

    /// Checks for the owner or a server operator, sending 482 to others.
    fn require_owner(&mut self, id: ClientId, key: &str) -> bool {
        let Some((channel, client)) = self.channels.get(key).zip(self.clients.get(&id)) else {
            return false;
        };
        let owner = match (&channel.ownership, &client.account) {
            (Some(ownership), Some(account)) => ownership.is_owner(account),
            _ => false,
        };
        if !owner && !client.operator {
            let name = channel.name.clone();
            let text = "You're not the channel's owner";
            self.error(id, ERR_CHANOPRIVSNEEDED, &[&name], text);
            return false;
        }
        true
    }

    /// Applies `±r`, for a client that is already known to be an operator. Has
    /// the same return convention as `set_member_mode`.
    pub(super) fn set_registered(
        &mut self,
        id: ClientId,
        key: &str,
        adding: bool,
    ) -> Option<Option<String>> {
        let registered = self.channels.get(key)?.ownership.is_some();
        if registered == adding {
            return None;
        }
        if !adding {
            if !self.require_owner(id, key) {
                return None;
            }
            self.channels.get_mut(key)?.ownership = None;
            return Some(None);
        }
        let Some(owner) = self.clients.get(&id)?.account.clone() else {
            self.server_notice(id, "Log in to an account to register a channel");
            return None;
        };
        if self.registry.as_ref()?.owned_by(&owner) >= MAX_CHANNELS_PER_OWNER {
            self.server_notice(id, "Your account owns too many channels already");
            return None;
        }
        info!(owner, channel = key, "channel registered");
        self.channels.get_mut(key)?.ownership = Some(Ownership {
            owner,
            operators: Vec::new(),
        });
        Some(None)
    }

    /// Applies `±a`, with the same return convention.
    pub(super) fn set_permanent_operator(
        &mut self,
        id: ClientId,
        key: &str,
        adding: bool,
        account: &str,
    ) -> Option<Option<String>> {
        if self.channels.get(key)?.ownership.is_none() {
            self.server_notice(id, "Register the channel first, with MODE +r");
            return None;
        }
        if !self.require_owner(id, key) {
            return None;
        }
        if adding && !self.is_account(account) {
            self.error(id, ERR_NOSUCHNICK, &[account], "No such account");
            return None;
        }
        let ownership = self.channels.get_mut(key)?.ownership.as_mut()?;
        let folded = irc_lower(account);
        let existing = ownership
            .operators
            .iter()
            .position(|name| irc_lower(name) == folded);
        match existing {
            Some(index) if !adding => Some(Some(ownership.operators.remove(index))),
            None if adding && !ownership.is_owner(account) => {
                if ownership.operators.len() >= MAX_PERMANENT_OPERATORS {
                    self.server_notice(id, "The list of permanent operators is full");
                    return None;
                }
                ownership.operators.push(account.into());
                Some(Some(account.into()))
            }
            _ => None,
        }
    }

    /// Lists the owner and the permanent operators.
    pub(super) fn send_permanent_operators(&mut self, id: ClientId, key: &str) {
        let Some(channel) = self.channels.get(key) else {
            return;
        };
        let mut reply = self.reply(id);
        if let Some(ownership) = &channel.ownership {
            let row = [channel.name.as_str(), &ownership.owner];
            reply.numeric(RPL_AUTOOPLIST, &row, Some("owner"));
            for account in &ownership.operators {
                let row = [channel.name.as_str(), account];
                reply.numeric(RPL_AUTOOPLIST, &row, Some("operator"));
            }
        }
        let end = Some("End of permanent operators");
        reply.numeric(RPL_ENDOFAUTOOPLIST, &[&channel.name], end);
        self.send(id, reply);
    }

    /// Stores a registered channel after a change, or after it ceased to be one.
    pub(super) fn save_channel(&mut self, key: &str) {
        if let (Some(registry), Some(channel)) = (&mut self.registry, self.channels.get(key)) {
            registry.store(channel, Utc::now().timestamp());
        }
    }
}
