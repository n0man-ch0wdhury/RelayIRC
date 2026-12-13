//! Recording channel messages and replaying them to members who were away.

use relayirc_proto::PrefixRef;
use tokio::task::JoinHandle;

use super::*;
use crate::history::{Entry, micros};

impl Hub {
    /// Enables history. The returned task ends once the hub is gone and
    /// everything is written.
    pub fn use_history(&mut self, db: rusqlite::Connection) -> anyhow::Result<JoinHandle<()>> {
        let now = Utc::now().timestamp_micros();
        let (history, writer, newest) = History::start(db, now)?;
        self.history = Some(history);
        self.last_message = newest;
        Ok(writer)
    }

    /// The current time in microseconds, or a little more if that is taken.
    pub(super) fn next_message_id(&mut self) -> MessageId {
        self.last_message = Utc::now().timestamp_micros().max(self.last_message + 1);
        self.last_message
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

    /// Notes that the client has received everything sent so far. Called when
    /// it sends something, which a dead connection cannot. Messages still on
    /// their way at that moment are counted too early, but only those.
    pub(super) fn confirm_received(&mut self, id: ClientId) {
        // A fresh ID, not the last one: on a quiet server that could be old
        // enough for the reader to count as long gone.
        let now = self.next_message_id();
        if let Some(client) = self.clients.get_mut(&id) {
            client.confirmed = now;
            client.replayed.clear();
        }
    }

    /// Stores how far a logged-in client has read in each of its channels.
    pub(super) fn save_position(&mut self, id: ClientId) {
        let (Some(history), Some(client)) = (&mut self.history, self.clients.get(&id)) else {
            return;
        };
        if let Some(account) = &client.account {
            let account = irc_lower(account);
            for key in client.channels.difference(&client.replayed) {
                history.mark_seen(key, &account, client.confirmed);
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
            history.sweep(Utc::now().timestamp_micros());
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
        client.replayed.insert(key.into());
        self.deliver(id, lines.into());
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
