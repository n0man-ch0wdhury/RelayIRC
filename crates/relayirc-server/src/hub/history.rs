//! Recording channel messages and replaying them to members who were away.

use relayirc_proto::PrefixRef;

use super::*;
use crate::history::{Entry, Settings, micros};

/// Clients are asked to confirm what they received at most this often.
pub(super) const RECEIPT_INTERVAL: Duration = Duration::from_secs(1);
/// And at least this often, even if there was nothing to receive.
const RECEIPT_REFRESH: Duration = Duration::from_secs(3600);

impl Hub {
    /// Enables history. `newest` is the highest message ID in use.
    pub fn use_history(&mut self, history: History, newest: MessageId) {
        self.history = Some(history);
        self.last_message = newest;
    }

    /// The current time in microseconds, or a little more if that is taken.
    pub(super) fn next_message_id(&mut self) -> MessageId {
        self.last_message = Utc::now().timestamp_micros().max(self.last_message + 1);
        self.last_message
    }

    /// Applies what was chosen for a channel earlier, or the server's defaults.
    pub(super) fn apply_settings(&self, key: &str, channel: &mut Channel) {
        if let Some(history) = &self.history {
            let settings = history.settings(key).unwrap_or(Settings {
                retention: self.config.history,
                until_seen: self.config.history_until_seen,
            });
            channel.retention = settings.retention;
            channel.modes.until_seen = settings.until_seen;
        }
    }

    /// Remembers a channel's `H` and `D` modes after an operator changed them.
    pub(super) fn save_settings(&mut self, id: ClientId, key: &str) {
        let (Some(history), Some(channel)) = (&mut self.history, self.channels.get(key)) else {
            return;
        };
        let settings = Settings {
            retention: channel.retention,
            until_seen: channel.modes.until_seen,
        };
        if !history.set_settings(key, settings, Utc::now().timestamp_micros()) {
            let text = "Too many channels have settings of their own; \
                        this one's will be lost when the channel empties";
            self.server_notice(id, text);
        }
    }

    /// Keeps a channel message for members who are away.
    pub(super) fn record(
        &mut self,
        sender: ClientId,
        id: MessageId,
        command: &str,
        key: &str,
        text: &str,
    ) {
        let source = self.hostmask(sender);
        let (Some(history), Some(channel)) = (&mut self.history, self.channels.get(key)) else {
            return;
        };
        if let Some(retention) = channel.retention {
            let entry = Entry {
                id,
                source,
                command: command.into(),
                text: text.into(),
                expires: id.saturating_add(micros(retention)),
                until_seen: channel.modes.until_seen,
            };
            history.record(key, entry);
        }
    }

    /// Asks logged-in clients to confirm the kept messages they were sent.
    ///
    /// The `PING` goes through the same queue as the messages, and clients
    /// answer in order, so its `PONG` proves that everything before it arrived.
    pub(super) fn request_receipts(&mut self) {
        let Some(history) = &self.history else {
            return;
        };
        let now = Utc::now().timestamp_micros();
        let due: Vec<ClientId> = self
            .clients
            .iter()
            .filter(|(_, client)| {
                let newer = |key: &String| history.newest(key) > client.confirmed;
                client.account.is_some()
                    && client.confirmed >= client.asked
                    // Occasionally without a reason, so that members of a quiet
                    // channel do not look long gone.
                    && (client.channels.iter().any(newer)
                        || now - client.confirmed > micros(RECEIPT_REFRESH))
            })
            .map(|(&id, _)| id)
            .collect();
        for id in due {
            self.request_receipt(id);
        }
    }

    fn request_receipt(&mut self, id: ClientId) {
        let now = self.next_message_id();
        if let Some(client) = self.clients.get_mut(&id) {
            client.asked = now;
            self.deliver(id, format!("PING :{now}\r\n").into());
        }
    }

    /// Handles `PONG`. Answers to the watchdog's `PING` carry no ID.
    pub(super) fn receipt(&mut self, id: ClientId, args: &[String]) {
        let confirmed = args.last().and_then(|token| token.parse().ok());
        if let (Some(confirmed), Some(client)) = (confirmed, self.clients.get_mut(&id))
            && client.confirmed < confirmed
            && confirmed <= client.asked
        {
            client.confirmed = confirmed;
            client.replayed.retain(|_, sent| *sent > confirmed);
        }
    }

