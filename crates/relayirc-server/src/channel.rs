//! Channel state and the rules that depend only on it.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use relayirc_proto::{irc_eq, irc_lower};

use crate::history::format_retention;
use crate::hub::UserId;

pub const MAX_BANS: usize = 100;
pub const MAX_MASK_LEN: usize = 100;
pub const MAX_KEY_LEN: usize = 30;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Member {
    pub op: bool,
    pub voice: bool,
}

impl Member {
    /// The `NAMES`/`WHO` prefix: the highest one, or all with `multi-prefix`.
    pub fn prefix(self, multi: bool) -> &'static str {
        match (self.op, self.voice) {
            (true, true) if multi => "@+",
            (true, _) => "@",
            (false, true) => "+",
            (false, false) => "",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Topic {
    pub text: String,
    pub set_by: String,
    pub set_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ban {
    pub mask: String,
    pub set_by: String,
    pub set_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Modes {
    /// `+i`: an invitation is required to join.
    pub invite_only: bool,
    /// `+m`: only operators and voiced members may speak.
    pub moderated: bool,
    /// `+n`: only members may speak.
    pub no_external: bool,
    /// `+s`: hidden from those who are not in it.
    pub secret: bool,
    /// `+t`: only operators may change the topic.
    pub topic_lock: bool,
    /// `+D`: kept messages are deleted once every member has them.
    pub until_seen: bool,
}

impl Modes {
    /// The flag for a mode letter, or `None` if there is no such simple mode.
    pub fn flag_mut(&mut self, letter: char) -> Option<&mut bool> {
        match letter {
            'i' => Some(&mut self.invite_only),
            'm' => Some(&mut self.moderated),
            'n' => Some(&mut self.no_external),
            's' => Some(&mut self.secret),
            't' => Some(&mut self.topic_lock),
            'D' => Some(&mut self.until_seen),
            _ => None,
        }
    }
}

impl std::fmt::Display for Modes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("+")?;
        for (set, letter) in [
            (self.until_seen, "D"),
            (self.invite_only, "i"),
            (self.moderated, "m"),
            (self.no_external, "n"),
            (self.secret, "s"),
            (self.topic_lock, "t"),
        ] {
            if set {
                f.write_str(letter)?;
            }
        }
        Ok(())
    }
}

/// `+r`: who a channel belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ownership {
    /// An account.
    pub owner: String,
    /// `+a`: accounts that are always operators, besides the owner.
    pub operators: Vec<String>,
}

impl Ownership {
    pub fn is_owner(&self, account: &str) -> bool {
        irc_eq(&self.owner, account)
    }

