//! Encrypted private conversations. They are with an account, whatever nickname
//! it uses, and once one is encrypted, nothing in it is sent in any other way.
//!
//! Messages wait in a queue until the keys of all devices are there, and leave
//! one at a time, so that they arrive in order.

use super::*;
use crate::keys::Content;

/// In one line, so that it fits 512 bytes.
const PART: usize = 400;
/// Of a message being received, with room for the longest.
const MAX_COPY: usize = 20_000;
/// In case devices keep changing, or the server says so.
const MAX_ATTEMPTS: u8 = 3;
/// As long as a message that is not encrypted.
const MAX_TEXT: usize = 4096;

/// Why the server was asked for the keys of an account.
enum Asked {
    /// To show the user's own devices.
    ToShow,
    /// To write to this account, or to tell our other devices.
    ToWrite(String),
}

struct Listed {
    device: String,
    signing: String,
    /// A key to start with, and its signature.
    start: Option<(String, String)>,
}

struct Waiting {
    to: String,
    /// As in a message that is not encrypted.
    text: String,
    reply: String,
    attempts: u8,
    /// What the server calls it, once it has been sent.
    reference: Option<String>,
}

#[derive(Default)]
pub(super) struct Encryption {
    queue: VecDeque<Waiting>,
    /// Questions about keys that the server has yet to answer, in order.
    asked: VecDeque<Asked>,
    listed: Vec<Listed>,
    /// The devices of accounts other than this one, by case-folded account, as
    /// far as known during this connection.
    devices: HashMap<String, Vec<String>>,
    /// Accounts whose devices were asked for keys since a message was sent.
    fetched: HashSet<String>,
    /// The user wants to encrypt messages to this account from now on.
    wanted: Option<String>,
    /// What came so far of a message.
    incoming: String,
    sent: u64,
}

impl App {
    /// Whether nothing may be sent to this target unless it is encrypted.
    pub(super) fn must_encrypt(&self, target: &str) -> bool {
        // Several targets must not be a way around this.
        let mut names = target.split(',').filter(|name| !name.starts_with('#'));
        if let Some(device) = &self.device {
            // Also while the keys for it are still on their way.
            let wanted = self.encryption.wanted.as_ref();
            return names.any(|name| {
                device.is_encrypted(name) || wanted.is_some_and(|wanted| irc_eq(wanted, name))
            });
        }
        let Some(directory) = &self.data_dir else {
            return false;
        };
        let login = self.login.as_ref().map(|login| &login.account);
        let own = self.account.as_ref().or(login).unwrap_or(&self.nick);
        names.any(|name| keys::was_encrypted(directory, &self.address, own, name))
    }

    /// For display.
    pub fn is_encrypted(&self, buffer: &Buffer) -> bool {
        let device = self.device.as_ref();
        buffer.kind == BufferKind::Query && device.is_some_and(|d| d.is_encrypted(&buffer.name))
    }

    /// Where to tell about a conversation.
    fn place(&self, account: &str) -> usize {
        self.find(account).unwrap_or(self.active)
    }

    /// Goes on without keys, as they can no longer be saved.
    fn lose_keys(&mut self, error: &anyhow::Error) {
        self.device = None;
        self.error(format!("No encryption keys: {error:#}"));
    }

    pub(super) fn encrypt(&mut self, choice: &str) {
        let buffer = self.active_buffer();
        if buffer.kind != BufferKind::Query {
            return self.error("First open a private conversation, with /msg <nick>");
        }
        let name = buffer.name.clone();
        let Some(device) = &mut self.device else {
            return self.error(if self.account.is_none() {
                "Log in first, by starting with --account"
            } else {
                "This device has no encryption keys. See the first window for the reason"
            });
        };
        let encrypted = device.is_encrypted(&name);
        match (choice, encrypted) {
            ("off", true) => match device.set_encrypted(&name, false) {
                Ok(()) => self.error("Messages here are no longer encrypted"),
                Err(error) => self.lose_keys(&error),
            },
            ("off", false) => self.error("Messages here are not encrypted"),
            ("", true) => self.info(self.active, "Messages here are encrypted already"),
            ("", false) if self.is_own_account(&name) => {
                self.error("Messages to yourself cannot be encrypted");
            }
            ("", false) => {
                self.encryption.wanted = Some(name);
                self.work();
            }
            _ => self.usage("/encrypt"),
        }
    }

