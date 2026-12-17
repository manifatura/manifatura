//! How an OpenAI-compatible server differs from OpenAI's own API, as data.
//!
//! Servers that speak Chat Completions differ in small ways: the name of the output limit, how
//! reasoning effort is spelled, whether reasoning must be sent back, and whether prompt caching
//! needs markers. [`Compat`] says which, so a gateway or server is configured, not coded.

use serde::Deserialize;

pub use crate::cache::CacheTtl;

/// How a server differs from OpenAI's Chat Completions.
///
/// ```
/// use manifatura_providers::compat::{CacheMarkers, Compat, EffortParam, ReasoningReplay};
///
/// // What OpenRouter takes, as `Compat::openrouter()` gives it.
/// let c = Compat::default()
///     .effort(EffortParam::Object)
///     .replay(ReasoningReplay::Details)
///     .cache(CacheMarkers::ForModels(vec!["anthropic/".into()]));
/// assert_eq!(c, Compat::openrouter());
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Compat {
    /// The field for the output limit.
    pub max_tokens: MaxTokensField,
    /// How reasoning effort is sent.
    pub effort: EffortParam,
    /// What reasoning goes back on later requests.
    pub replay: ReasoningReplay,
    /// Where prompt-cache markers go.
    pub cache: CacheMarkers,
    /// How long marked prompts stay cached; the server's own default when `None`.
    pub cache_ttl: Option<CacheTtl>,
    /// Whether the server accepts OpenAI-style `response_format` for structured outputs.
    /// `true` by default; set to `false` for older OpenAI-compatible servers so structured
    /// output requests fail loudly with `InvalidRequest` instead of sending unsupported fields.
    #[serde(default = "default_true")]
    pub structured_outputs: bool,
}

fn default_true() -> bool {
    true
}

impl Default for Compat {
    fn default() -> Self {
        Self {
            max_tokens: MaxTokensField::default(),
            effort: EffortParam::default(),
            replay: ReasoningReplay::default(),
            cache: CacheMarkers::default(),
            cache_ttl: None,
            structured_outputs: true,
        }
    }
}

impl Compat {
    /// OpenAI's own API: `max_completion_tokens`, which its reasoning models require.
    pub fn openai() -> Self {
        Self::default().max_tokens(MaxTokensField::MaxCompletionTokens)
    }

    /// OpenRouter: effort as `reasoning: {effort}`, reasoning details sent back, and cache
    /// markers for Anthropic's models, which cache only with them.
    pub fn openrouter() -> Self {
        Self::default()
            .effort(EffortParam::Object)
            .replay(ReasoningReplay::Details)
            .cache(CacheMarkers::ForModels(vec!["anthropic/".into()]))
    }

    /// The field for the output limit.
    pub fn max_tokens(mut self, field: MaxTokensField) -> Self {
        self.max_tokens = field;
        self
    }

    /// How reasoning effort is sent.
    pub fn effort(mut self, param: EffortParam) -> Self {
        self.effort = param;
        self
    }

    /// What reasoning goes back on later requests.
    pub fn replay(mut self, replay: ReasoningReplay) -> Self {
        self.replay = replay;
        self
    }

    /// Where prompt-cache markers go.
    pub fn cache(mut self, cache: CacheMarkers) -> Self {
        self.cache = cache;
        self
    }

    /// How long marked prompts stay cached.
    pub fn cache_ttl(mut self, ttl: CacheTtl) -> Self {
        self.cache_ttl = Some(ttl);
        self
    }

    /// Whether the server accepts `response_format` for structured outputs.
    pub fn structured_outputs(mut self, supported: bool) -> Self {
        self.structured_outputs = supported;
        self
    }
}

/// The field for the output limit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum MaxTokensField {
    /// `max_tokens`, which most servers take.
    #[default]
    MaxTokens,
    /// `max_completion_tokens`, which OpenAI's reasoning models require.
    MaxCompletionTokens,
}

/// How reasoning effort is sent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum EffortParam {
    /// `"reasoning_effort": "high"`.
    #[default]
    ReasoningEffort,
    /// `"reasoning": {"effort": "high"}`, as OpenRouter takes it.
    Object,
    /// Never sent.
    Omit,
}

/// What reasoning goes back on later requests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ReasoningReplay {
    /// None: the server does not need it.
    #[default]
    None,
    /// The `reasoning_details` the server streamed, unchanged and in order, on the assistant
    /// message that came with them, as OpenRouter needs to keep a model's reasoning across tool
    /// calls.
    Details,
}

/// Where prompt-cache markers (`cache_control`) go. Servers that cache by themselves need none.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum CacheMarkers {
    /// No markers.
    #[default]
    None,
    /// On every request: the system prompt and the latest message.
    All,
    /// On requests for models whose ids start with one of these, as a gateway's
    /// `anthropic/` models.
    ForModels(Vec<String>),
}

impl CacheMarkers {
    /// Whether a request for `model` carries markers.
    pub fn applies(&self, model: &str) -> bool {
        match self {
            CacheMarkers::None => false,
            CacheMarkers::All => true,
            CacheMarkers::ForModels(prefixes) => prefixes.iter().any(|p| model.starts_with(p)),
        }
    }
}
