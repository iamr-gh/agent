//! Read-only session cockpit. Disk I/O stays off the input/render thread.
mod catalog;

use catalog::{Catalog, Entry, Status, THEMES};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use llm_api::Result;
use ratatui::{
    Frame,
    layout::{Constraint, Layout},
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span},
    widgets::{
        Block, Borders, List, ListItem, ListState, Paragraph, Scrollbar, ScrollbarOrientation,
        ScrollbarState, Wrap,
    },
};
use std::{
    io::{self, IsTerminal},
    sync::mpsc,
    thread,
    time::Duration,
};
use unicode_segmentation::UnicodeSegmentation;

const ACCENT: Color = Color::Cyan;
const DIM: Color = Color::Gray;
const SELECTED: Color = Color::Blue;

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum View {
    #[default]
    Inbox,
    Themes,
    History,
}

#[derive(Default)]
struct App {
    catalog: Catalog,
    loaded: bool,
    view: View,
    theme: usize,
    query: String,
    terms: Vec<String>,
    editing: Option<String>,
    help: bool,
    reading: bool,
    rows: Vec<usize>,
    list: ListState,
    scroll: usize,
    max_scroll: usize,
    page: usize,
    list_page: usize,
    jump: Option<usize>,
}

fn all_terms(terms: &[String], contains: impl Fn(&str) -> bool) -> bool {
    terms.iter().all(|term| contains(term))
}

fn matching_message(entry: &Entry, terms: &[String]) -> Option<usize> {
    if terms.is_empty() {
        return None;
    }
    entry
        .saved
        .as_ref()?
        .messages
        .iter()
        .position(|m| all_terms(terms, |t| m.folded.contains(t)))
}

fn excerpt(text: &str, terms: &[String]) -> String {
    let mut words = text.split_whitespace();
    // Show the first matching word rather than the beginning of a long message.
    let found = words.by_ref().enumerate().find(|(_, word)| {
        let word = word.to_lowercase();
        terms.iter().any(|term| word.contains(term))
    });
    if found.is_none() {
        words = text.split_whitespace();
    }
    let prefix = if found.is_some_and(|(i, _)| i > 0) {
        "… "
    } else {
        ""
    };
    prefix
        .chars()
        .chain(
            found
                .map(|(_, word)| word)
                .into_iter()
                .chain(words)
                .flat_map(|word| word.chars().chain(std::iter::once(' '))),
        )
        .take(180)
        .collect()
}

fn matches(entry: &Entry, terms: &[String]) -> bool {
    if terms.is_empty() {
        return true;
    }
    let thread = entry.thread.map(|id| id.to_string());
    let meta = entry
        .saved
        .as_ref()
        .map(|s| format!("{} {} {}", s.title, s.workspace, s.model).to_lowercase());
    all_terms(terms, |t| {
        entry.id.contains(t)
            || thread.as_ref().is_some_and(|s| s.contains(t))
            || meta.as_ref().is_some_and(|s| s.contains(t))
    }) || matching_message(entry, terms).is_some()
}