    /// Puts a message in the queue.
    pub(super) fn say_encrypted(&mut self, target: &str, text: &str, action: bool, reply: &str) {
        let problem = if self.device.is_none() {
            "Not sent: messages here are encrypted, and this device has no keys now"
        } else if target.contains(',') {
            "Encrypted messages can only be sent to one person at a time"
        } else if text.len() > MAX_TEXT {
            "This is too long: a message can have 4096 bytes"
        } else {
            self.encryption.queue.push_back(Waiting {
                to: target.into(),
                text: body(text, action),
                reply: reply.into(),
                attempts: 0,
                reference: None,
            });
            return self.work();
        };
        self.error(problem);
        self.returned = true;
    }

    /// Sends the next message, or asks for what that takes.
    fn work(&mut self) {
        let next = self.encryption.queue.front();
        let busy = next.is_some_and(|next| next.reference.is_some());
        if busy || !self.encryption.asked.is_empty() {
            return;
        }
        // First, as messages may follow right after.
        let wanted = self.encryption.wanted.as_ref();
        let Some(to) = wanted.or(next.map(|next| &next.to)).cloned() else {
            return;
        };
        let (Some(own), Some(device)) = (self.account.clone(), &self.device) else {
            return self.give_up("this device has no keys now");
        };
        for account in [&to, &own] {
            let key = irc_lower(account);
            let devices = self.encryption.devices.get(&key);
            let missing = devices.is_some_and(|d| d.iter().any(|d| device.needs_key(&key, d)));
            let action = match devices {
                None => "LIST",
                Some(devices) if devices.is_empty() && *account == to => {
                    return self.give_up(
                        "they have no device that can read encrypted messages. \
                         They need to log in with RelayIRC's terminal client",
                    );
                }
                Some(_) if !missing => continue,
                Some(_) if !self.encryption.fetched.insert(key.clone()) => {
                    return self.give_up("the keys of a device are missing or wrong");
                }
                Some(_) => "GET",
            };
            self.encryption.asked.push_back(Asked::ToWrite(key));
            return self.send(Message::new("KEYS").param(action).param(account));
        }
        if self.encryption.wanted.take().is_some() {
            self.encryption.fetched.clear();
            self.start_encrypting(&to);
            // The next message may be for someone else.
            return self.work();
        }
        self.send_next(&own);
    }

    fn start_encrypting(&mut self, account: &str) {
        let changed = self.device.as_mut().map(|d| d.set_encrypted(account, true));
        if let Some(Err(error)) = changed {
            return self.lose_keys(&error);
        }
        let text = format!(
            "Messages here are encrypted from now on. The server still sees who writes to whom, and \
             when. Nobody has checked yet that these are really the devices of {account}"
        );
        self.info(self.place(account), text);
    }

    fn send_next(&mut self, own: &str) {
        let (Some(next), Some(device)) = (self.encryption.queue.front_mut(), &mut self.device)
        else {
            return;
        };
        let content = Content {
            from: irc_lower(own),
            to: irc_lower(&next.to),
            device: String::new(),
            text: next.text.clone(),
            reply: next.reply.clone(),
        };
        let mut devices = Vec::new();
        for account in [&content.to, &content.from] {
            let known = self.encryption.devices.get(account).into_iter().flatten();
            devices.extend(known.map(|device| (account.clone(), device.clone())));
        }
        let copies = match device.encrypt(&content, &devices) {
            Ok(copies) => copies,
            Err(error) => return self.give_up(&format!("{error:#}")),
        };
        self.encryption.sent += 1;
        next.attempts += 1;
        let reference = format!("e{}", self.encryption.sent);
        next.reference = Some(reference.clone());
        let to = next.to.clone();
        let part = |device: &str| Message::new("ENCRYPTED").param("PART").param(device);
        for (device, copy) in copies {
            let mut rest = copy.as_str();
            while !rest.is_empty() {
                // It is in ASCII.
                let (head, tail) = rest.split_at(rest.len().min(PART));
                self.send(part(&device).param(head));
                rest = tail;
            }
        }
        let send = Message::new("ENCRYPTED").param("SEND").param(reference);
        self.send(send.param(to));
    }

