//! The `/models` list, in the palette: the connected providers' models under a heading for each provider, a row each
//! with its id and efforts, the session's model marked `●`. Each row's efforts start with `default`, which sends none and leaves the effort to the model.
//! Typing searches every provider, by model id or provider name; ↑↓ move between models, Tab and Shift-Tab to the next
//! or previous provider, and a model moved to starts at `default` (the current one keeps the
//! session's); ←→ change the effort; Enter uses both, for this session and the ones started after; Esc clears the
//! search, then closes without changing anything.

use crate::provider::Model;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use manifatura::Effort;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::palette;
use super::theme::{accent, bright, dim, ok};
use crate::agent::{effort_label, efforts, fit_effort};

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
        self.effort = fit_effort(&self.models, &model.slug, wanted);
    }

    /// The selected model's choices: `default` (none sent), then its levels, from the least.
    fn levels(&self) -> Vec<(Option<Effort>, String)> {
        let Some(model) = self.models.get(self.selected) else {
            return Vec::new();
        };
        let default = match model.default_effort {
            Some(e) => format!(
                "sends none; the model reasons at its own ({})",
                effort_label(Some(e))
            ),
            None => "sends none; the model reasons at its own".into(),
        };
        std::iter::once((None, default))
            .chain(
                efforts(&self.models, &model.slug)
                    .into_iter()
                    .map(|(e, about)| (Some(e), about)),
            )
            .collect()
    }

    /// Moves the effort one level down (`-1`) or up (`1`), stopping at the ends.
    fn step(&mut self, by: isize) {
        let levels = self.levels();
        if levels.is_empty() {
            return;
        }
        let at = levels
            .iter()
            .position(|(l, _)| *l == self.effort)
            .unwrap_or(0);
        self.effort = levels[at.saturating_add_signed(by).min(levels.len() - 1)].0;
    }

    /// The models the search matches, grouped by provider in the order the providers come, best first within each,
    /// with where their ids matched.
    fn found(&self) -> Vec<(usize, Vec<u32>)> {
        // The id is searched loosely; the provider's names and the whole slug by the words typed.
        let texts: Vec<String> = self
            .models
            .iter()
            .map(|m| {
                let provider = provider_of(&m.slug);
                format!(
                    "{}\t{provider} {} {}",
                    model_id(&m.slug),
                    provider_title(provider).to_lowercase(),
                    m.slug
                )
            })
            .collect();
        let order = self.providers();
        let mut found = palette::search(&self.query, &texts);
        found.sort_by_key(|(i, _)| {
            let provider = provider_of(&self.models[*i].slug);
            order.iter().position(|p| *p == provider)
        });
        found
    }

    /// The providers, in the order their models come.
    fn providers(&self) -> Vec<&str> {
        let mut order: Vec<&str> = Vec::new();
        for m in &self.models {
            let provider = provider_of(&m.slug);
            if !order.contains(&provider) {
                order.push(provider);
            }
        }
        order
    }

    /// Moves to the first model found of the next (`1`) or previous (`-1`) provider, round the ends.
    fn jump(&mut self, by: isize) {
        let found = self.found();
        let mut starts: Vec<usize> = Vec::new();
        let mut last = None;
        for (i, _) in &found {
            let provider = provider_of(&self.models[*i].slug);
            if last != Some(provider) {
                starts.push(*i);
                last = Some(provider);
            }
        }
        if starts.len() < 2 {
            return;
        }
        let here = provider_of(&self.models[self.selected].slug);
        let at = starts
            .iter()
            .position(|i| provider_of(&self.models[*i].slug) == here)
            .unwrap_or(0);
        let next = (at as isize + by).rem_euclid(starts.len() as isize) as usize;
        self.select(starts[next]);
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
            KeyCode::Tab => self.jump(1),
            KeyCode::BackTab => self.jump(-1),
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

    /// The rows' columns: `default`, then the efforts any model found has, from the least.
    fn columns(&self, found: &[(usize, Vec<u32>)]) -> Vec<Option<Effort>> {
        std::iter::once(None)
            .chain(
                Effort::ALL
                    .into_iter()
                    .filter(|e| {
                        found.iter().any(|(i, _)| {
                            efforts(&self.models, &self.models[*i].slug)
                                .iter()
                                .any(|(x, _)| x == e)
                        })
                    })
                    .map(Some),
            )
            .collect()
    }

    pub(super) fn lines(&self, width: u16, height: u16) -> Vec<Line<'static>> {
        let (width, height) = (usize::from(width), usize::from(height));
        let found = self.found();
        let columns = self.columns(&found);
        let cell = columns
            .iter()
            .map(|e| effort_label(*e).len() + 2)
            .max()
            .unwrap_or(4);
        let current = format!("now · {}", effort_label(self.current.1));
        // Names as wide as the longest found; when that and every effort don't fit, only the cursor's effort shows,
        // and a name still too long is cut, to show whole under the list when selected.
        let longest = found
            .iter()
            .map(|(i, _)| model_id(&self.models[*i].slug).width())
            .max()
            .unwrap_or(0)
            .max(8);
        let around = current.width() + 9;
        let compact = longest + columns.len() * (cell + 2) + around > width;
        let cells = if compact {
            cell + 2
        } else {
            columns.len() * (cell + 2)
        };
        let name_width = longest.min(width.saturating_sub(cells + around).max(8));
        let grouped = self.title != "Effort";
        let rows: Vec<palette::Row> = found
            .iter()
            .map(|(i, hits)| {
                let model = &self.models[*i];
                let chosen = *i == self.selected;
                let now = model.slug == self.current.0;
                let offered = efforts(&self.models, &model.slug);
                let mut rest = Vec::new();
                let displayed = if chosen { self.effort } else { None };
                for effort in &columns {
                    if compact && displayed != *effort {
                        continue;
                    }
                    let label = effort_label(*effort);
                    let takes = effort.is_none_or(|e| offered.iter().any(|(x, _)| *x == e));
                    let (text, style) = if !takes {
                        (String::new(), Style::new())
                    } else if chosen && self.effort == *effort {
                        (format!("‹{label}›"), accent())
                    } else if effort.is_none() {
                        (label, bright())
                    } else {
                        (label, dim())
                    };
                    rest.push(Span::styled(palette::field(&text, cell), style));
                }
                let facts = if now { current.clone() } else { String::new() };
                let provider = provider_of(&model.slug);
                let group = (grouped && !provider.is_empty()).then(|| {
                    let count = found
                        .iter()
                        .filter(|(j, _)| provider_of(&self.models[*j].slug) == provider)
                        .count();
                    format!("{} · {count}", provider_title(provider))
                });
                palette::Row {
                    group,
                    mark: now.then(|| Span::styled("●", ok())),
                    name: model_id(&model.slug).to_owned(),
                    hits: hits.clone(),
                    rest,
                    facts,
                }
            })
            .collect();
        let selected = found
            .iter()
            .position(|(i, _)| *i == self.selected)
            .unwrap_or(0);
        // The selected model's full name when its row cuts it, and its effort's description, under the list.
        let selected_slug = self.models.get(self.selected).map(|m| m.slug.clone());
        // Wrapped, so a narrow list still shows all of it.
        let room = width.saturating_sub(5).max(8);
        let whole: Vec<Line<'static>> = selected_slug
            .filter(|slug| model_id(slug).width() > name_width)
            .map(|slug| {
                let chars: Vec<char> = slug.chars().collect();
                chars
                    .chunks(room)
                    .map(|part| Line::from(Span::styled(part.iter().collect::<String>(), bright())))
                    .collect()
            })
            .unwrap_or_default();
        let detail = self
            .levels()
            .into_iter()
            .find(|(e, _)| *e == self.effort)
            .filter(|(_, about)| !about.is_empty())
            .map(|(e, about)| {
                Line::from(vec![
                    Span::styled(format!("{} ", effort_label(e)), bright()),
                    Span::styled(about, dim()),
                ])
            });
        let header = palette::header(
            "MODEL",
            name_width,
            "EFFORT · default sends none",
            "",
            width,
        );
        let keys: &[(&str, &str)] = if grouped && self.providers().len() > 1 {
            &[
                ("↑↓", "move"),
                ("Tab", "provider"),
                ("←→", "effort"),
                ("Enter", "switch, here and for new sessions"),
                ("Esc", "close"),
            ]
        } else if self.models.len() > 1 {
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
            detail: whole.into_iter().chain(detail).collect(),
            keys,
            empty: format!("No model matches \"{}\"", self.query),
        }
        .lines(width, height)
    }
}

