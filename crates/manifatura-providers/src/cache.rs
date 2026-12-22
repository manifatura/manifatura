//! How long a marked prompt stays cached.

#[cfg(any(feature = "openai", feature = "responses", feature = "anthropic"))]
use manifatura_core::{Message, Role};
use serde::Deserialize;

/// The system notes `messages` end with. Notes a hook adds to the end of each request aren't in the
/// next one, or not in the same place, so a cache mark goes before them.
#[cfg(any(feature = "openai", feature = "responses", feature = "anthropic"))]
pub(crate) fn trailing_notes(messages: &[Message]) -> &[Message] {
    let notes = messages.iter().rev().take_while(|m| m.role == Role::System);
    &messages[messages.len() - notes.count()..]
}

/// How long a marked prompt stays cached (`cache_control.ttl`). A longer one costs more to
/// write. Unset, the API's own default applies (five minutes, for Anthropic's).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub enum CacheTtl {
    /// Five minutes.
    #[serde(rename = "5m")]
    FiveMinutes,
    /// An hour.
    #[serde(rename = "1h")]
    OneHour,
}

impl CacheTtl {
    /// The API's spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FiveMinutes => "5m",
            Self::OneHour => "1h",
        }
    }

    /// The `cache_control` marker for `ttl`: without one, the API's default.
    #[cfg(any(feature = "openai", feature = "anthropic"))]
    pub(crate) fn marker(ttl: Option<Self>) -> serde_json::Value {
        match ttl {
            Some(t) => serde_json::json!({ "type": "ephemeral", "ttl": t.as_str() }),
            None => serde_json::json!({ "type": "ephemeral" }),
        }
    }
}
