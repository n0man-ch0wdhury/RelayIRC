//! Identifier rules: nicknames, channel names, and case folding.

pub const MAX_NICK_LEN: usize = 30;
pub const MAX_CHANNEL_LEN: usize = 50;

/// Folds one character under `CASEMAPPING=rfc1459`, where `{}|^` are the
/// lowercase forms of `[]\~`.
fn fold(c: char) -> char {
    match c {
        '[' => '{',
        ']' => '}',
        '\\' => '|',
        '~' => '^',
        other => other.to_ascii_lowercase(),
    }
}

/// Lowercases an identifier under `CASEMAPPING=rfc1459`.
pub fn irc_lower(s: &str) -> String {
    s.chars().map(fold).collect()
}

/// Compares two identifiers under `CASEMAPPING=rfc1459`.
pub fn irc_eq(a: &str, b: &str) -> bool {
    a.chars().map(fold).eq(b.chars().map(fold))
}

/// RFC 2812 nickname grammar: a letter or special, then letters, digits,
/// specials or `-`.
pub fn is_valid_nick(nick: &str) -> bool {
    let special = |b: u8| matches!(b, b'['..=b'`' | b'{'..=b'}');
    let mut bytes = nick.bytes();
    nick.len() <= MAX_NICK_LEN
        && bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || special(b))
        && bytes.all(|b| b.is_ascii_alphanumeric() || special(b) || b == b'-')
}

/// `#` followed by at least one character, excluding separators and controls.
pub fn is_valid_channel(name: &str) -> bool {
    name.len() <= MAX_CHANNEL_LEN
        && name.strip_prefix('#').is_some_and(|rest| {
            !rest.is_empty()
                && !rest
                    .chars()
                    .any(|c| c.is_control() || c.is_whitespace() || matches!(c, ',' | ':'))
        })
}

/// Longest prefix of `s` that fits in `max` bytes without splitting a character.
pub fn truncate_utf8(s: &str, max: usize) -> &str {
    &s[..s.floor_char_boundary(max)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_folding_follows_rfc1459() {
        assert_eq!(irc_lower("Nick[]\\~"), "nick{}|^");
        assert!(irc_eq("#Chan[1]", "#chan{1}"));
        assert!(!irc_eq("abc", "abcd"));
    }

    #[test]
    fn nick_rules() {
        for ok in ["alice", "[bot]", "_x", "a-1", "`tick", "^^", "a|b"] {
            assert!(is_valid_nick(ok), "{ok}");
        }
        let long = "a".repeat(MAX_NICK_LEN + 1);
        for bad in [
            "", "1abc", "-a", "a b", "a!b", "a@b", "#a", "é", "a~", &long,
        ] {
            assert!(!is_valid_nick(bad), "{bad}");
        }
    }

    #[test]
    fn channel_rules() {
        assert!(is_valid_channel("#rust"));
        assert!(is_valid_channel("#été"));
        for bad in ["", "#", "rust", "#a b", "#a,b", "#a\u{7}", "#a:b"] {
            assert!(!is_valid_channel(bad), "{bad}");
        }
    }

    #[test]
    fn truncation_respects_char_boundaries() {
        assert_eq!(truncate_utf8("aé", 2), "a");
        assert_eq!(truncate_utf8("aé", 3), "aé");
        assert_eq!(truncate_utf8("abc", 10), "abc");
    }
}
