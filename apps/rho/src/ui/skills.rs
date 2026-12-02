//! The `/skills` palette: Tab switches between personal workspace availability and project model discovery.

use std::collections::{BTreeMap, BTreeSet};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use manifatura::skills::{SkillSet, Source, Visibility};

use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::palette;
use super::theme::ok;
use super::view::dim;

struct Row {
    name: String,
    description: String,
    /// Where it was found: project, user, claude or built in.
    source: &'static str,
    tokens: usize,
    seen: Visibility,
    disabled: bool,
}

impl Row {
    fn enabled(&self) -> bool {
        self.seen != Visibility::Off && !self.disabled
    }

    fn availability(&self) -> &'static str {
        match (self.seen, self.disabled) {
            (Visibility::Off, _) => "Off by project",
            (_, true) => "Off here",
            _ => "On",
        }
    }

    fn discovery(&self) -> &'static str {
        match self.seen {
            Visibility::Off => "—",
            Visibility::UserOnly => "Manual only",
            Visibility::NameOnly => "Discoverable · name only",
            Visibility::On => "Discoverable",
        }
    }

    fn catalog_tokens(&self) -> usize {
        match (self.enabled(), self.seen) {
            (true, Visibility::On) => self.tokens,
            (true, Visibility::NameOnly) => (self.name.len() + 3).div_ceil(4),
            _ => 0,
        }
    }
}

#[derive(Clone, Copy)]
enum Tab {
    Availability,
    Discovery,
}

/// What a key did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Close,
    Availability(String, bool),
    Discovery(String, Visibility),
    Insert(String),
}

pub(crate) struct SkillsPicker {
    rows: Vec<Row>,
    filter: String,
    selected: usize,
    tab: Tab,
}

/// Where a skill came from, as the list says it.
fn source(skill: &manifatura::skills::Skill) -> &'static str {
    let from_claude = skill
        .dir
        .as_ref()
        .is_some_and(|dir| dir.components().any(|c| c.as_os_str() == ".claude"));
    match skill.source {
        Source::Builtin => "built in",
        _ if from_claude => "claude",
        Source::Project => "workspace",
        _ => "user",
    }
}

impl SkillsPicker {
    pub(crate) fn new(
        skills: &SkillSet,
        project: &BTreeMap<String, Visibility>,
        disabled: &BTreeSet<String>,
    ) -> Self {
        let rows = skills
            .skills()
            .iter()
            .map(|skill| Row {
                name: skill.name.clone(),
                description: skill.description.clone(),
                source: source(skill),
                tokens: SkillSet::catalog_tokens(skill),
                seen: project.get(&skill.name).copied().unwrap_or_default(),
                disabled: disabled.contains(&skill.name),
            })
            .collect();
        Self {
            rows,
            filter: String::new(),
            selected: 0,
            tab: Tab::Availability,
        }
    }

    /// The rows shown, best match first, with where each name matched.
    fn shown(&self) -> Vec<(usize, Vec<u32>)> {
        let texts: Vec<String> = self
            .rows
            .iter()
            .map(|row| format!("{}\t{} {}", row.name, row.description, row.source))
            .collect();
        palette::search(&self.filter, &texts)
    }

    pub(crate) fn refresh(
        &mut self,
        project: &BTreeMap<String, Visibility>,
        disabled: &BTreeSet<String>,
    ) {
        for row in &mut self.rows {
            row.seen = project.get(&row.name).copied().unwrap_or_default();
            row.disabled = disabled.contains(&row.name);
        }
    }

