//! Read-only commands: `LIST`, `NAMES`, `WHO`, `WHOIS`, `USERHOST`.

use super::*;
use crate::channel::glob_match;

/// Bytes of names per `RPL_NAMREPLY`, leaving room for the numeric's header.
const NAMES_CHUNK: usize = 350;

impl Hub {
    pub(super) fn list(&mut self, id: ClientId, args: &[String]) {
        let wanted: Option<HashSet<String>> = args
            .first()
            .map(|names| names.split(',').map(irc_lower).collect());
        let mut channels: Vec<&Channel> = self
            .channels
            .iter()
            .filter(|(key, _)| wanted.as_ref().is_none_or(|w| w.contains(*key)))
            .map(|(_, channel)| channel)
            .filter(|channel| self.can_see(id, channel))
            .collect();
        channels.sort_by(|a, b| a.name.cmp(&b.name));

        let mut reply = self.reply(id);
        reply.numeric(RPL_LISTSTART, &["Channel"], Some("Users  Name"));
        for channel in channels {
            let count = channel.members.len().to_string();
            let topic = channel.topic.as_ref().map_or("", |t| &t.text);
            reply.numeric(RPL_LIST, &[&channel.name, &count], Some(topic));
        }
        reply.numeric(RPL_LISTEND, &[], Some("End of /LIST"));
        self.send(id, reply);
    }

    pub(super) fn names(&mut self, id: ClientId, args: &[String]) {
        let mut reply = self.reply(id);
        match args.first() {
            Some(names) => {
                for name in names.split(',') {
                    self.add_names(&mut reply, id, name);
                }
            }
            None => reply.numeric(RPL_ENDOFNAMES, &["*"], Some("End of /NAMES list")),
        }
        self.send(id, reply);
    }

    /// Appends the member list of `name`, or just its end marker if there is
    /// no such channel.
    pub(super) fn add_names(&self, reply: &mut Reply, id: ClientId, name: &str) {
        let caps = self.clients.get(&id).map(|c| c.caps).unwrap_or_default();
        let channel = self.channels.get(&irc_lower(name));
        let Some(channel) = channel.filter(|c| self.can_see(id, c)) else {
            return reply.numeric(RPL_ENDOFNAMES, &[name], Some("End of /NAMES list"));
        };
        let symbol = if channel.modes.secret { "@" } else { "=" };
        let mut chunk = String::new();
        for (member_id, member) in &channel.members {
            let Some(user) = self.users.get(member_id) else {
                continue;
            };
            let name = if caps.userhost_in_names {
                user.prefix().to_string()
            } else {
                user.nick().to_owned()
            };
            if chunk.len() + name.len() + 3 > NAMES_CHUNK {
                reply.numeric(RPL_NAMREPLY, &[symbol, &channel.name], Some(&chunk));
                chunk.clear();
            }
            if !chunk.is_empty() {
                chunk.push(' ');
            }
            chunk.push_str(member.prefix(caps.multi_prefix));
            chunk.push_str(&name);
        }
        reply.numeric(RPL_NAMREPLY, &[symbol, &channel.name], Some(&chunk));
        reply.numeric(RPL_ENDOFNAMES, &[&channel.name], Some("End of /NAMES list"));
    }

    pub(super) fn who(&mut self, id: ClientId, args: &[String]) {
        let mask = args.first().map_or("*", String::as_str);
        let multi = self.clients.get(&id).is_some_and(|c| c.caps.multi_prefix);
        let mut reply = self.reply(id);
        // WHOX: `%` and the wanted fields, optionally with a token to return.
        let wanted = args.get(1).and_then(|options| options.split_once('%'));
        let wanted = wanted.map(|(_, fields)| fields.split_once(',').unwrap_or((fields, "")));
        let mut row = |channel: &str, user: &User, prefix: &str| {
            let star = if user.operator { "*" } else { "" };
            let here = if user.away.is_some() { "G" } else { "H" };
            let flags = format!("{here}{star}{prefix}");
            if let Some((fields, token)) = wanted {
                let server = &self.config.server_name;
                let row = whox_fields(fields, token, channel, user, server, &flags);
                let row: Vec<&str> = row.iter().map(String::as_str).collect();
                let realname = fields.contains('r').then_some(&*user.realname);
                return reply.numeric(RPL_WHOSPCRPL, &row, realname);
            }
            let detail = format!("0 {}", user.realname);
            let server = &self.config.server_name;
            reply.numeric(
                RPL_WHOREPLY,
                &[
                    channel,
                    user.user(),
                    &user.host,
                    server,
                    user.nick(),
                    &flags,
                ],
                Some(&detail),
            );
        };

        if mask.starts_with('#') {
            let channel = self.channels.get(&irc_lower(mask));
            if let Some(channel) = channel.filter(|c| self.can_see(id, c)) {
                let inside = self
                    .user_id(id)
                    .is_some_and(|own| channel.members.contains_key(&own));
                for (member_id, member) in &channel.members {
                    if let Some(user) = self.users.get(member_id)
                        && (inside || !user.invisible)
                    {
                        row(&channel.name, user, member.prefix(multi));
                    }
                }
            }
        } else {
            let folded = irc_lower(mask);
            let own = self.user_id(id);
            let peers = own.map(|own| self.peers(own)).unwrap_or_default();
            for (other, user) in self.users.iter().filter(|(_, u)| u.registered) {
                let nick = irc_lower(user.nick());
                // Naming someone exactly finds them even if they are invisible.
                let visible = !user.invisible
                    || Some(*other) == own
                    || nick == folded
                    || peers.contains(other);
                if visible && (glob_match(&folded, &nick) || glob_match(&folded, &user.host)) {
                    row("*", user, "");
                }
            }
        }
        reply.numeric(RPL_ENDOFWHO, &[mask], Some("End of /WHO list"));
        self.send(id, reply);
    }

