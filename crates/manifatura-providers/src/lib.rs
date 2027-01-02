//! Model providers behind one `provider/model-id` registry: OpenAI's Chat Completions and the
//! servers compatible with it (OpenRouter, llama.cpp, vLLM), streamed over SSE. With the
//! `responses` feature, [`responses`] speaks OpenAI's Responses API; with `anthropic`,
//! [`anthropic`] speaks Anthropic's Messages API.
//!
//! ```no_run
//! # fn demo() -> Result<(), manifatura_providers::ModelsError> {
//! // LLAMACPP_URL, OPENAI_API_KEY, OPENROUTER_API_KEY, ANTHROPIC_API_KEY, MANIFATURA_MODEL
//! let models = manifatura_providers::from_env()?;
//! # Ok(()) }
//! ```

#![warn(missing_debug_implementations, missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

mod acc;
#[cfg(feature = "anthropic")]
pub mod anthropic;
pub mod cache;
#[cfg(feature = "openai")]
pub mod compat;
#[cfg(any(feature = "responses", feature = "vertex"))]
mod credentials;
#[cfg(all(
    test,
    any(
        feature = "openai",
        feature = "responses",
        feature = "anthropic",
        feature = "vertex"
    )
))]
mod fixtures;
#[cfg(feature = "vertex")]
mod gemini;
mod http;
#[cfg(feature = "openai")]
pub mod openai;
#[cfg(feature = "responses")]
pub mod responses;
#[cfg(any(feature = "openai", feature = "responses", feature = "anthropic"))]
mod schema;
mod sse;
mod tls;
#[cfg(feature = "vertex")]
pub mod vertex;
#[cfg(feature = "gemini")]
pub use vertex::Gemini;
#[cfg(feature = "vertex")]
pub use vertex::Vertex;

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use futures_util::stream::BoxStream;
use manifatura_core::{
    Abort, ErrorKind, ModelInfo, ModelRequest, Provider, ProviderError, Reasoning, Response,
    StreamEvent,
};
use serde::Deserialize;

#[cfg(feature = "anthropic")]
pub use anthropic::Anthropic;
pub use cache::{CacheMarkers, CacheTtl};
#[cfg(feature = "openai")]
pub use compat::Compat;
#[cfg(feature = "openai")]
pub use openai::OpenAi;
#[cfg(feature = "responses")]
pub use responses::{ReasoningSummary, Responses};

/// A provider could not be set up: its key's variable is unset, its API is not compiled in, or
/// `MANIFATURA_MODEL` names no registered provider.
#[derive(Debug)]
pub struct ModelsError(String);

impl std::fmt::Display for ModelsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ModelsError {}

/// What an app knows of a model, over what its provider says: each field set replaces the
/// provider's. Set it for one model (`provider/model-id`) or for all of a provider's
/// (`provider`), in code with [`Models::set_override`] or in a [`ProviderConfig`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct ModelOverride {
    /// The name for people.
    pub name: Option<String>,
    /// Input plus output tokens the model accepts.
    pub context_window: Option<u32>,
    /// The largest output the model produces.
    pub max_output: Option<u32>,
    /// The reasoning levels it takes.
    pub reasoning: Option<Reasoning>,
    /// Whether it reads images.
    pub images: Option<bool>,
    /// Whether it supports structured JSON Schema outputs.
    pub structured_output: Option<bool>,
}

impl ModelOverride {
    /// Nothing set.
    pub fn new() -> Self {
        Self::default()
    }

    /// The name for people.
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// The context window.
    pub fn context_window(mut self, tokens: u32) -> Self {
        self.context_window = Some(tokens);
        self
    }

    /// The output limit.
    pub fn max_output(mut self, tokens: u32) -> Self {
        self.max_output = Some(tokens);
        self
    }

    /// The reasoning levels it takes.
    pub fn reasoning(mut self, reasoning: Reasoning) -> Self {
        self.reasoning = Some(reasoning);
        self
    }

    /// Whether it reads images.
    pub fn images(mut self, images: bool) -> Self {
        self.images = Some(images);
        self
    }

    /// Whether it supports structured JSON Schema outputs.
    pub fn structured_output(mut self, supported: bool) -> Self {
        self.structured_output = Some(supported);
        self
    }

