//! Drawing. Reads the state and never changes it.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line as Row, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use unicode_width::UnicodeWidthStr;

use crate::app::{App, Buffer, BufferKind, Line, LineKind, wrap};

const SIDEBAR_WIDTH: u16 = 20;
const MEMBERS_WIDTH: u16 = 18;
/// Narrower than this, the side panes give way to the messages.
const MIN_WIDTH_FOR_SIDEBAR: u16 = 60;
const MIN_WIDTH_FOR_MEMBERS: u16 = 80;
/// Columns taken by `HH:MM `, which wrapped rows are indented by.
const TIME_WIDTH: usize = 6;

const DIM: Style = Style::new().fg(Color::DarkGray);
const BAR: Style = Style::new().fg(Color::White).bg(Color::Blue);
const NICK_COLORS: [Color; 6] = [
    Color::Cyan,
    Color::Green,
    Color::Yellow,
    Color::Magenta,
    Color::LightBlue,
    Color::LightRed,
];

pub fn draw(frame: &mut Frame, app: &App) {
    let area = frame.area();
    let buffer = app.active_buffer();
    let sidebar = if area.width >= MIN_WIDTH_FOR_SIDEBAR {
        SIDEBAR_WIDTH
    } else {
        0
    };
    let members = if area.width >= MIN_WIDTH_FOR_MEMBERS && buffer.has_members() {
        MEMBERS_WIDTH
    } else {
        0
    };
    let [left, center, right] = Layout::horizontal([
        Constraint::Length(sidebar),
        Constraint::Min(1),
        Constraint::Length(members),
    ])
    .areas(area);
    let [title, messages, status, input] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(center);

    if sidebar > 0 {
        draw_sidebar(frame, app, left);
    }
    if members > 0 {
        draw_members(frame, app, right);
    }
    draw_title(frame, buffer, title);
    draw_messages(frame, buffer, messages);
    draw_status(frame, app, status);
    draw_input(frame, app, input);
}

fn draw_sidebar(frame: &mut Frame, app: &App, area: Rect) {
    let block = Block::new().borders(Borders::RIGHT).border_style(DIM);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let rows: Vec<Row> = app
        .buffers
        .iter()
        .enumerate()
        .map(|(index, buffer)| {
            let style = if index == app.active {
                Style::new().add_modifier(Modifier::REVERSED)
            } else if buffer.highlight {
                Style::new()
                    .fg(Color::LightRed)
                    .add_modifier(Modifier::BOLD)
            } else if buffer.unread > 0 {
                Style::new().add_modifier(Modifier::BOLD)
            } else {
                Style::new().fg(Color::Gray)
            };
            let badge = match buffer.unread {
                0 => String::new(),
                n if n > 99 => " 99+".into(),
                n => format!(" {n}"),
            };
            let room = usize::from(inner.width).saturating_sub(badge.len());
            let name = clip(&buffer.name, room);
            let gap = " ".repeat(room.saturating_sub(name.width()));
            Row::styled(format!("{name}{gap}{badge}"), style)
        })
        .collect();
    // Keep the active buffer in view when there are more than fit.
    let offset = (app.active + 1).saturating_sub(usize::from(inner.height));
    let rows: Vec<Row> = rows.into_iter().skip(offset).collect();
    frame.render_widget(Paragraph::new(rows), inner);
}

fn draw_members(frame: &mut Frame, app: &App, area: Rect) {
    let block = Block::new().borders(Borders::LEFT).border_style(DIM);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let members = app.sorted_members();
    let height = usize::from(inner.height);
    let mut rows: Vec<Row> = members
        .iter()
        .take(height)
        .map(|member| {
            let symbol = member.status.chars().next().unwrap_or(' ');
            let style = if app.is_absent(&member.nick) {
                DIM
            } else {
                nick_style(&member.nick)
            };
            Row::from(vec![
                Span::styled(symbol.to_string(), Style::new().fg(Color::LightGreen)),
                Span::styled(member.nick.clone(), style),
            ])
        })
        .collect();
    if members.len() > height
        && let Some(last) = rows.last_mut()
    {
        *last = Row::styled(format!(" +{} more", members.len() - height + 1), DIM);
    }
    frame.render_widget(Paragraph::new(rows), inner);
}

