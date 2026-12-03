//! The rewind workflow and its picker: one of your earlier messages (typing searches them), then what to put back
//! as it was before it: the files, the conversation, or both.

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use manifatura::Session;
use ratatui::text::Line;

use super::{App, composer, palette, typed, view::Level};

/// Your messages on the session's current branch, newest first, each with the snapshot its turn took.
pub(super) async fn rewind_points(session: &Session) -> Result<Vec<Point>> {
    let path = session.path().await?;
    let mut points: Vec<Point> = path
        .iter()
        .filter_map(|e| match &e.record {
            manifatura::Record::Message { message } if message.role == manifatura::Role::User => {
                Some(Point {
                    id: e.id.clone(),
                    parent: e.parent_id.clone(),
                    text: typed(&message.text()),
                    tree: manifatura::snapshots::before(&path, &e.id),
                })
            }
            _ => None,
        })
        .collect();
    points.reverse();
    Ok(points)
}

impl App {
    /// Goes back to before `point`: the files as its turn found them, the conversation as it was before it, or
    /// both. A conversation that goes back puts the message in the composer, to edit and send again.
    pub(super) async fn rewind_to(&mut self, point: Point, restore: Restore) {
        let Some(ready) = &self.ready else { return };
        let mut files = None;
        if restore != Restore::Conversation {
            let Some(tree) = &point.tree else {
                self.view.notice(
                    Level::Warn,
                    "there is no snapshot of the files for that message",
                );
                return;
            };
            match ready.snapshots.restore(&*ready.env, tree).await {
                Ok(r) => {
                    files = Some(format!(
                        "files restored: {} written back, {} removed",
                        r.restored.len(),
                        r.removed.len()
                    ))
                }
                Err(error) => {
                    self.view.notice(
                        Level::Error,
                        format!("could not restore the files: {error}"),
                    );
                    return;
                }
            }
        }
        if restore != Restore::Code {
            match ready.session().branch(point.parent.clone()).await {
                Ok(()) => {
                    // The transcript goes back too: what came after the message is gone from the screen.
                    match ready.session().history().await {
                        Ok(history) => {
                            let entries = ready.session().entries().await;
                            self.view.clear();
                            super::restore_view(
                                &mut self.view,
                                ready,
                                &ready.id,
                                entries,
                                &history,
                            )
                            .await;
                        }
                        Err(error) => self.view.notice(
                            Level::Warn,
                            format!("could not redraw the conversation: {error}"),
                        ),
                    }
                    if let Some(files) = files.take() {
                        self.view.notice(Level::Info, files);
                    }
                    let first = point.text.lines().next().unwrap_or_default();
                    self.view.notice(
                        Level::Info,
                        format!("conversation rewound to before: {first}"),
                    );
                    self.context = None;
                    self.input = composer();
                    self.input.insert_str(&point.text);
                }
                Err(error) => self
                    .view
                    .notice(Level::Error, format!("could not rewind: {error}")),
            }
        }
        if let Some(files) = files {
            self.view.notice(Level::Info, files);
        }
    }
}

/// A message to go back to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Point {
    /// Its entry in the session.
    pub(crate) id: String,
    /// The entry before it, which the conversation goes back to.
    pub(crate) parent: Option<String>,
    /// What was typed.
    pub(crate) text: String,
    /// The files as its turn found them, if a snapshot was taken.
    pub(crate) tree: Option<String>,
}

/// What to put back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Restore {
    Both,
    Conversation,
    Code,
}

impl Restore {
    fn label(self) -> &'static str {
        match self {
            Restore::Both => "Restore the code and the conversation",
            Restore::Conversation => "Restore the conversation only",
            Restore::Code => "Restore the code only",
        }
    }
}

/// What a key did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Cancel,
    Go(Point, Restore),
}

pub(crate) struct Rewind {
    /// Newest first.
    points: Vec<Point>,
    /// The point selected, by its index in `points`.
    selected: usize,
    /// The point chosen, and the option highlighted.
    choosing: Option<usize>,
    query: String,
}

impl Rewind {
    /// A picker over `points`, newest first.
    pub(crate) fn new(points: Vec<Point>) -> Self {
        Self {
            points,
            selected: 0,
            choosing: None,
            query: String::new(),
        }
    }

    /// The messages the search matches, best first.
    fn found(&self) -> Vec<(usize, Vec<u32>)> {
        let texts: Vec<String> = self
            .points
            .iter()
            .map(|p| p.text.lines().next().unwrap_or_default().to_owned())
            .collect();
        palette::search(&self.query, &texts)
    }

    fn options(&self) -> Vec<Restore> {
        match self.points[self.selected].tree {
            Some(_) => vec![Restore::Both, Restore::Conversation, Restore::Code],
            None => vec![Restore::Conversation],
        }
    }