    /// Drops the wish or the message that cannot be fulfilled, and goes on.
    fn give_up(&mut self, reason: &str) {
        if let Some(account) = self.encryption.wanted.take() {
            let text = format!("Cannot encrypt: {reason}");
            self.note(self.place(&account), LineKind::Error, text);
        } else if let Some(waiting) = self.encryption.queue.pop_front() {
            self.not_sent(&waiting, reason);
        }
        self.encryption.fetched.clear();
        self.encryption.devices.clear();
        if !self.encryption.queue.is_empty() {
            self.work();
        }
    }

    /// With its text, as it is nowhere else any more.
    fn not_sent(&mut self, waiting: &Waiting, reason: &str) {
        let (text, _) = format::read(action(&waiting.text).unwrap_or(&waiting.text));
        let text = format!("Not sent: {reason}. Your message was: {text}");
        self.note(self.place(&waiting.to), LineKind::Error, text);
    }

    /// The connection was lost, and with it all answers.
    pub(super) fn stop_encrypting(&mut self) {
        let lost = std::mem::take(&mut self.encryption);
        self.encryption.sent = lost.sent;
        for waiting in lost.queue {
            let reason = match waiting.reference {
                Some(_) => "the connection was lost, so it may or may not have arrived",
                None => "the connection was lost",
            };
            self.not_sent(&waiting, reason);
        }
    }

    pub(super) fn ask_for_own_devices(&mut self, account: &str) {
        self.encryption.asked.push_back(Asked::ToShow);
        self.send(Message::new("KEYS").param("LIST").param(account));
    }

    pub(super) fn on_listed(&mut self, message: &Message) {
        let arg = |n: usize| message.params.get(n).cloned().unwrap_or_default();
        self.encryption.listed.push(Listed {
            device: arg(2),
            signing: arg(3),
            start: (message.params.len() > 5).then(|| (arg(4), arg(5))),
        });
    }

    pub(super) fn on_list_end(&mut self) {
        let listed = std::mem::take(&mut self.encryption.listed);
        let account = match self.encryption.asked.pop_front() {
            Some(Asked::ToWrite(account)) => account,
            Some(Asked::ToShow) => {
                self.devices = listed.into_iter().map(|l| l.device).collect();
                self.show_devices();
                return self.work();
            }
            None => return,
        };
        let Some(device) = &mut self.device else {
            return self.work();
        };
        let own_name = device.name();
        let first = !device.knows(&account);
        let (mut devices, mut new, mut problems) = (Vec::new(), Vec::new(), Vec::new());
        for listed in listed.into_iter().filter(|l| l.device != own_name) {
            let start = listed.start.as_ref().map(|(k, s)| (k.as_str(), s.as_str()));
            match device.meet(&account, &listed.device, &listed.signing, start) {
                Ok(true) => new.push(listed.device.clone()),
                Ok(false) => {}
                Err(error) => problems.push(format!("{error:#}")),
            }
            devices.push(listed.device);
        }
        self.encryption.devices.insert(account.clone(), devices);
        for problem in problems {
            self.note(self.place(&account), LineKind::Error, problem);
        }
        // There is nothing to compare the first ones with.
        for device in new.iter().filter(|_| !first) {
            self.tell_new_device(&account, device);
        }
        self.work();
    }

    fn tell_new_device(&mut self, account: &str, device: &str) {
        let name = short_name(device);
        let text = if self.is_own_account(account) {
            format!(
                "Your account has a new device, {name}. If it is not yours, change your password"
            )
        } else {
            format!("{account} has a new device, {name}, which can read what you write from now on")
        };
        self.note(self.place(account), LineKind::Error, text);
    }

    /// The server refuses to tell about keys.
    pub(super) fn on_keys_refused(&mut self, reason: &str) {
        self.encryption.listed.clear();
        if let Some(Asked::ToWrite(_)) = self.encryption.asked.pop_front() {
            self.give_up(reason);
        }
    }