    /// `known` with what is set here over it; a model known only from here when `known` is
    /// `None`.
    fn apply(&self, id: &str, known: Option<ModelInfo>) -> ModelInfo {
        let mut info = known.unwrap_or_else(|| ModelInfo::new(id));
        if let Some(name) = &self.name {
            info.name = name.clone();
        }
        if let Some(window) = self.context_window {
            info.context_window = Some(window);
            // An output limit from elsewhere can't be larger than the window set here.
            if self.max_output.is_none() {
                info.max_output = info.max_output.map(|out| out.min(window));
            }
        }
        if self.max_output.is_some() {
            info.max_output = self.max_output;
        }
        if let Some(r) = &self.reasoning {
            info.reasoning = r.clone();
        }
        if self.images.is_some() {
            info.images = self.images;
        }
        if let Some(structured) = self.structured_output {
            info.structured_output = structured;
        }
        info
    }
}

/// Says which call returned the media that follows a batch's results, where an API doesn't take it
/// in the result itself. This goes as the user's, so nothing the tool wrote is in it.
#[cfg(any(feature = "openai", feature = "anthropic", feature = "vertex"))]
fn returned_by(batch: &manifatura_core::Message, index: usize) -> String {
    use manifatura_core::Content;
    let results = |blocks: &[Content]| {
        let is_result = |c: &&Content| matches!(c, Content::ToolResult { .. });
        blocks.iter().filter(is_result).count()
    };
    let (nth, of) = (results(&batch.content[..=index]), results(&batch.content));
    format!("Returned by tool call {nth} of {of} above:")
}

/// Routes `provider/model-id` specifiers to registered providers.
///
/// A registry is shared: its clones see the same providers, and providers can be set and
/// removed while sessions use it, so an app can connect a provider without rebuilding its
/// runtime.
#[derive(Clone, Default)]
pub struct Models(Arc<RwLock<Inner>>);

#[derive(Default)]
struct Inner {
    providers: Vec<(String, Arc<dyn Provider>)>,
    default: Option<String>,
    /// By provider name (`llamacpp`) or full spec (`llamacpp/qwen3.5-9b`).
    overrides: Vec<(String, ModelOverride)>,
}

impl std::fmt::Debug for Models {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self.0.read().unwrap();
        let providers: Vec<&str> = inner.providers.iter().map(|(n, _)| n.as_str()).collect();
        f.debug_struct("Models")
            .field("providers", &providers)
            .field("default", &inner.default)
            .finish_non_exhaustive()
    }
}

impl Models {
    /// No providers.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `provider` under `name`, as [`set`](Self::set) does.
    pub fn with(self, name: impl Into<String>, provider: impl Provider + 'static) -> Self {
        self.set(name, provider);
        self
    }

    /// Registers `provider` under `name`; it replaces a provider registered under that name.
    pub fn set(&self, name: impl Into<String>, provider: impl Provider + 'static) {
        let name = name.into();
        let mut inner = self.0.write().unwrap();
        let provider: Arc<dyn Provider> = Arc::new(provider);
        match inner.providers.iter_mut().find(|(n, _)| *n == name) {
            Some(slot) => slot.1 = provider,
            None => inner.providers.push((name, provider)),
        }
    }

    /// Removes the provider registered under `name`; whether there was one.
    pub fn remove(&self, name: &str) -> bool {
        let mut inner = self.0.write().unwrap();
        let before = inner.providers.len();
        inner.providers.retain(|(n, _)| n != name);
        inner.providers.len() != before
    }

    /// The `provider/model-id` used when a request names no model.
    pub fn with_default(self, spec: impl Into<String>) -> Self {
        self.set_default(Some(spec.into()));
        self
    }

    /// Sets or clears the `provider/model-id` used when a request names no model.
    pub fn set_default(&self, spec: Option<String>) {
        self.0.write().unwrap().default = spec;
    }

    /// Sets what is known of a provider's models (`name`) or of one model (`name/model-id`), as
    /// [`set_override`](Self::set_override) does.
    pub fn with_override(self, target: impl Into<String>, o: ModelOverride) -> Self {
        self.set_override(target, o);
        self
    }

    /// Sets what is known of a provider's models (`name`) or of one model (`name/model-id`),
    /// over what the provider says. One model's override applies over its provider's.
    pub fn set_override(&self, target: impl Into<String>, o: ModelOverride) {
        let target = target.into();
        let mut inner = self.0.write().unwrap();
        inner.overrides.retain(|(t, _)| *t != target);
        inner.overrides.push((target, o));
    }

    /// The registered providers' names, in registration order.
    pub fn names(&self) -> Vec<String> {
        let inner = self.0.read().unwrap();
        inner.providers.iter().map(|(n, _)| n.clone()).collect()
    }

    /// Whether `spec` names a registered provider.
    pub fn knows(&self, spec: &str) -> bool {
        self.resolve(spec).is_some()
    }

