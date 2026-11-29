//! Visible pending messages for the terminal frontend.
//! Only this reader owns input during a turn; approvals temporarily suspend it.
use super::{
    image::{Attachments, Prompt},
    input, styles_enabled,
};
use crate::{INTERRUPTED, Result};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{self, IsTerminal, Write};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

thread_local! {
    static ACTIVE: RefCell<Option<Arc<Mutex<Screen>>>> = const { RefCell::new(None) };
}

#[derive(Default)]
pub(super) struct Typing {
    draft: input::Draft,
    history: Vec<String>,
    attachments: Attachments,
    pending: VecDeque<Prompt>,
    delivered: VecDeque<String>,
    selected: Option<usize>,
    held: bool,
    ready: Option<Prompt>,
}

impl Typing {
    pub(super) fn interrupted(&self) -> bool {
        self.held
    }

    fn delivered(&mut self, text: String) {
        self.delivered.push_back(text);
        while self.delivered.len() > 3 {
            self.delivered.pop_front();
        }
        self.selected = None;
    }

    fn send_selected(&mut self) {
        if let Some(index) = self.selected.take() {
            let message = self.pending.remove(index).unwrap();
            self.delivered(message.preview());
            self.ready = Some(message);
            self.held &= !self.pending.is_empty();
        }
    }

    fn submit(&mut self, line: String, working: bool) {
        input::remember(&mut self.history, &line);
        self.draft.history_end(&self.history);
        self.selected = None;
        let prompt = self.attachments.submit(line);
        if !working {
            if prompt.has_content() || prompt.eof() {
                self.held &= !self.pending.is_empty();
            }
            self.ready = Some(prompt);
        } else if prompt.has_content() || prompt.eof() {
            self.pending.push_back(prompt);
        }
    }

    fn key(&mut self, byte: u8, working: bool) {
        if byte == b'\t' {
            return;
        }
        if self.selected.is_some() {
            match byte {
                b'\r' | b'\n' => {
                    if !working {
                        self.send_selected();
                    }
                }
                b'e' => {
                    let index = self.selected.take().unwrap();
                    let message = self.pending.remove(index).unwrap();
                    self.attachments.images = message.images;
                    self.draft.editor.line = message
                        .text
                        .strip_suffix('\n')
                        .unwrap_or(&message.text)
                        .to_owned();
                    self.draft.editor.cursor = self.draft.editor.line.len();
                }
                _ => {
                    self.selected = None;
                    self.key(byte, working);
                }
            }
            return;
        }
        if self
            .attachments
            .key(byte, self.draft.editor.line.is_empty())
        {
            return;
        }
        if let Some(line) = self.draft.key(byte, &self.history) {
            self.submit(line, working);
        }
    }

    fn sequence(&mut self, sequence: &[u8]) {
        if self.draft.editor.line.is_empty()
            && self.attachments.images.is_empty()
            && !self.pending.is_empty()
        {
            match sequence {
                b"[A" | b"OA" => {
                    self.selected = Some(
                        self.selected
                            .map_or(self.pending.len() - 1, |i| i.saturating_sub(1)),
                    );
                    return;
                }
                b"[B" | b"OB" => {
                    self.selected = self
                        .selected
                        .and_then(|i| (i + 1 < self.pending.len()).then_some(i + 1));
                    return;
                }
                b"[3~" if self.selected.is_some() => {
                    let index = self.selected.take().unwrap();
                    self.pending.remove(index);
                    return;
                }
                _ => {}
            }
        }
        self.draft.key(27, &self.history);
        for byte in sequence {
            self.draft.key(*byte, &self.history);
        }
    }

    pub(super) fn read_line(&mut self) -> Result<Prompt> {
        if !self.held {
            if let Some(message) = self.pending.pop_front() {
                let preview = message.preview();
                Self::echo(&preview)?;
                self.delivered(preview);
                return Ok(message);
            }
        }
        if self.held && Self::supported() {
            let busy = self.start(false)?;
            loop {
                let ready = busy.screen.lock().unwrap().typing.ready.take();
                if ready.is_some() || INTERRUPTED.load(Ordering::Relaxed) {
                    busy.finish(self)?;
                    crate::check_interrupt()?;
                    let line = ready.unwrap();
                    Self::echo(&line.preview())?;
                    return Ok(line);
                }
                if busy.screen.lock().unwrap().error.is_some() {
                    busy.finish(self)?;
                    unreachable!();
                }
                thread::sleep(Duration::from_millis(16));
            }
        }
        let result = input::read_chat(&mut self.history, &mut self.draft, &mut self.attachments);
        if result.is_err() {
            self.draft = input::Draft::default();
            self.attachments = Attachments::default();
            self.pending.clear();
        } else if result.as_ref().is_ok_and(Prompt::has_content) {
            self.held = false;
        }
        result
    }

