//! Server operators: their status, and the commands reserved for them.
//!
//! Every use of their power is logged.

use super::*;
use crate::hub::channels::MAX_KICK_LEN;
use relayirc_proto::truncate_utf8;

impl Hub {
    pub(super) fn is_server_operator(&self, id: ClientId) -> bool {
        self.clients.get(&id).is_some_and(|c| c.operator)
    }

    /// Makes a registered client an operator if its account is one.
    pub(super) fn grant_operator(&mut self, id: ClientId) {
        let Some(client) = self.clients.get_mut(&id) else {
            return;
        };
        let listed = |name: &String| client.owns(&irc_lower(name));
        if !client.registered || client.operator || !self.config.operators.iter().any(listed) {
            return;
        }
        client.operator = true;
        let change = Message::new("MODE")
            .from(client.prefix())
            .param(client.nick())
            .trailing("+o");
        info!(id, client = self.hostmask(id), "is a server operator");
        self.broadcast([id], &change);
        self.error(id, RPL_YOUREOPER, &[], "You are now a server operator");
    }

    /// `OPER` has its own password on other servers. Here, the account decides.
    pub(super) fn oper(&mut self, id: ClientId) {
        if self.is_server_operator(id) {
            return self.error(id, RPL_YOUREOPER, &[], "You are now a server operator");
        }
        self.grant_operator(id);
        if !self.is_server_operator(id) {
            let text = "Log in to an operator's account instead";
            self.error(id, ERR_NOOPERHOST, &[], text);
        }
    }

    /// The authorization check behind every command in this file. Sends 481 if
    /// it fails.
    fn require_server_operator(&mut self, id: ClientId) -> bool {
        let allowed = self.is_server_operator(id);
        if !allowed {
            let text = "Permission denied: you're not a server operator";
            self.error(id, ERR_NOPRIVILEGES, &[], text);
        }
        allowed
    }

    pub(super) fn kill(&mut self, id: ClientId, args: &[String]) {
        if !self.require_server_operator(id) {
            return;
        }
        let Some(nick) = args.first() else {
            return self.need_more_params(id, "KILL");
        };
        let Some(victim) = self.find_user(nick) else {
            return self.error(id, ERR_NOSUCHNICK, &[nick], "No such nick/channel");
        };
        let reason = args.get(1).map_or("", |r| truncate_utf8(r, MAX_KICK_LEN));
        info!(
            by = self.hostmask(id),
            client = self.hostmask(victim),
            reason,
            "kill"
        );
        let own_nick = self.clients.get(&id).map_or("*", Client::nick);
        let reason = format!("Killed by {own_nick}: {reason}");
        self.remove(victim, reason.trim_end_matches([':', ' ']), true);
    }
}
