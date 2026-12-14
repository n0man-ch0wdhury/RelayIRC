//! `SEARCH`, following the `soju.im/search` extension.

use super::history::{encode, replayed};
use super::multiline::expand;
use super::*;
use crate::history::{Position, Query, parse_tags};

/// Messages found, unless a client asks for fewer.
const DEFAULT_LIMIT: usize = 50;
/// Between searches of one person. Nobody else is served during one.
const INTERVAL: Duration = Duration::from_secs(1);

/// A code, what it is about, and a text for `FAIL`.
type Refusal = (&'static str, String, &'static str);

/// What a client asks for, and where, if not everywhere.
fn parse(args: &[String]) -> Result<(Query, Option<String>), Refusal> {
    let invalid = |what: &str, text| ("INVALID_PARAMS", what.to_owned(), text);
    // Attributes are written like message tags, so spaces should be escaped.
    let mut query = Query {
        limit: DEFAULT_LIMIT,
        ..Query::default()
    };
    let mut place = None;
    let attributes = parse_tags(&args.join("\\s"));
    if attributes.is_empty() {
        return Err(invalid("*", "Nothing to search for"));
    }
    for Tag { key, value } in attributes {
        let time = || {
            let time = DateTime::parse_from_rfc3339(&value);
            let time = time.map_err(|_| invalid(&key, "Invalid time"))?;
            Ok(Position::time(time.timestamp_millis()))
        };
        match key.as_str() {
            "in" => place = Some(value),
            "from" => query.from = vec![irc_lower(&value)],
            "after" => query.after = Some(time()?),
            "before" => query.before = Some(time()?),
            "text" => query.words = value.split_whitespace().map(str::to_lowercase).collect(),
            "limit" => {
                let limit = value.parse().ok().filter(|&limit| limit > 0);
                let limit: usize = limit.ok_or_else(|| invalid("limit", "Invalid limit"))?;
                query.limit = limit.min(MAX_PAGE);
            }
            other => return Err(invalid(other, "Unknown attribute")),
        }
    }
    Ok((query, place))
}

impl Hub {
    pub(super) fn search(&mut self, id: ClientId, args: &[String]) {
        if !self.clients.get(&id).is_some_and(|c| c.caps.search) {
            let text = "Request the soju.im/search capability first";
            return self.error(id, ERR_UNKNOWNCOMMAND, &["SEARCH"], text);
        }
        match self.find_messages(id, args) {
            Ok(lines) => self.deliver(id, lines.into()),
            Err((code, context, text)) => self.fail(id, "SEARCH", code, &[&context], text),
        }
    }

    fn find_messages(&mut self, id: ClientId, args: &[String]) -> Result<String, Refusal> {
        let (mut query, place) = parse(args)?;
        let now = self.next_message_id();
        let refused = |code, text| (code, "*".to_owned(), text);
        let account = self.account_of(id).map(irc_lower);
        let account = account.ok_or(refused("NOT_LOGGED_IN", "Log in first"))?;
        let caps = self.clients.get(&id).map(|client| client.caps);
        let (Some(caps), Some(user)) = (caps, self.identity_mut(id)) else {
            return Err(refused("INTERNAL_ERROR", "Not connected"));
        };
        if user.searched.is_some_and(|at| at.elapsed() < INTERVAL) {
            let text = "Wait a moment before searching again";
            return Err(refused("INTERNAL_ERROR", text));
        }
        user.searched = Some(Instant::now());

        // Whatever someone is called now, they may have had another name.
        let user = query.from.first().and_then(|nick| self.find_user(nick));
        let user = user.and_then(|user| self.users.get(&user));
        query
            .from
            .extend(user.and_then(|user| user.account.as_deref().map(irc_lower)));

        let mut keys = self.reading(id);
        if let Some(place) = place {
            let key = if place.starts_with('#') {
                Some(irc_lower(&place))
            } else {
                self.conversation_with(id, &place)
            };
            keys.retain(|known| Some(known) == key.as_ref());
            // Not even whether there is such a channel.
            if keys.is_empty() && place.starts_with('#') {
                let text = "You are not in this channel";
                return Err(("INVALID_PARAMS", place, text));
            }
        }
        let history = self.history.as_ref();
        let history = history.ok_or(refused("INTERNAL_ERROR", "There is no history"))?;
        let mut found = Vec::new();
        for key in &keys {
            let entries = history.search(key, &account, &query, now);
            found.extend(entries.into_iter().map(|entry| (entry, key)));
        }
        found.sort_unstable_by_key(|(entry, _)| entry.id);
        let excess = found.len().saturating_sub(query.limit);
        if query.after.is_some() {
            found.truncate(query.limit);
        } else {
            found.drain(..excess);
        }

        let name = format!("search{now}");
        let marker = |sign: char| {
            Message::new("BATCH")
                .from(Prefix::server(&self.config.server_name))
                .param(format!("{sign}{name}"))
        };
        let mut messages = Vec::new();
        if caps.batch {
            messages.push(marker('+').param("soju.im/search"));
        }
        for (entry, key) in found {
            if let Some(view) = self.view(id, key) {
                let message = replayed(entry, &view, caps, &name);
                messages.extend(expand(message, entry.id, caps));
            }
        }
        if caps.batch {
            messages.push(marker('-'));
        }
        Ok(encode(&messages))
    }
}