    /// Stores how far a logged-in client has read in each of its channels.
    pub(super) fn save_position(&mut self, id: ClientId) {
        let (Some(history), Some(client)) = (&mut self.history, self.clients.get(&id)) else {
            return;
        };
        if let Some(account) = &client.account {
            let account = irc_lower(account);
            for key in &client.channels {
                if !client.replayed.contains_key(key) {
                    history.mark_seen(key, &account, client.confirmed);
                }
            }
        }
    }

    pub(super) fn sweep_history(&mut self) {
        if self.history.is_none() {
            return;
        }
        let ids: Vec<ClientId> = self.clients.keys().copied().collect();
        for id in ids {
            self.save_position(id);
        }
        if let Some(history) = &mut self.history {
            let now = Utc::now().timestamp_micros();
            // Registered channels keep their settings for as long as they exist.
            let registered = |key: &str| {
                let registry = self.registry.as_ref();
                registry.is_some_and(|registry| registry.is_registered(key))
            };
            history.sweep(now, |key| {
                self.channels.contains_key(key) || registered(key)
            });
        }
    }

    /// Makes a logged-in client's account a reader of a channel it is in. If it
    /// already was, sends what it has missed.
    pub(super) fn replay_missed(&mut self, id: ClientId, key: &str) {
        let now = self.next_message_id();
        let (Some(history), Some(channel), Some(client)) = (
            &mut self.history,
            self.channels.get(key),
            self.clients.get_mut(&id),
        ) else {
            return;
        };
        let Some(account) = client.account.as_deref().map(irc_lower) else {
            return;
        };
        history.add_reader(key, &account, now);
        let missed = history.missed(key, &account, now);
        if missed.is_empty() {
            return;
        }

        let caps = client.caps;
        // Unique, as nobody is sent the same message twice at once.
        let batch = format!("history{}", missed[0].id);
        let server = Prefix::server(&self.config.server_name);
        let mut lines = String::new();
        let mut push = |message: Message| match message.encode() {
            Ok(line) => lines.push_str(&line),
            Err(error) => warn!(%error, "dropped unencodable history"),
        };
        if caps.batch {
            push(
                Message::new("BATCH")
                    .from(server.clone())
                    .param(format!("+{batch}"))
                    .param("chathistory")
                    .param(&channel.name),
            );
        }
        for entry in missed {
            push(replayed(entry, &channel.name, caps, &batch));
        }
        if caps.batch {
            push(
                Message::new("BATCH")
                    .from(server)
                    .param(format!("-{batch}")),
            );
        }
        client.replayed.insert(key.into(), now);
        self.deliver(id, lines.into());
        self.request_receipt(id);
    }

    /// Ends an account's interest in a channel, unless another of its sessions
    /// is still there.
    pub(super) fn stop_reading(&mut self, id: ClientId, key: &str) {
        let Some(account) = self.clients.get(&id).and_then(|c| c.account.as_deref()) else {
            return;
        };
        let account = irc_lower(account);
        let elsewhere = self.member_ids(key).into_iter().any(|member| {
            member != id && self.clients.get(&member).is_some_and(|c| c.owns(&account))
        });
        if !elsewhere && let Some(history) = &mut self.history {
            history.remove_reader(key, &account);
        }
    }
}

fn replayed(entry: &Entry, channel: &str, caps: Caps, batch: &str) -> Message {
    let time = DateTime::from_timestamp_micros(entry.id).unwrap_or_default();
    let source = PrefixRef::parse(&entry.source);
    let mut message = Message::new(&entry.command).param(channel);
    message.prefix = Some(Prefix {
        name: source.name.into(),
        user: source.user.map(Into::into),
        host: source.host.map(Into::into),
    });
    if caps.batch {
        message.tags.push(Tag::new("batch", batch));
    }
    if caps.message_tags {
        message.tags.push(Tag::new("msgid", entry.id.to_string()));
    }
    if caps.server_time {
        let time = time.to_rfc3339_opts(SecondsFormat::Millis, true);
        message.tags.push(Tag::new("time", time));
        return message.trailing(&entry.text);
    }
    // Without a tag for it, the time goes into the text. Otherwise an old
    // message would look like a new one.
    let time = time.format("[%m-%d %H:%M UTC]");
    message.trailing(match entry.text.strip_prefix("\u{1}ACTION ") {
        Some(action) => format!("\u{1}ACTION {time} {action}"),
        None => format!("{time} {}", entry.text),
    })
}
