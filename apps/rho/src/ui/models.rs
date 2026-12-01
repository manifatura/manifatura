//! The `/models` list, in the palette: the plan's models, a row each with its efforts, the session's model marked
//! `●` and each model's default in bright. Typing searches; ↑↓ move between models, and a model moved to starts at
//! its default effort (the current one keeps the session's); ←→ change the effort; Enter uses both, for this
//! session and the ones started after; Esc clears the search, then closes without changing anything.

use crate::provider::Model;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use manifatura::Effort;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::palette;
use super::theme::{dim, theme};
use crate::agent::{effort_label, efforts, fit_effort};
use ratatui::style::Modifier;

/// What a key did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Cancel,
    /// Enter: this model at this effort.
    Choose(String, Option<Effort>),
}

pub(crate) struct ModelPicker {
    /// What the list is headed: the models and their efforts, or the current model's efforts alone.
    title: &'static str,
    models: Vec<Model>,
    /// The session's model and effort when the list opened.
    current: (String, Option<Effort>),
    /// The selected model, by its index in `models`.
    selected: usize,
    /// The effort the selected model would run at.
    effort: Option<Effort>,
    query: String,
}

impl ModelPicker {
    pub(crate) fn new(models: &[Model], model: &str, effort: Option<Effort>) -> Self {
        let selected = models.iter().position(|m| m.slug == model).unwrap_or(0);
        let mut picker = Self {
            title: "Model and effort",
            models: models.to_vec(),
            current: (model.to_owned(), effort),
            selected,
            effort: None,
            query: String::new(),
        };
        picker.select(selected);
        picker
    }

    /// The current model's efforts alone, for `/effort`.
    pub(crate) fn effort(models: &[Model], model: &str, effort: Option<Effort>) -> Self {
        let one = models
            .iter()
            .find(|m| m.slug == model)
            .cloned()
            .unwrap_or_else(|| Model::new(model));
        Self {
            title: "Effort",
            ..Self::new(&[one], model, effort)
        }
    }

    /// Moves to model `at`: the current model at the session's effort, another at its default.
    fn select(&mut self, at: usize) {
        self.selected = at;
        let Some(model) = self.models.get(at) else {
            return;
        };
        let wanted = if model.slug == self.current.0 {
            self.current.1
        } else {
            None
        };
        self.effort = fit_effort(&self.models, &model.slug, &[wanted]);
    }

    fn levels(&self) -> Vec<(Effort, String)> {
        self.models
            .get(self.selected)
            .map(|m| efforts(&self.models, &m.slug))
            .unwrap_or_default()
    }

    /// Moves the effort one level down (`-1`) or up (`1`), stopping at the ends.
    fn step(&mut self, by: isize) {
        let levels = self.levels();
        if levels.is_empty() {
            return;
        }
        let at = self
            .effort
            .and_then(|e| levels.iter().position(|(l, _)| *l == e));
        let next = match at {
            Some(at) => at.saturating_add_signed(by).min(levels.len() - 1),
            None if by < 0 => 0,
            None => levels.len() - 1,
        };
        self.effort = Some(levels[next].0);
    }

    /// The models the search matches, best first, with where their names matched.
    fn found(&self) -> Vec<(usize, Vec<u32>)> {
        let texts: Vec<String> = self.models.iter().map(|m| m.slug.clone()).collect();
        palette::search(&self.query, &texts)
    }

