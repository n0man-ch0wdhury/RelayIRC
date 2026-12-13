//! Server operators: their status, and the commands reserved for them.
//!
//! Every use of their power is logged.

use super::*;
use crate::hub::channels::MAX_KICK_LEN;
use crate::network::Network;
use crate::registry::ServerBan;
use relayirc_proto::truncate_utf8;

impl Hub {
    pub(super) fn is_server_operator(&self, id: ClientId) -> bool {
        self.identity(id).is_some_and(|u| u.operator)
    }

    /// Makes a registered client an operator if its account is one.
    pub(super) fn grant_operator(&mut self, id: ClientId) {
        let operators = &self.config.operators;
        let Some(user) = self
            .clients
            .get(&id)
            .and_then(|client| self.users.get_mut(&client.user))
        else {
            return;
        };
        let listed = |name: &String| user.owns(&irc_lower(name));
        if !user.registered || user.operator || !operators.iter().any(listed) {
            return;
        }
        user.operator = true;
        let change = Message::new("MODE")
            .from(user.prefix())
            .param(user.nick())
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
            client = self.users[&victim].prefix().to_string(),
            reason,
            "kill"
        );
        let reason = format!("Killed by {}: {reason}", self.nick_of(id));
        self.disconnect_user(victim, reason.trim_end_matches([':', ' ']));
    }

    pub fn use_registry(&mut self, registry: Registry) {
        self.registry = Some(registry);
    }

    pub(super) fn sweep_registry(&mut self) {
        if let Some(registry) = &mut self.registry {
            let in_use = |key: &str| self.channels.contains_key(key);
            registry.sweep(Utc::now().timestamp(), in_use);
        }
    }

    /// Turns away a new connection whose address is banned.
    pub(super) fn refuse_banned(&mut self, id: ClientId) {
        let (Some(registry), Some(client)) = (&self.registry, self.clients.get(&id)) else {
            return;
        };
        let now = Utc::now().timestamp();
        if let Some(ban) = registry.banned(client.peer.address, now) {
            let reason = banned_text(&ban.reason);
            let text = "You are banned from this server";
            self.error(id, ERR_YOUREBANNEDCREEP, &[], text);
            self.remove(id, &reason, true);
        }
    }

    /// `KLINE [time] <nick, address or range> [reason]`. The time is in minutes
    /// unless it has a unit; without one, the ban is permanent.
    pub(super) fn ban_network(&mut self, id: ClientId, args: &[String]) {
        if !self.require_server_operator(id) {
            return;
        }
        let duration = args.first().and_then(|time| parse_duration(time));
        let args = if duration.is_some() { &args[1..] } else { args };
        let Some(target) = args.first() else {
            return self.need_more_params(id, "KLINE");
        };
        // For a user, the network of each device.
        let mut networks: Vec<Network> = Vec::new();
        if let Some(user) = self.find_user(target) {
            for device in self.devices([&user]) {
                let network = self.clients.get(&device).map(|c| c.peer.address);
                let network = network.map(Network::of);
                networks.extend(network.filter(|n| !networks.contains(n)));
            }
        } else {
            match Network::parse(target) {
                Ok(network) => networks.push(network),
                Err(error) => {
                    let text = format!("Cannot ban {target}: {error}");
                    return self.server_notice(id, &text);
                }
            }
        }
        let names: Vec<String> = networks.iter().map(Network::to_string).collect();
        let names = names.join(", ");
        let covered: Vec<ClientId> = self
            .clients
            .iter()
            .filter(|(_, client)| networks.iter().any(|n| n.contains(client.peer.address)))
            .map(|(&id, _)| id)
            .collect();
        // Above all, this keeps operators from locking themselves out.
        if covered.iter().any(|&id| self.is_server_operator(id)) {
            let text = format!("Cannot ban {names}: a server operator is connected from there");
            return self.server_notice(id, &text);
        }
        let set_by = self.account_of(id).unwrap_or_default().to_owned();
        let Some(registry) = &mut self.registry else {
            return;
        };
        let reason = args.get(1).map_or("", |r| truncate_utf8(r, MAX_KICK_LEN));
        let now = Utc::now().timestamp();
        let ban = ServerBan {
            reason: reason.into(),
            set_by,
            set_at: now,
            expires: duration.map(|seconds| now + seconds),
        };
        let until = until(&ban);
        if !networks.iter().all(|&n| registry.ban(n, ban.clone())) {
            return self.server_notice(id, "Cannot ban: there are too many bans");
        }
        let by = self.hostmask(id);
        info!(by, networks = names, until, reason, "server ban");
        for &client in &covered {
            self.remove(client, &banned_text(reason), true);
        }
        let count = covered.len();
        let text = format!("Banned {names} {until}; disconnected {count}");
        self.server_notice(id, &text);
    }

    pub(super) fn unban_network(&mut self, id: ClientId, args: &[String]) {
        if !self.require_server_operator(id) {
            return;
        }
        let Some(target) = args.first() else {
            return self.need_more_params(id, "UNKLINE");
        };
        let network = Network::parse(target).ok();
        let found = match (network, &mut self.registry) {
            (Some(network), Some(registry)) => registry.unban(network),
            _ => false,
        };
        let text = if found {
            info!(by = self.hostmask(id), target, "server ban lifted");
            format!("Unbanned {target}")
        } else {
            format!("There is no ban on {target}")
        };
        self.server_notice(id, &text);
    }

    /// `STATS k` lists server bans. There are no other statistics.
    pub(super) fn stats(&mut self, id: ClientId, args: &[String]) {
        if !self.require_server_operator(id) {
            return;
        }
        let letter = args.first().map_or("*", String::as_str);
        let mut reply = self.reply(id);
        if let Some(registry) = &self.registry
            && letter.eq_ignore_ascii_case("k")
        {
            for (network, ban) in registry.bans(Utc::now().timestamp()) {
                let mut text = format!("{}, by {}", until(ban), ban.set_by);
                if !ban.reason.is_empty() {
                    text = format!("{text}: {}", ban.reason);
                }
                reply.numeric(RPL_STATSKLINE, &["K", &network.to_string()], Some(&text));
            }
        }
        reply.numeric(RPL_ENDOFSTATS, &[letter], Some("End of /STATS report"));
        self.send(id, reply);
    }
}

/// Parses minutes, or a number with `m`, `h` or `d`, into seconds. `None` if
/// it is something else, such as a nickname or an address.
fn parse_duration(text: &str) -> Option<i64> {
    let digits = text.trim_end_matches(['m', 'h', 'd']);
    let unit = match &text[digits.len()..] {
        "" | "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => return None,
    };
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let number = digits.parse::<u32>().ok().filter(|&n| n > 0)?;
    Some(i64::from(number) * unit)
}

fn until(ban: &ServerBan) -> String {
    match ban.expires.and_then(|at| DateTime::from_timestamp(at, 0)) {
        Some(time) => format!("until {}", time.format("%Y-%m-%d %H:%M UTC")),
        None => "permanently".into(),
    }
}

fn banned_text(reason: &str) -> String {
    if reason.is_empty() {
        "Banned".into()
    } else {
        format!("Banned: {reason}")
    }
}

#[cfg(test)]
mod tests {
    use super::parse_duration;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("10"), Some(600));
        assert_eq!(parse_duration("2h"), Some(7200));
        assert_eq!(parse_duration("7d"), Some(604_800));
        for other in ["", "d", "0", "dad", "1.2.3.4", "1hd", "-5", "99999999999"] {
            assert_eq!(parse_duration(other), None, "{other}");
        }
    }
}
