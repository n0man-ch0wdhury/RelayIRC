//! Connection registration: `CAP`, `PASS`, `NICK`, `USER`, `PING`.

use super::multiline::{MAX_BYTES, MAX_LINES};
use super::*;
use crate::channel::{MAX_KEY_LEN, MAX_MASK_LEN, MAX_MASKS};
use crate::hub::channels::{MAX_CHANNELS_PER_CLIENT, MAX_KICK_LEN, MAX_MODE_PARAMS, MAX_TOPIC_LEN};
use crate::hub::messaging::MAX_TARGETS;
use crate::hub::monitor::MAX_MONITORED;
use crate::hub::presence::MAX_AWAY_LEN;
use relayirc_proto::names::{MAX_CHANNEL_LEN, MAX_NICK_LEN};
use relayirc_proto::{MAX_BODY, is_valid_nick, truncate_utf8};

/// Longest username, counting the `~` that marks it as unverified.
const MAX_USER_LEN: usize = 10;
pub(super) const MAX_REALNAME_LEN: usize = 100;

impl Hub {
    pub(super) fn cap(&mut self, id: ClientId, args: &[String]) {
        let Some(client) = self.clients.get_mut(&id) else {
            return;
        };
        let user = self.users.get(&client.user);
        let nick = user.map_or("*", User::nick);
        let registered = user.is_some_and(|u| u.registered);
        let accounts = self.accounts.is_some() && client.peer.private;
        let history = self.history.is_some();
        let offered = |name: &str| {
            (accounts || !Caps::needs_accounts(name)) && (history || name != "draft/chathistory")
        };
        let subcommand = args.first().map(|s| s.to_ascii_uppercase());
        let answer = |nick: &str, kind: &str, list: String| {
            Message::new("CAP")
                .from(Prefix::server(&self.config.server_name))
                .param(nick)
                .param(kind)
                .trailing(list)
        };
        let mut earlier = Vec::new();
        let message = match subcommand.as_deref() {
            Some("LS") => {
                client.negotiating |= !registered;
                // Values such as the SASL mechanisms came with version 302.
                let version = args.get(1).and_then(|v| v.parse().ok()).unwrap_or(0);
                // That version includes it.
                client.caps.cap_notify |= version >= 302;
                let mut list: Vec<String> = Caps::NAMES
                    .into_iter()
                    .filter(|name| offered(name))
                    .map(|name| match name {
                        "sasl" if version >= 302 => "sasl=PLAIN".into(),
                        "draft/multiline" if version >= 302 => {
                            format!("{name}=max-bytes={MAX_BYTES},max-lines={MAX_LINES}")
                        }
                        name => name.into(),
                    })
                    .collect();
                // Not to be requested: older clients would try.
                if let Some((port, time)) = self.config.sts.filter(|_| version >= 302) {
                    list.push(format!("sts=port={port},duration={}", time.as_secs()));
                }
                // Newer clients know that a line ending in * is not the last.
                let around = self.config.server_name.len() + nick.len() + 20;
                let mut lines = vec![String::new()];
                for item in list {
                    match lines.last_mut() {
                        Some(line)
                            if around + line.len() + item.len() < MAX_BODY || version < 302 =>
                        {
                            line.push_str(if line.is_empty() { "" } else { " " });
                            line.push_str(&item);
                        }
                        _ => lines.push(item),
                    }
                }
                let last = lines.pop().unwrap_or_default();
                for line in lines {
                    let message = Message::new("CAP")
                        .from(Prefix::server(&self.config.server_name))
                        .param(nick)
                        .param("LS")
                        .param("*")
                        .trailing(line);
                    earlier.push(message);
                }
                answer(nick, "LS", last)
            }
            Some("LIST") => answer(nick, "LIST", client.caps.enabled().join(" ")),
            Some("REQ") => {
                client.negotiating |= !registered;
                let requested = args.get(1).map_or("", String::as_str);
                // All or nothing: one unknown name rejects the request.
                let mut caps = client.caps;
                let known = requested.split_whitespace().all(|item| {
                    let (name, on) = match item.strip_prefix('-') {
                        Some(name) => (name, false),
                        None => (item, true),
                    };
                    offered(name) && caps.get_mut(name).map(|cap| *cap = on).is_some()
                });
                if known {
                    client.caps = caps;
                    client
                        .tags_enabled
                        .store(caps.message_tags, Ordering::Relaxed);
                }
                let verdict = if known { "ACK" } else { "NAK" };
                answer(nick, verdict, requested.into())
            }
            Some("END") => {
                client.negotiating = false;
                return self.try_register(id);
            }
            other => {
                let name = other.unwrap_or("*").to_owned();
                return self.error(id, ERR_INVALIDCAPCMD, &[&name], "Invalid CAP command");
            }
        };
        let mut reply = self.reply(id);
        for message in earlier.iter().chain([&message]) {
            reply.message(message);
        }
        self.send(id, reply);
    }

