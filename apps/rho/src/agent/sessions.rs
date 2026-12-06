//! This directory's sessions, and what names them.

use anyhow::Result;
use manifatura::kit;
use manifatura::{Effort, SessionMeta, Store};

use super::AGENT_NAME;
use crate::provider::Model;

/// The model Codex names sessions with on the plan.
const TITLE_MODEL: &str = "openai/gpt-5.6-luna";

/// What names a session: Codex's model at low effort when the plan has it, else the session's own model and
/// effort.
pub(crate) fn titler(models: &[Model], model: &str, effort: Option<Effort>) -> kit::Titler {
    match models.iter().any(|m| m.slug == TITLE_MODEL) {
        true => kit::Titler::new().model(TITLE_MODEL).effort(Effort::Low),
        false => {
            let titler = kit::Titler::new().model(model);
            match effort {
                Some(effort) => titler.effort(effort),
                None => titler,
            }
        }
    }
}

/// This directory's sessions, most recent first.
pub(crate) async fn recent_sessions(store: &dyn Store) -> Result<Vec<SessionMeta>> {
    let mut sessions = store.list().await?;
    sessions.retain(|s| s.agent.as_deref() == Some(AGENT_NAME));
    sessions.sort_by_key(|s| std::cmp::Reverse(s.updated));
    Ok(sessions)
}

/// How long ago a time in milliseconds since the epoch was, roughly.
pub(crate) fn ago(ms: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let minutes = now.saturating_sub(ms) / 60_000;
    match minutes {
        0 => "just now".into(),
        1..=59 => format!("{minutes} min ago"),
        60..=1439 => format!("{} h ago", minutes / 60),
        _ => format!("{} days ago", minutes / 1440),
    }
}
