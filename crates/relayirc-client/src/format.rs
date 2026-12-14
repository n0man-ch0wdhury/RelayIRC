//! Bold text, colours and spoilers: from what people type, such as `**bold**`,
//! to the codes that IRC clients have in common, and from those to styles.
//!
//! The web client does the same in `format.js`.

use std::ops::Range;

const BOLD: char = '\u{2}';
const COLOUR: char = '\u{3}';
const HEX_COLOUR: char = '\u{4}';
const RESET: char = '\u{f}';
const CODE: char = '\u{11}';
const REVERSED: char = '\u{16}';
const ITALIC: char = '\u{1d}';
const STRUCK: char = '\u{1e}';
const UNDERLINE: char = '\u{1f}';

/// In the order of their numbers.
pub const COLOURS: [&str; 16] = [
    "white", "black", "navy", "green", "red", "brown", "purple", "orange", "yellow", "lime",
    "teal", "cyan", "blue", "pink", "grey", "silver",
];

/// Longest first: the mark, and the codes it stands for. A colour on itself
/// cannot be read, which is how clients agree to write spoilers.
const MARKS: [(&str, &str, &str); 5] = [
    ("**", "\u{2}", "\u{2}"),
    ("~~", "\u{1e}", "\u{1e}"),
    ("||", "\u{3}01,01", "\u{3}"),
    ("`", "\u{11}", "\u{11}"),
    ("*", "\u{1d}", "\u{1d}"),
];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Style {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub struck: bool,
    pub code: bool,
    pub reversed: bool,
    /// Numbers of colours.
    pub front: Option<u8>,
    pub back: Option<u8>,
}

impl Style {
    pub fn is_spoiler(self) -> bool {
        self.front.is_some() && self.front == self.back
    }

    /// The setting that a code switches on and off.
    fn switch(&mut self, code: char) -> Option<&mut bool> {
        match code {
            BOLD => Some(&mut self.bold),
            ITALIC => Some(&mut self.italic),
            UNDERLINE => Some(&mut self.underline),
            STRUCK => Some(&mut self.struck),
            CODE => Some(&mut self.code),
            REVERSED => Some(&mut self.reversed),
            _ => None,
        }
    }
}

/// The style of a part of a text, in bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub range: Range<usize>,
    pub style: Style,
}

/// Takes a number of one or two digits off the start.
fn number(text: &str) -> Option<(u8, &str)> {
    let digits = text.bytes().take(2).take_while(u8::is_ascii_digit).count();
    Some((text.get(..digits)?.parse().ok()?, &text[digits..]))
}

fn hex(text: &str) -> Option<&str> {
    let colour = text.get(..6)?;
    let valid = colour.bytes().all(|b| b.is_ascii_hexdigit());
    valid.then(|| &text[6..])
}

fn scan(text: &str) -> (String, Vec<Span>, Style) {
    let mut plain = String::with_capacity(text.len());
    let mut spans: Vec<Span> = Vec::new();
    let mut style = Style::default();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        if let Some(on) = style.switch(c) {
            *on = !*on;
            continue;
        }
        let shown = match c {
            COLOUR => {
                if let Some((front, after)) = number(rest) {
                    style.front = Some(front);
                    rest = after;
                    if let Some((back, after)) = rest.strip_prefix(',').and_then(number) {
                        style.back = Some(back);
                        rest = after;
                    }
                } else {
                    (style.front, style.back) = (None, None);
                }
                continue;
            }
            HEX_COLOUR => {
                if let Some(after) = hex(rest) {
                    rest = after.strip_prefix(',').and_then(hex).unwrap_or(after);
                }
                continue;
            }
            RESET => {
                style = Style::default();
                continue;
            }
            '\t' => ' ',
            '\n' => '\n',
            // Overrides of the direction can disguise who said what.
            '\u{61c}' | '\u{200e}' | '\u{200f}' => continue,
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => continue,
            // These could carry terminal escapes.
            c if c.is_control() => continue,
            c => c,
        };
        let start = plain.len();
        plain.push(shown);
        match spans.last_mut() {
            Some(span) if span.style == style && span.range.end == start => {
                span.range.end = plain.len();
            }
            _ if style == Style::default() => {}
            _ => spans.push(Span {
                range: start..plain.len(),
                style,
            }),
        }
    }
    (plain, spans, style)
}

