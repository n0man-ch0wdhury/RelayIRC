//! `labeled-response`: everything that answers a command with a `label` goes
//! back as one labeled message or batch.

use super::*;

/// As the specification demands, in bytes.
const MAX_LABEL: usize = 64;

/// What a labeled command has caused so far.
pub(super) struct Response {
    pub id: ClientId,
    /// `label=...`, encoded.
    label: String,
    /// The answer, not sent yet.
    pub lines: Vec<u8>,
    /// To be sent after the answer.
    pub after: Vec<Bytes>,
}

impl Hub {
    /// Starts to hold back what is sent to a client, if its command asks for a
    /// labeled answer.
    pub(super) fn start_response(&mut self, id: ClientId, message: &Message) {
        let wanted = |c: &Client| c.caps.labeled_response && c.caps.batch;
        if !self.clients.get(&id).is_some_and(wanted) {
            return;
        }
        let tag = message.tags.iter().rfind(|tag| tag.key == "label");
        let tag = tag.filter(|tag| (1..=MAX_LABEL).contains(&tag.value.len()));
        let mut label = String::new();
        if tag.is_some_and(|tag| tag.encode(&mut label).is_ok()) {
            self.response = Some(Response {
                id,
                label,
                lines: Vec::new(),
                after: Vec::new(),
            });
        }
    }

    /// Sends what has been held back.
    pub(super) fn finish_response(&mut self) {
        let Some(response) = self.response.take() else {
            return;
        };
        let id = response.id;
        if let Some(answer) = self.labeled(response.id, &response.label, response.lines) {
            self.deliver(id, answer.into());
        }
        for line in response.after {
            self.deliver(id, line);
        }
    }

    fn labeled(&mut self, id: ClientId, label: &str, lines: Vec<u8>) -> Option<String> {
        let lines = String::from_utf8(lines).unwrap_or_default();
        let lines: Vec<&str> = lines.split_inclusive("\r\n").collect();
        let server = self.config.server_name.clone();
        Some(match lines[..] {
            // The account worker answers later, when nobody knows the label.
            [] if self.clients.get(&id).is_some_and(|c| c.account_busy) => return None,
            [] => format!("@{label} :{server} ACK\r\n"),
            [line] => tagged(line, label),
            // A batch already, such as from CHATHISTORY.
            [first, .., last] if encloses(first, last) => {
                tagged(first, label) + &lines[1..].concat()
            }
            _ => {
                let name = format!("label{}", self.next_message_id());
                let mut answer = format!("@{label} :{server} BATCH +{name} labeled-response\r\n");
                let batch = format!("batch={name}");
                for line in lines {
                    // Those in a batch of their own belong to this one through it.
                    if has_batch(line) {
                        answer.push_str(line);
                    } else {
                        answer.push_str(&tagged(line, &batch));
                    }
                }
                answer + &format!(":{server} BATCH -{name}\r\n")
            }
        })
    }

    /// Sends something that is not part of an answer, even if one is being
    /// put together.
    pub(super) fn deliver_aside(&mut self, id: ClientId, line: Bytes) {
        let response = self.response.take();
        self.deliver(id, line);
        self.response = response;
    }
}

/// Adds a tag to an encoded line.
fn tagged(line: &str, tag: &str) -> String {
    match line.strip_prefix('@') {
        Some(rest) => format!("@{tag};{rest}"),
        None => format!("@{tag} {line}"),
    }
}

fn has_batch(line: &str) -> bool {
    let tags = line
        .strip_prefix('@')
        .and_then(|rest| rest.split(' ').next());
    tags.is_some_and(|tags| tags.split(';').any(|tag| tag.starts_with("batch=")))
}

/// Whether one batch starts with the first line and ends with the last.
fn encloses(first: &str, last: &str) -> bool {
    let name = |line: &str, sign: char| {
        let message = Message::parse(line.trim_end()).ok()?;
        let name = message.arg(0)?.strip_prefix(sign)?.to_owned();
        (message.command == "BATCH").then_some(name)
    };
    name(first, '+').is_some_and(|start| name(last, '-') == Some(start))
}