    fn echo(line: &str) -> io::Result<()> {
        let stderr = io::stderr();
        input::echo_line(
            &mut stderr.lock(),
            "> ",
            line,
            styles_enabled(stderr.is_terminal()),
        )
    }

    fn supported() -> bool {
        io::stdout().is_terminal() && io::stderr().is_terminal() && input::dimensions().1 >= 5
    }

    pub(super) fn busy(&mut self) -> Result<Option<Busy>> {
        if !Self::supported() {
            return Ok(None);
        }
        self.start(true).map(Some)
    }

    fn start(&mut self, working: bool) -> Result<Busy> {
        let terminal = input::Terminal::enter()?;
        self.draft.history_end(&self.history);
        let mut screen = Screen {
            terminal,
            typing: std::mem::take(self),
            size: input::dimensions(),
            paused: false,
            error: None,
            accepting: true,
            working,
            quota_footer: None,
            escape: Vec::new(),
            escape_at: Instant::now(),
            escaped: false,
        };
        screen.enter(false)?;
        let screen = Arc::new(Mutex::new(screen));
        ACTIVE.with(|active| *active.borrow_mut() = Some(screen.clone()));
        let stop = Arc::new(AtomicBool::new(false));
        let reader_screen = screen.clone();
        let reader_stop = stop.clone();
        let reader = thread::spawn(move || {
            while !reader_stop.load(Ordering::Relaxed) {
                {
                    let mut screen = reader_screen.lock().unwrap();
                    if !screen.paused {
                        if let Err(error) = screen.tick() {
                            screen.error = Some(error);
                            break;
                        }
                    }
                }
                thread::sleep(Duration::from_millis(16));
            }
        });
        Ok(Busy {
            screen,
            stop,
            reader: Some(reader),
        })
    }
}

pub(super) struct Busy {
    screen: Arc<Mutex<Screen>>,
    stop: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
}

impl Busy {
    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        ACTIVE.with(|active| *active.borrow_mut() = None);
    }

    pub(super) fn finish(mut self, typing: &mut Typing) -> Result<()> {
        self.stop();
        let mut screen = self.screen.lock().unwrap();
        // Resolve an Esc that arrived just before the turn finished. Incomplete
        // cursor sequences are returned to the ordinary draft parser instead.
        if screen.escape == [27] {
            screen.interrupt();
        } else if !screen.escape.is_empty() {
            let sequence = std::mem::take(&mut screen.escape);
            screen.typing.sequence(&sequence[1..]);
        }
        screen.leave()?;
        *typing = std::mem::take(&mut screen.typing);
        if INTERRUPTED.load(Ordering::Relaxed) && !screen.escaped {
            typing.draft = input::Draft::default();
            typing.attachments = Attachments::default();
            typing.pending.clear();
            typing.selected = None;
            typing.held = false;
        }
        if let Some(error) = screen.error.take() {
            return Err(error.into());
        }
        Ok(())
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.stop();
        let mut screen = self.screen.lock().unwrap();
        if !screen.paused {
            let _ = screen.leave();
        }
    }
}

struct Screen {
    terminal: input::Terminal,
    typing: Typing,
    size: (usize, usize),
    paused: bool,
    error: Option<io::Error>,
    accepting: bool,
    working: bool,
    quota_footer: Option<&'static str>,
    escape: Vec<u8>,
    escape_at: Instant,
    escaped: bool,
}

impl Screen {
    fn reserved(&self) -> usize {
        self.size.1.saturating_sub(5).clamp(3, 9)
    }
    fn height(&self) -> usize {
        self.size.1.saturating_sub(self.reserved()).max(1)
    }