/// The provider of a slug, `openrouter` in `openrouter/x-ai/grok`.
fn provider_of(slug: &str) -> &str {
    slug.split_once('/').map_or("", |(p, _)| p)
}

/// The model's id at its provider, `x-ai/grok` in `openrouter/x-ai/grok`.
fn model_id(slug: &str) -> &str {
    slug.split_once('/').map_or(slug, |(_, id)| id)
}

/// The provider's name as `/connect` shows it.
fn provider_title(provider: &str) -> &str {
    crate::provider::Kind::ALL
        .into_iter()
        .find(|k| k.name() == provider)
        .map_or(provider, |k| k.title())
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
    fn another_model_starts_at_default_and_arrows_change_the_effort() {
        let key = |code| KeyEvent::from(code);
        let mut picker = ModelPicker::new(&models(), "a", Some(Effort::Low));
        // The current model keeps the session's effort.
        assert_eq!(picker.effort, Some(Effort::Low));
        // Another starts at default, which sends none.
        picker.key(key(KeyCode::Down));
        assert_eq!(picker.effort, None);
        picker.key(key(KeyCode::Left));
        assert_eq!(picker.effort, None, "default is the first");
        picker.key(key(KeyCode::Right));
        picker.key(key(KeyCode::Right));
        assert_eq!(picker.effort, Some(Effort::Medium));
        picker.key(key(KeyCode::Up));
        assert_eq!(picker.effort, Some(Effort::Low));
        picker.key(key(KeyCode::Down));
        picker.key(key(KeyCode::Right));
        picker.key(key(KeyCode::Right));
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
    fn models_are_grouped_by_provider_with_their_ids_whole() {
        let key = |code| KeyEvent::from(code);
        let slugs = [
            "openai/gpt-6-astra",
            "openrouter/~moonshotai/kimi-k3-thinking-preview",
            "openai/gpt-6-sol",
            "openrouter/inclusionai/ling-2.6-flash-thinking",
        ];
        let models: Vec<Model> = slugs.iter().map(|s| Model::new(*s)).collect();
        let mut picker = ModelPicker::new(&models, "openai/gpt-6-sol", None);
        let rows: Vec<String> = picker.lines(100, 12).iter().map(Line::to_string).collect();
        let shown = rows.join("\n");
        // A heading per provider, each provider's models under it in the order they came, without the provider.
        let at = |text: &str| rows.iter().position(|r| r.contains(text)).unwrap_or(99);
        assert!(at("OPENAI · 2") < at("gpt-6-astra"), "{shown}");
        assert!(at("gpt-6-sol") < at("OPENROUTER · 2"), "{shown}");
        assert!(
            rows[at("kimi")].contains("~moonshotai/kimi-k3-thinking-preview"),
            "{shown}"
        );
        assert!(!shown.contains("openrouter/"), "{shown}");
        assert!(shown.contains("Tab provider"), "{shown}");

        // Tab goes to the next provider's first model, round the ends; Shift-Tab back.
        picker.key(key(KeyCode::Tab));
        assert_eq!(picker.models[picker.selected].slug, slugs[1]);
        picker.key(key(KeyCode::Tab));
        assert_eq!(picker.models[picker.selected].slug, slugs[0]);
        picker.key(key(KeyCode::BackTab));
        assert_eq!(picker.models[picker.selected].slug, slugs[1]);

        // Too narrow for a name: it is cut in its row and shown whole under the list.
        let narrow: Vec<String> = picker.lines(40, 12).iter().map(Line::to_string).collect();
        let under: String = narrow
            .iter()
            .filter(|r| r.starts_with("   ") && !r.contains("·"))
            .map(|r| r.trim())
            .collect();
        assert!(under.contains(slugs[1]), "{}", narrow.join("\n"));

        // The provider's name searches too, with the model's words.
        for c in "router ling".chars() {
            picker.key(key(KeyCode::Char(c)));
        }
        let found: Vec<&str> = picker
            .found()
            .iter()
            .map(|(i, _)| picker.models[*i].slug.as_str())
            .collect();
        assert_eq!(found, [slugs[3]]);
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
