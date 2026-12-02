//! The `/skills` list, in the palette: every skill found, with where it comes from, what its catalog entry costs
//! the prompt and who sees it. Typing searches; ←→ change who sees the selected skill; Enter saves and starts it;
//! Ctrl-S sorts by cost; Esc clears the search, then saves the choices for the project and closes.

use std::collections::BTreeMap;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use manifatura::skills::{SkillSet, Source, Visibility};

use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::palette;
use super::theme::{ok, warn};
use super::view::dim;

struct Row {
    name: String,
    description: String,
    /// Where it was found: project, user, claude or built in.
    source: &'static str,
    tokens: usize,
    seen: Visibility,
}

fn step_visibility(seen: Visibility, more: bool) -> Visibility {
    use Visibility::{NameOnly, Off, On, UserOnly};
    match (seen, more) {
        (Off, true) | (NameOnly, false) => UserOnly,
        (UserOnly, true) | (On, false) => NameOnly,
        (On | NameOnly, true) => On,
        (Off | UserOnly, false) => Off,
    }
}

/// What a key did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Closed without saving (Ctrl-C).
    Cancel,
    /// Closed with Esc: who sees each skill now.
    Save(BTreeMap<String, Visibility>),
    /// Enter: save, and start this skill.
    Start(String, BTreeMap<String, Visibility>),
}

pub(crate) struct SkillsPicker {
    rows: Vec<Row>,
    filter: String,
    selected: usize,
    by_tokens: bool,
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
    pub(crate) fn new(skills: &SkillSet) -> Self {
        let rows = skills
            .skills()
            .iter()
            .map(|skill| Row {
                name: skill.name.clone(),
                description: skill.description.clone(),
                source: source(skill),
                tokens: SkillSet::catalog_tokens(skill),
                seen: skills.visibility(&skill.name),
            })
            .collect();
        Self {
            rows,
            filter: String::new(),
            selected: 0,
            by_tokens: false,
        }
    }

    /// The rows shown, in order: those the search matches, best first, or by cost; with where each name matched.
    fn shown(&self) -> Vec<(usize, Vec<u32>)> {
        let texts: Vec<String> = self
            .rows
            .iter()
            .map(|row| format!("{}\t{} {}", row.name, row.description, row.source))
            .collect();
        let mut shown = palette::search(&self.filter, &texts);
        if self.by_tokens {
            shown.sort_by_key(|(i, _)| std::cmp::Reverse(self.rows[*i].tokens));
        }
        shown
    }

    fn choices(&self) -> BTreeMap<String, Visibility> {
        self.rows
            .iter()
            .map(|row| (row.name.clone(), row.seen))
            .collect()
    }

