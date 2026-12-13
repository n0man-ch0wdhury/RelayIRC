//! Parsed IRC messages: `[@tags] [:prefix] <COMMAND> [params...] [:trailing]`.
//!
//! [`MessageRef`] borrows from the input line and parses without allocating.
//! [`Message`] is the owned form, used to build messages and to pass them
//! between tasks.
//!
//! As in the IRC grammar, a trailing parameter is simply the last parameter:
//! `JOIN #a` and `JOIN :#a` mean the same thing. Both are found in `params`,
//! and [`MessageRef::trailing`] reports whether the `:` form was used.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::ops::Deref;

use crate::codec::MAX_BODY;
use crate::error::{EncodeError, ParseError};
use crate::names::truncate_utf8;

/// RFC 1459 allows at most 15 parameters.
pub const MAX_PARAMS: usize = 15;

/// Up to [`MAX_PARAMS`] borrowed parameters, stored inline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Params<'a> {
    items: [&'a str; MAX_PARAMS],
    len: usize,
}

impl<'a> Deref for Params<'a> {
    type Target = [&'a str];
    fn deref(&self) -> &Self::Target {
        &self.items[..self.len]
    }
}

/// The raw tag section, without the leading `@`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Tags<'a>(&'a str);

impl<'a> Tags<'a> {
    /// Iterates over `(key, value)` pairs with values unescaped. A missing
    /// value and an empty one are equivalent in IRCv3 and both yield `""`.
    pub fn iter(&self) -> impl Iterator<Item = (&'a str, Cow<'a, str>)> + use<'a> {
        self.0
            .split(';')
            .map(|item| item.split_once('=').unwrap_or((item, "")))
            .filter(|(key, _)| !key.is_empty())
            .map(|(key, value)| (key, unescape_tag(value)))
    }

    /// The value for `key`. The last occurrence wins, per IRCv3.
    pub fn get(&self, key: &str) -> Option<Cow<'a, str>> {
        self.iter()
            .filter(|(k, _)| *k == key)
            .last()
            .map(|(_, v)| v)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

fn unescape_tag(raw: &str) -> Cow<'_, str> {
    if !raw.contains('\\') {
        return Cow::Borrowed(raw);
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some(':') => out.push(';'),
            Some('s') => out.push(' '),
            Some('r') => out.push('\r'),
            Some('n') => out.push('\n'),
            Some(other) => out.push(other),
            None => {}
        }
    }
    Cow::Owned(out)
}

/// `nick[!user][@host]` or a server name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrefixRef<'a> {
    pub name: &'a str,
    pub user: Option<&'a str>,
    pub host: Option<&'a str>,
}

impl<'a> PrefixRef<'a> {
    pub fn parse(raw: &'a str) -> Self {
        let (rest, host) = match raw.split_once('@') {
            Some((rest, host)) => (rest, Some(host)),
            None => (raw, None),
        };
        let (name, user) = match rest.split_once('!') {
            Some((name, user)) => (name, Some(user)),
            None => (rest, None),
        };
        Self { name, user, host }
    }
}

/// A message borrowed from a received line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageRef<'a> {
    pub tags: Tags<'a>,
    pub prefix: Option<PrefixRef<'a>>,
    pub command: &'a str,
    pub params: Params<'a>,
    explicit_trailing: bool,
}

impl<'a> MessageRef<'a> {
    /// Parses raw bytes, rejecting malformed UTF-8.
    pub fn parse_bytes(line: &'a [u8]) -> Result<Self, ParseError> {
        Self::parse(std::str::from_utf8(line).map_err(|_| ParseError::InvalidUtf8)?)
    }

