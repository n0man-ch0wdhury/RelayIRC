//! Several servers side by side, each with an [`App`] of its own. Like those,
//! without I/O: the event loop has a connection for each, in the same order.

use std::path::PathBuf;

use anyhow::{Context, Result, bail, ensure};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use relayirc_proto::{is_valid_channel, is_valid_nick};

use crate::app::{App, Identity, Login, Request};
use crate::link::Target;
use crate::net::Address;

/// What `ircs://nick@host:port/channel,channel?login&ca=file` says.
#[derive(Debug)]
pub struct Place {
    pub target: Target,
    pub nick: Option<String>,
    pub channels: Vec<String>,
    /// Log in to the account with this nickname.
    pub login: bool,
}

impl Place {
    /// Without `irc://`, TLS is used.
    pub fn parse(url: &str) -> Result<Self> {
        let (tls, rest) = match url.split_once("://") {
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("ircs") => (true, rest),
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("irc") => (false, rest),
            Some((scheme, _)) => bail!("use irc:// or ircs:// and not {scheme}://"),
            None => (true, url),
        };
        let (rest, options) = rest.split_once('?').unwrap_or((rest, ""));
        let (host, channels) = rest.split_once('/').unwrap_or((rest, ""));
        let (nick, host) = match host.rsplit_once('@') {
            Some((nick, host)) => (Some(nick.to_owned()), host),
            None => (None, host),
        };
        if let Some(nick) = &nick {
            // Not repeated, as it may hold a password.
            ensure!(is_valid_nick(nick), "only a nickname can be before the '@'");
        }
        let address = Address::parse(host, if tls { 6697 } else { 6667 })?;
        ensure!(
            !address
                .host
                .contains(|c: char| c.is_whitespace() || c == '#'),
            "'{}' is not a valid host name",
            address.host
        );
        let channels: Vec<String> = channels
            .split(',')
            .filter(|name| !name.is_empty())
            .map(|name| {
                let name = name.strip_prefix("%23").unwrap_or(name);
                format!("#{}", name.strip_prefix('#').unwrap_or(name))
            })
            .collect();
        for channel in &channels {
            ensure!(
                is_valid_channel(channel),
                "'{channel}' is not a valid channel name"
            );
        }
        let (mut login, mut ca_file) = (false, None);
        for option in options.split('&').filter(|option| !option.is_empty()) {
            match option.split_once('=') {
                None if option == "login" => login = true,
                Some(("ca", file)) if tls && !file.is_empty() => {
                    ca_file = Some(PathBuf::from(file));
                }
                _ => bail!("unknown option '{option}'"),
            }
        }
        Ok(Self {
            target: Target {
                address,
                tls,
                ca_file,
            },
            nick,
            channels,
            login,
        })
    }

    /// Whether a password can be sent there without being overheard.
    fn is_private(&self) -> bool {
        self.target.tls || self.target.address.is_local()
    }
}

/// What the event loop has to do about its connections.
#[derive(Debug)]
pub enum Change {
    /// Connect to this, after all others.
    Added(Target),
    /// Drop this one, once what it has to send is sent.
    Removed(usize),
}

pub struct Servers {
    apps: Vec<App>,
    addresses: Vec<Address>,
    active: usize,
    /// The terminal has the focus, as far as it tells.
    focused: bool,
    /// What other servers are told, except for passwords and channels.
    identity: Identity,
}

impl Servers {
    /// `identity` is the one for the first server.
    pub fn new(app: App, address: Address, identity: Identity) -> Self {
        Self {
            apps: vec![app],
            addresses: vec![address],
            active: 0,
            focused: true,
            identity: Identity {
                // These are for the first server and nobody else.
                password: None,
                login: None,
                channels: Vec::new(),
                ..identity
            },
        }
    }

    pub fn apps(&self) -> &[App] {
        &self.apps
    }

    pub fn apps_mut(&mut self) -> &mut [App] {
        &mut self.apps
    }

    pub fn active(&self) -> usize {
        self.active
    }

    pub fn active_app(&mut self) -> &mut App {
        &mut self.apps[self.active]
    }

