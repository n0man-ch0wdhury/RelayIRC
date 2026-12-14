//! Recording channel messages and replaying them to members who were away.

use relayirc_proto::PrefixRef;

use super::multiline::expand;
use super::*;
use crate::history::{Entry, Position, Selection, Settings, micros, other_party};

/// Clients are asked to confirm what they received at most this often.
pub(super) const RECEIPT_INTERVAL: Duration = Duration::from_secs(1);
/// And at least this often, even if there was nothing to receive.
const RECEIPT_REFRESH: Duration = Duration::from_secs(3600);
/// Messages or targets per `CHATHISTORY` command.
pub(super) const MAX_PAGE: usize = 100;
/// Messages per channel for a device that joins others.
const RECENT: usize = 50;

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
        tags: Vec<Tag>,
        key: &str,
        text: &str,
    ) {
        let source = self.hostmask(sender);
        let account = self.account_of(sender).map(irc_lower);
        let (Some(history), Some(channel)) = (&mut self.history, self.channels.get(key)) else {
            return;
        };
        if let Some(retention) = channel.retention {
            let entry = Entry {
                id,
                account,
                source,
                command: command.into(),
                tags,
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
                let Some(user) = self.users.get(&client.user) else {
                    return false;
                };
                let newer = |key: &String| history.newest(key) > client.confirmed;
                let private = user.account.as_deref().map(irc_lower);
                let private = private.map(|account| history.conversations(&account));
                user.account.is_some()
                    && client.confirmed >= client.asked
                    // Occasionally without a reason, so that members of a quiet
                    // channel do not look long gone.
                    && (user.channels.iter().any(newer)
                        || private.iter().flatten().any(newer)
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
            let ping: Bytes = format!("PING :{now}\r\n").into();
            // After what it is about, but not a part of that.
            match self.response.as_mut().filter(|r| r.id == id) {
                Some(response) => response.after.push(ping),
                None => self.deliver(id, ping),
            }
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
        let keys = self.reading(id);
        let Some(account) = self.account_of(id).map(irc_lower) else {
            return;
        };
        let (Some(history), Some(client)) = (&mut self.history, self.clients.get(&id)) else {
            return;
        };
        for key in keys {
            if !client.replayed.contains_key(&key) {
                history.mark_seen(&key, &account, client.confirmed);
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
            let accounts = self.accounts.as_ref();
            let is_account = |key: &str| accounts.is_some_and(|a| a.keys.contains(key));
            history.sweep(now, |key| {
                self.channels.contains_key(key) || registered(key) || is_account(key)
            });
            self.metrics.history_messages.set(history.len());
        }
    }

    /// Makes a logged-in client's account a reader of a channel it is in. If it
    /// already was, sends what it has missed, unless it will ask for that.
    pub(super) fn replay_missed(&mut self, id: ClientId, key: &str) {
        self.replay(id, key, 0);
    }

    /// Sends a new device the latest messages. Others of the account's devices
    /// have received them, but nobody knows whether this one has.
    pub(super) fn replay_recent(&mut self, id: ClientId, key: &str) {
        self.replay(id, key, RECENT);
    }

    /// Sends at least the given number of messages, if there are as many.
    fn replay(&mut self, id: ClientId, key: &str, at_least: usize) {
        let now = self.next_message_id();
        let Some(account) = self.account_of(id).map(irc_lower) else {
            return;
        };
        if let Some(history) = &mut self.history {
            history.add_reader(key, &account, now);
        }
        if let Some(lines) = self.missed_lines(id, key, at_least) {
            self.deliver(id, lines.into());
            self.request_receipt(id);
        }
    }

    /// Sends a client the private messages it has missed, and at least the given
    /// number from each conversation.
    pub(super) fn replay_private(&mut self, id: ClientId, recent: bool) {
        let Some(account) = self.account_of(id).map(irc_lower) else {
            return;
        };
        let history = self.history.as_ref();
        let keys = history.map(|history| history.conversations(&account));
        let at_least = if recent { RECENT } else { 0 };
        // In one piece, as there can be more of them than fit the SendQ.
        let mut lines = String::new();
        for key in keys.unwrap_or_default() {
            lines.extend(self.missed_lines(id, &key, at_least));
        }
        if !lines.is_empty() {
            self.deliver(id, lines.into());
            self.request_receipt(id);
        }
    }

    /// How a client sees a channel or conversation.
    pub(super) fn view(&self, id: ClientId, key: &str) -> Option<View> {
        if let Some(channel) = self.channels.get(key) {
            return Some(View {
                name: channel.name.clone(),
                own: None,
            });
        }
        let user = self.identity(id)?;
        let account = irc_lower(user.account.as_deref()?);
        let other = other_party(key, &account)?;
        let online = self.online_as(other).and_then(|user| self.users.get(&user));
        Some(View {
            name: online.map_or(other, User::nick).into(),
            own: Some((account, user.nick().into())),
        })
    }

    /// What a client has to be sent about missed messages, if anything. Notes
    /// that they are on their way, or that it will ask for them.
    fn missed_lines(&mut self, id: ClientId, key: &str, at_least: usize) -> Option<String> {
        let now = self.next_message_id();
        let account = self.account_of(id).map(irc_lower)?;
        let view = self.view(id, key)?;
        let (history, client) = (self.history.as_ref()?, self.clients.get_mut(&id)?);
        // Left over if the client has been here before.
        client.unfetched.remove(key);
        client.replayed.remove(key);
        let mut missed = history.missed(key, &account, client.caps.extras(), now);
        // Both are the end of the same list.
        if missed.len() < at_least
            && !client.caps.chathistory
            && let Some(page) = history.page(
                key,
                &account,
                Selection::Latest(None),
                at_least,
                client.caps.extras(),
                now,
            )
        {
            missed = page.entries;
        }
        if missed.is_empty() {
            return None;
        }

        if client.caps.chathistory {
            // It asks by itself. Until it has, these are not received.
            let edits = client.caps.extras().edits;
            let missed = missed.iter().filter(|e| edits || e.edits().is_none());
            let missed: HashSet<MessageId> = missed.map(|entry| entry.id).collect();
            if missed.is_empty() {
                return None;
            }
            client.unfetched.insert(key.into(), missed);
            client.replayed.insert(key.into(), MessageId::MAX);
            return None;
        }
        let server = &self.config.server_name;
        client.replayed.insert(key.into(), now);
        Some(batch(&missed, &[], false, &view, server, client.caps, now))
    }

    /// Ends an account's interest in a channel.
    pub(super) fn stop_reading(&mut self, id: UserId, key: &str) {
        let user = self.users.get(&id);
        let Some(account) = user.and_then(|u| u.account.as_deref()) else {
            return;
        };
        if let Some(history) = &mut self.history {
            history.remove_reader(key, &irc_lower(account));
        }
    }
}

/// A channel, or a conversation as one of the two people sees it.
pub(super) struct View {
    /// The channel, or the other person.
    name: String,
    /// In conversations, one's own account and nickname.
    own: Option<(String, String)>,
}

/// Lines that hand over stored messages. Those in `missed`, in order, are marked
/// as new to the account. `id` is a new message ID, which makes
/// the name of the batch unique.
fn batch(
    entries: &[&Entry],
    missed: &[MessageId],
    end: bool,
    view: &View,
    server: &str,
    caps: Caps,
    id: MessageId,
) -> String {
    let name = format!("history{id}");
    let mut messages = Vec::new();
    let marker = |sign: char| {
        Message::new("BATCH")
            .from(Prefix::server(server))
            .param(format!("{sign}{name}"))
    };
    if caps.batch {
        let mut start = marker('+').param("chathistory").param(&view.name);
        if end && caps.message_tags {
            start.tags.push(Tag::new("draft/chathistory-end", ""));
        }
        messages.push(start);
    }
    messages.extend(entries.iter().flat_map(|entry| {
        let mut message = replayed(entry, view, caps, &name);
        if caps.message_tags && missed.contains(&entry.id) {
            message.tags.push(Tag::new("relayirc/missed", ""));
        }
        expand(message, entry.id, caps)
    }));
    if caps.batch {
        messages.push(marker('-'));
    }
    encode(&messages)
}

pub(super) fn encode(messages: &[Message]) -> String {
    let mut lines = String::new();
    for message in messages {
        match message.encode() {
            Ok(line) => lines.push_str(&line),
            Err(error) => warn!(%error, "dropped unencodable history"),
        }
    }
    lines
}

/// Parses `msgid=...` or `timestamp=...`. The error is a code and a text.
fn position(text: &str) -> Result<Position, (&'static str, &'static str)> {
    match text.split_once('=') {
        Some(("msgid", id)) => id
            .parse()
            .map(Position::message)
            .map_err(|_| ("INVALID_PARAMS", "Invalid message ID")),
        Some(("timestamp", time)) => DateTime::parse_from_rfc3339(time)
            .map(|time| Position::time(time.timestamp_millis()))
            .map_err(|_| ("INVALID_PARAMS", "Invalid timestamp")),
        _ => Err(("INVALID_MSGREFTYPE", "Use msgid= or timestamp=")),
    }
}

impl Hub {
    /// Handles `CHATHISTORY`, following the draft IRCv3 specification.
    pub(super) fn chathistory(&mut self, id: ClientId, args: &[String]) {
        let Some(client) = self.clients.get(&id) else {
            return;
        };
        if !client.caps.chathistory {
            let text = "Request the draft/chathistory capability first";
            return self.error(id, ERR_UNKNOWNCOMMAND, &["CHATHISTORY"], text);
        }
        let subcommand = args.first().map_or("", String::as_str);
        if let Err((code, context, text)) = self.answer_chathistory(id, args) {
            let context = [Some(subcommand), context.as_deref()];
            let context: Vec<&str> = context.into_iter().flatten().collect();
            self.fail(id, "CHATHISTORY", code, &context, text);
        }
    }

    /// The error is a code, what it is about, and a text.
    fn answer_chathistory(
        &mut self,
        id: ClientId,
        args: &[String],
    ) -> Result<(), (&'static str, Option<String>, &'static str)> {
        let invalid = |text| ("INVALID_PARAMS", None, text);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (&subcommand, args) = args
            .split_first()
            .ok_or(invalid("Insufficient parameters"))?;
        let subcommand = subcommand.to_ascii_uppercase();
        let expected = match subcommand.as_str() {
            "BEFORE" | "AFTER" | "LATEST" | "AROUND" | "TARGETS" => 3,
            "BETWEEN" => 4,
            _ => return Err(invalid("Unknown command")),
        };
        if args.len() < expected {
            return Err(invalid("Insufficient parameters"));
        }
        if args.len() > expected {
            return Err(invalid("Too many parameters"));
        }
        let limit = args[expected - 1].parse::<usize>().ok().filter(|&n| n > 0);
        let limit = limit.ok_or(invalid("Invalid limit"))?.min(MAX_PAGE);
        let at = |text: &str| {
            position(text).map_err(|(code, reason)| (code, Some(text.to_owned()), reason))
        };
        if subcommand == "TARGETS" {
            let range = Selection::Between(at(args[0])?, at(args[1])?);
            self.send_targets(id, range, limit);
            return Ok(());
        }
        let target = args[0];
        let selection = match subcommand.as_str() {
            "BEFORE" => Selection::Before(at(args[1])?),
            "AFTER" => Selection::After(at(args[1])?),
            "AROUND" => Selection::Around(at(args[1])?),
            "BETWEEN" => Selection::Between(at(args[1])?, at(args[2])?),
            _ if args[1] == "*" => Selection::Latest(None),
            _ => Selection::Latest(Some(at(args[1])?)),
        };
        self.send_page(id, target, selection, limit).ok_or((
            "INVALID_TARGET",
            Some(target.to_owned()),
            "Messages could not be retrieved",
        ))
    }

    /// `None` if the client may not see any messages of this channel. Only
    /// members may, as someone banned in their absence must not.
    fn send_page(
        &mut self,
        id: ClientId,
        target: &str,
        selection: Selection,
        limit: usize,
    ) -> Option<()> {
        let now = self.next_message_id();
        let key = if target.starts_with('#') {
            irc_lower(target)
        } else {
            self.conversation_with(id, target)?
        };
        let user = self.identity(id)?;
        if target.starts_with('#') && !user.channels.contains(&key) {
            return None;
        }
        let account = irc_lower(user.account.as_deref()?);
        let view = self.view(id, &key)?;
        let client = self.clients.get_mut(&id)?;
        let history = self.history.as_ref()?;
        let page = history.page(&key, &account, selection, limit, client.caps.extras(), now)?;
        let server = &self.config.server_name;
        let missed: Vec<MessageId> = match client.unfetched.get(&key) {
            Some(unfetched) => {
                let ids = page.entries.iter().map(|entry| entry.id);
                ids.filter(|id| unfetched.contains(id)).collect()
            }
            None => Vec::new(),
        };
        let lines = batch(
            &page.entries,
            &missed,
            page.end,
            &view,
            server,
            client.caps,
            now,
        );

        let mut complete = false;
        if let Some(unfetched) = client.unfetched.get_mut(&key) {
            for entry in &page.entries {
                unfetched.remove(&entry.id);
            }
            // Some may have been deleted in the meantime.
            unfetched.retain(|&id| history.contains(&key, id));
            complete = unfetched.is_empty();
        }
        if complete {
            client.unfetched.remove(&key);
            client.replayed.insert(key, now);
        }
        self.deliver(id, lines.into());
        if complete {
            self.request_receipt(id);
        }
        Some(())
    }

    /// Lists the client's channels and conversations whose newest message is
    /// within a range.
    fn send_targets(&mut self, id: ClientId, range: Selection, limit: usize) {
        let now = self.next_message_id();
        let keys = self.reading(id);
        let (Some(client), Some(user), Some(history)) =
            (self.clients.get(&id), self.identity(id), &self.history)
        else {
            return;
        };
        let mut targets: Vec<(MessageId, String)> = Vec::new();
        if let Some(account) = user.account.as_deref().map(irc_lower) {
            for key in &keys {
                let newest = history
                    .page(
                        key,
                        &account,
                        Selection::Latest(None),
                        1,
                        client.caps.extras(),
                        now,
                    )
                    .and_then(|page| page.entries.last().map(|entry| entry.id));
                if let (Some(newest), Some(view)) = (newest, self.view(id, key))
                    && range.contains(newest)
                {
                    targets.push((newest, view.name));
                }
            }
        }
        targets.sort_unstable();
        let end = targets.len() <= limit;
        if range.is_backwards() {
            targets.drain(..targets.len().saturating_sub(limit));
        } else {
            targets.truncate(limit);
        }

        let caps = client.caps;
        let name = format!("targets{now}");
        let from_server =
            |command: &str| Message::new(command).from(Prefix::server(&self.config.server_name));
        let mut messages = Vec::new();
        if caps.batch {
            let mut start = from_server("BATCH")
                .param(format!("+{name}"))
                .param("draft/chathistory-targets");
            if end && caps.message_tags {
                start.tags.push(Tag::new("draft/chathistory-end", ""));
            }
            messages.push(start);
        }
        for (newest, channel) in targets {
            let time = DateTime::from_timestamp_micros(newest).unwrap_or_default();
            let mut target = from_server("CHATHISTORY")
                .param("TARGETS")
                .param(channel)
                .param(time.to_rfc3339_opts(SecondsFormat::Millis, true));
            if caps.batch {
                target.tags.push(Tag::new("batch", &name));
            }
            messages.push(target);
        }
        if caps.batch {
            messages.push(from_server("BATCH").param(format!("-{name}")));
        }
        self.deliver(id, encode(&messages).into());
    }
}

pub(super) fn replayed(entry: &Entry, view: &View, caps: Caps, batch: &str) -> Message {
    let time = DateTime::from_timestamp_micros(entry.id).unwrap_or_default();
    let source = PrefixRef::parse(&entry.source);
    // Conversations go by the names that people have now, so that a client puts
    // old and new messages together.
    let (from, to) = match &view.own {
        None => (source.name, &*view.name),
        Some((account, nick)) if entry.account.as_ref() == Some(account) => (&**nick, &*view.name),
        Some((_, nick)) => (&*view.name, &**nick),
    };
    let mut message = Message::new(&entry.command).param(to);
    message.prefix = Some(Prefix {
        name: from.into(),
        user: source.user.map(Into::into),
        host: source.host.map(Into::into),
    });
    if caps.batch {
        message.tags.push(Tag::new("batch", batch));
    }
    if caps.message_tags {
        message.tags.push(Tag::new("msgid", entry.id.to_string()));
        message.tags.extend(entry.tags.iter().cloned());
    }
    if caps.server_time {
        let time = time.to_rfc3339_opts(SecondsFormat::Millis, true);
        message.tags.push(Tag::new("time", time));
    }
    if entry.command == "TAGMSG" {
        return message;
    }
    if entry.command == "REDACT" {
        let (id, reason) = entry.text.split_once(' ').unwrap_or((&entry.text, ""));
        let message = message.param(id);
        return if reason.is_empty() {
            message
        } else {
            message.trailing(reason)
        };
    }
    if caps.server_time {
        return message.trailing(&entry.text);
    }
    // Without a tag for it, the time goes into the text. Otherwise an old
    // message would look like a new one.
    let time = time.format("[%m-%d %H:%M UTC]");
    message.trailing(match entry.text.strip_prefix("\u{1}ACTION ") {
        Some(action) => format!("\u{1}ACTION {time} {action}"),
        // On each line, as each may become a message.
        None => format!("{time} {}", entry.text.replace('\n', &format!("\n{time} "))),
    })
}