    pub(super) fn whois(&mut self, id: ClientId, args: &[String]) {
        // `WHOIS <server> <nick>` is the long form; there is only one server.
        let Some(nick) = args.get(1).or(args.first()) else {
            return self.error(id, ERR_NONICKNAMEGIVEN, &[], "No nickname given");
        };
        let mut reply = self.reply(id);
        if let Some((target, user)) = self
            .find_user(nick)
            .and_then(|found| Some((found, self.users.get(&found)?)))
        {
            let nick = user.nick();
            reply.numeric(
                RPL_WHOISUSER,
                &[nick, user.user(), &user.host, "*"],
                Some(&user.realname),
            );
            let mut channels: Vec<String> = user
                .channels
                .iter()
                .filter_map(|key| self.channels.get(key))
                .filter(|c| self.can_see(id, c))
                .map(|c| {
                    let member = c.members.get(&target).copied().unwrap_or_default();
                    format!("{}{}", member.prefix(false), c.name)
                })
                .collect();
            channels.sort();
            // At most 50 bytes each plus a prefix and a space, so seven fit.
            for group in channels.chunks(7) {
                reply.numeric(RPL_WHOISCHANNELS, &[nick], Some(&group.join(" ")));
            }
            reply.numeric(
                RPL_WHOISSERVER,
                &[nick, &self.config.server_name],
                Some(&self.config.network),
            );
            if let Some(reason) = &user.away {
                reply.numeric(RPL_AWAY, &[nick], Some(reason));
            }
            if user.operator {
                reply.numeric(RPL_WHOISOPERATOR, &[nick], Some("is a server operator"));
            }
            let mut devices = user.devices.iter().filter_map(|id| self.clients.get(id));
            if devices.all(|device| device.peer.secure) {
                reply.numeric(
                    RPL_WHOISSECURE,
                    &[nick],
                    Some("is using a secure connection"),
                );
            }
            if let Some(account) = &user.account {
                let row = [nick, account.as_str()];
                reply.numeric(RPL_WHOISACCOUNT, &row, Some("is logged in as"));
            }
            let idle = user.last_spoke.elapsed().as_secs().to_string();
            let signed_on = user.signed_on.to_string();
            reply.numeric(
                RPL_WHOISIDLE,
                &[nick, &idle, &signed_on],
                Some("seconds idle, signon time"),
            );
        } else {
            reply.numeric(ERR_NOSUCHNICK, &[nick], Some("No such nick/channel"));
        }
        reply.numeric(RPL_ENDOFWHOIS, &[nick], Some("End of /WHOIS list"));
        self.send(id, reply);
    }

    pub(super) fn userhost(&mut self, id: ClientId, args: &[String]) {
        if args.is_empty() {
            return self.need_more_params(id, "USERHOST");
        }
        let found: Vec<String> = args
            .iter()
            .take(5)
            .filter_map(|nick| self.users.get(&self.find_user(nick)?))
            .map(|u| {
                let star = if u.operator { "*" } else { "" };
                let here = if u.away.is_some() { '-' } else { '+' };
                format!("{}{star}={here}{}@{}", u.nick(), u.user(), u.host)
            })
            .collect();
        self.numeric(id, RPL_USERHOST, &[], Some(&found.join(" ")));
    }
}

/// The requested fields, except the real name, in the order that WHOX defines.
fn whox_fields(
    fields: &str,
    token: &str,
    channel: &str,
    user: &User,
    server: &str,
    flags: &str,
) -> Vec<String> {
    let idle = || user.last_spoke.elapsed().as_secs().to_string();
    let mut row = Vec::new();
    for field in "tcuihsnfdlao".chars().filter(|&f| fields.contains(f)) {
        row.push(match field {
            't' if token.is_empty() || token.starts_with(':') => "0".into(),
            't' => token.chars().take(3).collect(),
            'c' => channel.into(),
            'u' => user.user().into(),
            // There are no hidden hosts, so both are the address.
            'i' | 'h' => user.host.clone(),
            's' => server.into(),
            'n' => user.nick().into(),
            'f' => flags.into(),
            'd' => "0".into(),
            'l' => idle(),
            'a' => user.account.clone().unwrap_or_else(|| "0".into()),
            _ => "n/a".into(),
        });
    }
    row
}