    pub(crate) fn key(&mut self, key: KeyEvent) -> Option<Outcome> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shown = self.shown();
        let at = shown.get(self.selected).map(|(i, _)| *i);
        match key.code {
            KeyCode::Char('c') if ctrl => return Some(Outcome::Close),
            KeyCode::Tab if key.kind == KeyEventKind::Press => {
                self.tab = match self.tab {
                    Tab::Availability => Tab::Discovery,
                    Tab::Discovery => Tab::Availability,
                };
            }
            KeyCode::Esc if !self.filter.is_empty() => {
                self.filter.clear();
                self.selected = 0;
            }
            KeyCode::Esc => return Some(Outcome::Close),
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => self.selected = (self.selected + 1).min(shown.len().saturating_sub(1)),
            KeyCode::Left | KeyCode::Right => {
                let row = &self.rows[at?];
                let left = key.code == KeyCode::Left;
                return match self.tab {
                    Tab::Availability if row.seen != Visibility::Off && row.disabled != left => {
                        Some(Outcome::Availability(row.name.clone(), left))
                    }
                    Tab::Discovery if row.enabled() => {
                        let seen = if left {
                            Visibility::UserOnly
                        } else {
                            Visibility::On
                        };
                        (seen != row.seen).then(|| Outcome::Discovery(row.name.clone(), seen))
                    }
                    _ => None,
                };
            }
            KeyCode::Enter => {
                let row = &self.rows[at?];
                return row.enabled().then(|| Outcome::Insert(row.name.clone()));
            }
            _ => {
                if palette::typed(&mut self.filter, &key) {
                    self.selected = 0;
                }
            }
        }
        None
    }

    pub(super) fn lines(&self, width: u16, height: u16) -> Vec<Line<'static>> {
        let (width, height) = (usize::from(width), usize::from(height));
        let shown = self.shown();
        let selected = self.selected.min(shown.len().saturating_sub(1));
        let name_width = self
            .rows
            .iter()
            .map(|r| r.name.width())
            .max()
            .unwrap_or(0)
            .clamp(8, 28)
            .min((width / 3).max(4));
        let rows: Vec<palette::Row> = shown
            .iter()
            .map(|(i, hits)| {
                let row = &self.rows[*i];
                let (mark, style) = if row.enabled() {
                    ("●", ok())
                } else {
                    ("○", dim())
                };
                palette::Row {
                    mark: Some(Span::styled(mark, style)),
                    name: row.name.clone(),
                    hits: hits.clone(),
                    rest: vec![
                        Span::styled(palette::field(row.availability(), 16), style),
                        Span::styled(row.discovery(), if row.enabled() { style } else { dim() }),
                    ],
                    ..palette::Row::default()
                }
            })
            .collect();
        let on = self.rows.iter().filter(|r| r.enabled()).count();
        let row = shown.get(selected).map(|(i, _)| &self.rows[*i]);
        let (current, other) = match self.tab {
            Tab::Availability => ("Availability", "Model discovery"),
            Tab::Discovery => ("Model discovery", "Availability"),
        };
        let title = format!("Skills · Workspace · {current}");
        let columns = format!("{}MODEL DISCOVERY", palette::field("AVAILABILITY", 16));
        let mut keys = vec![("Tab", other)];
        let mut detail = Vec::new();
        if let Some(row) = row {
            match self.tab {
                _ if row.seen == Visibility::Off => {
                    keys.push(("Off by project:", "edit .rho/config.toml"))
                }
                Tab::Availability => keys.extend([("←", "Off here"), ("→", "On here")]),
                Tab::Discovery if !row.enabled() => {
                    keys.push(("Off here:", "enable in Availability first"))
                }
                Tab::Discovery => keys.extend([("←", "Manual only"), ("→", "Discoverable")]),
            }
            if row.enabled() {
                keys.push(("Enter", "Insert command"));
            }
            let about = row.description.lines().next().unwrap_or_default();
            detail.push(Line::styled(
                format!("{} · {} · {about}", row.name, row.source),
                dim(),
            ));
            let scope = match self.tab {
                Tab::Availability => "Personal workspace setting",
                Tab::Discovery => "Shared project setting · catalog refreshes on /new",
            };
            detail.push(Line::styled(
                format!(
                    "{scope} · ~{} catalog tokens in new sessions",
                    row.catalog_tokens()
                ),
                dim(),
            ));
        }
        keys.push(("Esc", "Close"));
        palette::List {
            scope: &title,
            query: &self.filter,
            searches: true,
            reach: format!("{} of {} · {on} on", rows.len(), self.rows.len()),
            header: Some(palette::header("SKILL", name_width, &columns, "", width)),
            rows: &rows,
            selected,
            name_width,
            detail,
            keys: &keys,
            empty: format!("No skill matches \"{}\"", self.filter),
        }
        .lines(width, height)
    }
}

#[cfg(test)]
mod tests {
    use manifatura::skills::Skill;

    use super::*;

    fn set() -> SkillSet {
        let skill = |name: &str, about: &str| {
            Skill::parse(&format!(
                "---\nname: {name}\ndescription: {about}\n---\nDo it.\n"
            ))
            .unwrap()
        };
        SkillSet::of([
            skill("deploy", "Ship it."),
            skill(
                "tour",
                "Explain the codebase, from its entry points down to the details that matter.",
            ),
        ])
    }

    #[test]
    fn workspace_toggle_keeps_discovery_and_search() {
        let project = BTreeMap::from([("deploy".to_owned(), Visibility::NameOnly)]);
        let mut disabled = BTreeSet::new();
        let mut picker = SkillsPicker::new(&set(), &project, &disabled);
        let key = |code| KeyEvent::from(code);
        for c in "dep".chars() {
            picker.key(key(KeyCode::Char(c)));
        }
        assert_eq!(
            picker.key(key(KeyCode::Left)),
            Some(Outcome::Availability("deploy".into(), true))
        );
        disabled.insert("deploy".into());
        picker.refresh(&project, &disabled);
        assert_eq!(picker.key(key(KeyCode::Enter)), None);
        assert_eq!(picker.key(key(KeyCode::Left)), None);
        assert_eq!(picker.key(key(KeyCode::Tab)), None);
        assert_eq!(picker.key(key(KeyCode::Right)), None);
        assert_eq!(picker.key(key(KeyCode::Tab)), None);
        assert_eq!(
            picker.key(key(KeyCode::Right)),
            Some(Outcome::Availability("deploy".into(), false))
        );
        disabled.clear();
        picker.refresh(&project, &disabled);
        let rows = picker
            .lines(100, 12)
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rows.contains("Discoverable · name only"), "{rows}");
        assert_eq!(picker.filter, "dep");
        assert_eq!(
            picker.key(key(KeyCode::Enter)),
            Some(Outcome::Insert("deploy".into()))
        );
        assert_eq!(picker.key(key(KeyCode::Esc)), None);
        assert_eq!(picker.key(key(KeyCode::Esc)), Some(Outcome::Close));
    }

    #[test]
    fn project_off_is_locked_and_discovery_is_binary() {
        let project = BTreeMap::from([("deploy".to_owned(), Visibility::Off)]);
        let mut picker = SkillsPicker::new(&set(), &project, &BTreeSet::new());
        let key = KeyEvent::from;
        assert_eq!(picker.key(key(KeyCode::Right)), None);
        assert_eq!(picker.key(key(KeyCode::Enter)), None);
        assert_eq!(picker.key(key(KeyCode::Tab)), None);
        assert_eq!(picker.key(key(KeyCode::Right)), None);
        picker.key(key(KeyCode::Down));
        assert_eq!(picker.key(key(KeyCode::Right)), None);
        assert_eq!(
            picker.key(key(KeyCode::Left)),
            Some(Outcome::Discovery("tour".into(), Visibility::UserOnly))
        );
    }
}
