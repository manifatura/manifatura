//! Ctrl-O: the conversation with every tool's output, full screen, on the terminal's alternate screen, so the
//! scrollback keeps its one line per call and comes back as it was. It opens at the end; ↑↓ (or j k), PgUp PgDn
//! (or Space, b), Home End (g G) move; Ctrl-O, Esc or q close.

use std::collections::HashMap;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use manifatura::Message;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};

use super::view::{accent, dim, full_transcript};

pub(crate) struct TranscriptView {
    messages: Vec<Message>,
    /// Each subagent's calls, by the id of the task call that started it.
    subagent_calls: HashMap<String, Vec<String>>,
    /// What it is a transcript of: this session, or a subagent's.
    title: String,
    /// The lines for the width they were made for.
    lines: Option<(usize, Vec<Line<'static>>)>,
    /// The first line shown; `None` keeps the end in view.
    top: Option<usize>,
    /// The rows the lines had at the last draw, for paging.
    rows: usize,
}

impl TranscriptView {
    pub(crate) fn new(
        messages: Vec<Message>,
        subagent_calls: HashMap<String, Vec<String>>,
        title: String,
    ) -> Self {
        Self {
            messages,
            subagent_calls,
            title,
            lines: None,
            top: None,
            rows: 1,
        }
    }

    fn lines(&mut self, width: usize) -> &[Line<'static>] {
        if self.lines.as_ref().is_none_or(|(w, _)| *w != width) {
            self.lines = Some((
                width,
                full_transcript(&self.messages, &self.subagent_calls, width),
            ));
        }
        &self.lines.as_ref().expect("made").1
    }

    /// The last line that can be at the top, with the end at the bottom.
    fn last_top(&self) -> usize {
        let count = self.lines.as_ref().map_or(0, |(_, lines)| lines.len());
        count.saturating_sub(self.rows)
    }

    fn top(&self) -> usize {
        self.top
            .unwrap_or_else(|| self.last_top())
            .min(self.last_top())
    }

    fn scroll(&mut self, by: isize) {
        let top = self.top().saturating_add_signed(by).min(self.last_top());
        self.top = (top < self.last_top()).then_some(top);
    }

    /// Handles a key; `true` closes the view.
    pub(crate) fn key(&mut self, key: KeyEvent) -> bool {
        if key.kind == KeyEventKind::Release {
            return false;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let page = self.rows.saturating_sub(2).max(1) as isize;
        match key.code {
            KeyCode::Char('o' | 'c') if ctrl => return true,
            KeyCode::Esc | KeyCode::Char('q') => return true,
            KeyCode::Up | KeyCode::Char('k') => self.scroll(-1),
            KeyCode::Down | KeyCode::Char('j') => self.scroll(1),
            KeyCode::PageUp | KeyCode::Char('b') => self.scroll(-page),
            KeyCode::PageDown | KeyCode::Char(' ') => self.scroll(page),
            KeyCode::Char('u') if ctrl => self.scroll(-page / 2),
            KeyCode::Char('d') if ctrl => self.scroll(page / 2),
            KeyCode::Home | KeyCode::Char('g') => self.top = Some(0),
            KeyCode::End | KeyCode::Char('G') => self.top = None,
            _ => {}
        }
        false
    }

    /// Scrolls by the mouse wheel.
    pub(crate) fn wheel(&mut self, down: bool) {
        self.scroll(if down { 3 } else { -3 });
    }

    pub(crate) fn draw(&mut self, f: &mut Frame) {
        let area = f.area();
        if area.height < 2 || area.width == 0 {
            return;
        }
        self.rows = usize::from(area.height - 1);
        let count = self.lines(usize::from(area.width)).len();
        let top = self.top();
        let rows = self.rows;
        let shown: Vec<Line<'static>> = self.lines(usize::from(area.width))[top..]
            .iter()
            .take(rows)
            .cloned()
            .collect();
        for (i, line) in shown.into_iter().enumerate() {
            f.render_widget(
                line,
                Rect {
                    y: area.y + i as u16,
                    height: 1,
                    ..area
                },
            );
        }
        let at = if count <= rows {
            "all".to_owned()
        } else if top + rows >= count {
            "end".to_owned()
        } else {
            format!("{}%", (top + rows) * 100 / count)
        };
        let footer = Line::from(vec![
            Span::styled("Transcript", accent()),
            Span::styled(
                format!(
                    " · {} · {count} lines · {at} · ↑↓ PgUp PgDn Home End · Ctrl-O or Esc closes",
                    self.title
                ),
                dim(),
            ),
        ]);
        f.render_widget(
            footer,
            Rect {
                y: area.bottom() - 1,
                height: 1,
                ..area
            },
        );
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
    fn it_opens_at_the_end_scrolls_and_closes() {
        let messages: Vec<Message> = (0..30)
            .map(|i| Message::user(format!("question {i}")))
            .collect();
        let mut view = TranscriptView::new(messages, HashMap::new(), "this session".into());
        let mut term = Terminal::new(TestBackend::new(60, 8)).unwrap();
        let key = |code| KeyEvent::from(code);
        term.draw(|f| view.draw(f)).unwrap();
        let shown = rows(&term);
        assert!(shown.iter().any(|r| r.contains("question 29")), "{shown:?}");
        assert!(
            shown[7].starts_with("Transcript · this session") && shown[7].contains("end"),
            "{shown:?}"
        );
        view.key(key(KeyCode::Home));
        term.draw(|f| view.draw(f)).unwrap();
        assert!(rows(&term).iter().any(|r| r.contains("question 0")));
        view.key(key(KeyCode::PageDown));
        view.key(key(KeyCode::Up));
        term.draw(|f| view.draw(f)).unwrap();
        assert!(!rows(&term).iter().any(|r| r.contains("question 0")));
        view.key(key(KeyCode::End));
        term.draw(|f| view.draw(f)).unwrap();
        assert!(rows(&term).iter().any(|r| r.contains("question 29")));
        assert!(!view.key(key(KeyCode::Char('x'))));
        assert!(view.key(key(KeyCode::Esc)));
        assert!(view.key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL)));
    }
}