    pub(crate) fn key(&mut self, key: KeyEvent) -> Option<Outcome> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        let ctrl_c =
            key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c');
        let found = self.found();
        let at = found.iter().position(|(i, _)| *i == self.selected);
        match (self.choosing, key.code) {
            (_, _) if ctrl_c => Some(Outcome::Cancel),
            (None, KeyCode::Esc) if !self.query.is_empty() => {
                self.query.clear();
                None
            }
            (None, KeyCode::Esc) => Some(Outcome::Cancel),
            (Some(_), KeyCode::Esc | KeyCode::Left) => {
                self.choosing = None;
                None
            }
            (None, KeyCode::Up) => {
                if let Some(&(i, _)) = at.and_then(|at| found.get(at.saturating_sub(1))) {
                    self.selected = i;
                }
                None
            }
            (None, KeyCode::Down) => {
                let next = at.map_or(0, |at| (at + 1).min(found.len().saturating_sub(1)));
                if let Some(&(i, _)) = found.get(next) {
                    self.selected = i;
                }
                None
            }
            (None, KeyCode::Enter) if at.is_some() => {
                self.choosing = Some(0);
                None
            }
            (None, _) => {
                if palette::typed(&mut self.query, &key)
                    && let Some(&(i, _)) = self.found().first()
                {
                    self.selected = i;
                }
                None
            }
            (Some(i), KeyCode::Up) => {
                self.choosing = Some(i.saturating_sub(1));
                None
            }
            (Some(i), KeyCode::Down) => {
                self.choosing = Some((i + 1).min(self.options().len() - 1));
                None
            }
            (Some(i), KeyCode::Enter) => {
                let restore = self.options()[i];
                Some(Outcome::Go(self.points[self.selected].clone(), restore))
            }
            _ => None,
        }
    }

    pub(super) fn lines(&self, width: u16, height: u16) -> Vec<Line<'static>> {
        let (width, height) = (usize::from(width), usize::from(height));
        match self.choosing {
            None => {
                let found = self.found();
                let rows: Vec<palette::Row> = found
                    .iter()
                    .map(|(i, hits)| {
                        let p = &self.points[*i];
                        palette::Row {
                            name: p.text.lines().next().unwrap_or_default().to_owned(),
                            hits: hits.clone(),
                            facts: if p.tree.is_some() {
                                String::new()
                            } else {
                                "no snapshot of the files".into()
                            },
                            ..palette::Row::default()
                        }
                    })
                    .collect();
                let selected = found
                    .iter()
                    .position(|(i, _)| *i == self.selected)
                    .unwrap_or(0);
                palette::List {
                    scope: "rewind",
                    query: &self.query,
                    searches: true,
                    reach: format!(
                        "{} of {} messages · newest first",
                        rows.len(),
                        self.points.len()
                    ),
                    header: None,
                    rows: &rows,
                    selected,
                    name_width: width.saturating_sub(34).max(width / 3),
                    detail: vec![],
                    keys: &[("↑↓", "move"), ("Enter", "choose"), ("Esc", "close")],
                    empty: format!("No message matches \"{}\"", self.query),
                }
                .lines(width, height)
            }
            Some(chosen) => {
                let text = self.points[self.selected]
                    .text
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_owned();
                let rows: Vec<palette::Row> = self
                    .options()
                    .into_iter()
                    .map(|option| palette::Row {
                        name: option.label().to_owned(),
                        ..palette::Row::default()
                    })
                    .collect();
                palette::List {
                    scope: "rewind › restore",
                    query: "",
                    searches: false,
                    reach: String::new(),
                    header: Some(format!("   before: {text}")),
                    rows: &rows,
                    selected: chosen,
                    name_width: 40,
                    detail: vec![],
                    keys: &[
                        ("↑↓", "move"),
                        ("Enter", "rewind"),
                        ("←", "back to the messages"),
                        ("Esc", "back"),
                    ],
                    empty: String::new(),
                }
                .lines(width, height)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(id: &str, tree: Option<&str>) -> Point {
        Point {
            id: id.into(),
            parent: Some(format!("{id}-parent")),
            text: format!("message {id}"),
            tree: tree.map(str::to_string),
        }
    }

    #[test]
    fn pick_a_message_then_what_to_restore() {
        let mut rw = Rewind::new(vec![point("b", Some("t2")), point("a", Some("t1"))]);
        let key = |code| KeyEvent::from(code);
        assert_eq!(rw.key(key(KeyCode::Down)), None);
        let rows: Vec<String> = rw.lines(60, 8).iter().map(Line::to_string).collect();
        assert!(rows[2].starts_with("▎   message a"), "{rows:?}");
        assert_eq!(rw.key(key(KeyCode::Enter)), None);
        assert_eq!(rw.key(key(KeyCode::Down)), None);
        assert_eq!(rw.key(key(KeyCode::Down)), None);
        let rows: Vec<String> = rw.lines(60, 8).iter().map(Line::to_string).collect();
        assert!(rows[4].starts_with("▎   Restore the code only"), "{rows:?}");
        assert_eq!(
            rw.key(key(KeyCode::Enter)),
            Some(Outcome::Go(point("a", Some("t1")), Restore::Code))
        );
        // Esc goes back a step, then cancels.
        assert_eq!(rw.key(key(KeyCode::Esc)), None);
        assert_eq!(rw.key(key(KeyCode::Esc)), Some(Outcome::Cancel));
    }

    #[test]
    fn without_a_snapshot_only_the_conversation_goes_back() {
        let mut rw = Rewind::new(vec![point("a", None)]);
        let rows: Vec<String> = rw.lines(70, 8).iter().map(Line::to_string).collect();
        assert!(
            rows[1].trim_end().ends_with("no snapshot of the files"),
            "{rows:?}"
        );
        rw.key(KeyEvent::from(KeyCode::Enter));
        rw.key(KeyEvent::from(KeyCode::Down));
        assert_eq!(
            rw.key(KeyEvent::from(KeyCode::Enter)),
            Some(Outcome::Go(point("a", None), Restore::Conversation))
        );
    }
}