    /// The name to log in with, if this can be added.
    pub fn check(&self, place: &Place, login: bool) -> Result<String> {
        let address = &place.target.address;
        let known =
            |a: &Address| a.port == address.port && a.host.eq_ignore_ascii_case(&address.host);
        ensure!(
            !self.addresses.iter().any(known),
            "{} port {} is already one of your servers",
            address.host,
            address.port
        );
        ensure!(
            !login || place.is_private(),
            "use ircs:// to log in, or your password could be read on the way"
        );
        Ok(place.nick.as_ref().unwrap_or(&self.identity.nick).clone())
    }

    /// Adds a server that is yet to be connected to. `password` is that of the
    /// account with our nickname.
    pub fn add(&mut self, place: Place, password: Option<String>) -> Result<Target> {
        let nick = self.check(&place, password.is_some())?;
        let host = &place.target.address.host;
        let name = match self.apps.iter().any(|app| app.server == *host) {
            true => place.target.address.to_string(),
            false => host.clone(),
        };
        let identity = Identity {
            login: password.map(|password| Login {
                account: nick.clone(),
                password,
            }),
            private: place.is_private(),
            channels: place.channels,
            address: place.target.address.to_string(),
            nick,
            ..self.identity.clone()
        };
        let mut app = App::offline(&name, &identity);
        app.set_preferences(self.apps[self.active].preferences());
        app.leave();
        self.apps.push(app);
        self.addresses.push(place.target.address.clone());
        Ok(place.target)
    }

    fn show(&mut self, index: usize, buffer: usize) {
        self.apps[self.active].leave();
        self.active = index;
        self.apps[index].enter(buffer, self.focused);
    }

    pub fn focus(&mut self, focused: bool) {
        self.focused = focused;
        self.active_app().focus(focused);
    }

    /// `page` is as for [`App::on_key`].
    pub fn on_key(&mut self, key: KeyEvent, page: usize) -> Option<Change> {
        if key.kind != KeyEventKind::Release
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && self.apps.len() > 1
        {
            // Past the last conversation of a server is the first of the next.
            let app = &self.apps[self.active];
            let count = self.apps.len();
            match key.code {
                KeyCode::Char('n') if app.active + 1 == app.buffers.len() => {
                    self.show((self.active + 1) % count, 0);
                    return None;
                }
                KeyCode::Char('p') if app.active == 0 => {
                    let previous = (self.active + count - 1) % count;
                    self.show(previous, self.apps[previous].buffers.len() - 1);
                    return None;
                }
                _ => {}
            }
        }
        self.active_app().on_key(key, page);
        if key.code == KeyCode::Enter && self.apps.len() > 1 {
            let preferences = self.active_app().preferences();
            for app in &mut self.apps {
                app.set_preferences(preferences.clone());
            }
        }
        match self.active_app().take_request()? {
            Request::Quit(reason) => {
                for (index, app) in self.apps.iter_mut().enumerate() {
                    if index != self.active {
                        app.quit(&reason);
                    }
                }
                None
            }
            Request::Connect(url, password) => match self.connect(&url, password) {
                Ok(target) => {
                    self.show(self.apps.len() - 1, 0);
                    Some(Change::Added(target))
                }
                Err(error) => {
                    self.active_app().error(format!("{error:#}"));
                    None
                }
            },
            Request::Disconnect(_) if self.apps.len() == 1 => {
                let text = "This is your only server. /quit to leave";
                self.active_app().error(text);
                None
            }
            Request::Disconnect(reason) => {
                self.active_app().say_goodbye(&reason);
                Some(Change::Removed(self.active))
            }
        }
    }

    fn connect(&mut self, url: &str, password: String) -> Result<Target> {
        let place = Place::parse(url)?;
        let password = Some(password).filter(|password| !password.is_empty());
        if place.login {
            password
                .as_ref()
                .context("enter the password after the address")?;
        }
        self.add(place, password)
    }