    pub fn is_operator(&self, account: &str) -> bool {
        self.is_owner(account) || self.operators.iter().any(|name| irc_eq(name, account))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinDenied {
    InviteOnly,
    Banned,
    WrongKey,
    Full,
}

#[derive(Debug)]
pub struct Channel {
    /// The name as first typed; lookups use the case-folded form.
    pub name: String,
    pub created_at: i64,
    pub topic: Option<Topic>,
    pub modes: Modes,
    /// `+k`: the password for joining.
    pub key: Option<String>,
    /// `+l`: how many members there may be.
    pub limit: Option<u32>,
    /// `+H`: how long messages are kept for members who are away.
    pub retention: Option<Duration>,
    /// `None` unless registered.
    pub ownership: Option<Ownership>,
    pub bans: Vec<Ban>,
    pub members: BTreeMap<UserId, Member>,
    /// Users with an unused invitation.
    pub invited: HashSet<UserId>,
}

impl Channel {
    pub fn new(name: &str, created_at: i64) -> Self {
        Self {
            name: name.into(),
            created_at,
            topic: None,
            modes: Modes {
                invite_only: false,
                moderated: false,
                no_external: true,
                secret: false,
                topic_lock: true,
                until_seen: false,
            },
            key: None,
            limit: None,
            retention: None,
            ownership: None,
            bans: Vec::new(),
            members: BTreeMap::new(),
            invited: HashSet::new(),
        }
    }

    pub fn is_op(&self, id: UserId) -> bool {
        self.members.get(&id).is_some_and(|m| m.op)
    }

    /// The channel's modes as reported by `MODE`: letters, then parameters. The
    /// key is only for members.
    pub fn mode_params(&self, show_key: bool) -> Vec<String> {
        let registered = if self.ownership.is_some() { "r" } else { "" };
        let mut modes = vec![format!("{}{registered}", self.modes)];
        let key = self.key.as_ref();
        for (letter, param) in [
            (
                'k',
                key.map(|key| if show_key { key } else { "*" }.to_owned()),
            ),
            ('l', self.limit.map(|limit| limit.to_string())),
            ('H', self.retention.map(format_retention)),
        ] {
            if let Some(param) = param {
                modes[0].push(letter);
                modes.push(param);
            }
        }
        modes
    }

    /// `hostmask` is the user's full `nick!user@host`.
    pub fn is_banned(&self, hostmask: &str) -> bool {
        !self.bans.is_empty() && {
            let folded = irc_lower(hostmask);
            self.bans
                .iter()
                .any(|ban| glob_match(&irc_lower(&ban.mask), &folded))
        }
    }

    /// An invitation overrides `+i` and `+k`, but neither a ban nor the limit, as
    /// any member can invite.
    pub fn check_join(
        &self,
        id: UserId,
        hostmask: &str,
        key: Option<&str>,
    ) -> Result<(), JoinDenied> {
        let invited = self.invited.contains(&id);
        let full = |limit| self.members.len() >= limit as usize;
        if self.is_banned(hostmask) {
            Err(JoinDenied::Banned)
        } else if self.modes.invite_only && !invited {
            Err(JoinDenied::InviteOnly)
        } else if self.key.is_some() && self.key.as_deref() != key && !invited {
            Err(JoinDenied::WrongKey)
        } else if self.limit.is_some_and(full) {
            Err(JoinDenied::Full)
        } else {
            Ok(())
        }
    }

    pub fn can_speak(&self, id: UserId, hostmask: &str) -> bool {
        match self.members.get(&id) {
            Some(m) if m.op || m.voice => true,
            Some(_) => !self.modes.moderated && !self.is_banned(hostmask),
            None => !self.modes.no_external && !self.modes.moderated && !self.is_banned(hostmask),
        }
    }
}

/// Whether a channel can have this password. It must fit a list of them as a
/// parameter of `JOIN`.
pub fn is_valid_key(key: &str) -> bool {
    (1..=MAX_KEY_LEN).contains(&key.len())
        && !key.starts_with(':')
        && key != "*"
        && !key.contains(|c: char| c == ',' || c.is_whitespace() || c.is_control())
}

/// Expands shorthand ban masks to `nick!user@host` form.
pub fn normalize_mask(mask: &str) -> String {
    let (left, host) = match mask.split_once('@') {
        Some((left, host)) => (Some(left), host),
        None => (None, "*"),
    };
    let star = |s: &str| {
        if s.is_empty() {
            "*".into()
        } else {
            s.to_owned()
        }
    };
    let (nick, user) = match (left, mask.split_once('!')) {
        // "user@host", with no nick part
        (Some(left), None) => ("*".into(), star(left)),
        (Some(left), Some(_)) => {
            let (nick, user) = left.split_once('!').unwrap_or((left, "*"));
            (star(nick), star(user))
        }
        (None, Some((nick, user))) => (star(nick), star(user)),
        (None, None) => (star(mask), "*".into()),
    };
    format!("{nick}!{user}@{}", star(host))
}

/// Matches `*` and `?` wildcards. Runs in O(pattern × text) at worst, so a
/// hostile mask cannot stall the hub.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let (p, t) = (pattern.as_bytes(), text.as_bytes());
    let (mut pi, mut ti) = (0, 0);
    let mut backtrack = None;
    while ti < t.len() {
        match p.get(pi) {
            Some(b'*') => {
                backtrack = Some((pi + 1, ti));
                pi += 1;
            }
            Some(&c) if c == b'?' || c == t[ti] => {
                pi += 1;
                ti += 1;
            }
            _ => match backtrack {
                Some((after_star, matched)) => {
                    pi = after_star;
                    ti = matched + 1;
                    backtrack = Some((after_star, ti));
                }
                None => return false,
            },
        }
    }
    p[pi..].iter().all(|&c| c == b'*')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globbing() {
        for (pattern, text, expected) in [
            ("*!*@host", "a!b@host", true),
            ("a?c", "abc", true),
            ("a?c", "ac", false),
            ("*a*b*c", "xxaxxbxxc", true),
            ("*a*b*c", "xxaxxbxx", false),
            ("", "", true),
            ("*", "", true),
            ("", "a", false),
        ] {
            assert_eq!(glob_match(pattern, text), expected, "{pattern} {text}");
        }
        // Exponential in a naive recursive matcher.
        assert!(!glob_match(&"*a".repeat(50), &"a".repeat(49)));
    }

    #[test]
    fn mask_normalization() {
        for (input, expected) in [
            ("bob", "bob!*@*"),
            ("bob!u", "bob!u@*"),
            ("u@h", "*!u@h"),
            ("a!b@c", "a!b@c"),
            ("@h", "*!*@h"),
            ("!@", "*!*@*"),
        ] {
            assert_eq!(normalize_mask(input), expected);
        }
    }

    #[test]
    fn speaking_rules() {
        let mut c = Channel::new("#c", 0);
        c.members.insert(UserId(1), Member::default());
        c.members.insert(
            UserId(2),
            Member {
                op: false,
                voice: true,
            },
        );
        assert!(c.can_speak(UserId(1), "a!b@c"));
        assert!(!c.can_speak(UserId(9), "x!y@z"), "+n blocks outsiders");
        c.modes.moderated = true;
        assert!(!c.can_speak(UserId(1), "a!b@c"));
        assert!(c.can_speak(UserId(2), "v!b@c"));
        c.modes.moderated = false;
        c.bans.push(Ban {
            mask: "A!*@*".into(),
            set_by: "op".into(),
            set_at: 0,
        });
        assert!(
            !c.can_speak(UserId(1), "a!b@c"),
            "bans are case-insensitive"
        );
        assert!(c.can_speak(UserId(2), "a!b@c"), "voice overrides a ban");
        assert_eq!(
            c.check_join(UserId(3), "a!b@c", None),
            Err(JoinDenied::Banned)
        );
    }
}