    /// Each provider's models, as `provider/model-id`, with the overrides over them; a provider
    /// that could not list them gives its error. In registration order.
    pub async fn list(&self) -> Vec<(String, Result<Vec<ModelInfo>, ProviderError>)> {
        let providers = self.0.read().unwrap().providers.clone();
        let mut out = Vec::new();
        for (name, p) in providers {
            let listed = p.models().await.map(|models| {
                models
                    .into_iter()
                    .filter_map(|m| {
                        let spec = format!("{name}/{}", m.id);
                        self.overlay(&spec, Some(m))
                    })
                    .collect()
            });
            out.push((name, listed));
        }
        out
    }

    /// `known` under `spec`'s id, with the overrides for its provider, then for it, over it.
    fn overlay(&self, spec: &str, known: Option<ModelInfo>) -> Option<ModelInfo> {
        let provider = spec.split_once('/').map(|(p, _)| p).unwrap_or(spec);
        let inner = self.0.read().unwrap();
        let find = |target: &str| {
            inner
                .overrides
                .iter()
                .find(|(t, _)| t == target)
                .map(|(_, o)| o)
        };
        let mut info = known;
        for o in [find(provider), find(spec)].into_iter().flatten() {
            info = Some(o.apply(spec, info));
        }
        let mut info = info?;
        info.id = spec.to_string();
        Some(info)
    }

    fn resolve(&self, spec: &str) -> Option<(Arc<dyn Provider>, String)> {
        let (name, model) = spec.split_once('/')?;
        let inner = self.0.read().unwrap();
        let p = inner.providers.iter().find(|(n, _)| n == name)?;
        Some((p.1.clone(), model.to_string()))
    }
}

/// A stream that only fails with `e`.
fn failed(e: ProviderError) -> BoxStream<'static, StreamEvent> {
    futures_util::stream::iter([StreamEvent::Done(Response::failed(e))]).boxed()
}

impl Provider for Models {
    fn stream(&self, mut req: ModelRequest, abort: Abort) -> BoxStream<'static, StreamEvent> {
        if let Some(info) = self.model_info(&req.model)
            && let Err(e) = info.check(req.reasoning)
        {
            return failed(e);
        }
        match self.resolve(&req.model) {
            Some((p, model)) => {
                req.model = model;
                p.stream(req, abort)
            }
            None => failed(ProviderError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "no provider for model `{}` (expected provider/model-id; providers: {})",
                    req.model,
                    self.names().join(", ")
                ),
            )),
        }
    }

    fn default_model(&self) -> Option<String> {
        self.0.read().unwrap().default.clone()
    }

    fn model_info(&self, spec: &str) -> Option<ModelInfo> {
        let known = self
            .resolve(spec)
            .and_then(|(p, model)| p.model_info(&model));
        self.overlay(spec, known)
    }

    /// Every provider's models, as [`list`](Models::list) gives them; the first provider that
    /// cannot list its models fails the whole listing.
    fn models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, ProviderError>> {
        Box::pin(async move {
            let mut all = Vec::new();
            for (_, listed) in self.list().await {
                all.extend(listed?);
            }
            Ok(all)
        })
    }
}

/// The API a configured provider speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Api {
    /// OpenAI-compatible Chat Completions; [`Compat`] says how the server differs.
    OpenAi,
    /// OpenRouter: Chat Completions at its URL, with [`Compat::openrouter`].
    OpenRouter,
    /// Anthropic's Messages API (with the `anthropic` feature). It needs a key.
    Anthropic,
}

/// One provider, as an app's config file gives it, registered under its table name:
///
/// ```toml
/// [groq]
/// api = "openai"
/// base_url = "https://api.groq.com/openai/v1"
/// api_key_env = "GROQ_API_KEY"
///
/// [gpu]
/// api = "openai"
/// base_url = "http://gpu-box:8000/v1"
/// compat = { effort = "omit" }
/// context_window = 32768
/// connect_timeout_ms = 15000
/// read_timeout_ms = 180000
///
/// [gpu.models."qwen3.5-32b"]
/// reasoning = { efforts = ["low", "medium", "high"] }
/// ```
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ProviderConfig {
    /// The API the provider speaks.
    pub api: Api,
    /// Where it is; the API's default when `None`.
    pub base_url: Option<String>,
    /// A literal key. Prefer `api_key_env`; a file holding keys should be private (mode 0600).
    pub api_key: Option<String>,
    /// The environment variable holding the key, read when the provider is registered.
    pub api_key_env: Option<String>,
    /// Headers sent with every request.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// How long to wait for a connection, in milliseconds; no limit when `None`.
    pub connect_timeout_ms: Option<u64>,
    /// How long to wait for each read of a response, in milliseconds; no limit when `None`.
    pub read_timeout_ms: Option<u64>,
    /// Anthropic: whether to mark prompts for its cache. Off by default; an OpenAI-compatible
    /// server sets its markers in `compat`.
    #[serde(default)]
    pub cache: bool,
    /// How long marked prompts stay cached (`"5m"`, `"1h"`); the API's default when `None`.
    pub cache_ttl: Option<CacheTtl>,
    /// How the server differs from OpenAI's API; the API's own when `None`.
    #[cfg(feature = "openai")]
    pub compat: Option<Compat>,
    /// The context window of the provider's models, e.g. the `-c` of a llama.cpp server.
    pub context_window: Option<u32>,
    /// The output limit of its models.
    pub max_output: Option<u32>,
    /// What is known of its models, by model id, over what the provider says.
    #[serde(default)]
    pub models: BTreeMap<String, ModelOverride>,
}