    pub(crate) fn key(&mut self, key: KeyEvent) -> Option<Outcome> {
        if key.kind == KeyEventKind::Release || self.models.is_empty() {
            return (key.code == KeyCode::Esc).then_some(Outcome::Cancel);
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let found = self.found();
        let at = found.iter().position(|(i, _)| *i == self.selected);
        match key.code {
            KeyCode::Esc if !self.query.is_empty() => {
                self.query.clear();
            }
            KeyCode::Esc => return Some(Outcome::Cancel),
            KeyCode::Char('c') if ctrl => return Some(Outcome::Cancel),
            KeyCode::Enter if at.is_some() => {
                return Some(Outcome::Choose(
                    self.models[self.selected].slug.clone(),
                    self.effort,
                ));
            }
            KeyCode::Up => {
                if let Some(&(i, _)) = at.and_then(|at| found.get(at.saturating_sub(1))) {
                    self.select(i);
                }
            }
            KeyCode::Down => {
                let next = at.map_or(0, |at| (at + 1).min(found.len().saturating_sub(1)));
                if let Some(&(i, _)) = found.get(next) {
                    self.select(i);
                }
            }
            KeyCode::Left => self.step(-1),
            KeyCode::Right => self.step(1),
            _ => {
                if palette::typed(&mut self.query, &key)
                    && let Some(&(i, _)) = self.found().first()
                {
                    self.select(i);
                }
            }
        }
        None
    }

    /// The efforts any model has, from the least: the rows' columns.
    fn columns(&self) -> Vec<Effort> {
        Effort::ALL
            .into_iter()
            .filter(|e| {
                self.models
                    .iter()
                    .any(|m| efforts(&self.models, &m.slug).iter().any(|(x, _)| x == e))
            })
            .collect()
    }

    pub(super) fn lines(&self, width: u16, height: u16) -> Vec<Line<'static>> {
        let (width, height) = (usize::from(width), usize::from(height));
        let theme = theme();
        let columns = self.columns();
        let cell = columns
            .iter()
            .map(|e| effort_label(Some(*e)).len() + 2)
            .max()
            .unwrap_or(4);
        let name_width = self
            .models
            .iter()
            .map(|m| m.slug.width())
            .max()
            .unwrap_or(0)
            .clamp(8, 28)
            .min((width / 3).max(4));
        let current = format!("now · {}", effort_label(self.current.1));
        let compact = name_width + columns.len() * (cell + 2) + current.width() + 9 > width;
        let found = self.found();
        let rows: Vec<palette::Row> = found
            .iter()
            .map(|(i, hits)| {
                let model = &self.models[*i];
                let chosen = *i == self.selected;
                let now = model.slug == self.current.0;
                let offered = efforts(&self.models, &model.slug);
                let mut rest = Vec::new();
                let displayed = if chosen {
                    self.effort
                } else {
                    model.default_effort
                };
                for effort in &columns {
                    if compact && displayed != Some(*effort) {
                        continue;
                    }
                    let label = effort_label(Some(*effort));
                    let (text, style) = if !offered.iter().any(|(e, _)| e == effort) {
                        (String::new(), Style::new())
                    } else if chosen && self.effort == Some(*effort) {
                        (
                            format!("‹{label}›"),
                            Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
                        )
                    } else if model.default_effort == Some(*effort) {
                        (label, Style::new().fg(theme.bright))
                    } else {
                        (label, dim())
                    };
                    rest.push(Span::styled(palette::field(&text, cell), style));
                }
                let facts = if now { current.clone() } else { String::new() };
                palette::Row {
                    mark: now.then(|| Span::styled("●", Style::new().fg(theme.ok))),
                    name: model.slug.clone(),
                    hits: hits.clone(),
                    rest,
                    facts,
                    ..palette::Row::default()
                }
            })
            .collect();
        let selected = found
            .iter()
            .position(|(i, _)| *i == self.selected)
            .unwrap_or(0);
        // The selected effort's description, under the list.
        let detail = self
            .levels()
            .into_iter()
            .find(|(e, _)| Some(*e) == self.effort)
            .filter(|(_, about)| !about.is_empty())
            .map(|(e, about)| {
                Line::from(vec![
                    Span::styled(
                        format!("{} ", effort_label(Some(e))),
                        Style::new().fg(theme.bright),
                    ),
                    Span::styled(about, dim()),
                ])
            });
        let header = palette::header(
            "MODEL",
            name_width,
            "EFFORT · bright: the model's default",
            "",
            width,
        );
        let keys: &[(&str, &str)] = if self.models.len() > 1 {
            &[
                ("↑↓", "move"),
                ("←→", "effort"),
                ("Enter", "switch, here and for new sessions"),
                ("Esc", "close"),
            ]
        } else {
            &[
                ("←→", "effort"),
                ("Enter", "switch, here and for new sessions"),
                ("Esc", "close"),
            ]
        };
        palette::List {
            scope: if self.title == "Effort" {
                "effort"
            } else {
                "models"
            },
            query: &self.query,
            searches: self.models.len() > 1,
            reach: format!(
                "{} of {} · this session and new ones",
                rows.len(),
                self.models.len()
            ),
            header: Some(header),
            rows: &rows,
            selected,
            name_width,
            detail: detail.into_iter().collect(),
            keys,
            empty: format!("No model matches \"{}\"", self.query),
        }
        .lines(width, height)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn models() -> Vec<Model> {
        let model = |slug: &str, default: Effort| {
            let mut m = Model::new(slug);
            m.default_effort = Some(default);
            m.efforts = [Effort::Low, Effort::Medium, Effort::High, Effort::XHigh]
                .into_iter()
                .map(|e| (e, String::new()))
                .collect();
            m
        };
        vec![model("a", Effort::Medium), model("b", Effort::High)]
    }

    #[test]
    fn another_model_starts_at_its_default_and_arrows_change_the_effort() {
        let key = |code| KeyEvent::from(code);
        let mut picker = ModelPicker::new(&models(), "a", Some(Effort::Low));
        // The current model keeps the session's effort.
        assert_eq!(picker.effort, Some(Effort::Low));
        picker.key(key(KeyCode::Down));
        assert_eq!(picker.effort, Some(Effort::High));
        picker.key(key(KeyCode::Right));
        picker.key(key(KeyCode::Right));
        assert_eq!(picker.effort, Some(Effort::XHigh));
        picker.key(key(KeyCode::Up));
        assert_eq!(picker.effort, Some(Effort::Low));
        picker.key(key(KeyCode::Down));
        picker.key(key(KeyCode::Left));
        assert_eq!(
            picker.key(key(KeyCode::Enter)),
            Some(Outcome::Choose("b".into(), Some(Effort::Medium)))
        );
        let rows: Vec<String> = picker.lines(100, 10).iter().map(Line::to_string).collect();
        // A row per model with its efforts; the session's model marked, the cursor's effort in ‹›.
        assert!(
            rows[1].contains("MODEL") && rows[1].contains("EFFORT"),
            "{rows:?}"
        );
        assert!(
            rows[2].contains("● a") && rows[2].contains("now · low"),
            "{rows:?}"
        );
        assert!(
            rows[3].contains("b") && rows[3].contains("‹medium›"),
            "{rows:?}"
        );
        let compact = picker.lines(34, 10);
        assert!(compact[3].to_string().contains("‹medium›"));
        // Typing searches.
        picker.key(key(KeyCode::Char('a')));
        assert_eq!(picker.found().len(), 1);
        picker.key(key(KeyCode::Esc));
        assert!(picker.query.is_empty());
        assert_eq!(picker.key(key(KeyCode::Esc)), Some(Outcome::Cancel));
    }

    #[test]
    fn effort_alone_changes_only_the_effort() {
        let key = |code| KeyEvent::from(code);
        let mut picker = ModelPicker::effort(&models(), "b", Some(Effort::High));
        let rows: Vec<String> = picker.lines(100, 10).iter().map(Line::to_string).collect();
        // One model: no search, its row alone.
        // It fills the bar, the keys on its last line.
        assert!(rows.len() == 10 && rows[2].contains("‹high›"), "{rows:?}");
        assert!(rows[9].contains("Enter switch"), "{rows:?}");
        picker.key(key(KeyCode::Down));
        picker.key(key(KeyCode::Left));
        assert_eq!(
            picker.key(key(KeyCode::Enter)),
            Some(Outcome::Choose("b".into(), Some(Effort::Medium)))
        );
    }
}
