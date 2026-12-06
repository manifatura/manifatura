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

#[cfg(test)]
mod tests {
    use super::*;

    fn model(slug: &str, default: Option<Effort>, efforts: &[Effort]) -> Model {
        let mut m = Model::new(slug);
        m.default_effort = default;
        m.efforts = efforts.iter().map(|e| (*e, String::new())).collect();
        m
    }

    #[test]
    fn an_effort_the_model_lacks_falls_through_to_the_next_then_its_default() {
        let models = [
            model("a", Some(Effort::Medium), &[Effort::Low, Effort::Medium]),
            model("b", Some(Effort::High), &[Effort::High, Effort::XHigh]),
        ];
        let fit = |model, wanted: &[Option<Effort>]| fit_effort(&models, model, wanted);
        // A flag, then what the session recorded, then the config's default.
        assert_eq!(
            fit("a", &[Some(Effort::Low), Some(Effort::Medium)]),
            Some(Effort::Low)
        );
        assert_eq!(
            fit("a", &[None, Some(Effort::XHigh), Some(Effort::Low)]),
            Some(Effort::Low)
        );
        assert_eq!(fit("b", &[Some(Effort::Low), None]), Some(Effort::High));
        assert_eq!(fit("b", &[]), Some(Effort::High));
        // A model the catalog does not know takes what is asked.
        assert_eq!(fit("c", &[Some(Effort::Max)]), Some(Effort::Max));
        assert_eq!(default_effort(&models, "c"), None);
    }

    #[test]
    fn the_last_choice_recorded_is_the_sessions() {
        let change = |model: Option<&str>, reasoning| {
            manifatura::Entry::new(
                None,
                manifatura::Record::ModelChange {
                    model: model.map(str::to_string),
                    reasoning,
                },
            )
        };
        let entries = [
            change(Some("a"), Some(Effort::Low)),
            change(Some("b"), None),
            change(None, Some(Effort::High)),
        ];
        assert_eq!(
            recorded_choice(&entries),
            (Some("b".to_string()), Some(Effort::High))
        );
        assert_eq!(recorded_choice(&[]), (None, None));
    }

    #[test]
    fn efforts_read_and_print() {
        assert_eq!(parse_effort("High"), Ok(Effort::High));
        assert_eq!(parse_effort("none"), Ok(Effort::Off));
        assert_eq!(parse_effort("xhigh"), Ok(Effort::XHigh));
        assert!(parse_effort("extreme").is_err());
        assert_eq!(effort_label(None), "default");
        assert_eq!(effort_label(Some(Effort::Medium)), "medium");
    }
}
