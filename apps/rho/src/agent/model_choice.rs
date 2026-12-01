//! Recovers session model choices and selects, parses, and labels reasoning effort.

use manifatura::Effort;

use crate::provider::Model;

/// The model and effort a session last recorded, from its entries.
pub(crate) fn recorded_choice(entries: &[manifatura::Entry]) -> (Option<String>, Option<Effort>) {
    let (mut model, mut effort) = (None, None);
    for entry in entries {
        if let manifatura::Record::ModelChange {
            model: m,
            reasoning: r,
        } = &entry.record
        {
            model = m.clone().or(model);
            effort = r.or(effort);
        }
    }
    (model, effort)
}

/// The first of `wanted` that `model` offers, else the model's own default.
pub(crate) fn fit_effort(
    models: &[Model],
    model: &str,
    wanted: &[Option<Effort>],
) -> Option<Effort> {
    let listed = models.iter().find(|m| m.slug == model);
    let offered = |e: &Effort| {
        listed.is_none_or(|m| m.efforts.is_empty() || m.efforts.iter().any(|(x, _)| x == e))
    };
    wanted
        .iter()
        .flatten()
        .find(|e| offered(e))
        .copied()
        .or_else(|| default_effort(models, model))
}

/// The effort `model` uses when none is chosen, from the plan's catalog.
pub(crate) fn default_effort(models: &[Model], model: &str) -> Option<Effort> {
    models
        .iter()
        .find(|m| m.slug == model)
        .and_then(|m| m.default_effort)
}

/// Reads an effort: `off`, `low`, `medium`, `high`, `xhigh`, `max` or `ultra`.
pub(crate) fn parse_effort(text: &str) -> Result<Effort, String> {
    Effort::parse(text).ok_or_else(|| {
        format!(
            "no effort {}: use off, low, medium, high, xhigh, max or ultra",
            text.trim()
        )
    })
}

/// The efforts `model` accepts, from the least, with the catalog's descriptions; off, low, medium and high for a
/// model the catalog lists none for.
pub(crate) fn efforts(models: &[Model], model: &str) -> Vec<(Effort, String)> {
    match models.iter().find(|m| m.slug == model) {
        Some(m) if !m.efforts.is_empty() => m.efforts.clone(),
        _ => [Effort::Off, Effort::Low, Effort::Medium, Effort::High]
            .into_iter()
            .map(|e| (e, String::new()))
            .collect(),
    }
}

/// An effort as `/effort` names it; the model's own default when none is set.
pub(crate) fn effort_label(effort: Option<Effort>) -> String {
    match effort {
        None => "default".into(),
        Some(Effort::Off) => "off".into(),
        Some(effort) => effort.as_str().into(),
    }
}
