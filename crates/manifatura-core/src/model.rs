//! What a model is and can do, and how an app names one.
//!
//! A provider describes each model it serves with a [`ModelInfo`]: its limits and the
//! [`Reasoning`] levels it accepts. Those are facts about the model; how a level is spelled on
//! the wire is the provider's business. A request that leaves
//! [`ModelRequest::reasoning`](crate::ModelRequest::reasoning) at `None` sends no effort, so the
//! model reasons at its own default. A request for a level the model does not accept fails
//! before it is sent ([`ModelInfo::check`]).
//!
//! A [`ModelRef`] names a model as `provider/model`, optionally with an effort:
//! `anthropic/claude-opus-5-5#high`.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::types::{Effort, ErrorKind, ProviderError};

/// A model a provider serves: its limits and what it accepts.
///
/// ```
/// use manifatura_core::{Effort, ModelInfo, Reasoning};
///
/// let info = ModelInfo::new("claude-opus-5-5")
///     .context_window(1_000_000)
///     .max_output(128_000)
///     .name("Claude Opus 5.5")
///     .reasoning(Reasoning::Efforts(vec![Effort::Low, Effort::Medium, Effort::High]))
///     .images(true);
/// assert!(info.check(Some(Effort::High)).is_ok());
/// assert!(info.check(Some(Effort::Off)).is_err());
/// assert!(info.check(None).is_ok());
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ModelInfo {
    /// The model's id. A single provider gives its own id (`claude-opus-5-5`); a registry of
    /// providers gives the full `provider/model` spec.
    pub id: String,
    /// A name for people; the id when the provider gives none.
    pub name: String,
    /// Input plus output tokens the model accepts; `None` when nobody said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    /// The largest output the model produces; `None` when nobody said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output: Option<u32>,
    /// The reasoning levels it accepts.
    #[serde(default)]
    pub reasoning: Reasoning,
    /// Whether it reads images; `None` when nobody said. Only where this is `Some(false)` does a
    /// note go in place of an image a tool returned
    /// ([`ToolResult::with_media`](crate::ToolResult::with_media)).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<bool>,
    /// Whether it supports structured JSON Schema outputs ([`OutputFormat`](crate::OutputFormat)).
    #[serde(default)]
    pub structured_output: bool,
}

impl ModelInfo {
    /// A model named by its id, of which nothing else is known: not its limits, its reasoning
    /// levels or whether it reads images.
    pub fn new(id: impl Into<String>) -> Self {
        let id = id.into();
        Self {
            name: id.clone(),
            id,
            context_window: None,
            max_output: None,
            reasoning: Reasoning::Unknown,
            images: None,
            structured_output: false,
        }
    }

    /// Input plus output tokens the model accepts.
    pub fn context_window(mut self, tokens: u32) -> Self {
        self.context_window = Some(tokens);
        self
    }

    /// The largest output the model produces.
    pub fn max_output(mut self, tokens: u32) -> Self {
        self.max_output = Some(tokens);
        self
    }

    /// The name for people.
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    /// The reasoning levels it accepts.
    pub fn reasoning(mut self, reasoning: Reasoning) -> Self {
        self.reasoning = reasoning;
        self
    }

    /// Whether it reads images.
    pub fn images(mut self, images: bool) -> Self {
        self.images = Some(images);
        self
    }

    /// Whether it supports structured JSON Schema outputs.
    pub fn structured_output(mut self, supported: bool) -> Self {
        self.structured_output = supported;
        self
    }

