//! Messages of several lines, following the draft IRCv3 specification
//! `draft/multiline`.
//!
//! Everywhere else in the hub, such a message is one whose text has line
//! breaks. It only becomes a batch, or several messages for those who do not
//! know such batches, on its way to a client.

use relayirc_proto::{MAX_BODY, truncate_utf8};

use super::*;

/// Of the text, with line breaks.
pub(super) const MAX_BYTES: usize = 4096;
/// Others may get each as a message of its own.
pub(super) const MAX_LINES: usize = 24;

const KIND: &str = "draft/multiline";
/// On a line that continues the one before.
const CONCAT: &str = "draft/multiline-concat";

/// A message being received.
pub(super) struct Incoming {
    name: String,
    /// The command that started it, which has the tags.
    opening: Message,
    target: String,
    /// Of the lines, once there are any.
    command: Option<String>,
    text: String,
    lines: usize,
    /// There was a mistake. What remains is dropped.
    refused: bool,
}

impl Hub {
    /// `BATCH +<name> draft/multiline <target>` and `BATCH -<name>`.
    pub(super) fn batch(&mut self, id: ClientId, message: Message) {
        let Some(client) = self.clients.get_mut(&id) else {
            return;
        };
        if !client.caps.takes_multiline() {
            let text = "Request the draft/multiline capability first";
            return self.error(id, ERR_UNKNOWNCOMMAND, &["BATCH"], text);
        }
        let name = message.arg(0).unwrap_or_default();
        if let Some(name) = name.strip_prefix('-') {
            let open = client.incoming.take_if(|incoming| incoming.name == name);
            return match open {
                Some(incoming) if incoming.refused => {}
                Some(incoming) => self.finish_batch(id, incoming),
                None => self.invalid_batch(id, "There is no such batch"),
            };
        }
        let problem = match (name.strip_prefix('+'), message.arg(1)) {
            (None | Some(""), _) => Some("A batch needs a name"),
            (_, Some(KIND)) => None,
            _ => Some("Only draft/multiline batches are accepted"),
        };
        let problem = match client.incoming {
            Some(_) => Some("Finish the other batch first"),
            None => problem,
        };
        if let Some(problem) = problem {
            self.start_response(id, &message);
            return self.invalid_batch(id, problem);
        }
        let target = message.arg(2).unwrap_or_default();
        let valid = !target.is_empty() && !target.contains(',');
        client.incoming = Some(Incoming {
            name: name[1..].into(),
            target: target.into(),
            command: None,
            text: String::new(),
            lines: 0,
            refused: !valid,
            opening: message,
        });
        if !valid {
            self.invalid_batch(id, "A batch needs one target");
        }
    }

    fn invalid_batch(&mut self, id: ClientId, text: &str) {
        self.fail(id, "BATCH", "MULTILINE_INVALID", &[], text);
    }

    /// Takes a message that says it is part of a batch. Returns any other.
    pub(super) fn take_line(
        &mut self,
        id: ClientId,
        command: &str,
        message: Message,
    ) -> Option<Message> {
        let name = message.tags.iter().rfind(|tag| tag.key == "batch");
        let client = self.clients.get_mut(&id);
        let (Some(name), Some(client)) = (name, client.filter(|c| c.caps.takes_multiline())) else {
            return Some(message);
        };
        let open = client.incoming.as_mut();
        let Some(incoming) = open.filter(|incoming| incoming.name == name.value) else {
            self.invalid_batch(id, "There is no such batch");
            return None;
        };
        if incoming.refused {
            return None;
        }
        if let Err((code, context, text)) = incoming.add(command, &message) {
            incoming.refused = true;
            let context: Vec<&str> = context.iter().map(String::as_str).collect();
            self.fail(id, "BATCH", code, &context, text);
        }
        None
    }

    /// Goes on as if the client had sent everything in a single message.
    fn finish_batch(&mut self, id: ClientId, incoming: Incoming) {
        self.start_response(id, &incoming.opening);
        let command = incoming.command.unwrap_or_default();
        if incoming.text.trim().is_empty() {
            return self.invalid_batch(id, "There is no text in this batch");
        }
        let mut message = Message::new(&command)
            .param(incoming.target)
            .trailing(incoming.text);
        message.tags = incoming.opening.tags;
        self.relay_message(id, &command, &message);
    }
}

/// A code, what it is about, and a text for `FAIL`.
type Refusal = (&'static str, Vec<String>, &'static str);