    /// Sends 462 if already registered.
    fn refuse_reregistration(&mut self, id: ClientId) -> bool {
        let registered = self.identity(id).is_some_and(|u| u.registered);
        if registered {
            self.error(id, ERR_ALREADYREGISTERED, &[], "You may not reregister");
        }
        registered
    }

    pub(super) fn pass(&mut self, id: ClientId, args: &[String]) {
        if self.refuse_reregistration(id) {
            return;
        }
        let Some(password) = args.first() else {
            return self.need_more_params(id, "PASS");
        };
        if let Some(client) = self.clients.get_mut(&id) {
            client.password = Some(password.clone());
        }
    }

    pub(super) fn user(&mut self, id: ClientId, args: &[String]) {
        if self.refuse_reregistration(id) {
            return;
        }
        let (Some(user), Some(realname)) = (args.first(), args.get(3)) else {
            return self.need_more_params(id, "USER");
        };
        let user: String = user
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            .take(MAX_USER_LEN - 1)
            .collect();
        if user.is_empty() {
            return self.need_more_params(id, "USER");
        }
        if let Some(identity) = self.identity_mut(id) {
            identity.user = Some(format!("~{user}"));
            identity.realname = truncate_utf8(realname, MAX_REALNAME_LEN).into();
        }
        self.try_register(id);
    }

    pub(super) fn nick(&mut self, id: ClientId, args: &[String]) {
        let Some(nick) = args.first().filter(|n| !n.is_empty()) else {
            return self.error(id, ERR_NONICKNAMEGIVEN, &[], "No nickname given");
        };
        if !is_valid_nick(nick) {
            return self.error(id, ERR_ERRONEUSNICKNAME, &[nick], "Erroneous nickname");
        }
        let key = irc_lower(nick);
        let (Some(own), Some(user)) = (self.user_id(id), self.identity(id)) else {
            return;
        };
        let owns = user.owns(&key);
        let is_account = self.is_account(nick);
        if !user.registered && is_account {
            // Perhaps another device of its owner, who may log in only after
            // this. So the nickname is not taken yet, and `try_register` checks.
            if let Some(user) = self.users.get_mut(&own)
                && let Some(old) = user.nick.replace(nick.clone())
            {
                self.release_nick(own, &old);
            }
            return self.try_register(id);
        }
        let reserved = !owns && is_account;
        // Holding the key already means this is only a change of case.
        let holder = self.nicks.get(&key).copied().filter(|&h| h != own);
        match holder {
            Some(holder) if owns => self.disconnect_user(holder, "Replaced by the account owner"),
            None if !reserved => {}
            _ => return self.nick_unavailable(id, nick, reserved),
        }
        let Some(user) = self.users.get_mut(&own) else {
            return;
        };
        if user.nick.as_ref() == Some(nick) {
            return;
        }
        let old_prefix = user.prefix();
        let renamed = irc_lower(user.nick()) != key;
        let registered = user.registered;
        if let Some(old) = user.nick.replace(nick.clone()) {
            self.release_nick(own, &old);
        }
        self.nicks.insert(key, own);
        if registered {
            let mut audience = self.peers(own);
            audience.insert(own);
            let change = Message::new("NICK").from(old_prefix).trailing(nick);
            let old = change.prefix.as_ref().map_or("", |prefix| &prefix.name);
            self.broadcast(self.devices(&audience), &change);
            if renamed {
                self.notify_monitors(old, None);
                let prefix = self.prefix(id);
                self.notify_monitors(nick, Some(&prefix));
            }
        } else {
            self.try_register(id);
        }
    }

