//! Reads tool plan steps and formats them as transcript checklist rows.

use ratatui::style::Style;
use serde_json::Value;

use super::{accent, dim};

pub(super) fn checklist(input: &Value) -> Vec<(String, Style)> {
    steps(input)
        .into_iter()
        .map(|(step, status)| match status.as_str() {
            "completed" => (format!("✓ {step}"), dim()),
            "in_progress" => (format!("● {step}"), accent()),
            _ => (format!("○ {step}"), Style::new()),
        })
        .collect()
}

/// A plan's steps and their status (`pending`, `in_progress`, `completed`).
pub(super) fn steps(input: &Value) -> Vec<(String, String)> {
    input["plan"]
        .as_array()
        .map(|steps| {
            steps
                .iter()
                .map(|s| {
                    (
                        s["step"].as_str().unwrap_or_default().to_owned(),
                        s["status"].as_str().unwrap_or("pending").to_owned(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}