    /// Whether a request may ask this model for `effort`. `None` (the model's own default) is
    /// always allowed; a level the model does not accept is an
    /// [`ErrorKind::InvalidRequest`] naming the levels it does.
    pub fn check(&self, effort: Option<Effort>) -> Result<(), ProviderError> {
        let Some(effort) = effort else { return Ok(()) };
        if self.reasoning.accepts(effort) {
            return Ok(());
        }
        let message = match &self.reasoning {
            Reasoning::Efforts(levels) if !levels.is_empty() => format!(
                "{} does not take effort {}; it takes {}",
                self.id,
                effort.as_str(),
                levels
                    .iter()
                    .map(|e| e.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            _ => format!("{} takes no reasoning effort", self.id),
        };
        Err(ProviderError::new(ErrorKind::InvalidRequest, message))
    }
}

/// The reasoning levels a model accepts.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Reasoning {
    /// It has no reasoning control: only the default (no effort) is sent.
    None,
    /// Not known, as for a model on a local server: any level is sent as asked, and the server
    /// may refuse it. Apps should send none unless the user picks one.
    #[default]
    Unknown,
    /// These levels, from the least. [`Effort::Off`] is among them only when the model can stop
    /// reasoning.
    Efforts(Vec<Effort>),
}

impl Reasoning {
    /// Whether a request may ask for `effort`.
    pub fn accepts(&self, effort: Effort) -> bool {
        match self {
            Reasoning::None => false,
            Reasoning::Unknown => true,
            Reasoning::Efforts(levels) => levels.contains(&effort),
        }
    }

    /// The levels it lists, from the least; empty when there are none or they are unknown.
    pub fn levels(&self) -> &[Effort] {
        match self {
            Reasoning::Efforts(levels) => levels,
            _ => &[],
        }
    }

    /// `wanted` if accepted, else the nearest level it lists: the next one below, or the least
    /// when none is below. `None` when it lists no levels and `wanted` is not accepted.
    pub fn fit(&self, wanted: Effort) -> Option<Effort> {
        if self.accepts(wanted) {
            return Some(wanted);
        }
        let levels = self.levels();
        levels
            .iter()
            .rev()
            .find(|e| **e < wanted)
            .or_else(|| levels.first())
            .copied()
    }

    /// The least reasoning to ask for: [`Effort::Off`] where accepted, else the lowest level
    /// listed. `None` (send no effort) when it lists none, or when it is unknown and so
    /// may not take `Off`.
    pub fn least(&self) -> Option<Effort> {
        match self {
            Reasoning::Efforts(levels) => levels.first().copied(),
            _ => None,
        }
    }
}

/// A model named as `provider/model`, with an optional effort: `provider/model#effort`.
///
/// The provider ends at the first `/` and the model at the first `#` after it, so a model id
/// may hold slashes, as a gateway's do: `openrouter/anthropic/claude-opus-5-5#high`. An effort
/// of `default` is the same as none.
///
/// ```
/// use manifatura_core::{Effort, ModelRef};
///
/// let r: ModelRef = "openrouter/anthropic/claude-opus-5-5#high".parse().unwrap();
/// assert_eq!(r.provider, "openrouter");
/// assert_eq!(r.model, "anthropic/claude-opus-5-5");
/// assert_eq!(r.effort, Some(Effort::High));
/// assert_eq!(r.spec(), "openrouter/anthropic/claude-opus-5-5");
/// assert_eq!(r.to_string(), "openrouter/anthropic/claude-opus-5-5#high");
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct ModelRef {
    /// The provider's name in the registry.
    pub provider: String,
    /// The model's id at that provider.
    pub model: String,
    /// The effort to ask for; `None` for the model's default.
    pub effort: Option<Effort>,
}

impl ModelRef {
    /// `model` at `provider`, at the model's default effort.
    pub fn new(provider: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            effort: None,
        }
    }

    /// The effort to ask for.
    pub fn effort(mut self, effort: Option<Effort>) -> Self {
        self.effort = effort;
        self
    }

    /// `provider/model`, without the effort: what [`ModelRequest::model`](crate::ModelRequest::model)
    /// holds for a registry of providers.
    pub fn spec(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }
}

impl fmt::Display for ModelRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.provider, self.model)?;
        if let Some(e) = self.effort {
            write!(f, "#{}", e.as_str())?;
        }
        Ok(())
    }
}

/// A string that is not `provider/model[#effort]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelRefError(String);

impl fmt::Display for ModelRefError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ModelRefError {}

