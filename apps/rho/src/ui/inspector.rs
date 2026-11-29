//! A subagent's work in the pane under the transcript, opened from the task list (or ← → on an empty composer) and
//! followed live, so the scrollback stays as it is. ↑↓ PgUp PgDn Home End scroll, Tab and ← → go to the next or
//! previous subagent, Esc closes, and typing closes it for the composer.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use manifatura::{Event, Message};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::Line;

use super::view::{Item, Verbosity, View, dim};

/// The most rows the inspector takes.
pub(crate) const ROWS: u16 = 18;

pub(crate) struct Inspector {
    /// An index into the session's subagents.
    pub(crate) child: usize,
    view: View,
    /// What it has written so far.
    items: Vec<Item>,
    /// How many lines up from the end it shows; 0 follows the end.
    back: usize,
    /// The rows its lines had at the last draw, for paging.
    rows: usize,
}

/// What a key asked for.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Move {
    Nothing,
    Close,
    /// The next (1) or previous (-1) subagent.
    Step(isize),
    /// Not one of its keys: it closes, and the key goes to the composer.
    Pass,
}

impl Inspector {
    /// Subagent `child`'s conversation so far, at `verbosity` but never less than a line for each call; `running`
    /// follows its calls still under way.
    pub(crate) fn new(
        child: usize,
        verbosity: Verbosity,
        history: &[Message],
        running: bool,
    ) -> Self {
        let mut view = View::new();
        view.verbosity = match verbosity {
            Verbosity::Minimal => Verbosity::Normal,
            other => other,
        };
        view.replay(history);
        if running {
            view.follow(history);
        }
        Self {
            child,
            view,
            items: Vec::new(),
            back: 0,
            rows: 1,
        }
    }

    pub(crate) fn apply(&mut self, event: &Event) {
        self.view.apply(event);
    }

    pub(crate) fn key(&mut self, key: KeyEvent) -> Move {
        if key.kind == KeyEventKind::Release {
            return Move::Nothing;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let page = self.rows.saturating_sub(1).max(1) as isize;
        match key.code {
            KeyCode::Esc => return Move::Close,
            KeyCode::Char('c') if ctrl => return Move::Close,
            KeyCode::Tab | KeyCode::Right => return Move::Step(1),
            KeyCode::BackTab | KeyCode::Left => return Move::Step(-1),
            KeyCode::Up => self.scroll(1),
            KeyCode::Down => self.scroll(-1),
            KeyCode::PageUp => self.scroll(page),
            KeyCode::PageDown => self.scroll(-page),
            KeyCode::Home => self.back = usize::MAX,
            KeyCode::End => self.back = 0,
            KeyCode::Modifier(_) => {}
            // Ctrl-D and the like are not typing: one would quit from the empty composer.
            _ if ctrl => {}
            _ => return Move::Pass,
        }
        Move::Nothing
    }

    /// Scrolls by the mouse wheel.
    pub(crate) fn wheel(&mut self, down: bool) {
        self.scroll(if down { -3 } else { 3 });
    }

    /// `up` lines further from the end (down when negative).
    fn scroll(&mut self, up: isize) {
        self.back = self.back.saturating_add_signed(up);
    }

    /// Everything it shows: what it wrote, then what is under way.
    fn lines(&mut self, width: usize) -> Vec<Line<'static>> {
        self.items.extend(self.view.take_committed());
        let mut lines: Vec<Line<'static>> = self
            .items
            .iter()
            .flat_map(|item| item.lines(width))
            .collect();
        let live = self.view.live_lines(width, usize::MAX);
        if live.is_empty() {
            lines.extend(self.view.running_lines(width));
        } else {
            lines.extend(live);
        }
        while lines.first().is_some_and(|line| line.width() == 0) {
            lines.remove(0);
        }
        lines
    }

    /// Draws `title` over the lines that fit, then the keys.
    pub(crate) fn draw(&mut self, f: &mut Frame, area: Rect, title: Line<'static>) {
        if area.height < 3 || area.width == 0 {
            return;
        }
        let width = usize::from(area.width);
        let lines = self.lines(width);
        self.rows = usize::from(area.height - 2);
        let last_top = lines.len().saturating_sub(self.rows);
        self.back = self.back.min(last_top);
        let top = last_top - self.back;
        let at = if self.back == 0 {
            "end".to_owned()
        } else {
            format!("{} lines up", self.back)
        };
        let mut rows = vec![title];
        rows.extend(lines.into_iter().skip(top).take(self.rows));
        while rows.len() < usize::from(area.height) - 1 {
            rows.push(Line::default());
        }
        rows.push(Line::styled(
            format!("{at} · ↑↓ PgUp PgDn scroll · Tab ← → next subagent · Esc close"),
            dim(),
        ));
        for (i, line) in rows.into_iter().enumerate() {
            f.render_widget(
                line,
                Rect {
                    y: area.y + i as u16,
                    height: 1,
                    ..area
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn rows(term: &Terminal<TestBackend>) -> Vec<String> {
        let buffer = term.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }

    #[test]
    fn it_follows_the_end_scrolls_back_and_steps_between_subagents() {
        let history: Vec<Message> = (0..20)
            .map(|i| Message::user(format!("question {i}")))
            .collect();
        let mut inspector = Inspector::new(0, Verbosity::Minimal, &history, false);
        assert_eq!(inspector.view.verbosity, Verbosity::Normal);
        let mut term = Terminal::new(TestBackend::new(60, 8)).unwrap();
        let title = || Line::raw("explore subagent · done in 4s");
        term.draw(|f| inspector.draw(f, f.area(), title())).unwrap();
        let shown = rows(&term);
        assert_eq!(shown[0], "explore subagent · done in 4s");
        assert!(shown.iter().any(|r| r.contains("question 19")), "{shown:?}");
        assert!(shown[7].starts_with("end ·"), "{shown:?}");

        let key = |code| KeyEvent::from(code);
        inspector.key(key(KeyCode::Home));
        term.draw(|f| inspector.draw(f, f.area(), title())).unwrap();
        let shown = rows(&term);
        assert!(shown.iter().any(|r| r.contains("question 0")), "{shown:?}");
        assert!(shown[7].contains("lines up"), "{shown:?}");
        inspector.key(key(KeyCode::End));
        term.draw(|f| inspector.draw(f, f.area(), title())).unwrap();
        assert!(rows(&term).iter().any(|r| r.contains("question 19")));

        assert_eq!(inspector.key(key(KeyCode::Tab)), Move::Step(1));
        assert_eq!(inspector.key(key(KeyCode::Left)), Move::Step(-1));
        assert_eq!(inspector.key(key(KeyCode::Esc)), Move::Close);
        assert_eq!(inspector.key(key(KeyCode::Char('j'))), Move::Pass);
    }
}