/// Text without codes and anything that is not safe to display, and the styles
/// of its parts.
pub fn read(text: &str) -> (String, Vec<Span>) {
    let (plain, spans, _) = scan(text);
    (plain, spans)
}

/// The codes that are still in force at the end of a text, for a message that
/// continues it.
pub fn unfinished(text: &str) -> String {
    let (_, _, mut style) = scan(text);
    let mut codes = String::new();
    for code in [BOLD, ITALIC, UNDERLINE, STRUCK, CODE, REVERSED] {
        if style.switch(code).is_some_and(|on| *on) {
            codes.push(code);
        }
    }
    if let Some(front) = style.front {
        codes.push_str(&format!("{COLOUR}{front:02}"));
        if let Some(back) = style.back {
            codes.push_str(&format!(",{back:02}"));
        }
    }
    codes
}

/// Where a mark that begins at `start` ends.
fn closing(text: &str, mark: &str, start: usize) -> Option<usize> {
    let word = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
    let sign = mark.chars().next();
    let before = text[..start].chars().next_back();
    let from = start + mark.len();
    let inner = text[from..].chars().next()?;
    if word(before) || before == sign || inner.is_whitespace() {
        return None;
    }
    let single = mark == "*";
    if single && Some(inner) == sign {
        return None;
    }
    let mut search = from + inner.len_utf8();
    while let Some(found) = text[search..].find(mark) {
        let mut at = search + found;
        // Of several, the last ones: ***both***.
        while mark.len() > 1 && text[at + mark.len()..].chars().next() == sign {
            at += 1;
        }
        let before = text[..at].chars().next_back();
        let after = text[at + mark.len()..].chars().next();
        let double = single && (before == sign || after == sign);
        if !double && !before.is_some_and(char::is_whitespace) && !word(after) {
            return Some(at);
        }
        search = at + 1;
    }
    None
}

/// Turns marks into codes. Those that do not enclose anything stay as they are.
pub fn write(text: &str) -> String {
    let mut coded = String::with_capacity(text.len());
    let mut at = 0;
    while let Some(c) = text[at..].chars().next() {
        let rest = &text[at..];
        if rest.starts_with("https://") || rest.starts_with("http://") {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            coded.push_str(&rest[..end]);
            at += end;
            continue;
        }
        let escaped = rest.strip_prefix('\\').and_then(|r| r.chars().next());
        if let Some(sign) = escaped.filter(|c| "*~|`".contains(*c)) {
            coded.push(sign);
            at += 2;
            continue;
        }
        let mut marks = MARKS.iter().filter(|(mark, ..)| rest.starts_with(mark));
        let found =
            marks.find_map(|&(mark, on, off)| Some((mark, on, off, closing(text, mark, at)?)));
        if let Some((mark, on, off, end)) = found {
            let inner = &text[at + mark.len()..end];
            coded.push_str(on);
            if mark == "`" {
                coded.push_str(inner);
            } else {
                coded.push_str(&write(inner));
            }
            coded.push_str(off);
            at = end + mark.len();
        } else {
            coded.push(c);
            at += c.len_utf8();
        }
    }
    coded
}

/// Text in a colour, if there is one of that name.
pub fn coloured(name: &str, text: &str) -> Option<String> {
    let number = COLOURS.iter().position(|c| c.eq_ignore_ascii_case(name))?;
    // A comma would be taken for that of a background.
    let apart = if text.starts_with(',') {
        "\u{2}\u{2}"
    } else {
        ""
    };
    Some(format!("{COLOUR}{number:02}{apart}{}", write(text)))
}

