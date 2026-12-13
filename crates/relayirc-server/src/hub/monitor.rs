//! `MONITOR`: telling clients when certain people come and go, without sharing
//! a channel with them.

use super::*;
use relayirc_proto::is_valid_nick;

/// Nicknames per connection.
pub const MAX_MONITORED: usize = 100;
/// Space for names in one line, which must fit 512 bytes.
const NAMES_LEN: usize = 350;

/// Adds one or more lines that list names.
fn list(reply: &mut Reply, code: u16, names: &[String]) {
    let mut line = String::new();
    for name in names {
        if !line.is_empty() && line.len() + name.len() >= NAMES_LEN {
            reply.numeric(code, &[], Some(&line));
            line.clear();
        }
        if !line.is_empty() {
            line.push(',');
        }
        line.push_str(name);
    }
    if !line.is_empty() {
        reply.numeric(code, &[], Some(&line));
    }
}

impl Hub {
    /// `MONITOR + a,b`, `- a,b`, `C` to clear, `L` to list, `S` for who is online.
    pub(super) fn monitor(&mut self, id: ClientId, args: &[String]) {
        let Some(action) = args.first() else {
            return self.need_more_params(id, "MONITOR");
        };
        let names = args.get(1).map_or("", String::as_str).split(',');
        let names: Vec<&str> = names.filter(|name| is_valid_nick(name)).collect();
        match action.to_ascii_uppercase().as_str() {
            "+" => self.start_monitoring(id, &names),
            "-" => {
                for name in names {
                    self.stop_monitoring(id, &irc_lower(name));
                }
            }
            "C" => self.clear_monitoring(id),
            "L" => {
                let mut reply = self.reply(id);
                list(&mut reply, RPL_MONLIST, &self.monitored(id));
                reply.numeric(RPL_ENDOFMONLIST, &[], Some("End of MONITOR list"));
                self.send(id, reply);
            }
            "S" => self.show_monitored(id, &self.monitored(id)),
            _ => {}
        }
    }

    fn monitored(&self, id: ClientId) -> Vec<String> {
        let client = self.clients.get(&id);
        let names = client.into_iter().flat_map(|c| c.monitoring.values());
        names.cloned().collect()
    }

    fn start_monitoring(&mut self, id: ClientId, names: &[&str]) {
        let Some(client) = self.clients.get_mut(&id) else {
            return;
        };
        let (mut added, mut refused) = (Vec::new(), Vec::new());
        for &name in names {
            let key = irc_lower(name);
            if client.monitoring.contains_key(&key) {
                continue;
            }
            if client.monitoring.len() >= MAX_MONITORED {
                refused.push(name);
                continue;
            }
            client.monitoring.insert(key.clone(), name.into());
            self.monitors.entry(key).or_default().insert(id);
            added.push(name.to_owned());
        }
        self.show_monitored(id, &added);
        if !refused.is_empty() {
            let limit = MAX_MONITORED.to_string();
            let text = "Monitor list is full.";
            self.error(id, ERR_MONLISTFULL, &[&limit, &refused.join(",")], text);
        }
    }

    fn stop_monitoring(&mut self, id: ClientId, key: &str) {
        if let Some(client) = self.clients.get_mut(&id) {
            client.monitoring.remove(key);
        }
        if let Some(watchers) = self.monitors.get_mut(key) {
            watchers.remove(&id);
            if watchers.is_empty() {
                self.monitors.remove(key);
            }
        }
    }

    pub(super) fn clear_monitoring(&mut self, id: ClientId) {
        let client = self.clients.get(&id);
        let keys: Vec<String> = client
            .into_iter()
            .flat_map(|c| c.monitoring.keys().cloned())
            .collect();
        for key in keys {
            self.stop_monitoring(id, &key);
        }
    }

    fn show_monitored(&mut self, id: ClientId, names: &[String]) {
        let (mut online, mut offline) = (Vec::new(), Vec::new());
        for name in names {
            match self.find_user(name).and_then(|user| self.users.get(&user)) {
                Some(user) => online.push(user.prefix().to_string()),
                None => offline.push(name.clone()),
            }
        }
        let mut reply = self.reply(id);
        list(&mut reply, RPL_MONONLINE, &online);
        list(&mut reply, RPL_MONOFFLINE, &offline);
        self.send(id, reply);
    }

    /// Tells those monitoring a nickname that it is in use, or no longer.
    pub(super) fn notify_monitors(&mut self, nick: &str, online: Option<&Prefix>) {
        let Some(watchers) = self.monitors.get(&irc_lower(nick)) else {
            return;
        };
        let (code, name) = match online {
            Some(prefix) => (RPL_MONONLINE, prefix.to_string()),
            None => (RPL_MONOFFLINE, nick.to_owned()),
        };
        for id in watchers.iter().copied().collect::<Vec<_>>() {
            self.numeric(id, code, &[], Some(&name));
        }
    }

    /// Adds those who monitor a user and want to know more than whether they are
    /// online.
    pub(super) fn with_monitors(&self, user: UserId, mut audience: Vec<ClientId>) -> Vec<ClientId> {
        let nick = self.users.get(&user).map(User::nick);
        let watchers = nick.and_then(|nick| self.monitors.get(&irc_lower(nick)));
        let watchers = watchers.into_iter().flatten().copied();
        for id in self.with_cap(watchers, |caps| caps.extended_monitor) {
            if !audience.contains(&id) {
                audience.push(id);
            }
        }
        audience
    }
}