    fn enter(&mut self, resized: bool) -> io::Result<()> {
        let mut out = io::stderr().lock();
        if self.size.1 < 5 {
            write!(out, "\x1b[r\x1b[{};1H\x1b7", self.size.1)?;
        } else if resized {
            write!(
                out,
                "\x1b[1;{}r\x1b[{};1H\x1b7",
                self.height(),
                self.height()
            )?;
        } else {
            // Scroll with line feeds in the full screen. Explicit Scroll Up
            // (CSI S) can discard earlier transcript rows instead of saving them.
            write!(out, "\x1b7\x1b[{};1H", self.size.1)?;
            for _ in 0..self.reserved() {
                out.write_all(b"\n")?;
            }
            write!(
                out,
                "\x1b[1;{}r\x1b8\x1b[{}A\x1b7",
                self.height(),
                self.reserved()
            )?;
        }
        self.paused = false;
        self.paint(&mut out)
    }

    fn leave(&mut self) -> io::Result<()> {
        let mut out = io::stderr().lock();
        if self.size.1 >= 5 {
            write!(out, "\x1b[{};1H\x1b[J", self.height() + 1)?;
        }
        write!(out, "\x1b[r\x1b8")?;
        self.paused = true;
        out.flush()
    }

    fn interrupt(&mut self) {
        self.escape.clear();
        if self.working {
            self.escaped = true;
            self.typing.held = true;
            self.typing.selected = None;
            self.accepting = false;
            INTERRUPTED.store(true, Ordering::Relaxed);
        } else {
            self.typing.selected = None;
        }
    }

    fn drain(&mut self) -> io::Result<bool> {
        if !self.accepting {
            return Ok(false);
        }
        let mut dirty = false;
        for _ in 0..4096 {
            let byte = match self.terminal.try_read_byte()? {
                input::ReadKey::Byte(byte) => byte,
                input::ReadKey::Pending => break,
                input::ReadKey::Eof => {
                    self.typing.attachments = Attachments::default();
                    self.typing.submit(String::new(), self.working);
                    self.accepting = false;
                    return Ok(true);
                }
            };
            dirty = true;
            if !self.escape.is_empty() {
                self.escape.push(byte);
                if self.escape.len() == 2 {
                    if matches!(byte, b'[' | b'O') {
                        continue;
                    }
                    self.interrupt();
                } else if (0x40..=0x7e).contains(&byte) || self.escape.len() > 32 {
                    let sequence = std::mem::take(&mut self.escape);
                    self.typing.sequence(&sequence[1..]);
                }
            } else if byte == 27 {
                self.escape.push(byte);
                self.escape_at = Instant::now();
            } else {
                self.typing.key(byte, self.working);
                if self.typing.ready.is_some()
                    || self.typing.pending.back().is_some_and(Prompt::eof)
                {
                    self.accepting = false;
                }
            }
            if !self.accepting {
                break;
            }
        }
        if self.escape == [27] && self.escape_at.elapsed() >= Duration::from_millis(60) {
            self.interrupt();
            dirty = true;
        }
        Ok(dirty)
    }

    fn tick(&mut self) -> io::Result<()> {
        let size = input::dimensions();
        if size != self.size {
            self.size = size;
            self.enter(true)?;
        }
        if !INTERRUPTED.load(Ordering::Relaxed) && self.drain()? {
            self.paint(&mut io::stderr().lock())?;
        }
        Ok(())
    }