/// Cuts a text at the edges of its spans.
pub fn pieces<'a>(text: &'a str, spans: &[Span]) -> Vec<(&'a str, Style)> {
    let mut all = Vec::new();
    let mut end = 0;
    for Span { range, style } in spans {
        all.push((&text[end..range.start], Style::default()));
        all.push((&text[range.clone()], *style));
        end = range.end;
    }
    all.push((&text[end..], Style::default()));
    all.retain(|(piece, _)| !piece.is_empty());
    all
}

pub const VEIL: &str = "▒▒▒";

/// What may be shown, in one line, where people have not asked for spoilers.
pub fn veiled(text: &str, spans: &[Span]) -> String {
    let pieces = pieces(text, spans).into_iter();
    pieces
        .map(|(piece, style)| if style.is_spoiler() { VEIL } else { piece })
        .collect::<String>()
        .replace('\n', " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(text: &str) -> Vec<(String, Style)> {
        let (plain, spans) = read(text);
        let shown = |span: Span| (plain[span.range].to_owned(), span.style);
        spans.into_iter().map(shown).collect()
    }

    #[test]
    fn marks() {
        // The same as in the tests of the web client.
        let none = Style::default();
        let bold = Style { bold: true, ..none };
        let italic = Style {
            italic: true,
            ..none
        };
        let struck = Style {
            struck: true,
            ..none
        };
        let code = Style { code: true, ..none };
        let both = Style {
            italic: true,
            ..bold
        };
        let spoiler = Style {
            front: Some(1),
            back: Some(1),
            ..none
        };
        let untouched = "2*3*4 5 * 6 * 7 a||b||c **kwargs, *args";
        let cases = [
            ("a **b c** d", "a b c d", vec![("b c", bold)]),
            (
                "*a* ~~b~~ `*c*`",
                "a b *c*",
                vec![("a", italic), ("b", struck), ("*c*", code)],
            ),
            ("***x***", "x", vec![("x", both)]),
            (
                "**a *b* c**",
                "a b c",
                vec![("a ", bold), ("b", both), (" c", bold)],
            ),
            ("||it was 5||!", "it was 5!", vec![("it was 5", spoiler)]),
            (untouched, untouched, vec![]),
            (
                "https://a.b/*c* \\*d\\* ** x",
                "https://a.b/*c* *d* ** x",
                vec![],
            ),
            ("**é** \"*ü*\"", "é \"ü\"", vec![("é", bold), ("ü", italic)]),
        ];
        for (typed, text, spans) in cases {
            let coded = write(typed);
            assert_eq!(read(&coded).0, text);
            let spans: Vec<_> = spans.into_iter().map(|(t, s)| (t.to_owned(), s)).collect();
            assert_eq!(shown(&coded), spans, "{typed}");
        }
    }

    #[test]
    fn codes() {
        let colours = |text: &str| -> Vec<(String, Option<u8>, Option<u8>)> {
            let shown = shown(text).into_iter();
            shown.map(|(t, s)| (t, s.front, s.back)).collect()
        };
        assert_eq!(
            colours("\u{3}4,12a\u{3}5b\u{3}c\u{4}FF0000x"),
            [
                ("a".into(), Some(4), Some(12)),
                ("b".into(), Some(5), Some(12))
            ]
        );
        assert_eq!(
            colours(&coloured("Red", ",5").unwrap()),
            [(",5".into(), Some(4), None)]
        );
        assert_eq!(coloured("reddish", "x"), None);
        assert_eq!(unfinished("\u{2}a\u{3}4,12b"), "\u{2}\u{3}04,12");
        let (text, spans) = read(&write("He ||dies||."));
        assert_eq!(veiled(&text, &spans), "He ▒▒▒.");
    }
}