    /// Parses one line, with or without its line terminator.
    pub fn parse(line: &'a str) -> Result<Self, ParseError> {
        let line = line.strip_suffix('\n').unwrap_or(line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        if has_forbidden(line) {
            return Err(ParseError::ForbiddenByte);
        }

        let mut rest = line.trim_start_matches(' ');
        if rest.is_empty() {
            return Err(ParseError::Empty);
        }
        let mut tags = Tags::default();
        if let Some(tagged) = rest.strip_prefix('@') {
            let (raw, tail) = next_word(tagged);
            tags = Tags(raw);
            rest = tail;
        }
        let mut prefix = None;
        if let Some(prefixed) = rest.strip_prefix(':') {
            let (raw, tail) = next_word(prefixed);
            prefix = Some(PrefixRef::parse(raw));
            rest = tail;
        }
        let (command, mut rest) = next_word(rest);
        if command.is_empty() {
            return Err(ParseError::MissingCommand);
        }
        if !is_valid_command(command) {
            return Err(ParseError::InvalidCommand);
        }

        let mut params = Params::default();
        let mut explicit_trailing = false;
        while !rest.is_empty() && params.len < MAX_PARAMS {
            let param;
            if let Some(trailing) = rest.strip_prefix(':') {
                explicit_trailing = true;
                (param, rest) = (trailing, "");
            } else if params.len == MAX_PARAMS - 1 {
                // The 15th parameter takes the rest of the line even without ':'.
                (param, rest) = (rest, "");
            } else {
                (param, rest) = next_word(rest);
            }
            params.items[params.len] = param;
            params.len += 1;
        }

        Ok(Self {
            tags,
            prefix,
            command,
            params,
            explicit_trailing,
        })
    }

    /// The final parameter, if it was written with a leading `:`.
    pub fn trailing(&self) -> Option<&'a str> {
        self.params
            .last()
            .copied()
            .filter(|_| self.explicit_trailing)
    }

    pub fn to_owned(&self) -> Message {
        Message {
            tags: self
                .tags
                .iter()
                .map(|(key, value)| Tag::new(key, value))
                .collect(),
            prefix: self.prefix.map(|p| Prefix {
                name: p.name.into(),
                user: p.user.map(Into::into),
                host: p.host.map(Into::into),
            }),
            command: self.command.into(),
            params: self.params.iter().map(|&p| p.into()).collect(),
            explicit_trailing: self.explicit_trailing,
        }
    }
}

/// Splits off the next space-delimited word, skipping runs of spaces after it.
fn next_word(s: &str) -> (&str, &str) {
    match s.split_once(' ') {
        Some((word, rest)) => (word, rest.trim_start_matches(' ')),
        None => (s, ""),
    }
}

fn is_valid_command(c: &str) -> bool {
    !c.is_empty()
        && (c.bytes().all(|b| b.is_ascii_alphabetic())
            || (c.len() == 3 && c.bytes().all(|b| b.is_ascii_digit())))
}

fn has_forbidden(s: &str) -> bool {
    s.bytes().any(|b| matches!(b, b'\0' | b'\r' | b'\n'))
}

/// An owned message tag, holding the unescaped value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag {
    pub key: String,
    pub value: String,
}

impl Tag {
    pub fn new(key: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            value: value.into(),
        }
    }

    /// Appends `key[=escaped-value]` to `out`.
    pub fn encode(&self, out: &mut String) -> Result<(), EncodeError> {
        let reserved = |c: char| matches!(c, ' ' | ';' | '=' | '\0' | '\r' | '\n');
        if self.key.is_empty() || self.key.contains(reserved) {
            return Err(EncodeError::InvalidTagKey);
        }
        if self.value.contains('\0') {
            return Err(EncodeError::ForbiddenByte);
        }
        out.push_str(&self.key);
        if !self.value.is_empty() {
            out.push('=');
        }
        for c in self.value.chars() {
            match c {
                ';' => out.push_str("\\:"),
                ' ' => out.push_str("\\s"),
                '\\' => out.push_str("\\\\"),
                '\r' => out.push_str("\\r"),
                '\n' => out.push_str("\\n"),
                other => out.push(other),
            }
        }
        Ok(())
    }
}

/// Owned form of [`PrefixRef`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prefix {
    pub name: String,
    pub user: Option<String>,
    pub host: Option<String>,
}

impl Prefix {
    pub fn server(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            user: None,
            host: None,
        }
    }

    pub fn user(nick: impl Into<String>, user: impl Into<String>, host: impl Into<String>) -> Self {
        Self {
            name: nick.into(),
            user: Some(user.into()),
            host: Some(host.into()),
        }
    }
}

impl std::fmt::Display for Prefix {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.name)?;
        if let Some(user) = &self.user {
            write!(f, "!{user}")?;
        }
        if let Some(host) = &self.host {
            write!(f, "@{host}")?;
        }
        Ok(())
    }
}

/// An owned message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub tags: Vec<Tag>,
    pub prefix: Option<Prefix>,
    pub command: String,
    pub params: Vec<String>,
    explicit_trailing: bool,
}

