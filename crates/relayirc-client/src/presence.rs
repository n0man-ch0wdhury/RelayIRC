//! Who comes and goes, in short.
//!
//! The web client does the same in `irc.js`.

use std::collections::HashMap;

use relayirc_proto::irc_lower;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Presence {
    Joined(String),
    Left(String),
    Renamed(String, String),
}

struct Person {
    first: String,
    nick: String,
    /// They were there at the beginning.
    before: bool,
    now: bool,
    /// They were away at some time.
    left: bool,
}

fn listed(names: &[String]) -> String {
    let more;
    let (start, last) = match names {
        [] => return String::new(),
        [name] => return name.clone(),
        [a, b, c, d, rest @ ..] if rest.len() > 1 => {
            more = format!("{} others", rest.len());
            ([a, b, c, d].map(String::as_str).join(", "), &more)
        }
        [start @ .., last] => (start.join(", "), last),
    };
    format!("{start} and {last}")
}

/// What all the coming and going amounts to: someone who joined and left again
/// is named once.
pub fn summary<'a>(changes: impl IntoIterator<Item = &'a Presence>) -> String {
    let mut people: Vec<Person> = Vec::new();
    let mut by_name: HashMap<String, usize> = HashMap::new();
    for change in changes {
        let (Presence::Joined(nick) | Presence::Left(nick) | Presence::Renamed(nick, _)) = change;
        let index = *by_name.entry(irc_lower(nick)).or_insert_with(|| {
            people.push(Person {
                first: nick.clone(),
                nick: nick.clone(),
                before: !matches!(change, Presence::Joined(_)),
                now: true,
                left: false,
            });
            people.len() - 1
        });
        let person = &mut people[index];
        match change {
            Presence::Joined(_) => person.now = true,
            Presence::Left(_) => (person.now, person.left) = (false, true),
            Presence::Renamed(_, to) => {
                person.nick.clone_from(to);
                by_name.remove(&irc_lower(nick));
                by_name.insert(irc_lower(to), index);
            }
        }
    }

    let mut parts = Vec::new();
    for (before, now, what) in [
        (false, true, "joined"),
        (true, true, "left and came back"),
        (false, false, "joined and left"),
        (true, false, "left"),
    ] {
        let fits = |p: &&Person| p.before == before && p.now == now && (p.left || !before);
        let names: Vec<String> = people.iter().filter(fits).map(|p| p.nick.clone()).collect();
        if !names.is_empty() {
            parts.push(format!("{} {what}", listed(&names)));
        }
    }
    let stayed = people.iter().filter(|p| p.before && !p.left);
    let renamed: Vec<String> = stayed
        .map(|Person { first, nick, .. }| {
            if first == nick {
                format!("{nick} changed names and back")
            } else {
                format!("{first} is now {nick}")
            }
        })
        .collect();
    if !renamed.is_empty() {
        parts.push(listed(&renamed));
    }
    parts.join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_short() {
        // The same as in the tests of the web client.
        for (changes, expected) in [
            ("+a +b +c", "a, b and c joined"),
            ("+a -vic +b", "a and b joined; vic left"),
            ("+a -a +b -B", "a and b joined and left"),
            ("-vic +vic", "vic left and came back"),
            (
                "vic>x x>y -alice alice2>z",
                "alice left; vic is now y and alice2 is now z",
            ),
            ("+a a>b", "b joined"),
            ("-vic alice>vic", "vic left; alice is now vic"),
            ("vic>x x>vic", "vic changed names and back"),
            ("+a +b +c +d +e", "a, b, c, d and e joined"),
            ("+a +b +c +d +e +f", "a, b, c, d and 2 others joined"),
        ] {
            let parse = |change: &str| match (change.split_once('>'), change.split_at(1)) {
                (Some((nick, to)), _) => Presence::Renamed(nick.into(), to.into()),
                (_, ("+", nick)) => Presence::Joined(nick.into()),
                (_, (_, nick)) => Presence::Left(nick.into()),
            };
            let changes: Vec<Presence> = changes.split(' ').map(parse).collect();
            assert_eq!(summary(&changes), expected, "{changes:?}");
        }
    }
}