    fn nick_unavailable(&mut self, id: ClientId, nick: &str, reserved: bool) {
        let text = if reserved {
            "Nickname belongs to an account; log in to use it"
        } else {
            "Nickname is already in use"
        };
        self.error(id, ERR_NICKNAMEINUSE, &[nick], text);
    }

    pub(super) fn ping(&mut self, id: ClientId, args: &[String]) {
        let Some(token) = args.first() else {
            return self.error(id, ERR_NOORIGIN, &[], "No origin specified");
        };
        let pong = Message::new("PONG")
            .from(Prefix::server(&self.config.server_name))
            .param(&self.config.server_name)
            .trailing(token);
        let mut reply = self.reply(id);
        reply.message(&pong);
        self.send(id, reply);
    }

    /// Completes registration once `NICK`, `USER`, any `CAP` negotiation and any
    /// login are all done.
    pub(super) fn try_register(&mut self, id: ClientId) {
        let (Some(client), Some(user)) = (self.clients.get(&id), self.identity(id)) else {
            return;
        };
        if user.registered
            || client.negotiating
            || client.account_busy
            || user.nick.is_none()
            || user.user.is_none()
        {
            return;
        }
        // Kept, because a refused nickname leads to another attempt.
        let given = client.password.clone().unwrap_or_default();
        if let Some(expected) = &self.config.password
            && !constant_time_eq(expected.as_bytes(), given.as_bytes())
        {
            self.error(id, ERR_PASSWDMISMATCH, &[], "Password incorrect");
            return self.remove(id, "Bad password", true);
        }
        let own = client.user;
        if let Some(online) = user.account.as_deref().and_then(|a| self.online_as(a)) {
            return self.attach(id, online);
        }
        let nick = user.nick().to_owned();
        let key = irc_lower(&nick);
        let account = user.account.as_deref().map(irc_lower);
        if account.as_ref() != Some(&key) && self.is_account(&nick) {
            self.release_nick(own, &nick);
            if let Some(user) = self.users.get_mut(&own) {
                user.nick = None;
            }
            return self.nick_unavailable(id, &nick, true);
        }
        // An account's nickname is taken only now.
        if let Some(holder) = self.nicks.insert(key, own).filter(|&h| h != own) {
            self.disconnect_user(holder, "Replaced by the account owner");
        }
        if let Some(account) = account {
            self.online.insert(account, own);
        }
        let Some(user) = self.users.get_mut(&own) else {
            return;
        };
        user.registered = true;
        user.signed_on = Utc::now().timestamp();
        user.last_spoke = Instant::now();
        self.registered += 1;
        let prefix = user.prefix();
        info!(id, client = prefix.to_string(), "registered");
        self.notify_monitors(&nick, Some(&prefix));
        self.welcome(id);
        self.send_motd(id);
        self.replay_private(id, false);
        self.grant_operator(id);
    }