impl ProviderConfig {
    /// A provider speaking `api`, at its default URL, with no key.
    pub fn new(api: Api) -> Self {
        Self {
            api,
            base_url: None,
            api_key: None,
            api_key_env: None,
            headers: BTreeMap::new(),
            connect_timeout_ms: None,
            read_timeout_ms: None,
            cache: false,
            cache_ttl: None,
            #[cfg(feature = "openai")]
            compat: None,
            context_window: None,
            max_output: None,
            models: BTreeMap::new(),
        }
    }
}

impl Models {
    /// Registers a configured provider under `name`, replacing any provider of that name, with
    /// its overrides.
    pub fn configure(&self, name: &str, cfg: &ProviderConfig) -> Result<(), ModelsError> {
        #[cfg_attr(
            not(any(feature = "openai", feature = "anthropic")),
            allow(unused_variables)
        )]
        let key = match (&cfg.api_key, &cfg.api_key_env) {
            (Some(k), _) => Some(k.clone()),
            (None, Some(var)) => Some(std::env::var(var).map_err(|_| {
                ModelsError(format!(
                    "provider `{name}`: environment variable {var} is not set"
                ))
            })?),
            (None, None) => None,
        };
        // A Result rather than an early return, so code after it stays reachable when no
        // API is compiled in.
        let registered: Result<(), ModelsError> = match cfg.api {
            #[cfg(feature = "openai")]
            Api::OpenAi | Api::OpenRouter => {
                let (url, compat) = match cfg.api {
                    Api::OpenRouter => (openai::OPENROUTER_BASE_URL, Compat::openrouter()),
                    _ => (openai::DEFAULT_BASE_URL, Compat::default()),
                };
                let mut compat = cfg.compat.clone().unwrap_or(compat);
                if let Some(ttl) = cfg.cache_ttl {
                    compat = compat.cache_ttl(ttl);
                }
                let mut p =
                    OpenAi::compatible(cfg.base_url.as_deref().unwrap_or(url)).compat(compat);
                if let Some(k) = key {
                    p = p.key(k);
                }
                for (h, v) in &cfg.headers {
                    p = p.header(h, v);
                }
                if let Some(ms) = cfg.connect_timeout_ms {
                    p = p.connect_timeout(std::time::Duration::from_millis(ms));
                }
                if let Some(ms) = cfg.read_timeout_ms {
                    p = p.read_timeout(std::time::Duration::from_millis(ms));
                }
                self.set(name, p);
                Ok(())
            }
            #[cfg(feature = "anthropic")]
            Api::Anthropic => {
                let key = key.ok_or_else(|| {
                    ModelsError(format!(
                        "provider `{name}`: Anthropic's API needs api_key or api_key_env"
                    ))
                })?;
                let mut p = Anthropic::new(key).cache(cfg.cache);
                if let Some(ttl) = cfg.cache_ttl {
                    p = p.cache_ttl(ttl);
                }
                if let Some(url) = &cfg.base_url {
                    p = p.base_url(url);
                }
                for (h, v) in &cfg.headers {
                    p = p.header(h, v);
                }
                if let Some(ms) = cfg.connect_timeout_ms {
                    p = p.connect_timeout(std::time::Duration::from_millis(ms));
                }
                if let Some(ms) = cfg.read_timeout_ms {
                    p = p.read_timeout(std::time::Duration::from_millis(ms));
                }
                self.set(name, p);
                Ok(())
            }
            #[allow(unreachable_patterns)]
            api => Err(ModelsError(format!(
                "provider `{name}`: {api:?} support is not compiled in"
            ))),
        };
        registered?;
        if cfg.context_window.is_some() || cfg.max_output.is_some() {
            let mut o = ModelOverride::new();
            o.context_window = cfg.context_window;
            o.max_output = cfg.max_output;
            self.set_override(name, o);
        }
        for (model, o) in &cfg.models {
            self.set_override(format!("{name}/{model}"), o.clone());
        }
        Ok(())
    }
}