impl Incoming {
    fn add(&mut self, command: &str, message: &Message) -> Result<(), Refusal> {
        let invalid = |text| Err(("MULTILINE_INVALID", Vec::new(), text));
        if self.command.get_or_insert_with(|| command.into()) != command || command == "TAGMSG" {
            return invalid("Use either PRIVMSG or NOTICE in a batch");
        }
        let target = message.arg(0).unwrap_or_default();
        if irc_lower(target) != irc_lower(&self.target) {
            let context = vec![self.target.clone(), target.into()];
            let text = "All lines of a batch need the same target";
            return Err(("MULTILINE_INVALID_TARGET", context, text));
        }
        let text = message.arg(1).unwrap_or_default();
        // An action, for example, cannot be divided for those who need that.
        if text.contains('\u{1}') {
            return invalid("Only ordinary text can have several lines");
        }
        let continues = message.tags.iter().any(|tag| tag.key == CONCAT);
        if continues && (self.lines == 0 || text.is_empty()) {
            return invalid("There is nothing to continue");
        }
        // Continuations count as well, as each is a line to be relayed.
        self.lines += 1;
        if self.lines > MAX_LINES {
            let context = vec![MAX_LINES.to_string()];
            return Err(("MULTILINE_MAX_LINES", context, "Too many lines"));
        }
        if self.lines > 1 && !continues {
            self.text.push('\n');
        }
        self.text.push_str(text);
        if self.text.len() > MAX_BYTES {
            let context = vec![MAX_BYTES.to_string()];
            return Err(("MULTILINE_MAX_BYTES", context, "Too much text"));
        }
        Ok(())
    }
}

/// The lines that a message needs, and whether each continues the one before.
/// `None` if one is enough.
fn divide(message: &Message) -> Option<Vec<(&str, bool)>> {
    let text = message.arg(1)?;
    if !matches!(&*message.command, "PRIVMSG" | "NOTICE") || text.starts_with('\u{1}') {
        return None;
    }
    let around = line(message, "").encode_body().ok()?;
    let room = MAX_BODY
        .checked_sub(around.len())
        .filter(|&room| room > 100)?;
    if text.len() <= room && !text.contains('\n') {
        return None;
    }
    let mut lines = Vec::new();
    for whole in text.split('\n') {
        let mut rest = whole;
        while rest.len() > room {
            let head = truncate_utf8(rest, room);
            // After a space, if there is one.
            let cut = head.rfind(' ').map_or(head.len(), |space| space + 1);
            lines.push((&rest[..cut], rest.len() < whole.len()));
            rest = &rest[cut..];
        }
        lines.push((rest, rest.len() < whole.len()));
    }
    Some(lines)
}

/// Whether a message does not fit a line.
pub(super) fn is_long(message: &Message) -> bool {
    divide(message).is_some()
}

/// The same message with another text, and without tags.
fn line(message: &Message, text: &str) -> Message {
    let target = message.arg(0).unwrap_or_default();
    let mut line = Message::new(&message.command).param(target).trailing(text);
    line.prefix.clone_from(&message.prefix);
    line
}

/// What to send to a client with these capabilities for a message, which may
/// have line breaks. `id` is that of the message.
pub(super) fn expand(message: Message, id: MessageId, caps: Caps) -> Vec<Message> {
    let Some(lines) = divide(&message) else {
        return vec![message];
    };
    if caps.takes_multiline() {
        let name = format!("lines{id}");
        let marker = |sign: char| {
            let mut marker = Message::new("BATCH").param(format!("{sign}{name}"));
            marker.prefix.clone_from(&message.prefix);
            marker
        };
        let mut start = marker('+').param(KIND).param(message.arg(0).unwrap_or("*"));
        let mut end = marker('-');
        // It may be in another batch itself.
        let outer = message.tags.iter().filter(|tag| tag.key == "batch");
        end.tags.extend(outer.cloned());
        start.tags.clone_from(&message.tags);
        let lines = lines.into_iter().map(|(text, continues)| {
            let mut line = line(&message, text);
            line.tags.push(Tag::new("batch", &name));
            if continues {
                line.tags.push(Tag::new(CONCAT, ""));
            }
            line
        });
        return [start].into_iter().chain(lines).chain([end]).collect();
    }
    // An empty message would be an error for some.
    let lines = lines
        .into_iter()
        .filter(|(text, _)| !text.trim().is_empty());
    let lines = lines.enumerate().map(|(index, (text, _))| {
        let mut line = line(&message, text);
        // What refers to a message, or is about it, belongs to the first.
        let tags = message
            .tags
            .iter()
            .filter(|tag| index == 0 || !(tag.key == "msgid" || tag.key.starts_with('+')));
        line.tags = tags.cloned().collect();
        line
    });
    lines.collect()
}
