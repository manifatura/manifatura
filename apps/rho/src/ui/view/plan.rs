//! Reads tool plan steps; they are coloured only when drawn, so a theme change reaches old plans too.

use ratatui::style::Style;
use serde_json::Value;

use super::{accent, dim};

/// Where a step of a plan is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    Pending,
    InProgress,
    Completed,
}

/// A step of a plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Step {
    pub(crate) text: String,
    pub(crate) status: Status,
}

impl Step {
    /// Its mark and text, `✓ Read`, and its colour in the theme now.
    pub(crate) fn row(&self) -> (String, Style) {
        let (mark, style) = match self.status {
            Status::Completed => ('✓', dim()),
            Status::InProgress => ('●', accent()),
            Status::Pending => ('○', Style::new()),
        };
        (format!("{mark} {}", self.text), style)
    }
}

/// A plan's steps, from an `update_plan` call's input.
pub(crate) fn steps(input: &Value) -> Vec<Step> {
    input["plan"]
        .as_array()
        .map(|steps| {
            steps
                .iter()
                .map(|s| Step {
                    text: s["step"].as_str().unwrap_or_default().to_owned(),
                    status: match s["status"].as_str() {
                        Some("completed") => Status::Completed,
                        Some("in_progress") => Status::InProgress,
                        _ => Status::Pending,
                    },
                })
                .collect()
        })
        .unwrap_or_default()
}
