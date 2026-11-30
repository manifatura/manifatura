//! Lists in the palette that lead somewhere or are only read: Ctrl-K (everything: sessions, models, skills,
//! servers, commands, keys), `/help`, `/status`, `/rules`. Typing searches them; Tab narrows to one kind and
//! Backspace on an empty search widens again; Enter does the row's thing; Esc clears the search, then closes.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::palette;
use super::theme::theme;

/// What Enter on a row does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Act {
    /// Run this command.
    Command(String),
    /// Go back to this session.
    Resume(String),
    /// Use this model, at its default effort.
    Model(String),
    /// Put this in the composer, to finish.
    Insert(String),
}

/// One row: its group, what it is and what it says, facts on the right, and what Enter does, if anything.
pub(crate) struct Entry {
    pub(crate) group: &'static str,
    pub(crate) name: String,
    pub(crate) about: String,
    pub(crate) facts: String,
    pub(crate) run: Option<Act>,
}

impl Entry {
    pub(crate) fn new(
        group: &'static str,
        name: impl Into<String>,
        about: impl Into<String>,
    ) -> Self {
        Self {
            group,
            name: name.into(),
            about: about.into(),
            facts: String::new(),
            run: None,
        }
    }

    pub(crate) fn run(mut self, act: Act) -> Self {
        self.run = Some(act);
        self
    }

    pub(crate) fn facts(mut self, facts: impl Into<String>) -> Self {
        self.facts = facts.into();
        self
    }
}

/// What a key did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Close,
    /// Enter on a row that leads somewhere.
    Run(Act),
}

pub(crate) struct Listing {
    scope: &'static str,
    /// What the search line says on its right.
    reach: String,
    entries: Vec<Entry>,
    selected: usize,
    query: String,
    /// The kinds Tab narrows to, and the one it has, if any.
    scopes: Vec<&'static str>,
    narrowed: Option<usize>,
}

/// The keys, as `/help` lists them.
pub(crate) const KEYS: [(&str, &str); 17] = [
    (
        "Alt-↑ Alt-↓",
        "select a block; Enter opens it, c copies it, @ attaches it, Esc lets go",
    ),
    (
        "Ctrl-K",
        "everything: sessions, models, skills, servers, commands, keys",
    ),
    ("Ctrl-R", "the sessions in this directory"),
    (
        "Enter",
        "send; while the agent works, steer it before its next step",
    ),
    ("Shift-Enter", "a new line"),
    (
        "Esc",
        "stop the agent; in a list, clear the search, then close",
    ),
    ("↑ ↓", "what you sent before; in a list, move"),
    ("/", "the commands, as you type"),
    ("@", "pick a file"),
    ("Tab", "complete"),
    (
        "← →",
        "on an empty composer: step through the session and its subagents",
    ),
    (
        "↓",
        "on an empty composer: the agents strip (t there: the tasks)",
    ),
    ("PgUp PgDn", "scroll the conversation; the wheel too"),
    ("Ctrl-B", "show or hide the sidebar"),
    ("Ctrl-L", "the log, with --logs"),
    ("Ctrl-C", "stop the agent; twice, quit"),
    (
        "Ctrl-D",
        "quit, on an empty composer; in a list, delete or stop",
    ),
];

impl Listing {
    pub(crate) fn new(scope: &'static str, reach: impl Into<String>, entries: Vec<Entry>) -> Self {
        Self {
            scope,
            reach: reach.into(),
            entries,
            selected: 0,
            query: String::new(),
            scopes: Vec::new(),
            narrowed: None,
        }
    }

    /// Everything, for Ctrl-K: Tab narrows it to one of its groups.
    pub(crate) fn everything(entries: Vec<Entry>, narrowed: Option<&str>) -> Self {
        let mut scopes: Vec<&'static str> = Vec::new();
        for entry in &entries {
            if !scopes.contains(&entry.group) {
                scopes.push(entry.group);
            }
        }
        let narrowed = narrowed.and_then(|n| scopes.iter().position(|s| *s == n));
        Self {
            scopes,
            narrowed,
            ..Self::new("all", "", entries)
        }
    }

    fn found(&self) -> Vec<(usize, Vec<u32>)> {
        let texts: Vec<String> = self
            .entries
            .iter()
            .map(|e| format!("{}\t{} {}", e.name, e.about, e.group))
            .collect();
        let scope = self.narrowed.map(|n| self.scopes[n]);
        let mut found: Vec<(usize, Vec<u32>)> = palette::search(&self.query, &texts)
            .into_iter()
            .filter(|(i, _)| scope.is_none_or(|s| self.entries[*i].group == s))
            .collect();
        // Results stay under their groups, in the groups' order, best first within each.
        let order = |group: &str| self.entries.iter().position(|e| e.group == group);
        found.sort_by_key(|(i, _)| order(self.entries[*i].group));
        found
    }