impl Message {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            tags: Vec::new(),
            prefix: None,
            command: command.into(),
            params: Vec::new(),
            explicit_trailing: false,
        }
    }

    #[must_use]
    pub fn from(mut self, prefix: Prefix) -> Self {
        self.prefix = Some(prefix);
        self
    }

    #[must_use]
    pub fn param(mut self, param: impl Into<String>) -> Self {
        self.params.push(param.into());
        self
    }

    /// Adds the final parameter, always written with a leading `:`.
    #[must_use]
    pub fn trailing(mut self, text: impl Into<String>) -> Self {
        self.params.push(text.into());
        self.explicit_trailing = true;
        self
    }

    pub fn parse(line: &str) -> Result<Self, ParseError> {
        MessageRef::parse(line).map(|m| m.to_owned())
    }

    /// Parameter `i`, if present.
    pub fn arg(&self, i: usize) -> Option<&str> {
        self.params.get(i).map(String::as_str)
    }

    /// The numeric reply code, if the command is one.
    pub fn numeric(&self) -> Option<u16> {
        if self.command.len() == 3 {
            self.command.parse().ok()
        } else {
            None
        }
    }

    /// Serializes everything but the tags, with CRLF, truncated to 512 bytes.
    ///
    /// Fails instead of emitting a line that would parse differently, so
    /// untrusted text can never smuggle in a second command.
    pub fn encode_body(&self) -> Result<String, EncodeError> {
        let mut out = String::with_capacity(128);
        if let Some(prefix) = &self.prefix {
            // Writing to a String cannot fail.
            let _ = write!(out, ":{prefix}");
            if prefix.name.is_empty() || out.contains(' ') {
                return Err(EncodeError::InvalidPrefix);
            }
            out.push(' ');
        }
        if !is_valid_command(&self.command) {
            return Err(EncodeError::InvalidCommand);
        }
        out.push_str(&self.command);
        for (i, param) in self.params.iter().enumerate() {
            let last = i + 1 == self.params.len();
            let needs_colon = param.is_empty() || param.contains(' ') || param.starts_with(':');
            if needs_colon && !last {
                return Err(EncodeError::InvalidMiddleParam);
            }
            out.push(' ');
            if needs_colon || (last && self.explicit_trailing) {
                out.push(':');
            }
            out.push_str(param);
        }
        if has_forbidden(&out) {
            return Err(EncodeError::ForbiddenByte);
        }
        out.truncate(truncate_utf8(&out, MAX_BODY - 2).len());
        out.push_str("\r\n");
        Ok(out)
    }

    /// Serializes the whole message, tags included, with CRLF.
    pub fn encode(&self) -> Result<String, EncodeError> {
        let body = self.encode_body()?;
        if self.tags.is_empty() {
            return Ok(body);
        }
        let mut out = String::from("@");
        for (i, tag) in self.tags.iter().enumerate() {
            if i > 0 {
                out.push(';');
            }
            tag.encode(&mut out)?;
        }
        out.push(' ');
        out.push_str(&body);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> MessageRef<'_> {
        MessageRef::parse(line).unwrap()
    }

    #[test]
    fn full_message() {
        let m = parse("@time=12:00;+x=a\\sb;flag :al!u@h.example PRIVMSG #c :hi there\r\n");
        assert_eq!(m.tags.get("time").unwrap(), "12:00");
        assert_eq!(m.tags.get("+x").unwrap(), "a b");
        assert_eq!(m.tags.get("flag").unwrap(), "");
        assert_eq!(m.tags.get("nope"), None);
        let p = m.prefix.unwrap();
        assert_eq!(
            (p.name, p.user, p.host),
            ("al", Some("u"), Some("h.example"))
        );
        assert_eq!(m.command, "PRIVMSG");
        assert_eq!(&*m.params, ["#c", "hi there"]);
        assert_eq!(m.trailing(), Some("hi there"));
    }

    #[test]
    fn missing_prefix_and_params() {
        let m = parse("QUIT");
        assert!(m.prefix.is_none() && m.params.is_empty() && m.tags.is_empty());
        assert_eq!(m.trailing(), None);
    }

    #[test]
    fn prefix_forms() {
        let p = |s| PrefixRef::parse(s);
        assert_eq!(p("irc.example").user, None);
        assert_eq!((p("n@h").name, p("n@h").host), ("n", Some("h")));
        assert_eq!((p("n!u").user, p("n!u").host), (Some("u"), None));
    }

    #[test]
    fn trailing_edge_cases() {
        assert_eq!(&*parse("PRIVMSG #c :").params, ["#c", ""]);
        assert_eq!(&*parse("PRIVMSG #c ::)").params, ["#c", ":)"]);
        assert_eq!(&*parse("PRIVMSG #c :  a : b  ").params, ["#c", "  a : b  "]);
        assert_eq!(&*parse("PRIVMSG #c a:b").params, ["#c", "a:b"]);
        assert_eq!(&*parse("JOIN   #a   key ").params, ["#a", "key"]);
    }

    #[test]
    fn fifteenth_param_takes_the_rest() {
        let m = parse("X 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16");
        assert_eq!(m.params.len(), 15);
        assert_eq!(m.params[14], "15 16");
    }

    #[test]
    fn rejects_malformed() {
        let err = |s| MessageRef::parse(s).unwrap_err();
        assert_eq!(err(""), ParseError::Empty);
        assert_eq!(err("   \r\n"), ParseError::Empty);
        assert_eq!(err(":prefix"), ParseError::MissingCommand);
        assert_eq!(err("@tag"), ParseError::MissingCommand);
        assert_eq!(err("@tag :prefix "), ParseError::MissingCommand);
        assert_eq!(err("PR1V x"), ParseError::InvalidCommand);
        assert_eq!(err("12 x"), ParseError::InvalidCommand);
        assert_eq!(err("PING a\0b"), ParseError::ForbiddenByte);
        assert_eq!(err("PING a\rQUIT"), ParseError::ForbiddenByte);
        assert_eq!(
            MessageRef::parse_bytes(b"PRIVMSG #c :\xff\xfe").unwrap_err(),
            ParseError::InvalidUtf8
        );
    }

    #[test]
    fn tag_escaping_round_trips() {
        let value = "a; b\\c\r\nd=e";
        let mut m = Message::new("PING").param("x");
        m.tags = vec![Tag::new("k", value), Tag::new("empty", "")];
        let line = m.encode().unwrap();
        assert_eq!(line, "@k=a\\:\\sb\\\\c\\r\\nd=e;empty PING x\r\n");
        assert_eq!(Message::parse(&line).unwrap(), m);
        assert_eq!(parse("@a=x\\ PING").tags.get("a").unwrap(), "x");
        assert_eq!(parse("@a=1;a=2 PING").tags.get("a").unwrap(), "2");
    }

    #[test]
    fn round_trips() {
        for line in [
            "PING token\r\n",
            ":srv 001 nick :Welcome there\r\n",
            ":n!u@h PRIVMSG #c :one\r\n",
            ":n!u@h TOPIC #c :\r\n",
            "MODE #c +b *!*@h\r\n",
        ] {
            assert_eq!(Message::parse(line).unwrap().encode().unwrap(), line);
        }
    }

    #[test]
    fn encoder_adds_colon_only_when_needed() {
        let enc = |m: Message| m.encode().unwrap();
        assert_eq!(
            enc(Message::new("A").param("b").param("c d")),
            "A b :c d\r\n"
        );
        assert_eq!(enc(Message::new("A").param(":x")), "A ::x\r\n");
        assert_eq!(enc(Message::new("A").param("")), "A :\r\n");
    }

    #[test]
    fn encoder_refuses_injection() {
        let err = |m: Message| m.encode().unwrap_err();
        assert_eq!(
            err(Message::new("PRIVMSG").param("#c").trailing("x\r\nQUIT")),
            EncodeError::ForbiddenByte
        );
        assert_eq!(
            err(Message::new("PRIVMSG").param("a b").trailing("x")),
            EncodeError::InvalidMiddleParam
        );
        assert_eq!(err(Message::new("A B")), EncodeError::InvalidCommand);
        assert_eq!(
            err(Message::new("A").from(Prefix::server("a b"))),
            EncodeError::InvalidPrefix
        );
    }

    #[test]
    fn encoder_truncates_to_512_on_a_char_boundary() {
        let line = Message::new("PRIVMSG")
            .param("#c")
            .trailing("é".repeat(400))
            .encode()
            .unwrap();
        assert!(line.len() <= 512 && line.len() >= 511);
        assert!(line.ends_with("é\r\n"));
    }

    /// Every input must produce a value or an error, never a panic.
    #[test]
    fn arbitrary_bytes_never_panic() {
        let alphabet = b"@:; =\\!a1#\r\n\0\xff\xc3\xa9";
        let mut seed = 0x9e37_79b9_u32;
        for _ in 0..50_000 {
            let mut line = Vec::new();
            for _ in 0..seed % 24 {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                line.push(alphabet[seed as usize % alphabet.len()]);
            }
            seed = seed.wrapping_add(0x6d2b_79f5);
            if let Ok(m) = MessageRef::parse_bytes(&line) {
                let owned = m.to_owned();
                if let Ok(encoded) = owned.encode() {
                    assert_eq!(Message::parse(&encoded).unwrap().params, owned.params);
                }
            }
        }
    }
}