impl App {
    fn entry(&self) -> Option<&Entry> {
        Some(&self.catalog.entries[*self.rows.get(self.list.selected()?)?])
    }
    fn key(&self) -> Option<(Option<i64>, String)> {
        self.entry().map(|e| {
            (
                e.thread,
                if e.thread.is_some() {
                    String::new()
                } else {
                    e.id.clone()
                },
            )
        })
    }
    fn refresh(&mut self, mut catalog: Catalog) {
        catalog.expire_live();
        let selected = self.key();
        if !self.loaded
            && !catalog.entries.iter().any(|e| e.status.inbox())
            && self.view == View::Inbox
            && self.query.is_empty()
            && self.editing.is_none()
        {
            self.view = View::History;
        }
        self.catalog = catalog;
        self.loaded = true;
        self.rebuild(selected);
    }
    fn search_terms(&self) -> &[String] {
        if self.view == View::History {
            &self.terms
        } else {
            &[]
        }
    }
    fn jump_to_match(&mut self) {
        self.scroll = 0;
        self.jump = self
            .entry()
            .and_then(|e| matching_message(e, self.search_terms()));
    }
    fn rebuild(&mut self, selected: Option<(Option<i64>, String)>) {
        self.rows = self
            .catalog
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                (match self.view {
                    View::Inbox => e.status.inbox(),
                    View::Themes => e
                        .saved
                        .as_ref()
                        .is_some_and(|s| !s.themes[self.theme].is_empty()),
                    View::History => true,
                }) && (self.view != View::History || matches(e, &self.terms))
            })
            .map(|(i, _)| i)
            .collect();
        if self.view == View::Inbox {
            self.rows.sort_by_key(|&i| self.catalog.entries[i].status);
        }
        let row = self.rows.iter().position(|&i| {
            let e = &self.catalog.entries[i];
            selected.as_ref().is_some_and(|(thread, id)| {
                *thread == e.thread && (thread.is_some() || *id == e.id)
            })
        });
        self.list
            .select(row.or_else(|| (!self.rows.is_empty()).then_some(0)));
        if row.is_none() {
            self.jump_to_match();
        }
        if self.rows.is_empty() {
            self.reading = false;
        }
    }
    fn set_view(&mut self, view: View) {
        self.view = view;
        self.reading = false;
        self.rebuild(self.key());
        self.jump_to_match();
    }
    fn set_query(&mut self, query: String) {
        self.terms = query
            .to_lowercase()
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        self.query = query;
        self.view = View::History;
        self.reading = false;
        self.rebuild(self.key());
        self.jump_to_match();
    }
    fn move_row(&mut self, delta: isize) {
        if let Some(row) = self.list.selected() {
            let new = row.saturating_add_signed(delta).min(self.rows.len() - 1);
            if new != row {
                self.list.select(Some(new));
                self.jump_to_match();
            }
        }
    }
    fn move_scroll(&mut self, delta: isize) {
        self.scroll = self
            .scroll
            .saturating_add_signed(delta)
            .min(self.max_scroll);
    }
    fn handle(&mut self, key: KeyEvent) -> bool {
        use KeyCode::*;
        if key.kind == KeyEventKind::Release {
            return false;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == Char('c') {
            return true;
        }
        if self.help {
            self.help = false;
            return false;
        }
        if let Some(input) = &mut self.editing {
            match key.code {
                Esc => self.editing = None,
                Enter => {
                    let search = self.editing.take().unwrap_or_default();
                    self.set_query(search);
                }
                Backspace => {
                    if let Some((start, _)) = input.grapheme_indices(true).next_back() {
                        input.truncate(start);
                    }
                }
                Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => input.clear(),
                Char(c)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                        && !c.is_control()
                        && input.len() < 4096 =>
                {
                    input.push(c)
                }
                _ => {}
            }
            return false;
        }
        match key.code {
            Char('q') => return true,
            Char('?') => self.help = true,
            Char('1') => self.set_view(View::Inbox),
            Char('2') => self.set_view(View::Themes),
            Char('3') => self.set_view(View::History),
            Char('/') => self.editing = Some(self.query.clone()),
            Esc if self.reading => self.reading = false,
            Esc if self.view == View::History && !self.query.is_empty() => {
                self.set_query(String::new())
            }
            Enter | Tab if self.entry().is_some() => self.reading = !self.reading,
            Left | Char('[') if self.view == View::Themes && !self.reading => {
                self.theme = (self.theme + THEMES.len() - 1) % THEMES.len();
                self.rebuild(self.key());
            }
            Right | Char(']') if self.view == View::Themes && !self.reading => {
                self.theme = (self.theme + 1) % THEMES.len();
                self.rebuild(self.key());
            }
            Up | Char('k') if self.reading => self.move_scroll(-1),
            Down | Char('j') if self.reading => self.move_scroll(1),
            Up | Char('k') => self.move_row(-1),
            Down | Char('j') => self.move_row(1),
            PageUp if self.reading => self.move_scroll(-(self.page.max(1) as isize)),
            PageDown if self.reading => self.move_scroll(self.page.max(1) as isize),
            PageUp => self.move_row(-(self.list_page.max(1) as isize)),
            PageDown => self.move_row(self.list_page.max(1) as isize),
            Home | Char('g') if self.reading => self.scroll = 0,
            End | Char('G') if self.reading => self.scroll = self.max_scroll,
            Home | Char('g') => self.move_row(isize::MIN),
            End | Char('G') => self.move_row(isize::MAX),
            _ => {}
        }
        false
    }

    fn draw(&mut self, frame: &mut Frame) {
        let [header, info, body, footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .areas(frame.area());
        let mut tabs = vec![Span::styled(" AG  ", Style::new().fg(ACCENT).bold())];
        for (name, view) in [
            ("1 Inbox", View::Inbox),
            ("2 Themes", View::Themes),
            ("3 History", View::History),
        ] {
            tabs.push(Span::styled(
                format!(" {name} "),
                if self.view == view {
                    Style::new().bg(SELECTED).fg(Color::White).bold()
                } else {
                    Style::new().fg(DIM)
                },
            ));
            tabs.push(Span::raw(" "));
        }
        frame.render_widget(Line::from(tabs), header);
        let feed = if self.catalog.live_until.is_some() {
            "● Discord live"
        } else {
            "○ No live Discord status"
        };
        let mut subtitle = if self.loaded {
            format!(
                " {feed}  ·  {} of {} chats",
                self.rows.len(),
                self.catalog.entries.len()
            )
        } else {
            " Loading catalog…".into()
        };
        if self.view == View::Themes {
            subtitle.push_str(&format!(
                "  ·  ← {} → ({}/{})",
                THEMES[self.theme].0,
                self.theme + 1,
                THEMES.len()
            ));
        }
        if self.view == View::History && !self.query.is_empty() {
            subtitle.push_str(&format!("  ·  Search: {}", self.query));
        }
        if let Some(warning) = self.catalog.warning {
            subtitle.push_str(&format!("  ·  {warning}"));
        }
        if self.catalog.skipped > 0 {
            subtitle.push_str(&format!(
                "  ·  {} snapshots unreadable",
                self.catalog.skipped
            ));
        }
        frame.render_widget(Line::styled(subtitle, Style::new().fg(DIM)), info);
        let wide = body.width >= 88;
        let [left, right] = if wide {
            Layout::horizontal([Constraint::Percentage(38), Constraint::Percentage(62)]).areas(body)
        } else {
            [body, body]
        };
        if wide || !self.reading {
            self.draw_list(frame, left);
        }
        if wide || self.reading {
            self.draw_detail(frame, right);
        }
        let footer_text = if let Some(input) = &self.editing {
            format!(" / {input}▏  [Enter search · Esc cancel]")
        } else if self.reading {
            " j/k Scroll   PgUp/Dn Page   g/G Start/End   Esc Back   / Search   ? Help".into()
        } else {
            " j/k Move   Enter Read   / Search all   ? Help   q Quit".into()
        };
        frame.render_widget(Line::styled(footer_text, Style::new().fg(ACCENT)), footer);
        if self.help {
            frame.render_widget(ratatui::widgets::Clear, body);
            frame.render_widget(Paragraph::new("1 Inbox: observed runs, approvals and waits\n2 Themes: ←/→ to browse overlapping keyword suggestions\n3 History: all retained snapshots and mapped threads\n\n/ Search across history; Enter applies, Esc clears\nj/k or ↑/↓ Move; Enter/Tab toggle transcript focus\nPgUp/PgDn scroll transcript; g/G jump to start/end\nq Quit; any key closes this help\n\nRead only. Does not send, approve, interrupt, or resume work.").wrap(Wrap { trim: false }).block(panel("Keyboard guide", true)), body);
        }
    }

    fn draw_list(&mut self, frame: &mut Frame, area: ratatui::layout::Rect) {
        let title = match self.view {
            View::Inbox => "Needs attention / In flight",
            View::Themes => THEMES[self.theme].0,
            View::History => "Conversations",
        };
        let block = panel(title, !self.reading);
        self.list_page = usize::from(block.inner(area).height) / 2;
        if self.rows.is_empty() {
            let message = if !self.loaded {
                "Reading saved sessions…"
            } else if self.view == View::History && !self.query.is_empty() {
                "No matches. Press / to edit or Esc to clear search."
            } else if self.view == View::Inbox && self.catalog.live_until.is_none() {
                "Live state unavailable. Press 3 to browse saved chats."
            } else if self.view == View::Inbox {
                "Nothing observed in flight. Press 3 for History."
            } else if self.view == View::Themes {
                "No keyword matches in this theme. Use ←/→ or press 3."
            } else {
                "No saved sessions found."
            };
            frame.render_widget(
                Paragraph::new(message)
                    .wrap(Wrap { trim: false })
                    .block(block),
                area,
            );
            return;
        }
        let terms: &[String] = if self.view == View::History {
            &self.terms
        } else {
            &[]
        };
        let items = self.rows.iter().map(|&i| {
            let e = &self.catalog.entries[i];
            let source = if e.thread.is_some() {
                "Discord"
            } else {
                "Saved"
            };
            let queue = if e.queued > 0 {
                format!(" · {} queued", e.queued)
            } else {
                String::new()
            };
            let second = if let Some(n) = matching_message(e, terms) {
                let m = &e
                    .saved
                    .as_ref()
                    .expect("matched message has a snapshot")
                    .messages[n];
                format!("{}: {}", m.role, excerpt(&m.text, &self.terms))
            } else if self.view == View::Themes {
                e.saved
                    .as_ref()
                    .map_or(String::new(), |s| s.themes[self.theme].join(", "))
            } else {
                format!("{} · {source}{queue}", e.status.label())
            };
            ListItem::new(vec![
                Line::styled(e.title(), Style::new().bold()),
                Line::styled(second, Style::new().fg(status_color(e.status))),
            ])
        });
        frame.render_stateful_widget(
            List::new(items)
                .block(block)
                .highlight_symbol("▸ ")
                .highlight_style(Style::new().bg(SELECTED).add_modifier(Modifier::BOLD)),
            area,
            &mut self.list,
        );
    }

    fn draw_detail(&mut self, frame: &mut Frame, area: ratatui::layout::Rect) {
        let block = panel("Transcript · saved text", self.reading);
        let inner = block.inner(area);
        let Some(entry) = self.entry() else {
            frame.render_widget(
                Paragraph::new("Select a conversation to preview it.").block(block),
                area,
            );
            return;
        };
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let mut lines = vec![
            Line::styled(entry.title(), Style::new().fg(ACCENT).bold()),
            Line::styled(
                format!("{}  ·  {}", entry.status.label(), super::display(&entry.id)),
                Style::new().fg(status_color(entry.status)),
            ),
        ];
        let mut match_start = None;
        if let Some(thread) = entry.thread {
            lines.push(Line::styled(
                format!("Discord thread {thread}"),
                Style::new().fg(DIM),
            ));
        }
        if let Some(s) = &entry.saved {
            lines.push(Line::styled(
                format!(
                    "{}  ·  {}",
                    super::display(&s.model),
                    super::display(&s.workspace)
                ),
                Style::new().fg(DIM),
            ));
            for (i, (name, _)) in THEMES.iter().enumerate() {
                if !s.themes[i].is_empty() {
                    lines.push(Line::styled(
                        format!("{name} ← {}", s.themes[i].join(", ")),
                        Style::new().fg(DIM),
                    ));
                }
            }
            let matched = matching_message(entry, self.search_terms());
            for (i, m) in s.messages.iter().enumerate() {
                lines.push(Line::default());
                if self.jump == Some(i) {
                    match_start = Some(lines.len());
                }
                let style = if Some(i) == matched {
                    Style::new().fg(Color::Yellow).bold()
                } else {
                    Style::new()
                        .fg(if m.role == "assistant" {
                            Color::Green
                        } else {
                            ACCENT
                        })
                        .bold()
                };
                lines.push(Line::styled(
                    if m.role == "assistant" {
                        "Assistant"
                    } else {
                        "You"
                    },
                    style,
                ));
                lines.extend(m.text.lines().map(Line::raw));
            }
            if s.messages.is_empty() {
                lines.push(Line::raw("No saved user or assistant text."));
            }
        } else {
            lines.push(Line::raw(
                "No readable saved transcript for this thread yet.",
            ));
        }
        let wrap = Wrap { trim: false };
        let target = match_start.map(|i| {
            Paragraph::new(lines[..i].to_vec())
                .wrap(wrap)
                .line_count(inner.width)
        });
        let paragraph = Paragraph::new(lines).wrap(wrap);
        let count = paragraph.line_count(inner.width);
        let page = usize::from(inner.height);
        let limit = count.saturating_sub(page).min(u16::MAX as usize);
        let scroll = target.unwrap_or(self.scroll).min(limit);
        frame.render_widget(paragraph.block(block).scroll((scroll as u16, 0)), area);
        if limit > 0 {
            let mut state = ScrollbarState::new(limit + 1)
                .position(scroll)
                .viewport_content_length(page);
            frame.render_stateful_widget(
                Scrollbar::new(ScrollbarOrientation::VerticalRight)
                    .begin_symbol(None)
                    .end_symbol(None),
                area,
                &mut state,
            );
        }
        self.page = page.saturating_sub(1);
        self.max_scroll = limit;
        self.scroll = scroll;
        self.jump = None;
    }
}

fn panel(title: &str, focused: bool) -> Block<'_> {
    Block::new()
        .borders(Borders::ALL)
        .title(format!(" {title} "))
        .border_style(Style::new().fg(if focused { ACCENT } else { DIM }))
}