    /// The server has not passed on a message.
    pub(super) fn on_encrypted_refused(&mut self, code: &str, reference: &str, reason: &str) {
        let next = self.encryption.queue.front_mut();
        let Some(next) = next.filter(|next| next.reference.as_deref() == Some(reference)) else {
            return;
        };
        if code == "DEVICES_CHANGED" && next.attempts < MAX_ATTEMPTS {
            next.reference = None;
            self.encryption.devices.clear();
            self.encryption.fetched.clear();
            return self.work();
        }
        self.give_up(reason);
    }

    pub(super) fn on_encrypted(&mut self, message: &Message) {
        let arg = |n: usize| message.params.get(n).map_or("", String::as_str);
        match arg(0) {
            "PART" if self.encryption.incoming.len() < MAX_COPY => {
                self.encryption.incoming.push_str(arg(1));
            }
            "MESSAGE" => self.on_copy(message, arg(1), arg(2), arg(3)),
            "SENT" => {
                let is_this = |next: &mut Waiting| next.reference.as_deref() == Some(arg(1));
                let Some(sent) = self.encryption.queue.pop_front_if(is_this) else {
                    return;
                };
                self.encryption.fetched.clear();
                self.is_new(arg(2));
                let index = self.open(&sent.to, BufferKind::Query);
                let nick = self.nick.clone();
                let incoming = Incoming {
                    time: Local::now(),
                    from: &nick,
                    text: &sent.text,
                    notice: false,
                    id: arg(2),
                    reply: &sent.reply,
                    edited: 0,
                    live: true,
                };
                self.show_text(index, &incoming);
                self.buffers[index].told_typing = None;
                self.buffers[index].new_lines = 0;
                self.work();
            }
            _ => {}
        }
    }