fn draw_title(frame: &mut Frame, buffer: &Buffer, area: Rect) {
    let title = if buffer.topic.is_empty() {
        format!(" {}", buffer.name)
    } else {
        format!(" {} | {}", buffer.name, buffer.topic)
    };
    frame.render_widget(Paragraph::new(title).style(BAR), area);
}

fn draw_messages(frame: &mut Frame, buffer: &Buffer, area: Rect) {
    let height = usize::from(area.height);
    // Fill from the bottom up, so the cost depends on the screen and not on
    // the length of the scrollback.
    let mut rows: Vec<Row> = Vec::with_capacity(height);
    for line in buffer.lines.iter().rev().skip(buffer.scroll) {
        if rows.len() >= height {
            break;
        }
        rows.extend(render_line(line, usize::from(area.width)).into_iter().rev());
    }
    rows.truncate(height);
    rows.reverse();
    let top = u16::try_from(height - rows.len()).unwrap_or(0);
    let area = Rect {
        y: area.y + top,
        height: area.height - top,
        ..area
    };
    frame.render_widget(Paragraph::new(rows), area);
}

fn render_line(line: &Line, width: usize) -> Vec<Row<'static>> {
    let head = match line.kind {
        LineKind::Message => format!("<{}> ", line.from),
        LineKind::Action => format!("* {} ", line.from),
        LineKind::Notice => format!("-{}- ", line.from),
        LineKind::Event => "-- ".into(),
        LineKind::Info => String::new(),
        LineKind::Error => "!! ".into(),
    };
    let body = match line.kind {
        _ if line.deleted => DIM,
        _ if line.highlight => Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        LineKind::Message | LineKind::Info => Style::new(),
        LineKind::Action => Style::new().add_modifier(Modifier::ITALIC),
        LineKind::Notice => Style::new().fg(Color::Cyan),
        LineKind::Event => DIM,
        LineKind::Error => Style::new().fg(Color::LightRed),
    };
    let head_style = match line.kind {
        LineKind::Message | LineKind::Action | LineKind::Notice => nick_style(&line.from),
        _ => body,
    };
    let mark = if line.is_edited() { " (edited)" } else { "" };
    let text = format!("{head}{}{mark}", line.text);
    wrap(&text, width.saturating_sub(TIME_WIDTH))
        .into_iter()
        .enumerate()
        .map(|(i, range)| {
            let margin = if i == 0 {
                line.time.format("%H:%M ").to_string()
            } else {
                " ".repeat(TIME_WIDTH)
            };
            let split = head.len().clamp(range.start, range.end);
            Row::from(vec![
                Span::styled(margin, DIM),
                Span::styled(text[range.start..split].to_owned(), head_style),
                Span::styled(text[split..range.end].to_owned(), body),
            ])
        })
        .collect()
}

fn draw_status(frame: &mut Frame, app: &App, area: Rect) {
    let mut spans = vec![Span::raw(format!(" {} ", app.nick))];
    if !app.connected {
        let alert = Style::new().fg(Color::White).bg(Color::Red);
        spans.push(Span::styled(" DISCONNECTED ", alert));
        spans.push(Span::raw(" /reconnect to try now "));
    }
    if app.away.is_some() {
        spans.push(Span::raw("(away) "));
    }
    let scroll = app.active_buffer().scroll;
    if scroll > 0 {
        spans.push(Span::raw(format!("| {scroll} newer, PgDn ")));
    }
    match app.typing()[..] {
        [] => {}
        [nick] => spans.push(Span::raw(format!("| {nick} is typing "))),
        [a, b] => spans.push(Span::raw(format!("| {a}, {b} are typing "))),
        _ => spans.push(Span::raw("| several are typing ")),
    }
    let activity = app.activity();
    if !activity.is_empty() {
        spans.push(Span::raw("| new: "));
        for (_, buffer) in activity {
            let style = if buffer.highlight {
                Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD)
            } else {
                Style::new()
            };
            spans.push(Span::styled(format!("{} ", buffer.name), style));
        }
    }
    frame.render_widget(Paragraph::new(Row::from(spans)).style(BAR), area);
}

