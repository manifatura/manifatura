//! The rewind workflow and its picker: one of your earlier messages (typing searches them), then what to put back
//! as it was before it: the files, the conversation, or both.

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use manifatura::Session;
use ratatui::text::Line;

use super::{App, composer, ops, palette, typed, view::Level};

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

/// A rewind under way, and what the screen does with its report.
pub(super) struct Rewinding {
    /// What it goes back to, as the notice says it.
    what: String,
    /// The message to put back in the composer, once the conversation goes back.
    text: Option<String>,
    task: tokio::task::JoinHandle<ops::Report>,
}

impl Rewinding {
    pub(super) async fn finished(&mut self) -> ops::Report {
        (&mut self.task).await.unwrap_or_else(|error| ops::Report {
            error: Some(format!("the rewind stopped: {error}")),
            ..ops::Report::default()
        })
    }
}

impl App {
    /// Goes back to before `point`: the files as its turn found them, the conversation as it was before it, or
    /// both. A conversation that goes back puts the message in the composer, to edit and send again.
    pub(super) fn rewind_to(&mut self, point: Point, restore: Restore) {
        let Some(target) = ops::Target::before(&point, restore) else {
            self.view.notice(
                Level::Warn,
                "there is no snapshot of the files for that message",
            );
            return;
        };
        let first = point.text.lines().next().unwrap_or_default();
        let text = target.leaf.is_some().then(|| point.text.clone());
        self.start_rewind(target, format!("rewound to before: {first}"), text);
    }

    /// Takes up the last rewind a session opened from `entries` recorded, for the picker's undo row, unless a
    /// message was sent since, and says so when it stopped partway, as when rho was closed while it ran.
    pub(super) async fn recall_rewind(&mut self, entries: &[manifatura::Entry]) {
        let Some(ready) = &self.ready else { return };
        // A message sent after it ended its undo.
        let Some(last) = ops::last(entries).filter(|last| !last.sent_after) else {
            return;
        };
        if ops::unfinished(&ready.snapshots, ready.env.as_ref(), &last).await {
            self.view.notice(
                Level::Warn,
                "the last rewind stopped partway: its undo, first in /rewind, puts back what it changed",
            );
        }
        self.undo = Some(last.undo);
    }

    /// The rewind picker's first row: back to where the last rewind started.
    pub(super) fn undo_rewind(&mut self) {
        match self.undo.clone() {
            Some(target) => self.start_rewind(target, "last rewind undone".into(), None),
            None => self.view.notice(Level::Info, "no rewind to undo"),
        }
    }

    /// Runs a rewind on its own task, unless something running would still change the files or the
    /// conversation while it does; its report comes back through [`Self::rewound`].
    fn start_rewind(&mut self, target: ops::Target, what: String, text: Option<String>) {
        let Some(ready) = &self.ready else { return };
        if self.rewinding.is_some() {
            return self
                .view
                .notice(Level::Info, "a rewind is already under way");
        }
        let mut running: Vec<String> = self
            .children
            .iter()
            .filter(|c| c.finished.is_none())
            .map(|c| format!("{} subagent · {}", c.agent, c.label))
            .collect();
        // Commands running in the background only stand in the way of the files.
        if target.tree.is_some() {
            running.extend(
                ready
                    .exec
                    .processes(&ready.id)
                    .into_iter()
                    .filter(|p| p.exit.is_none())
                    .map(|p| format!("command {} · {}", p.id, p.command)),
            );
        }
        if !running.is_empty() {
            self.view.notice(
                Level::Warn,
                "not rewinding while these run; stop them or wait for them first:",
            );
            for line in running {
                self.view.notice(Level::Warn, format!("  {line}"));
            }
            return;
        }
        let handles = ops::Handles {
            session: ready.session(),
            snapshots: ready.snapshots.clone(),
            env: ready.env.clone(),
        };
        let task = tokio::spawn(async move { ops::rewind(&handles, &target).await });
        self.rewinding = Some(Rewinding { what, text, task });
    }