impl FromStr for ModelRef {
    type Err = ModelRefError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bad = |why: &str| ModelRefError(format!("`{s}` is not provider/model[#effort]: {why}"));
        let (provider, rest) = s.split_once('/').ok_or_else(|| bad("no `/`"))?;
        if provider.is_empty() || provider.contains('#') {
            return Err(bad("no provider"));
        }
        let (model, effort) = match rest.split_once('#') {
            Some((model, effort)) => (model, Some(effort)),
            None => (rest, None),
        };
        if model.is_empty() {
            return Err(bad("no model"));
        }
        let effort = match effort {
            None => None,
            Some(e) if e.trim().eq_ignore_ascii_case("default") => None,
            Some(e) => Some(Effort::parse(e).ok_or_else(|| bad("unknown effort"))?),
        };
        Ok(Self {
            provider: provider.into(),
            model: model.into(),
            effort,
        })
    }
}

impl Serialize for ModelRef {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ModelRef {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ref_splits_at_the_first_slash_and_the_first_hash_after_it() {
        let r: ModelRef = "openrouter/anthropic/claude-opus-5-5#xhigh"
            .parse()
            .unwrap();
        assert_eq!(
            (r.provider.as_str(), r.model.as_str(), r.effort),
            (
                "openrouter",
                "anthropic/claude-opus-5-5",
                Some(Effort::XHigh)
            )
        );
        let r: ModelRef = "llamacpp/qwen".parse().unwrap();
        assert_eq!(r.effort, None);
        assert_eq!(r.to_string(), "llamacpp/qwen");
        let r: ModelRef = "a/b#default".parse().unwrap();
        assert_eq!(r.effort, None);
        let r: ModelRef = "a/b#off".parse().unwrap();
        assert_eq!(r.effort, Some(Effort::Off));
        assert_eq!(r.to_string().parse::<ModelRef>().unwrap(), r);
        for bad in ["model", "/model", "a/", "a/#high", "a/b#loud", "a#b/c"] {
            assert!(bad.parse::<ModelRef>().is_err(), "{bad}");
        }
        let json = serde_json::to_string(&r).unwrap();
        assert_eq!(json, "\"a/b#none\"");
        assert_eq!(serde_json::from_str::<ModelRef>(&json).unwrap(), r);
    }

    #[test]
    fn efforts_fit_to_what_the_model_takes() {
        let r = Reasoning::Efforts(vec![Effort::Low, Effort::Medium, Effort::High]);
        assert_eq!(r.fit(Effort::Medium), Some(Effort::Medium));
        assert_eq!(r.fit(Effort::Max), Some(Effort::High));
        assert_eq!(r.fit(Effort::Off), Some(Effort::Low));
        assert_eq!(r.least(), Some(Effort::Low));
        let off = Reasoning::Efforts(vec![Effort::Off, Effort::High]);
        assert_eq!(off.least(), Some(Effort::Off));
        assert_eq!(Reasoning::Unknown.fit(Effort::Max), Some(Effort::Max));
        assert_eq!(Reasoning::Unknown.least(), None);
        assert_eq!(Reasoning::None.fit(Effort::High), None);
        assert!(!Reasoning::None.accepts(Effort::Off));
    }

    #[test]
    fn a_level_the_model_lacks_is_refused_with_the_ones_it_has() {
        let info = ModelInfo::new("m")
            .context_window(1000)
            .max_output(100)
            .reasoning(Reasoning::Efforts(vec![Effort::Low, Effort::High]));
        let e = info.check(Some(Effort::Off)).unwrap_err();
        assert_eq!(e.kind, ErrorKind::InvalidRequest);
        assert_eq!(e.message, "m does not take effort none; it takes low, high");
        assert!(info.check(None).is_ok());
        let none = ModelInfo::new("n")
            .context_window(1000)
            .max_output(100)
            .reasoning(Reasoning::None);
        assert_eq!(
            none.check(Some(Effort::Low)).unwrap_err().message,
            "n takes no reasoning effort"
        );
        assert!(
            ModelInfo::new("u")
                .context_window(1)
                .max_output(1)
                .check(Some(Effort::Ultra))
                .is_ok()
        );
    }
}
