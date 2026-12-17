//! Choosing one of your earlier messages: the list and search `/rewind` and `/fork` share.

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use manifatura::Session;
use ratatui::text::Line;

use super::{palette, typed};

/// One of your messages, as the pickers show it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MessagePoint {
    /// Its entry in the session.
    pub(crate) id: String,
    /// What was typed.
    pub(crate) text: String,
}

/// Your messages on the session's current branch, newest first.
pub(crate) async fn points(session: &Session) -> Result<Vec<MessagePoint>> {
    let path = session.path().await?;
    let mut points: Vec<MessagePoint> = path
        .iter()
        .filter_map(|e| match &e.record {
            manifatura::Record::Message { message } if message.role == manifatura::Role::User => {
                Some(MessagePoint {
                    id: e.id.clone(),
                    text: typed(&message.text()),
                })
            }
            _ => None,
        })
        .collect();
    points.reverse();
    Ok(points)
}

/// What a key did in the message list.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Key {
    Cancel,
    Enter,
    Other,
}

/// The message list's search and selection.
pub(crate) struct MessagePicker {
    /// Newest first.
    points: Vec<MessagePoint>,
    /// The point selected, by its index in `points`.
    selected: usize,
    query: String,
}

impl MessagePicker {
    /// A picker over `points`, newest first.
    pub(crate) fn new(points: Vec<MessagePoint>) -> Self {
        Self {
            points,
            selected: 0,
            query: String::new(),
        }
    }

    pub(crate) fn query(&self) -> &str {
        &self.query
    }

    pub(crate) fn selected_index(&self) -> usize {
        self.selected
    }

    pub(crate) fn selected_point(&self) -> Option<&MessagePoint> {
        self.points.get(self.selected)
    }

    /// The messages the search matches, best first.
    pub(crate) fn found(&self) -> Vec<(usize, Vec<u32>)> {
        let texts: Vec<String> = self
            .points
            .iter()
            .map(|p| p.text.lines().next().unwrap_or_default().to_owned())
            .collect();
        palette::search(&self.query, &texts)
    }

    /// The shared list keys: typing searches, ↑↓ move, Esc clears the search and then closes.
    pub(crate) fn key(&mut self, key: KeyEvent) -> Key {
        if key.kind == KeyEventKind::Release {
            return Key::Other;
        }
        let ctrl_c =
            key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c');
        if ctrl_c {
            return Key::Cancel;
        }
        let found = self.found();
        let at = found.iter().position(|(i, _)| *i == self.selected);
        match key.code {
            KeyCode::Esc if !self.query.is_empty() => {
                self.query.clear();
                Key::Other
            }
            KeyCode::Esc => Key::Cancel,
            KeyCode::Up => {
                if let Some(&(i, _)) = at.and_then(|at| found.get(at.saturating_sub(1))) {
                    self.selected = i;
                }
                Key::Other
            }
            KeyCode::Down => {
                let next = at.map_or(0, |at| (at + 1).min(found.len().saturating_sub(1)));
                if let Some(&(i, _)) = found.get(next) {
                    self.selected = i;
                }
                Key::Other
            }
            KeyCode::Enter => Key::Enter,
            _ => {
                if palette::typed(&mut self.query, &key)
                    && let Some(&(i, _)) = self.found().first()
                {
                    self.selected = i;
                }
                Key::Other
            }
        }
    }

    /// The fork picker: the shared list, with no undo row or restore choice.
    pub(crate) fn lines(&self, width: u16, height: u16) -> Vec<Line<'static>> {
        let (width, height) = (usize::from(width), usize::from(height));
        let found = self.found();
        let rows: Vec<palette::Row> = found
            .iter()
            .map(|(i, hits)| {
                let point = &self.points[*i];
                palette::Row {
                    name: point.text.lines().next().unwrap_or_default().to_owned(),
                    hits: hits.clone(),
                    ..palette::Row::default()
                }
            })
            .collect();
        let selected = found
            .iter()
            .position(|(i, _)| *i == self.selected)
            .unwrap_or(0);
        palette::List {
            scope: "fork",
            query: &self.query,
            searches: true,
            reach: format!(
                "{} of {} messages · newest first",
                found.len(),
                self.points.len()
            ),
            header: None,
            rows: &rows,
            selected,
            name_width: width.saturating_sub(34).max(width / 3),
            detail: vec![],
            keys: &[("↑↓", "move"), ("Enter", "fork"), ("Esc", "close")],
            empty: format!("No message matches \"{}\"", self.query),
        }
        .lines(width, height)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(id: &str, text: &str) -> MessagePoint {
        MessagePoint {
            id: id.into(),
            text: text.into(),
        }
    }

    #[test]
    fn searching_selects_the_matching_message() {
        let mut picker = MessagePicker::new(vec![
            point("b", "fix the build"),
            point("a", "explain the parser"),
        ]);
        assert_eq!(picker.key(KeyEvent::from(KeyCode::Char('p'))), Key::Other);
        assert_eq!(picker.selected_point().map(|p| p.id.as_str()), Some("a"));
        assert_eq!(picker.key(KeyEvent::from(KeyCode::Enter)), Key::Enter);
        assert_eq!(picker.key(KeyEvent::from(KeyCode::Esc)), Key::Other);
        assert_eq!(picker.query(), "");
        assert_eq!(picker.key(KeyEvent::from(KeyCode::Esc)), Key::Cancel);
    }

    #[test]
    fn identical_text_keeps_the_message_ids_apart() {
        let mut picker = MessagePicker::new(vec![point("new", "same"), point("old", "same")]);
        assert_eq!(picker.key(KeyEvent::from(KeyCode::Down)), Key::Other);
        assert_eq!(picker.selected_point().unwrap().id, "old");
        assert_eq!(picker.key(KeyEvent::from(KeyCode::Up)), Key::Other);
        assert_eq!(picker.selected_point().unwrap().id, "new");
    }

    #[test]
    fn ctrl_c_cancels_the_fork_picker() {
        let mut picker = MessagePicker::new(vec![point("a", "message")]);
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(picker.key(ctrl_c), Key::Cancel);
        let rows: Vec<String> = picker.lines(70, 8).iter().map(Line::to_string).collect();
        assert!(rows.iter().any(|row| row.contains("fork")), "{rows:?}");
    }
}