    /// A message for this device is complete.
    fn on_copy(&mut self, message: &Message, to: &str, from: &str, device: &str) {
        let copy = std::mem::take(&mut self.encryption.incoming);
        let is_own = self.is_own_account(from);
        let other = if is_own { to } else { from };
        let Some(own) = self.device.as_mut().filter(|own| {
            let for_us = if is_own { from } else { to };
            own.belongs_to(for_us) && is_valid_nick(other)
        }) else {
            return;
        };
        let id = message.tags.iter().find(|tag| tag.key == "msgid");
        let id = id.map(|tag| tag.value.clone()).unwrap_or_default();
        let knew = own.knows(from);
        let received = own.decrypt(from, to, device, &copy);
        let nick = message.prefix.as_ref().map_or(from, |p| p.name.as_str());
        if !is_own && (self.ignores(from) || self.ignores(nick)) {
            return;
        }
        let index = self.open(other, BufferKind::Query);
        let received = match received {
            Ok(received) => received,
            Err(error) => {
                let text = format!("A message from {from} cannot be read: {error:#}");
                return self.note(index, LineKind::Error, text);
            }
        };
        if let Some(error) = &received.problem {
            self.lose_keys(error);
        }
        if received.new_device && knew {
            self.tell_new_device(from, device);
        }
        if !self.must_encrypt(other) {
            // The answer must not give away what was said.
            self.start_encrypting(other);
        }
        if !id.is_empty() && !self.is_new(&id) {
            return;
        }
        self.buffers[index].typing.remove(&irc_lower(nick));
        let name = if is_own {
            self.nick.clone()
        } else {
            from.into()
        };
        let incoming = Incoming {
            time: time_of(message),
            from: &name,
            text: &received.content.text,
            notice: false,
            id: &id,
            reply: &received.content.reply,
            edited: 0,
            live: true,
        };
        self.show_text(index, &incoming);
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{enter, feed, last, sent};
    use super::*;
    use std::path::Path;

    type Keys = Vec<(String, String)>;

    /// What a server knows of a device, and the client that it belongs to.
    struct Known {
        account: &'static str,
        name: String,
        signing: String,
        fallback: (String, String),
        one_time: Keys,
        copy: String,
    }

    /// Just enough of a server for these tests.
    #[derive(Default)]
    struct Server {
        known: Vec<Known>,
        messages: u32,
        /// Everything that it got to see.
        log: String,
    }

    fn client(directory: &Path, name: &str) -> App {
        let identity = Identity {
            nick: name.into(),
            user: name.into(),
            password: None,
            login: None,
            private: true,
            channels: vec![],
            ignored: vec![],
            alerts: vec![],
            muted: vec![],
            monitored: vec![],
            data_dir: Some(directory.into()),
            address: "irc.test:1".into(),
        };
        let mut app = App::new("irc.test", &identity);
        log_in(&mut app, name);
        app.tags = true;
        app
    }

    fn log_in(app: &mut App, name: &str) {
        app.take_outgoing();
        feed(app, &format!(":srv 001 {name} :Welcome"));
        feed(
            app,
            &format!(":srv 005 {name} relayirc/KEYS :are supported"),
        );
        feed(
            app,
            &format!(":srv 900 {name} {name}!u@h {name} :Logged in"),
        );
    }

    impl Server {
        /// Answers the clients, whose accounts these are, until all is quiet.
        fn serve(&mut self, apps: &mut [(&'static str, &mut App)]) {
            let mut quiet = false;
            while !quiet {
                quiet = true;
                for index in 0..apps.len() {
                    for line in sent(apps[index].1) {
                        quiet = false;
                        assert!(line.len() <= 510, "{line}");
                        self.log.push_str(&line);
                        self.answer(apps, index, &line);
                    }
                }
            }
        }

        fn answer(&mut self, apps: &mut [(&'static str, &mut App)], index: usize, line: &str) {
            let account = apps[index].0;
            let own = apps[index].1.device.as_ref().unwrap().name();
            let words: Vec<String> = line.split(' ').map(str::to_owned).collect();
            let words: Vec<&str> = words.iter().map(String::as_str).collect();
            let mut answers = Vec::new();
            match words[..] {
                ["KEYS", "PUBLISH", name, signing, key, signature] => {
                    self.known.retain(|known| known.name != name);
                    self.known.push(Known {
                        account,
                        name: name.into(),
                        signing: signing.into(),
                        fallback: (key.into(), signature.into()),
                        one_time: Vec::new(),
                        copy: String::new(),
                    });
                    answers.push(format!("KEYS COUNT {name} 0"));
                }
                ["KEYS", "ADD", ..] => {
                    let known = self.known.iter_mut().find(|k| k.name == own).unwrap();
                    for pair in words[2..].chunks(2) {
                        known.one_time.push((pair[0].into(), pair[1].into()));
                    }
                }
                ["KEYS", what, of] => {
                    for known in self.known.iter_mut().filter(|k| irc_eq(k.account, of)) {
                        let mut line = format!("KEYS DEVICE {of} {} {}", known.name, known.signing);
                        if what == "GET" {
                            let key = known.one_time.pop().unwrap_or(known.fallback.clone());
                            line += &format!(" {} {}", key.0, key.1);
                        }
                        answers.push(line);
                    }
                    answers.push(format!("KEYS END {of}"));
                }
                ["ENCRYPTED", "PART", device, part] => {
                    let mut known = self.known.iter_mut();
                    known.find(|k| k.name == device).unwrap().copy += part;
                }
                ["ENCRYPTED", "SEND", reference, to] => {
                    let concerned = |k: &&mut Known| {
                        (irc_eq(k.account, to) || k.account == account) && k.name != own
                    };
                    let complete = self
                        .known
                        .iter_mut()
                        .filter(concerned)
                        .all(|known| !known.copy.is_empty());
                    self.messages += 1;
                    for known in self.known.iter_mut().filter(concerned) {
                        let copy = std::mem::take(&mut known.copy);
                        let device = |app: &App| app.device.as_ref().map(keys::Device::name);
                        let mut apps = apps.iter_mut();
                        let app = apps.find(|(_, app)| device(app).as_ref() == Some(&known.name));
                        if let Some((_, app)) = app.filter(|_| complete) {
                            feed(app, &format!(":srv ENCRYPTED PART {copy}"));
                            let id = self.messages;
                            feed(
                                app,
                                &format!(
                                    "@msgid={id} :{account}!u@h ENCRYPTED MESSAGE {to} {account} {own}"
                                ),
                            );
                        }
                    }
                    answers.push(if complete {
                        format!("ENCRYPTED SENT {reference} {}", self.messages)
                    } else {
                        format!("FAIL ENCRYPTED DEVICES_CHANGED {reference} :Changed")
                    });
                }
                _ => {}
            }
            for answer in answers {
                feed(apps[index].1, &format!(":srv {answer}"));
            }
        }
    }

    /// The last line in a conversation, with who said it.
    fn heard(app: &App, with: &str) -> String {
        let line = last(app, app.find(with).unwrap());
        format!("{}: {}", line.from, line.text)
    }

    /// Types something and returns whether anything was to be sent at once.
    fn say(app: &mut App, text: &str) -> bool {
        let before = app.outgoing.len();
        for c in text.chars() {
            app.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE), 10);
        }
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), 10);
        app.outgoing.len() > before
    }

    #[test]
    fn an_encrypted_conversation() {
        let directory = tempfile::tempdir().unwrap();
        let place = |name: &str| directory.path().join(name);
        let mut server = Server::default();
        let mut alice = client(&place("a"), "alice");
        let mut bob = client(&place("b"), "bob");
        let mut phone = client(&place("phone"), "bob");
        server.serve(&mut [
            ("alice", &mut alice),
            ("bob", &mut bob),
            ("bob", &mut phone),
        ]);
        say(&mut alice, "/msg Bob");
        say(&mut alice, "/encrypt");
        // Before the keys are there.
        say(&mut alice, "the first secret");
        say(&mut alice, "/me has another secret");
        let mut all = [
            ("alice", &mut alice),
            ("bob", &mut bob),
            ("bob", &mut phone),
        ];
        server.serve(&mut all);
        for app in [&bob, &phone] {
            assert_eq!(heard(app, "alice"), "alice: has another secret");
            assert!(app.must_encrypt("ALICE"), "the answer is encrypted, too");
            let buffer = &app.buffers[app.find("alice").unwrap()];
            assert!(buffer.lines.iter().any(|l| l.text == "the first secret"));
            assert!(buffer.highlight);
        }
        assert_eq!(heard(&alice, "bob"), "alice: has another secret");

        let long = "a secret of some length ".repeat(160);
        say(&mut bob, "/msg alice");
        say(&mut bob, &format!("/reply alice {long}"));
        let mut all = [
            ("alice", &mut alice),
            ("bob", &mut bob),
            ("bob", &mut phone),
        ];
        server.serve(&mut all);
        let expected = format!("bob: [re alice: has another secret] {}", long.trim_end());
        assert_eq!(heard(&alice, "bob"), expected);
        assert_eq!(
            heard(&phone, "alice"),
            expected,
            "on the other device as well"
        );

        // Bob gets another device, which is announced and gets messages.
        let mut tablet = client(&place("tablet"), "bob");
        server.serve(&mut [("bob", &mut tablet)]);
        say(&mut alice, "the last secret");
        let mut all = [
            ("alice", &mut alice),
            ("bob", &mut bob),
            ("bob", &mut phone),
            ("bob", &mut tablet),
        ];
        server.serve(&mut all);
        assert_eq!(heard(&tablet, "alice"), "alice: the last secret");
        let buffer = &alice.buffers[alice.find("bob").unwrap()];
        let told = |l: &&Line| l.text.contains("has a new device");
        assert_eq!(buffer.lines.iter().filter(told).count(), 1);
        assert!(!server.log.contains("secret") && !server.log.contains("PRIVMSG"));
    }

    #[test]
    fn nothing_is_sent_unencrypted() {
        let directory = tempfile::tempdir().unwrap();
        let place = |name: &str| directory.path().join(name);
        let mut server = Server::default();
        let mut alice = client(&place("a"), "alice");
        let mut bob = client(&place("b"), "bob");
        server.serve(&mut [("alice", &mut alice), ("bob", &mut bob)]);
        feed(&mut alice, ":bob!u@h PRIVMSG alice :plain");
        assert_eq!(heard(&alice, "bob"), "bob: plain");
        say(&mut alice, "/msg bob");
        say(&mut alice, "/encrypt");
        server.serve(&mut [("alice", &mut alice), ("bob", &mut bob)]);
        assert!(alice.is_encrypted(alice.active_buffer()));
        feed(&mut alice, "@msgid=x1 :bob!u@h PRIVMSG alice :plain");
        assert!(heard(&alice, "bob").contains("was not encrypted"));

        // Neither by several targets, nor as a change, nor in a search.
        alice.tags = true;
        alice.edits = true;
        alice.searches = true;
        assert!(!say(&mut alice, "/msg carol,bob secret"));
        alice.input = Input::default();
        say(&mut alice, "/msg bob");
        feed(&mut alice, "@msgid=x2 :alice!u@h PRIVMSG bob :mine");
        assert!(!say(&mut alice, "/edit secret"));
        assert!(!say(&mut alice, "/search secret"));

        // The conversation stays with the account, whatever its nickname.
        feed(&mut alice, ":bob!u@h NICK robert");
        assert!(alice.find("bob").is_some() && alice.find("robert").is_none());

        // With the connection lost, the text is shown again.
        assert!(say(&mut alice, "secret one"));
        alice.on_closed("gone");
        let buffer = &alice.buffers[alice.find("bob").unwrap()];
        assert!(
            buffer
                .lines
                .iter()
                .any(|l| l.text.ends_with("Your message was: secret one"))
        );

        // A second program cannot have the keys, but knows what to do.
        alice.on_connected();
        log_in(&mut alice, "alice");
        let mut second = client(&place("a"), "alice");
        assert!(second.device.is_none());
        assert!(!say(&mut second, "/msg BOB secret"));
        assert!(last(&second, second.active).text.contains("no keys"));
        second.input = Input::default();
        assert_eq!(
            enter(&mut second, "/msg carol hello"),
            ["PRIVMSG carol :hello"]
        );

        say(&mut alice, "/encrypt off");
        sent(&mut alice);
        assert_eq!(enter(&mut alice, "hello"), ["PRIVMSG bob :hello"]);
    }

    #[test]
    fn when_it_is_not_possible() {
        let directory = tempfile::tempdir().unwrap();
        let mut server = Server::default();
        let mut alice = client(directory.path(), "alice");
        server.serve(&mut [("alice", &mut alice)]);
        assert!(!say(&mut alice, "/encrypt"));
        say(&mut alice, "/msg bob");
        say(&mut alice, "/encrypt");
        server.serve(&mut [("alice", &mut alice)]);
        assert!(heard(&alice, "bob").contains("no device"));
        assert!(!alice.must_encrypt("bob"), "it has not begun");

        say(&mut alice, "/encrypt");
        say(&mut alice, "not for everyone");
        server.serve(&mut [("alice", &mut alice)]);
        assert!(heard(&alice, "bob").contains("not for everyone"));
        assert!(!server.log.contains("everyone"), "{}", server.log);

        // A server that always finds something wrong, and one that says nonsense.
        let mut bob = client(&directory.path().join("b"), "bob");
        server.serve(&mut [("bob", &mut bob)]);
        say(&mut alice, "/encrypt");
        server.serve(&mut [("alice", &mut alice), ("bob", &mut bob)]);
        say(&mut alice, "secret");
        let mut refused = 0;
        loop {
            let lines = sent(&mut alice);
            if lines.is_empty() {
                break;
            }
            for line in lines {
                if let Some(rest) = line.strip_prefix("ENCRYPTED SEND ") {
                    let reference = rest.split(' ').next().unwrap();
                    refused += 1;
                    let code = "FAIL ENCRYPTED DEVICES_CHANGED";
                    feed(&mut alice, &format!(":srv {code} {reference} :Changed"));
                } else {
                    server.answer(&mut [("alice", &mut alice)], 0, &line);
                }
            }
        }
        assert_eq!(refused, MAX_ATTEMPTS);
        assert!(heard(&alice, "bob").contains("Your message was: secret"));
        for odd in [
            "ENCRYPTED",
            "ENCRYPTED MESSAGE",
            "ENCRYPTED PART",
            "ENCRYPTED SENT",
            "ENCRYPTED MESSAGE alice bob x",
            "KEYS END",
            "KEYS DEVICE",
            "FAIL ENCRYPTED",
            "FAIL KEYS X GET",
        ] {
            feed(&mut alice, &format!(":srv {odd}"));
        }
        assert!(heard(&alice, "bob").contains("cannot be read"));
    }
}
