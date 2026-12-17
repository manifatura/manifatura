//! This directory's sessions, and what names them.

use anyhow::Result;
use manifatura::kit;
use manifatura::{Abort, Effort, Message, ModelRequest, Session, SessionMeta, Store};
use schemars::JsonSchema;
use serde::Deserialize;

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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use manifatura::{
        Agent, MemoryStore, OutputFormat, Runtime, SessionId, testing::ScriptedProvider,
    };

    #[tokio::test]
    async fn suggest_title_uses_structured_output_when_supported() {
        let p = ScriptedProvider::new()
            .text(r#"{"title":"Fix OAuth token refresh"}"#)
            .text("Plain fallback title");
        let rt = Runtime::builder()
            .provider(p.clone())
            .store(Arc::new(MemoryStore::new()))
            .model("openai/m-struct")
            .build();
        let session = rt.session(&Agent::new("x"), SessionId::new());

        let mut m_struct = Model::new("openai/m-struct");
        m_struct.structured_output = true;
        let m_plain = Model::new("openai/m-plain");
        let models = vec![m_struct, m_plain];

        let t1 = suggest_title(&session, &models, "openai/m-struct", None, "fix refresh")
            .await
            .unwrap();
        assert_eq!(t1, "Fix OAuth token refresh");

        let t2 = suggest_title(&session, &models, "openai/m-plain", None, "fix refresh")
            .await
            .unwrap();
        assert_eq!(t2, "Plain fallback title");

        let reqs = p.requests();
        assert!(matches!(
            reqs[0].output,
            Some(OutputFormat::JsonSchema { .. })
        ));
        assert!(reqs[1].output.is_none());
    }
}
/// Structured title returned via `kit::generate_object` when the active model supports structured
/// outputs, avoiding quotes or markdown preambles.
#[derive(Deserialize, JsonSchema)]
struct SessionTitle {
    /// A short, plain-text title (3-6 words, no quotes or trailing punctuation).
    title: String,
}

/// Suggests a short session title for `request`, using `kit::generate_object` when the chosen
/// model advertises `structured_output` and falling back to `kit::Titler` otherwise.
pub(crate) async fn suggest_title(
    session: &Session,
    models: &[Model],
    model: &str,
    effort: Option<Effort>,
    request: &str,
) -> Result<String> {
    let chosen = if models.iter().any(|m| m.slug == TITLE_MODEL) {
        TITLE_MODEL
    } else {
        model
    };
    let structured = models
        .iter()
        .find(|m| m.slug == chosen)
        .is_some_and(|m| m.structured_output);
    if structured && !chosen.is_empty() {
        let mut req = ModelRequest::new(chosen, vec![Message::user(request)])
            .system("Write a concise 3 to 6 word plain-text title for this conversation.");
        if let Some(e) = if chosen == TITLE_MODEL {
            Some(Effort::Low)
        } else {
            effort
        } {
            req = req.reasoning(e);
        }
        let provider = session.runtime().provider().clone();
        if let Ok(out) =
            kit::generate_object::<SessionTitle>(provider.as_ref(), req, Abort::new()).await
        {
            let cleaned = out.value.title.trim().replace(char::is_control, " ");
            if !cleaned.is_empty() {
                return Ok(cleaned);
            }
        }
    }
    let title = titler(models, model, effort)
        .suggest(session, request)
        .await
        .map_err(anyhow::Error::msg)?;
    Ok(title.text().to_owned())
}