/// The providers the environment configures:
///
/// - `llamacpp`: llama.cpp's server at `LLAMACPP_URL` (default `http://localhost:8080`).
/// - `openai`: OpenAI's API, when `OPENAI_API_KEY` is set.
/// - `openrouter`: OpenRouter, when `OPENROUTER_API_KEY` is set.
/// - `google`: Gemini Developer API with `GEMINI_API_KEY` and the `gemini` feature.
/// - `anthropic`: Anthropic's API, when `ANTHROPIC_API_KEY` is set (with the `anthropic`
///   feature).
///
/// The default model is `MANIFATURA_MODEL`, else none. Other servers are added with
/// [`Models::set`] or [`Models::configure`].
pub fn from_env() -> Result<Models, ModelsError> {
    let m = Models::new();
    #[cfg(feature = "openai")]
    {
        let llama = env_or("LLAMACPP_URL", "http://localhost:8080");
        m.set(
            "llamacpp",
            OpenAi::compatible(format!("{}/v1", llama.trim_end_matches('/'))),
        );
        if let Some(key) = env_key("OPENAI_API_KEY") {
            m.set("openai", OpenAi::new(key));
        }
        if let Some(key) = env_key("OPENROUTER_API_KEY") {
            m.set("openrouter", OpenAi::openrouter(key));
        }
    }
    #[cfg(feature = "anthropic")]
    if let Some(key) = env_key("ANTHROPIC_API_KEY") {
        m.set("anthropic", Anthropic::new(key));
    }
    #[cfg(feature = "gemini")]
    if let Some(key) = env_key("GEMINI_API_KEY") {
        m.set("google", Gemini::key(key));
    }
    if let Some(spec) = env_key("MANIFATURA_MODEL") {
        if !m.knows(&spec) {
            return Err(ModelsError(format!(
                "MANIFATURA_MODEL={spec}: expected provider/model-id with one of: {}",
                m.names().join(", ")
            )));
        }
        m.set_default(Some(spec));
    }
    Ok(m)
}

/// The variable's value, when it is set and not empty.
fn env_key(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

#[cfg(feature = "openai")]
fn env_or(key: &str, default: &str) -> String {
    env_key(key).unwrap_or_else(|| default.to_string())
}

/// A cost in US dollars as a provider wrote it (`0.0012`, `1.2e-5`), in picodollars: read from its
/// decimal text, never through arithmetic on a float. A part below a picodollar is rounded to
/// the nearest; `None` for a negative or unreadable amount.
#[cfg(feature = "openai")]
pub(crate) fn picodollars(n: &serde_json::Number) -> Option<u64> {
    let text = n.to_string();
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((m, e)) => (m.to_owned(), e.parse::<i32>().ok()?),
        None => (text, 0),
    };
    if mantissa.starts_with('-') {
        return None;
    }
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((&mantissa, ""));
    let digits = format!("{whole}{fraction}");
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // The amount is digits × 10^(exponent − fraction length) dollars: shift to picodollars.
    let shift = exponent - fraction.len() as i32 + 12;
    let value: u128 = digits.parse().ok()?;
    let pico = if shift >= 0 {
        value.checked_mul(10u128.checked_pow(shift as u32)?)?
    } else {
        let div = 10u128.checked_pow((-shift) as u32)?;
        (value + div / 2) / div
    };
    u64::try_from(pico).ok()
}

#[cfg(all(test, feature = "openai"))]
mod cost_tests {
    use super::picodollars;

    fn pico(json: &str) -> Option<u64> {
        picodollars(&serde_json::from_str(json).unwrap())
    }

    #[test]
    fn a_reported_cost_reads_exactly_in_picodollars() {
        assert_eq!(pico("0.0012"), Some(1_200_000_000));
        assert_eq!(pico("0.95"), Some(950_000_000_000));
        assert_eq!(pico("0"), Some(0));
        assert_eq!(pico("3"), Some(3_000_000_000_000));
        assert_eq!(pico("1.2e-5"), Some(12_000_000));
        assert_eq!(pico("0.0000000000004"), Some(0));
        assert_eq!(pico("0.0000000000006"), Some(1));
        assert_eq!(pico("-0.1"), None);
    }
}