    pub(crate) fn key(&mut self, key: KeyEvent) -> Option<Outcome> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let found = self.found();
        match key.code {
            KeyCode::Char('c') if ctrl => return Some(Outcome::Close),
            KeyCode::Esc if !self.query.is_empty() => {
                self.query.clear();
                self.selected = 0;
            }
            KeyCode::Esc => return Some(Outcome::Close),
            KeyCode::Tab if !self.scopes.is_empty() => {
                self.narrowed = match self.narrowed {
                    None => Some(0),
                    Some(n) if n + 1 < self.scopes.len() => Some(n + 1),
                    Some(_) => None,
                };
                self.selected = 0;
            }
            KeyCode::Backspace if self.query.is_empty() && self.narrowed.is_some() => {
                self.narrowed = None;
                self.selected = 0;
            }
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => self.selected = (self.selected + 1).min(found.len().saturating_sub(1)),
            KeyCode::Enter => {
                let entry = found.get(self.selected).map(|(i, _)| &self.entries[*i]);
                return entry.and_then(|e| e.run.clone()).map(Outcome::Run);
            }
            _ => {
                if palette::typed(&mut self.query, &key) {
                    self.selected = 0;
                }
            }
        }
        None
    }

    pub(crate) fn lines(&self, width: u16, height: u16) -> Vec<Line<'static>> {
        let (width, height) = (usize::from(width), usize::from(height));
        let found = self.found();
        let name_width = self
            .entries
            .iter()
            .map(|e| e.name.chars().count())
            .max()
            .unwrap_or(0)
            .clamp(6, 36);
        // One group needs no header.
        let grouped = self
            .entries
            .iter()
            .any(|e| e.group != self.entries[0].group);
        let rows: Vec<palette::Row> = found
            .iter()
            .map(|(i, hits)| {
                let entry = &self.entries[*i];
                palette::Row {
                    group: grouped.then(|| entry.group.to_owned()),
                    name: entry.name.clone(),
                    hits: hits.clone(),
                    rest: vec![Span::styled(
                        entry.about.clone(),
                        Style::new().fg(theme().text),
                    )],
                    facts: entry.facts.clone(),
                    ..palette::Row::default()
                }
            })
            .collect();
        let selected = self.selected.min(rows.len().saturating_sub(1));
        let runs = found
            .get(selected)
            .is_some_and(|(i, _)| self.entries[*i].run.is_some());
        let mut keys = vec![("↑↓", "move")];
        if runs {
            keys.push(("Enter", "go"));
        }
        if !self.scopes.is_empty() {
            keys.push(("Tab", "narrow"));
        }
        keys.push(("Esc", "close"));
        let scope = match self.narrowed {
            Some(n) => self.scopes[n],
            None => self.scope,
        };
        let reach = match self.scopes.is_empty() {
            true => self.reach.clone(),
            false => format!("{} of {}", rows.len(), self.entries.len()),
        };
        palette::List {
            scope,
            query: &self.query,
            searches: true,
            reach,
            header: None,
            rows: &rows,
            selected,
            name_width,
            detail: None,
            keys: &keys,
            empty: format!("Nothing matches \"{}\"", self.query),
        }
        .lines(width, height)
    }

    pub(super) fn height(&self, width: u16, limit: u16) -> u16 {
        self.lines(width, limit).len() as u16
    }

    pub(super) fn draw(&self, f: &mut Frame, area: Rect) {
        let lines = self.lines(area.width, area.height);
        let top = area.height.saturating_sub(lines.len() as u16);
        f.render_widget(
            Paragraph::new(lines),
            Rect {
                y: area.y + top,
                height: area.height - top,
                ..area
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_searches_and_enter_runs_a_command() {
        let run = Entry::new("commands", "/status", "model, session, sandbox")
            .run(Act::Command("/status".into()));
        let mut list = Listing::new(
            "keys",
            "2",
            vec![
                Entry::new("keys", "Ctrl-B", "show or hide the sidebar"),
                run,
            ],
        );
        let key = |code| KeyEvent::from(code);
        for c in "stat".chars() {
            list.key(key(KeyCode::Char(c)));
        }
        assert_eq!(list.found().len(), 1);
        assert_eq!(
            list.key(key(KeyCode::Enter)),
            Some(Outcome::Run(Act::Command("/status".into())))
        );
        assert_eq!(list.key(key(KeyCode::Esc)), None);
        assert_eq!(list.found().len(), 2);
        assert_eq!(list.key(key(KeyCode::Esc)), Some(Outcome::Close));
    }

    #[test]
    fn tab_narrows_everything_to_a_kind_and_backspace_widens_it() {
        let mut list = Listing::everything(
            vec![
                Entry::new("sessions", "Fix the build", "").run(Act::Resume("s1".into())),
                Entry::new("models", "gpt-6.2-sol", "").run(Act::Model("gpt-6.2-sol".into())),
            ],
            None,
        );
        let key = |code| KeyEvent::from(code);
        assert_eq!(list.found().len(), 2);
        list.key(key(KeyCode::Tab));
        list.key(key(KeyCode::Tab));
        assert_eq!(list.found().len(), 1);
        assert_eq!(
            list.key(key(KeyCode::Enter)),
            Some(Outcome::Run(Act::Model("gpt-6.2-sol".into())))
        );
        list.key(key(KeyCode::Backspace));
        assert_eq!(list.found().len(), 2);
    }
}