    /// Forgets a server, and returns what it was still to be sent.
    pub fn remove(&mut self, index: usize) -> App {
        let removed = self.apps.remove(index);
        self.addresses.remove(index);
        if index < self.active {
            self.active -= 1;
        } else if index == self.active {
            self.active = index.saturating_sub(1);
            let app = &mut self.apps[self.active];
            app.enter(app.active, self.focused);
        }
        removed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use relayirc_proto::Message;

    fn servers() -> Servers {
        let identity = Identity {
            nick: "me".into(),
            user: "me".into(),
            password: Some("server secret".into()),
            login: Some(Login {
                account: "me".into(),
                password: "account secret".into(),
            }),
            private: true,
            channels: vec!["#c".into()],
            ignored: vec!["troll".into()],
            alerts: vec![],
            muted: vec![],
            monitored: vec![],
            data_dir: None,
            address: "irc.test:6667".into(),
        };
        let address = Address::parse("one.test", 6667).unwrap();
        let mut servers = Servers::new(App::new("one.test", &identity), address, identity);
        feed(&mut servers, 0, ":s 001 me :Welcome");
        feed(&mut servers, 0, ":me!u@h JOIN #c");
        sent(&mut servers, 0);
        servers
    }

    fn feed(servers: &mut Servers, index: usize, line: &str) {
        servers.apps[index].on_message(&Message::parse(line).unwrap());
    }

    fn sent(servers: &mut Servers, index: usize) -> Vec<String> {
        let messages = servers.apps[index].take_outgoing();
        let lines = messages.iter().map(|m| m.encode().unwrap());
        lines.map(|line| line.trim_end().to_owned()).collect()
    }

    fn enter(servers: &mut Servers, text: &str) -> Option<Change> {
        servers.active_app().on_paste(text);
        servers.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), 10)
    }

    fn ctrl(servers: &mut Servers, c: char) -> (usize, usize) {
        servers.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL), 10);
        (servers.active, servers.active_app().active)
    }

    fn last(servers: &mut Servers) -> String {
        let app = servers.active_app();
        app.buffers[app.active].lines.back().unwrap().text.clone()
    }

    #[test]
    fn places() {
        let place = Place::parse("ircs://bob@irc.test:7000/a,#b,%23c?login&ca=/x/y.pem").unwrap();
        assert_eq!(
            place.target.address,
            Address::parse("irc.test:7000", 1).unwrap()
        );
        assert_eq!(place.nick.as_deref(), Some("bob"));
        assert_eq!(place.channels, ["#a", "#b", "#c"]);
        assert!(place.login && place.target.tls);
        assert_eq!(place.target.ca_file, Some("/x/y.pem".into()));

        let port = |url| {
            Place::parse(url)
                .map(|p| (p.target.tls, p.target.address.port))
                .ok()
        };
        assert_eq!(
            port("irc.test"),
            Some((true, 6697)),
            "TLS unless told otherwise"
        );
        assert_eq!(port("IRC://irc.test/"), Some((false, 6667)));
        assert_eq!(port("ircs://[::1]:1"), Some((true, 1)));
        for wrong in [
            "",
            "https://irc.test",
            "ircs://a:secret@irc.test",
            "irc.test#c",
            "irc.test/a b",
            "irc.test?x",
            "irc://irc.test?ca=x",
        ] {
            assert!(Place::parse(wrong).is_err(), "{wrong}");
        }
        let error = Place::parse("ircs://a:secret@irc.test").unwrap_err();
        assert!(!format!("{error:#}").contains("secret"));
    }

    #[test]
    fn another_server_gets_no_passwords_of_the_first() {
        let mut servers = servers();
        assert!(matches!(
            enter(&mut servers, "/connect ircs://you@two.test/d"),
            Some(Change::Added(target)) if target.address.port == 6697
        ));
        assert_eq!(servers.active, 1);
        assert!(sent(&mut servers, 1).is_empty(), "not connected yet");
        servers.apps[1].on_connected();
        let lines = sent(&mut servers, 1);
        assert_eq!(lines, ["CAP LS 302", "NICK you", "USER me 0 * :me"]);
        feed(&mut servers, 1, ":s CAP * LS :sasl");
        assert_eq!(sent(&mut servers, 1), ["CAP END"], "no login");
        feed(&mut servers, 1, ":s 001 you :Welcome");
        feed(&mut servers, 1, ":s 376 you :End");
        assert!(sent(&mut servers, 1).contains(&"JOIN #d".to_owned()));
    }

    #[test]
    fn logging_in_to_another_server() {
        let mut servers = servers();
        assert!(enter(&mut servers, "/connect irc://two.test secret").is_none());
        assert!(last(&mut servers).contains("use ircs://"));
        assert!(enter(&mut servers, "/connect two.test?login").is_none());
        assert!(last(&mut servers).contains("enter the password"));
        servers.active_app().on_paste("/connect two.test secret");
        assert_eq!(
            servers.active_app().input.displayed().0,
            "/connect two.test ******"
        );
        assert!(enter(&mut servers, "").is_some());
        servers.apps[1].on_connected();
        sent(&mut servers, 1);
        feed(&mut servers, 1, ":s CAP * LS :sasl");
        assert_eq!(sent(&mut servers, 1), ["CAP REQ :sasl"]);
    }

    #[test]
    fn moving_between_servers() {
        let mut servers = servers();
        enter(&mut servers, "/connect two.test");
        assert_eq!(ctrl(&mut servers, 'n'), (0, 0));
        assert_eq!(ctrl(&mut servers, 'n'), (0, 1));
        assert_eq!(ctrl(&mut servers, 'n'), (1, 0));
        assert_eq!(ctrl(&mut servers, 'p'), (0, 1));
        servers.active_app().on_paste("draft");
        ctrl(&mut servers, 'n');
        assert_eq!(servers.active_app().input.text, "", "it stays where it was");

        // Out of sight, although it is the active conversation there.
        feed(&mut servers, 0, ":bob!u@h PRIVMSG #c :hi me");
        assert_eq!(servers.apps[0].buffers[1].unread, 1);
        assert!(servers.apps[0].buffers[1].highlight);
        ctrl(&mut servers, 'p');
        assert_eq!(servers.active_app().input.text, "draft");
        assert_eq!(servers.apps[0].buffers[1].unread, 0);
        feed(&mut servers, 0, ":troll!u@h PRIVMSG #c :hi me");
        feed(&mut servers, 0, ":bob!u@h PRIVMSG #c :hi me");
        assert_eq!(servers.apps[0].buffers[1].unread, 0);
    }

    #[test]
    fn preferences_are_the_same_everywhere() {
        let mut servers = servers();
        enter(&mut servers, "/bell on");
        enter(&mut servers, "/connect two.test");
        enter(&mut servers, "/alert crab");
        assert!(servers.apps[1].bell);
        servers.focus(true);
        feed(&mut servers, 0, ":bob!u@h PRIVMSG #c :a crab");
        assert!(
            servers.apps[0].take_bell(),
            "the user looks at another server"
        );
        assert!(servers.apps[0].buffers[1].highlight);
    }

    #[test]
    fn leaving_servers() {
        let mut servers = servers();
        assert!(enter(&mut servers, "/disconnect").is_none());
        assert!(last(&mut servers).contains("only server"));
        assert!(sent(&mut servers, 0).is_empty());
        enter(&mut servers, "/connect irc://two.test");
        assert!(enter(&mut servers, "/connect irc://TWO.test").is_none());
        assert!(last(&mut servers).contains("already"));
        enter(&mut servers, "/connect irc://two.test:7");
        assert_eq!(servers.apps[2].server, "two.test:7");
        assert!(matches!(
            enter(&mut servers, "/disconnect bye"),
            Some(Change::Removed(2))
        ));
        let messages = servers.remove(2).take_outgoing();
        assert_eq!(messages[0].encode().unwrap(), "QUIT :bye\r\n");
        assert_eq!((servers.active, servers.apps.len()), (1, 2));

        enter(&mut servers, "/quit good night");
        assert!(servers.active_app().should_quit);
        assert_eq!(sent(&mut servers, 0), ["QUIT :good night"]);
    }
}