    pub(super) fn welcome(&mut self, id: ClientId) {
        let hostmask = self.hostmask(id);

        let Config {
            server_name,
            network,
            ..
        } = &*self.config;
        let version = concat!("relayirc-", env!("CARGO_PKG_VERSION"));
        let created = self.started.format("%Y-%m-%d %H:%M:%S UTC");
        let mut reply = self.reply(id);
        let mut text = |code, text: String| reply.numeric(code, &[], Some(&text));
        text(
            RPL_WELCOME,
            format!("Welcome to the {network} Network, {hostmask}"),
        );
        text(
            RPL_YOURHOST,
            format!("Your host is {server_name}, running version {version}"),
        );
        text(RPL_CREATED, format!("This server was created {created}"));
        // User modes, then channel modes.
        let (owners, history) = (self.registry.is_some(), self.history.is_some());
        let optional = |on: bool, letters: &'static str| if on { letters } else { "" };
        let (a, r) = (optional(owners, "a"), optional(owners, "r"));
        let (d, h) = (optional(history, "D"), optional(history, "H"));
        let modes = format!("{d}{h}I{a}beiklmno{r}stv");
        // Lists, then modes with a parameter always, when set, and never.
        let groups = format!("CHANMODES=I{a}be,k,{h}l,{d}imn{r}st");
        reply.numeric(RPL_MYINFO, &[server_name, version, "io", &modes], None);
        for tokens in [
            vec![
                "CASEMAPPING=rfc1459".to_owned(),
                "CHANTYPES=#".into(),
                "PREFIX=(ov)@+".into(),
                groups,
                format!("CHANLIMIT=#:{MAX_CHANNELS_PER_CLIENT}"),
                format!("MAXLIST=b:{MAX_MASKS},e:{MAX_MASKS},I:{MAX_MASKS}"),
                "EXCEPTS=e".into(),
                "INVEX=I".into(),
                format!("MODES={MAX_MODE_PARAMS}"),
                format!("NETWORK={network}"),
            ],
            vec![
                format!("NICKLEN={MAX_NICK_LEN}"),
                format!("USERLEN={MAX_USER_LEN}"),
                format!("CHANNELLEN={MAX_CHANNEL_LEN}"),
                format!("TOPICLEN={MAX_TOPIC_LEN}"),
                format!("KEYLEN={MAX_KEY_LEN}"),
                format!("KICKLEN={MAX_KICK_LEN}"),
                format!("NAMELEN={MAX_REALNAME_LEN}"),
                format!("AWAYLEN={MAX_AWAY_LEN}"),
                format!("TARGMAX=PRIVMSG:{MAX_TARGETS},NOTICE:{MAX_TARGETS}"),
                format!("MONITOR={MAX_MONITORED}"),
                "UTF8ONLY".into(),
                "WHOX".into(),
            ],
            if history {
                vec![
                    format!("CHATHISTORY={MAX_PAGE}"),
                    "MSGREFTYPES=msgid,timestamp".into(),
                ]
            } else {
                Vec::new()
            },
            // With the size of the largest one accepted, in bytes.
            self.images
                .iter()
                .map(|images| format!("relayirc/IMAGES={}", images.limits.size))
                .chain(
                    self.images
                        .iter()
                        .filter_map(|_| self.config.web_url.as_ref())
                        .map(|url| format!("relayirc/WEB={url}")),
                )
                .chain(self.keys.iter().map(|_| "relayirc/KEYS".into()))
                .chain(self.previews.iter().map(|_| "relayirc/PREVIEWS".into()))
                .collect(),
        ] {
            if tokens.is_empty() {
                continue;
            }
            let tokens: Vec<&str> = tokens.iter().map(String::as_str).collect();
            reply.numeric(RPL_ISUPPORT, &tokens, Some("are supported by this server"));
        }
        self.send(id, reply);
    }

    pub(super) fn send_motd(&mut self, id: ClientId) {
        let mut reply = self.reply(id);
        let title = format!("- {} Message of the day -", self.config.server_name);
        reply.numeric(RPL_MOTDSTART, &[], Some(&title));
        for line in &self.config.motd {
            reply.numeric(RPL_MOTD, &[], Some(&format!("- {line}")));
        }
        reply.numeric(RPL_ENDOFMOTD, &[], Some("End of /MOTD command."));
        self.send(id, reply);
    }
}

/// Compares without revealing, through timing, how much of a guess was right.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let difference = a.iter().zip(b).fold(0, |acc, (x, y)| acc | (x ^ y));
    a.len() == b.len() && std::hint::black_box(difference) == 0
}

// The mask limit keeps a full MODE line within 512 bytes.
const _: () = assert!(MAX_MODE_PARAMS * (MAX_MASK_LEN + 1) + MAX_CHANNEL_LEN + 100 < 512);