fn status_color(status: Status) -> Color {
    match status {
        Status::Approval | Status::Login => Color::Yellow,
        Status::Running => Color::Green,
        Status::Quota | Status::Queued => ACCENT,
        Status::Idle | Status::Unknown => DIM,
    }
}

pub(super) fn run() -> Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err("--tui requires a terminal".into());
    }
    let root = crate::session::location()?;
    let discord = catalog::discord_dir();
    let (tx, rx) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("cockpit-catalog".into())
        .spawn(move || {
            let mut reader = catalog::Reader::default();
            while tx.send(reader.read(&root, discord.as_deref())).is_ok() {
                thread::sleep(Duration::from_secs(1));
            }
        })?;
    let mut terminal = ratatui::try_init()?;
    let result = (|| -> Result<()> {
        let mut app = App::default();
        let mut dirty = true;
        loop {
            if let Ok(catalog) = rx.try_recv() {
                app.refresh(catalog);
                dirty = true;
            }
            if app.catalog.expire_live() {
                app.rebuild(app.key());
                dirty = true;
            }
            if dirty {
                terminal.draw(|f| app.draw(f))?;
                dirty = false;
            }
            if event::poll(Duration::from_millis(100))? {
                match event::read()? {
                    Event::Key(key) => {
                        if app.handle(key) {
                            return Ok(());
                        }
                        dirty = true;
                    }
                    Event::Resize(..) => dirty = true,
                    _ => {}
                }
            }
            if crate::INTERRUPTED.load(std::sync::atomic::Ordering::Relaxed) {
                return Ok(());
            }
        }
    })();
    let restored = ratatui::try_restore();
    result?;
    restored?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use catalog::{Message, Snapshot};
    use ratatui::{Terminal, backend::TestBackend};
    use std::{sync::Arc, time::SystemTime};

    fn entry(id: &str, status: Status, text: &str) -> Entry {
        Entry {
            id: id.into(),
            saved: Some(Arc::new(Snapshot {
                title: id.into(),
                workspace: "/work".into(),
                model: "model".into(),
                messages: vec![Message {
                    role: "assistant".into(),
                    text: text.into(),
                    folded: text.to_lowercase(),
                }],
                themes: vec![vec![]; THEMES.len()],
            })),
            thread: None,
            status,
            queued: 0,
            modified: SystemTime::UNIX_EPOCH,
        }
    }

    fn press(app: &mut App, key: KeyCode) {
        assert!(!app.handle(KeyEvent::new(key, KeyModifiers::NONE)));
    }

    #[test]
    fn search_jumps_to_retained_text_without_hiding_inbox_blockers() {
        let mut app = App::default();
        app.refresh(Catalog {
            entries: vec![
                entry("live", Status::Approval, "Waiting"),
                entry(
                    "saved",
                    Status::Unknown,
                    "Some earlier context.\n".repeat(30).as_str(),
                ),
                entry("decision", Status::Unknown, "Earlier decision: blue tab"),
            ],
            live_until: Some(SystemTime::now() + Duration::from_secs(6)),
            ..Catalog::default()
        });
        press(&mut app, KeyCode::Char('/'));
        for c in "BLUE tab".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.rows.len(), 1);
        assert_eq!(app.entry().unwrap().id, "decision");
        assert_eq!(app.jump, Some(0));
        assert_eq!(
            excerpt("Earlier decision: blue tab", &app.terms).trim(),
            "… blue tab"
        );
        // The compact layout keeps the jump pending until the transcript is opened.
        let mut terminal = Terminal::new(TestBackend::new(60, 10)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        assert_eq!(app.jump, Some(0));
        press(&mut app, KeyCode::Enter);
        terminal.draw(|f| app.draw(f)).unwrap();
        assert_eq!(app.jump, None);
        press(&mut app, KeyCode::Char('1'));
        assert_eq!(app.entry().unwrap().status, Status::Approval);
    }

    #[test]
    fn refresh_keeps_selected_identity_when_rows_move_and_expires_status() {
        let mut app = App::default();
        let a = || entry("a", Status::Running, "one");
        let b = || entry("b", Status::Approval, "two");
        app.refresh(Catalog {
            entries: vec![a(), b()],
            ..Catalog::default()
        });
        assert_eq!(app.entry().unwrap().id, "b");
        press(&mut app, KeyCode::Down);
        assert_eq!(app.entry().unwrap().id, "a");
        app.refresh(Catalog {
            entries: vec![
                entry("a", Status::Approval, "one"),
                entry("b", Status::Queued, "two"),
            ],
            ..Catalog::default()
        });
        assert_eq!(app.list.selected(), Some(0));
        assert_eq!(app.entry().unwrap().id, "a");
        app.refresh(Catalog {
            entries: vec![b(), a()],
            live_until: Some(SystemTime::UNIX_EPOCH),
            ..Catalog::default()
        });
        assert!(app.rows.is_empty());
        assert!(
            app.catalog
                .entries
                .iter()
                .all(|e| e.status == Status::Unknown)
        );
    }
}