    fn paint(&self, out: &mut impl Write) -> io::Result<()> {
        if self.size.1 < 5 {
            return out.flush();
        }
        let top = self.height() + 1;
        let width = self.size.0.saturating_sub(1).max(1);
        let label = if self.quota_footer.is_some() {
            self.quota_footer
        } else if self.typing.selected.is_some() {
            if self.working {
                Some("e: edit | Del: remove")
            } else {
                Some("Enter: send | e: edit | Del: remove")
            }
        } else if !self.working {
            Some("Paused | ↑: select pending | Enter: send")
        } else {
            Some("Enter: queue · Esc: interrupt")
        };
        let footer_rows = if label.is_none() {
            0
        } else if self.reserved() >= 6 {
            2
        } else {
            1
        };
        let editor_slots = if self.reserved() >= 6 { 2 } else { 1 };
        let list_slots = self.reserved() - footer_rows - editor_slots;
        write!(out, "\x1b[{top};1H\x1b[J")?;
        if !self.working || !self.typing.pending.is_empty() || !self.typing.delivered.is_empty() {
            let list = self.typing.list_rows(width, list_slots);
            for (index, row) in list.iter().enumerate() {
                write!(out, "\x1b[{};1H{row}", top + index)?;
            }
        }
        if let Some(label) = label {
            for (index, row) in input::wrapped_rows(label, width)
                .iter()
                .take(footer_rows)
                .enumerate()
            {
                write!(out, "\x1b[{};1H{row}", top + list_slots + index)?;
            }
        }
        let editor_top = top + list_slots + footer_rows;
        let prefix = self.typing.attachments.prefix();
        let text = format!("> {prefix}{}", self.typing.draft.editor.line);
        let rows = input::wrapped_rows(&text, width);
        let (cursor_row, column) = input::wrapped_cursor(
            &text,
            2 + prefix.len() + self.typing.draft.editor.cursor,
            width,
        );
        let start = cursor_row.saturating_sub(editor_slots - 1);
        let end = rows.len().min(start + editor_slots);
        for (index, row) in rows[start..end].iter().enumerate() {
            write!(
                out,
                "\x1b[{};1H{}",
                editor_top + index,
                super::styled(row, super::Style::Input, styles_enabled(true))
            )?;
        }
        write!(
            out,
            "\x1b[{};{}H",
            editor_top + cursor_row - start,
            column + 1
        )?;
        out.flush()
    }

    fn output(&self, text: &str, stderr: bool) -> io::Result<()> {
        let mut terminal = io::stderr().lock();
        terminal.write_all(b"\x1b8")?;
        terminal.flush()?;
        if stderr {
            terminal.write_all(text.as_bytes())?;
        } else {
            let mut stdout = io::stdout().lock();
            stdout.write_all(text.as_bytes())?;
            stdout.flush()?;
        }
        terminal.write_all(b"\x1b7")?;
        self.paint(&mut terminal)
    }
}

impl Typing {
    fn list_rows(&self, width: usize, slots: usize) -> Vec<String> {
        let mut rows = Vec::new();
        let mut selected_row = None;
        for (index, message) in self.pending.iter().enumerate() {
            let selected = self.selected == Some(index);
            if selected {
                selected_row = Some(rows.len());
            }
            let safe = super::display(message.preview().trim_end()).replace(['\n', '\t'], " ");
            let text = format!("{} Queued: {safe}", if selected { "▶" } else { "·" });
            let wrapped = input::wrapped_rows(&text, width);
            let limit = if selected { slots } else { 2.min(slots) };
            let truncated = wrapped.len() > limit;
            rows.extend(wrapped.into_iter().take(limit));
            if truncated {
                if let Some(last) = rows.last_mut() {
                    use unicode_segmentation::UnicodeSegmentation;
                    use unicode_width::UnicodeWidthStr;
                    while last.width() >= width {
                        let end = last.grapheme_indices(true).next_back().unwrap().0;
                        last.truncate(end);
                    }
                    last.push('…');
                }
            }
        }
        let pending_rows = rows.len();
        for text in self.delivered.iter().rev() {
            let safe = super::display(text.trim_end()).replace(['\n', '\t'], " ");
            rows.push(input::wrapped_rows(&format!("✓ Delivered: {safe}"), width).remove(0));
        }
        if rows.is_empty() {
            rows.push("No pending messages".chars().take(width).collect());
        }
        let start = selected_row.map_or_else(
            || pending_rows.saturating_sub(slots),
            |row| row.min(rows.len().saturating_sub(slots)),
        );
        rows.into_iter().skip(start).take(slots).collect()
    }
}

pub(super) fn quota_notice(text: &str, footer: Option<&'static str>) -> io::Result<()> {
    ACTIVE.with(|active| {
        if let Some(screen) = active.borrow().as_ref() {
            screen.lock().unwrap().quota_footer = footer;
        }
    });
    output(text, true)
}

pub(super) fn output(text: &str, stderr: bool) -> io::Result<()> {
    ACTIVE.with(|active| {
        if let Some(screen) = active.borrow().as_ref() {
            let screen = screen.lock().unwrap();
            if !screen.paused {
                return screen.output(text, stderr);
            }
        }
        if stderr {
            let mut out = io::stderr().lock();
            out.write_all(text.as_bytes())?;
            out.flush()
        } else {
            let mut out = io::stdout().lock();
            out.write_all(text.as_bytes())?;
            out.flush()
        }
    })
}