    /// A rewind's report: the transcript drawn again if the conversation moved, and what happened, step by step.
    pub(super) async fn rewound(&mut self, report: ops::Report) {
        let Some(Rewinding { what, text, .. }) = self.rewinding.take() else {
            return;
        };
        if report.undo.is_some() {
            self.undo = report.undo.clone();
        }
        if report.branched {
            // The transcript goes back too: what came after the message is gone from the screen.
            self.redraw().await;
            self.read_context();
            if let Some(text) = text {
                self.input = composer();
                self.input.insert_str(&text);
            }
        }
        if let Some(files) = &report.files {
            self.view.notice(
                Level::Info,
                format!(
                    "files restored: {} written back, {} removed",
                    files.restored.len(),
                    files.removed.len()
                ),
            );
        }
        match &report.error {
            None => self.view.notice(Level::Info, what),
            Some(error) => {
                self.view.notice(Level::Error, error.clone());
                if report.files.is_some() || report.branched {
                    self.view.notice(
                        Level::Warn,
                        "the rewind stopped partway: its undo, first in /rewind, puts back what it changed",
                    );
                }
            }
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
    /// Back to where the last rewind started.
    Undo,
}

pub(crate) struct Rewind {
    /// Newest first.
    points: Vec<Point>,
    /// The point selected, by its index in `points`.
    selected: usize,
    /// The point chosen, and the option highlighted.
    choosing: Option<usize>,
    query: String,
    /// Whether the last rewind can be undone: a row above the messages, while nothing is typed.
    undo: bool,
    /// Whether that row is selected.
    on_undo: bool,
}

impl Rewind {
    /// A picker over `points`, newest first.
    pub(crate) fn new(points: Vec<Point>) -> Self {
        Self {
            points,
            selected: 0,
            choosing: None,
            query: String::new(),
            undo: false,
            on_undo: false,
        }
    }

    /// Offers to undo the last rewind, selected when there is no message to go back to.
    pub(crate) fn undo(mut self, on: bool) -> Self {
        self.undo = on;
        self.on_undo = on && self.points.is_empty();
        self
    }

    fn undo_shown(&self) -> bool {
        self.undo && self.query.is_empty()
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
        if self.on_undo && self.choosing.is_none() && !ctrl_c {
            match key.code {
                KeyCode::Enter => return Some(Outcome::Undo),
                KeyCode::Esc => return Some(Outcome::Cancel),
                KeyCode::Up => return None,
                KeyCode::Down if !self.points.is_empty() => {
                    self.on_undo = false;
                    return None;
                }
                KeyCode::Down => return None,
                _ => self.on_undo = false,
            }
        }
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
            (None, KeyCode::Up) if at == Some(0) && self.undo_shown() => {
                self.on_undo = true;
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
                let undo = self.undo_shown().then(|| palette::Row {
                    name: "↶ undo the last rewind".into(),
                    facts: "puts back what it changed".into(),
                    ..palette::Row::default()
                });
                let rows: Vec<palette::Row> = undo
                    .into_iter()
                    .chain(found.iter().map(|(i, hits)| {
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
                    }))
                    .collect();
                let shift = usize::from(self.undo_shown());
                let selected = match self.on_undo {
                    true => 0,
                    false => {
                        found
                            .iter()
                            .position(|(i, _)| *i == self.selected)
                            .unwrap_or(0)
                            + shift
                    }
                };
                palette::List {
                    scope: "rewind",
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

    #[test]
    fn undo_is_the_row_above_the_messages() {
        let key = |code| KeyEvent::from(code);
        let mut rw = Rewind::new(vec![point("b", Some("t2")), point("a", Some("t1"))]).undo(true);
        let rows: Vec<String> = rw.lines(70, 8).iter().map(Line::to_string).collect();
        assert!(rows[1].contains("undo the last rewind"), "{rows:?}");
        assert!(rows[2].starts_with("▎   message b"), "{rows:?}");
        assert_eq!(rw.key(key(KeyCode::Up)), None);
        let rows: Vec<String> = rw.lines(70, 8).iter().map(Line::to_string).collect();
        assert!(
            rows[1].starts_with("▎") && rows[1].contains("undo"),
            "{rows:?}"
        );
        assert_eq!(rw.key(key(KeyCode::Enter)), Some(Outcome::Undo));

        // Typing searches the messages, and the row goes while it does.
        let mut rw = Rewind::new(vec![point("a", None)]).undo(true);
        rw.key(key(KeyCode::Up));
        rw.key(key(KeyCode::Char('a')));
        let rows: Vec<String> = rw.lines(70, 8).iter().map(Line::to_string).collect();
        assert!(!rows.iter().any(|r| r.contains("undo")), "{rows:?}");
        assert_eq!(rw.key(key(KeyCode::Enter)), None);
    }

    #[test]
    fn with_nothing_left_to_go_back_to_undo_is_selected() {
        let mut rw = Rewind::new(vec![]).undo(true);
        assert_eq!(rw.key(KeyEvent::from(KeyCode::Enter)), Some(Outcome::Undo));
    }
}