fn draw_input(frame: &mut Frame, app: &App, area: Rect) {
    let prompt = match app.active_buffer().kind {
        BufferKind::Server => "/ ",
        BufferKind::Channel | BufferKind::Query => "> ",
    };
    let (text, cursor) = app.input.displayed();
    let room = usize::from(area.width).saturating_sub(prompt.len() + 1);
    let column = text[..cursor].width();
    // Scroll sideways so that the cursor is always visible.
    let hidden = column.saturating_sub(room);
    let mut skipped = 0;
    let start = text
        .char_indices()
        .find(|(_, c)| {
            let done = skipped >= hidden;
            skipped += unicode_width::UnicodeWidthChar::width(*c).unwrap_or(0);
            done
        })
        .map_or(text.len(), |(i, _)| i);
    let visible = &text[start..];
    let row = Row::from(vec![Span::styled(prompt, DIM), Span::raw(visible)]);
    frame.render_widget(Paragraph::new(row), area);

    let before = text.get(start..cursor).unwrap_or_default();
    let x = u16::try_from(prompt.len() + before.width()).unwrap_or(u16::MAX);
    let x = area.x.saturating_add(x).min(area.right().saturating_sub(1));
    frame.set_cursor_position(Position::new(x, area.y));
}

fn nick_style(nick: &str) -> Style {
    let hash = nick.bytes().fold(0_usize, |h, b| {
        h.wrapping_mul(31)
            .wrapping_add(b.to_ascii_lowercase().into())
    });
    Style::new().fg(NICK_COLORS[hash % NICK_COLORS.len()])
}

/// The longest prefix of `s` that fits in `columns`.
fn clip(s: &str, columns: usize) -> &str {
    let mut used = 0;
    for (i, c) in s.char_indices() {
        used += unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if used > columns {
            return &s[..i];
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Identity;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use relayirc_proto::Message;

    fn app() -> App {
        let identity = Identity {
            nick: "me".into(),
            user: "me".into(),
            password: None,
            login: None,
            private: true,
            channels: vec![],
            ignored: vec![],
            monitored: vec![],
        };
        let mut app = App::new("irc.test", &identity);
        for line in [
            ":s 001 me :Welcome",
            ":me!u@h JOIN #rust",
            ":s 332 me #rust :All about crabs",
            ":s 353 me = #rust :@ferris me",
            ":s 366 me #rust :End",
            ":ferris!u@h PRIVMSG #rust :a long line that has to wrap because it does not fit",
            ":ferris!u@h PRIVMSG me :psst",
        ] {
            app.on_message(&Message::parse(line).unwrap());
        }
        app
    }

    fn screen(app: &App, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| draw(frame, app)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect())
            .collect()
    }

    #[test]
    fn full_layout() {
        let rows = screen(&app(), 90, 12);
        assert!(rows[0].contains("#rust | All about crabs"), "{rows:#?}");
        assert!(rows[0].contains("@ferris"), "{rows:#?}");
        assert!(
            rows[2].starts_with("ferris") && rows[2].contains(" 1│"),
            "{rows:#?}"
        );
        assert!(rows[8].contains("<ferris> a long line"), "{rows:#?}");
        assert!(rows[9].contains("│      it does not fit"), "{rows:#?}");
        assert!(rows[10].contains("new: ferris"), "{rows:#?}");
    }

    #[test]
    fn side_panes_yield_on_narrow_terminals() {
        let rows = screen(&app(), 40, 12);
        assert!(rows[0].starts_with(" #rust"), "{rows:#?}");
    }

    #[test]
    fn any_size_renders() {
        let mut app = app();
        app.on_paste(&"日本 wide text ".repeat(20));
        for width in 1..100 {
            for height in [1, 2, 3, 4, 10] {
                screen(&app, width, height);
            }
        }
    }
}