/// Approvals use a fresh editor, not pending messages or the live draft.
pub(super) fn suspend<T>(run: impl FnOnce() -> Result<T>) -> Result<T> {
    let screen = ACTIVE.with(|active| active.borrow().clone());
    if let Some(screen) = &screen {
        let mut screen = screen.lock().unwrap();
        while screen.drain()? {}
        screen.leave()?;
    }
    let result = run();
    if let Some(screen) = screen {
        let mut screen = screen.lock().unwrap();
        screen.size = input::dimensions();
        screen.enter(false)?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn type_text(typing: &mut Typing, text: &str, working: bool) {
        for byte in text.bytes() {
            typing.key(byte, working);
        }
    }

    fn queued_text(typing: &Typing) -> Vec<&str> {
        typing
            .pending
            .iter()
            .map(|prompt| prompt.text.as_str())
            .collect()
    }

    #[test]
    fn tab_leaves_draft_and_pending_selection_unchanged() {
        for working in [true, false] {
            let mut typing = Typing::default();
            type_text(&mut typing, "first\nsecond\n", true);
            typing.sequence(b"[A");
            typing.key(b'\t', working);
            assert_eq!(typing.selected, Some(1));
            assert_eq!(queued_text(&typing), ["first\n", "second\n"]);
            assert!(typing.ready.is_none());
            assert!(typing.delivered.is_empty());

            type_text(&mut typing, "third\t", working);
            assert_eq!(typing.draft.editor.line, "third");
            assert_eq!(queued_text(&typing), ["first\n", "second\n"]);
            assert!(typing.ready.is_none());
        }
    }

    #[test]
    fn paused_selection_edits_removes_or_explicitly_sends() {
        let mut typing = Typing::default();
        type_text(&mut typing, "first\nsecond\n/quit\n", true);
        assert_eq!(typing.pending[2].text, "/quit\n");
        typing.held = true;
        typing.sequence(b"[A");
        typing.sequence(b"[3~");
        assert_eq!(typing.pending.len(), 2);
        typing.sequence(b"[A");
        typing.key(b'e', false);
        assert_eq!(typing.draft.editor.line, "second");
        type_text(&mut typing, " edited\n", false);
        assert_eq!(typing.ready.take().unwrap().text, "second edited\n");
        assert!(typing.held);
        typing.sequence(b"[A");
        typing.key(b'\n', false);
        assert_eq!(typing.ready.unwrap().text, "first\n");
        assert!(typing.pending.is_empty());
    }

    #[test]
    fn image_only_follow_ups_can_be_edited_sent_and_deleted() {
        use super::super::image::Image;
        let mut typing = Typing::default();
        typing
            .attachments
            .images
            .push(Image::new(b"\x89PNG\r\n\x1a\n").unwrap());
        typing.key(4, true);
        assert!(typing.pending.is_empty());
        typing.key(b'\n', true);
        assert!(typing.pending[0].has_content());
        assert_eq!(typing.pending[0].preview().trim(), "[Image]");
        typing.sequence(b"[A");
        typing.key(b'e', true);
        assert!(typing.pending.is_empty());
        type_text(&mut typing, "Describe this\n", true);
        typing.sequence(b"[A");
        typing.key(b'\n', false);
        let sent = typing.ready.take().unwrap().into_message();
        assert_eq!(sent.content[0]["text"], "Describe this\n");
        assert_eq!(sent.content[1]["data"], "iVBORw0KGgo=");
        assert_eq!(typing.delivered.back().unwrap(), "[Image] Describe this\n");

        typing
            .attachments
            .images
            .push(Image::new(b"\xff\xd8\xff").unwrap());
        typing.key(b'\n', true);
        typing.sequence(b"[A");
        typing.sequence(b"[3~");
        assert!(typing.pending.is_empty());
    }

    #[test]
    fn pending_rows_fit_tiny_widths_without_splitting_unicode() {
        use unicode_width::UnicodeWidthStr;
        let mut typing = Typing::default();
        type_text(&mut typing, "界e\u{301}🙂abcdef\n", true);
        for width in 1..20 {
            let rows = typing.list_rows(width, 1);
            assert_eq!(rows.len(), 1);
            assert!(rows[0].width() <= width, "{rows:?}");
        }
    }
}