    pub(crate) fn key(&mut self, key: KeyEvent) -> Option<Outcome> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shown = self.shown();
        let at = shown.get(self.selected).map(|(i, _)| *i);
        match key.code {
            KeyCode::Char('c') if ctrl => return Some(Outcome::Cancel),
            KeyCode::Char('s') if ctrl => self.by_tokens = !self.by_tokens,
            KeyCode::Esc if !self.filter.is_empty() => {
                self.filter.clear();
                self.selected = 0;
            }
            KeyCode::Esc => return Some(Outcome::Save(self.choices())),
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => self.selected = (self.selected + 1).min(shown.len().saturating_sub(1)),
            KeyCode::Left | KeyCode::Right => {
                if let Some(i) = at {
                    self.rows[i].seen =
                        step_visibility(self.rows[i].seen, key.code == KeyCode::Right);
                }
            }
            KeyCode::Enter => {
                if let Some(i) = at {
                    return Some(Outcome::Start(self.rows[i].name.clone(), self.choices()));
                }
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
            .enumerate()
            .map(|(at, (i, hits))| {
                let row = &self.rows[*i];
                let (mark, style) = match row.seen {
                    Visibility::On => ("●", ok()),
                    Visibility::Off => ("○", dim()),
                    _ => ("◐", warn()),
                };
                let seen = match at == selected {
                    true => format!("‹{}›", row.seen.as_str()),
                    false => row.seen.as_str().to_owned(),
                };
                palette::Row {
                    mark: Some(Span::styled(mark, style)),
                    name: row.name.clone(),
                    hits: hits.clone(),
                    rest: vec![
                        Span::styled(palette::field(&seen, 11), style),
                        Span::styled(palette::field(row.source, 9), dim()),
                        Span::raw(
                            row.description
                                .lines()
                                .next()
                                .unwrap_or_default()
                                .to_owned(),
                        ),
                    ],
                    facts: format!("{} tok", row.tokens),
                    ..palette::Row::default()
                }
            })
            .collect();
        let on = self
            .rows
            .iter()
            .filter(|r| r.seen == Visibility::On)
            .count();
        let sort = if self.by_tokens { " · by cost" } else { "" };
        let columns = format!(
            "{}{}DESCRIPTION",
            palette::field("WHO SEES IT", 11),
            palette::field("FROM", 9),
        );
        palette::List {
            scope: "skills",
            query: &self.filter,
            searches: true,
            reach: format!("{} of {} · {on} on{sort}", rows.len(), self.rows.len()),
            header: Some(palette::header("SKILL", name_width, &columns, "TOKENS", width)),
            rows: &rows,
            selected,
            name_width,
            detail: vec![Line::styled(
                "on: you and the model · name-only: the model sees its name · user-only: only /skill:name · off",
                dim(),
            )],
            keys: &[
                ("↑↓", "move"),
                ("←", "less visible"),
                ("→", "more visible"),
                ("Enter", "start it"),
                ("Ctrl-S", "sort by cost"),
                ("Esc", "save and close"),
            ],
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
        .with_visibility(BTreeMap::from([("deploy".to_string(), Visibility::Off)]))
    }

    #[test]
    fn typing_filters_arrows_adjust_visibility_and_esc_saves() {
        let mut picker = SkillsPicker::new(&set());
        let key = |code| KeyEvent::from(code);
        let rows: Vec<String> = picker.lines(100, 10).iter().map(Line::to_string).collect();
        assert!(
            rows[2].contains("deploy") && rows[2].contains("off"),
            "{rows:?}"
        );
        assert!(
            rows[3].contains("tour") && rows[3].contains("on"),
            "{rows:?}"
        );
        // Ctrl-S sorts by cost: the longer description first.
        picker.key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        let rows: Vec<String> = picker.lines(100, 10).iter().map(Line::to_string).collect();
        assert!(rows[2].contains("tour"), "{rows:?}");
        for c in "dep".chars() {
            picker.key(key(KeyCode::Char(c)));
        }
        assert_eq!(picker.shown().len(), 1);
        picker.key(key(KeyCode::Left)); // Already at Off.
        assert_eq!(picker.choices()["deploy"], Visibility::Off);
        picker.key(key(KeyCode::Right));
        // Esc clears the search, then saves.
        assert_eq!(picker.key(key(KeyCode::Esc)), None);
        assert_eq!(
            picker.key(key(KeyCode::Esc)),
            Some(Outcome::Save(BTreeMap::from([
                ("deploy".to_string(), Visibility::UserOnly),
                ("tour".to_string(), Visibility::On),
            ])))
        );
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(picker.key(ctrl_c), Some(Outcome::Cancel));
    }

    #[test]
    fn visibility_steps_stop_at_both_ends() {
        use Visibility::{NameOnly, Off, On, UserOnly};
        let levels = [Off, UserOnly, NameOnly, On];
        for (i, level) in levels.into_iter().enumerate() {
            assert_eq!(step_visibility(level, false), levels[i.saturating_sub(1)]);
            assert_eq!(step_visibility(level, true), levels[(i + 1).min(3)]);
        }
    }
}
