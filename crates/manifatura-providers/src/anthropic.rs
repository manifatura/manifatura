//! Anthropic's Messages API (`POST {base}/messages`), streamed over SSE, with prompt caching.
//!
//! Every request carries the whole conversation. With [`Anthropic::cache`] on, it marks three
//! places with `cache_control`, within the API's limit of four: the last tool, the system
//! prompt, and the last block before any system notes the conversation ends with. Tools and the
//! system prompt rarely change, and the last mark moves forward each turn, so the next request
//! reads the conversation so far from the cache. [`Usage::cache_read`] and
//! [`Usage::cache_write`] report what the API read and wrote.
//!
//! [`ModelRequest::reasoning`] turns on adaptive thinking at that effort, with summarised
//! reasoning streamed as [`StreamEvent::ReasoningDelta`]; `None` sends neither, and the model
//! thinks at its default. [`model_info`] says which levels each model takes: [`Effort::Off`]
//! only where thinking can be turned off, sent as `disabled`, or as `between_tools` on Claude
//! Sonnet 5.5. Thinking blocks come back as [`Content::Thinking`] with their signature, or a
//! `redacted_thinking` block's data, in its [`Native`](manifatura_core::Native) state, and go back unchanged.
//!
//! An effort changed mid-conversation ([`Content::EffortChange`]) goes as a per-message effort
//! (a `role: "system"` message with `output_config.effort`) on the models that take one, so the
//! prompt cache holds; the request then asks for the effort the conversation started at.
//! Elsewhere the request asks for the effort in force.
//!
//! ```no_run
//! use manifatura_providers::anthropic::Anthropic;
//!
//! let provider = Anthropic::new("sk-ant-…");
//! ```
//!
//! [`Usage::cache_read`]: manifatura_core::Usage::cache_read
//! [`Usage::cache_write`]: manifatura_core::Usage::cache_write
//! [`ModelRequest::reasoning`]: manifatura_core::ModelRequest::reasoning

use std::collections::HashMap;

use futures_util::stream::BoxStream;
use std::sync::{Arc, RwLock};

use futures_util::future::BoxFuture;
use manifatura_core::{
    Abort, Content, Effort, ErrorKind, MediaSource, Message, ModelInfo, ModelRequest, OutputFormat,
    Provider, ProviderError, Reasoning, Response, Role, StopReason, StreamEvent, ToolChoice, Usage,
    system_note_text,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::acc::{Acc, Block};
use crate::cache::{CacheTtl, trailing_notes};
use crate::http::{self, SendError};
use crate::sse::{self, ReadEnd};

/// The Anthropic API's base URL.
pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com/v1";

/// The `anthropic-version` sent with every request.
pub const API_VERSION: &str = "2026-10-21";

/// The beta that per-message effort needs.
pub const EFFORT_MESSAGES_BETA: &str = "mid-conversation-output-config-2026-07-01";

/// A provider for Anthropic's Messages API.
#[derive(Clone)]
pub struct Anthropic {
    key: String,
    base: String,
    cache: bool,
    cache_ttl: Option<CacheTtl>,
    headers: Vec<(String, String)>,
    http: http::Http,
    /// What the last listing said, by model id.
    listed: Arc<RwLock<HashMap<String, ModelInfo>>>,
}

/// Leaves the key out.
impl std::fmt::Debug for Anthropic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Anthropic")
            .field("base", &self.base)
            .field("key", &"…")
            .field("cache", &self.cache)
            .finish_non_exhaustive()
    }
}

impl Anthropic {
    /// The Anthropic API, with `api_key` sent as `x-api-key`.
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            key: api_key.into(),
            base: DEFAULT_BASE_URL.into(),
            cache: false,
            cache_ttl: None,
            headers: Vec::new(),
            http: http::Http::default(),
            listed: Arc::default(),
        }
    }

    /// Another base URL, e.g. a proxy's `https://proxy.example/v1`.
    pub fn base_url(mut self, url: impl Into<String>) -> Self {
        self.base = url.into().trim_end_matches('/').to_string();
        self
    }

    /// Marks cache breakpoints, so the API caches the prompt: on the last tool, the system
    /// prompt and the latest message, within the API's limit of four. Off by default, and
    /// without markers Anthropic's API caches nothing: an app that sends the same prompt again
    /// usually wants this on.
    pub fn cache(mut self, on: bool) -> Self {
        self.cache = on;
        self
    }

    /// How long marked prompts stay cached; unset, the API's default (five minutes).
    pub fn cache_ttl(mut self, ttl: CacheTtl) -> Self {
        self.cache_ttl = Some(ttl);
        self
    }

    /// How long to wait for a connection to the server. Unset, there is no limit.
    pub fn connect_timeout(mut self, wait: std::time::Duration) -> Self {
        self.http.connect_timeout(wait);
        self
    }

    /// How long to wait for each read of a response, so a stream that stalls fails while a
    /// long one that keeps arriving doesn't. Unset, there is no limit: a stalled call waits
    /// until it is aborted.
    pub fn read_timeout(mut self, wait: std::time::Duration) -> Self {
        self.http.read_timeout(wait);
        self
    }

    /// Adds a header to every request, e.g. `anthropic-beta`.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

impl Provider for Anthropic {
    fn stream(&self, req: ModelRequest, abort: Abort) -> BoxStream<'static, StreamEvent> {
        let this = self.clone();
        http::spawn_stream(abort, move |tx, abort| this.run(req, abort, tx))
    }

    fn model_info(&self, model: &str) -> Option<ModelInfo> {
        let listed = self.listed.read().unwrap().get(model).cloned();
        listed.or_else(|| model_info(model))
    }

    /// The API's `/v1/models`, with the levels each model takes from [`model_info`].
    fn models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, ProviderError>> {
        Box::pin(async move {
            let models = self.list().await?;
            *self.listed.write().unwrap() =
                models.iter().map(|m| (m.id.clone(), m.clone())).collect();
            Ok(models)
        })
    }
}

impl Anthropic {
    async fn list(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        let url = format!("{}/models?limit=1000", self.base);
        let mut r = self
            .http
            .client()
            .get(&url)
            .header("x-api-key", &self.key)
            .header("anthropic-version", API_VERSION);
        for (k, v) in &self.headers {
            r = r.header(k, v);
        }
        let resp = r.send().await.map_err(|e| {
            ProviderError::new(
                ErrorKind::Network,
                format!("could not reach {url}: {}", http::error_chain(&e)),
            )
        })?;
        let status = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        if !(200..300).contains(&status) {
            return Err(http::classify(status, &body));
        }
        let v: Value = serde_json::from_str(&body).map_err(|e| {
            ProviderError::new(ErrorKind::Other, format!("{url} did not answer JSON: {e}"))
        })?;
        Ok(v["data"]
            .as_array()
            .map(|models| models.iter().filter_map(listed).collect())
            .unwrap_or_default())
    }
}

/// A model from the API's listing, with what [`model_info`] knows of it.
fn listed(m: &Value) -> Option<ModelInfo> {
    let id = m["id"].as_str().filter(|id| !id.is_empty())?;
    let known = model_info(id);
    let n = |k: &str| m[k].as_u64().map(|n| n as u32);
    let reasoning = known
        .as_ref()
        .map(|k| k.reasoning.clone())
        .unwrap_or_default();
    let mut info = ModelInfo::new(id)
        .name(m["display_name"].as_str().unwrap_or(id))
        .reasoning(reasoning)
        .images(true)
        .structured_output(true);
    info.context_window = n("max_input_tokens").or(known.as_ref().and_then(|k| k.context_window));
    info.max_output = n("max_tokens").or(known.as_ref().and_then(|k| k.max_output));
    Some(info)
}

/// What this crate knows of a Claude model: its limits and the efforts it takes. `None` for
/// models it does not know; the API's listing ([`Provider::models`]) knows the rest.
///
/// ```
/// use manifatura_core::Effort;
/// use manifatura_providers::anthropic::model_info;
///
/// // Claude Opus 5.5 cannot turn thinking off.
/// let opus = model_info("claude-opus-5-5").unwrap();
/// assert!(!opus.reasoning.accepts(Effort::Off));
/// assert!(model_info("claude-sonnet-5-5").unwrap().reasoning.accepts(Effort::Off));
/// ```
pub fn model_info(model: &str) -> Option<ModelInfo> {
    use Effort::*;
    let up_to_max = [Low, Medium, High, XHigh, Max];
    let with_off = [Off, Low, Medium, High, XHigh, Max];
    // The most specific prefix first.
    let (window, output, levels): (u32, u32, &[Effort]) = match model {
        m if m.starts_with("claude-fable-") || m.starts_with("claude-mythos-") => {
            (1_000_000, 128_000, &up_to_max)
        }
        m if m.starts_with("claude-opus-5-5") => (1_000_000, 128_000, &up_to_max),
        m if m.starts_with("claude-opus-5")
            || m.starts_with("claude-sonnet-5")
            || m.starts_with("claude-haiku-5")
            || m.starts_with("claude-opus-4-7")
            || m.starts_with("claude-opus-4-8") =>
        {
            (1_000_000, 128_000, &with_off)
        }
        m if m.starts_with("claude-opus-4-6") || m.starts_with("claude-sonnet-4-6") => {
            (1_000_000, 128_000, &[Off, Low, Medium, High, Max])
        }
        m if m.starts_with("claude-haiku-4-5") => {
            return Some(
                ModelInfo::new(model)
                    .context_window(200_000)
                    .max_output(64_000)
                    .images(true)
                    .structured_output(true),
            );
        }
        _ => return None,
    };
    Some(
        ModelInfo::new(model)
            .context_window(window)
            .max_output(output)
            .reasoning(Reasoning::Efforts(levels.to_vec()))
            .images(true)
            .structured_output(true),
    )
}

/// Whether `model` takes a per-message effort (with thinking on).
fn takes_effort_messages(model: &str) -> bool {
    [
        "claude-fable-5-1",
        "claude-fable-5-2",
        "claude-mythos-5-1",
        "claude-mythos-5-2",
        "claude-opus-5",
        "claude-sonnet-5-5",
        "claude-haiku-5-5",
    ]
    .iter()
    .any(|p| model.starts_with(p))
}

/// The effort changes in `req`, when they go as per-message effort: the model takes it, and
/// every effort along the way is a level, as thinking must stay on.
fn effort_messages(req: &ModelRequest) -> Option<Vec<(Effort, Effort)>> {
    let changes: Vec<(Option<Effort>, Option<Effort>)> = req
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|c| match c {
            Content::EffortChange { from, to } => Some((*from, *to)),
            _ => None,
        })
        .collect();
    if changes.is_empty() || !takes_effort_messages(&req.model) {
        return None;
    }
    let level = |e: Option<Effort>| e.filter(|e| *e != Effort::Off);
    changes
        .into_iter()
        .map(|(from, to)| Some((level(from)?, level(to)?)))
        .collect()
}

impl Anthropic {
    /// The request body for `req`.
    pub(crate) fn body(&self, req: &ModelRequest) -> Result<Value, ProviderError> {
        let changes = effort_messages(req);
        let mut messages = Vec::new();
        for m in &req.messages {
            push_message(&mut messages, m, changes.is_some())?;
        }
        let mut b = json!({
            "model": req.model,
            "messages": messages,
            "stream": true,
        });
        if let Some(n) = req.max_tokens {
            b["max_tokens"] = json!(n);
        }
        if !req.system.is_empty() {
            b["system"] = json!([{ "type": "text", "text": req.system }]);
        }
        if !req.tools.is_empty() {
            b["tools"] = req
                .tools
                .iter()
                .map(|t| {
                    json!({ "name": t.name, "description": t.description,
                        "input_schema": t.input_schema })
                })
                .collect();
            if req.tool_choice == ToolChoice::Off {
                b["tool_choice"] = json!({ "type": "none" });
            }
        }
        // With per-message effort, the conversation asks for the effort it started at.
        let start = match &changes {
            Some(changes) => changes.first().map(|(from, _)| *from),
            None => req.reasoning,
        };
        match start {
            None => {}
            // Claude Sonnet 5.5 refuses `disabled`; its way to stop thinking is `between_tools`.
            Some(Effort::Off) if req.model.starts_with("claude-sonnet-5-5") => {
                b["thinking"] = json!({ "type": "between_tools" })
            }
            Some(Effort::Off) => b["thinking"] = json!({ "type": "disabled" }),
            Some(e) => {
                b["thinking"] = json!({ "type": "adaptive", "display": "summarized" });
                b["output_config"]["effort"] = json!(effort(e));
            }
        }
        if let Some(output) = &req.output {
            match output {
                OutputFormat::JsonSchema { schema, .. } => {
                    let schema = crate::schema::enforceable(schema)
                        .map_err(|why| ProviderError::new(ErrorKind::InvalidRequest, why))?;
                    b["output_config"]["format"] =
                        json!({ "type": "json_schema", "schema": schema });
                }
                OutputFormat::JsonObject => {
                    return Err(ProviderError::new(
                        ErrorKind::InvalidRequest,
                        "Anthropic Messages API requires OutputFormat::JsonSchema (schemaless JsonObject is not supported)",
                    ));
                }
                _ => {
                    return Err(ProviderError::new(
                        ErrorKind::InvalidRequest,
                        "unsupported OutputFormat variant",
                    ));
                }
            }
        }
        if self.cache {
            let mut notes = 0;
            for m in trailing_notes(&req.messages) {
                notes += user_blocks(m)?.len();
            }
            mark_cache(&mut b, notes, CacheTtl::marker(self.cache_ttl));
        }
        Ok(b)
    }
}

/// The API's effort level for `e`; levels above `max` ask for `max`.
fn effort(e: Effort) -> &'static str {
    match e {
        Effort::Low => "low",
        Effort::Medium => "medium",
        Effort::High => "high",
        Effort::XHigh => "xhigh",
        _ => "max",
    }
}

/// Marks the last tool, the system prompt and the last cacheable block before the `notes` blocks of
/// system notes the conversation ends with.
fn mark_cache(b: &mut Value, notes: usize, mark: Value) {
    if let Some(t) = b["tools"].as_array_mut().and_then(|t| t.last_mut()) {
        t["cache_control"] = mark.clone();
    }
    if let Some(s) = b["system"].as_array_mut().and_then(|s| s.last_mut()) {
        s["cache_control"] = mark.clone();
    }
    // Not an effort message, which has no content.
    let last = b["messages"]
        .as_array_mut()
        .into_iter()
        .flatten()
        .rev()
        .filter(|m| m["role"] != "system")
        .filter_map(|m| m["content"].as_array_mut())
        .flat_map(|c| c.iter_mut().rev())
        .skip(notes)
        .find(|block| {
            !matches!(
                block["type"].as_str(),
                Some("thinking" | "redacted_thinking")
            )
        });
    if let Some(block) = last {
        block["cache_control"] = mark;
    }
}

/// Appends `m` as API blocks, joining it to the previous message when the roles match (tool
/// results and system notes both go as the user's).
fn push_message(
    out: &mut Vec<Value>,
    m: &Message,
    effort_messages: bool,
) -> Result<(), ProviderError> {
    if let [Content::EffortChange { to: Some(to), .. }] = m.content.as_slice() {
        if effort_messages {
            out.push(json!({ "role": "system", "content": [], "output_config": { "effort": effort(*to) } }));
        }
        return Ok(());
    }
    let (role, blocks) = match m.role {
        Role::Assistant => ("assistant", assistant_blocks(m)),
        Role::Tool => ("user", tool_result_blocks(m)?),
        Role::User | Role::System => ("user", user_blocks(m)?),
    };
    if blocks.is_empty() {
        return Ok(());
    }
    match out.last_mut() {
        Some(prev) if prev["role"] == role => {
            if let Some(c) = prev["content"].as_array_mut() {
                c.extend(blocks);
            }
        }
        _ => out.push(json!({ "role": role, "content": blocks })),
    }
    Ok(())
}

fn assistant_blocks(m: &Message) -> Vec<Value> {
    m.content
        .iter()
        .filter_map(|c| match c {
            // A thinking block goes back only with the state the API gave it.
            Content::Thinking {
                text,
                native: Some(native),
            } => match (&native.data, native.data["redacted_thinking"].as_str()) {
                (_, Some(data)) => Some(json!({ "type": "redacted_thinking", "data": data })),
                (Value::String(sig), _) => {
                    Some(json!({ "type": "thinking", "thinking": text, "signature": sig }))
                }
                _ => None,
            },
            Content::Text { text, .. } if !text.is_empty() => {
                Some(json!({ "type": "text", "text": text }))
            }
            Content::ToolCall { id, name, input } => {
                // The API takes an object; input that did not parse goes back empty.
                let input = if input.is_object() {
                    input.clone()
                } else {
                    json!({})
                };
                Some(json!({ "type": "tool_use", "id": id, "name": name, "input": input }))
            }
            _ => None,
        })
        .collect()
}

fn tool_result_blocks(m: &Message) -> Result<Vec<Value>, ProviderError> {
    let mut out = Vec::new();
    // A failed result takes text only: what else it returned follows the results.
    let mut after = Vec::new();
    for c in &m.content {
        let Content::ToolResult {
            call_id,
            output,
            is_error,
            media,
        } = c
        else {
            continue;
        };
        let media = media
            .iter()
            .map(|m| anthropic_media_block(&m.media_type, &m.source))
            .collect::<Result<Vec<_>, _>>()?;
        let mut b = json!({ "type": "tool_result", "tool_use_id": call_id });
        if !output.is_empty() {
            b["content"] = json!(output);
        }
        if *is_error {
            b["is_error"] = json!(true);
            after.extend(media);
        } else if !media.is_empty() {
            let mut blocks = Vec::new();
            if !output.is_empty() {
                blocks.push(json!({ "type": "text", "text": output }));
            }
            blocks.extend(media);
            b["content"] = json!(blocks);
        }
        out.push(b);
    }
    out.extend(after);
    Ok(out)
}

fn user_blocks(m: &Message) -> Result<Vec<Value>, ProviderError> {
    let mut out = Vec::new();
    for c in &m.content {
        match c {
            Content::Text { text, .. } if text.is_empty() => {}
            Content::Text { text, .. } if m.role == Role::System => {
                out.push(json!({ "type": "text", "text": system_note_text(text) }));
            }
            Content::Text { text, .. } => {
                out.push(json!({ "type": "text", "text": text }));
            }
            Content::Media { media_type, source } => {
                out.push(anthropic_media_block(media_type, source)?);
            }
            _ => {}
        }
    }
    Ok(out)
}

fn anthropic_media_block(media_type: &str, source: &MediaSource) -> Result<Value, ProviderError> {
    let block_type = if media_type.starts_with("image/") {
        "image"
    } else if media_type == "application/pdf" {
        "document"
    } else {
        return Err(ProviderError::new(
            ErrorKind::InvalidRequest,
            format!("Anthropic Messages API does not support media type `{media_type}`"),
        ));
    };
    let src = match source {
        MediaSource::Base64(data) => json!({
            "type": "base64",
            "media_type": media_type,
            "data": data,
        }),
        MediaSource::Url(url) => json!({
            "type": "url",
            "url": url,
        }),
        _ => {
            return Err(ProviderError::new(
                ErrorKind::InvalidRequest,
                "unsupported MediaSource variant",
            ));
        }
    };
    Ok(json!({ "type": block_type, "source": src }))
}

/// Takes the counts `u` has: `message_start` has them all, `message_delta` the running ones.
fn read_usage(u: &Value, out: &mut Usage) {
    let set = |field: &str, to: &mut u64| {
        if let Some(n) = u[field].as_u64() {
            *to = n;
        }
    };
    set("input_tokens", &mut out.input);
    set("output_tokens", &mut out.output);
    set("cache_read_input_tokens", &mut out.cache_read);
    set("cache_creation_input_tokens", &mut out.cache_write);
    if let Some(n) = u["cache_creation"]["ephemeral_1h_input_tokens"].as_u64() {
        out.cache_write_long = n;
    }
    // Fast mode is reported as the speed; otherwise the tier the API names.
    let tier = match u["speed"].as_str() {
        Some("fast") => Some("fast"),
        _ => u["service_tier"].as_str(),
    };
    if let Some(tier) = tier {
        out.tier = Some(tier.to_owned());
    }
}

fn stop_of(reason: &str, details: &Value) -> StopReason {
    match reason {
        "tool_use" => StopReason::ToolUse,
        "max_tokens" | "model_context_window_exceeded" => StopReason::Length,
        "refusal" => {
            let mut message = "the model declined to answer".to_string();
            if let Some(why) = details["explanation"]
                .as_str()
                .or(details["category"].as_str())
            {
                message.push_str(": ");
                message.push_str(why);
            }
            StopReason::Error(ProviderError::new(ErrorKind::Other, message))
        }
        "schema_enforcement_failed" => StopReason::Error(ProviderError::new(
            ErrorKind::Other,
            "the model's output never matched the schema",
        )),
        _ => StopReason::Stop,
    }
}

/// The kind of an error the API reports by type, in a stream's `error` event.
fn kind_of(ty: &str, message: &str) -> ErrorKind {
    if message.to_ascii_lowercase().contains("prompt is too long") {
        return ErrorKind::ContextOverflow;
    }
    match ty {
        "overloaded_error" | "api_error" | "timeout_error" => ErrorKind::Server,
        "rate_limit_error" => ErrorKind::RateLimited,
        "authentication_error" | "permission_error" => ErrorKind::Auth,
        "invalid_request_error" | "not_found_error" | "request_too_large" => {
            ErrorKind::InvalidRequest
        }
        _ => ErrorKind::Other,
    }
}

impl Anthropic {
    async fn run(self, mut req: ModelRequest, abort: Abort, tx: mpsc::Sender<StreamEvent>) {
        // The API requires an output limit: the request's, or the most the model can write.
        req.max_tokens = req
            .max_tokens
            .or_else(|| self.model_info(&req.model).and_then(|i| i.max_output));
        if req.max_tokens.is_none() {
            let error = ProviderError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "the Messages API needs max_tokens, and {}'s output limit is unknown: set \
                     max_tokens on the request, or the model's max_output",
                    req.model
                ),
            );
            return http::finish(&tx, Response::failed(error)).await;
        }
        let body = match self.body(&req) {
            Ok(b) => b.to_string(),
            Err(e) => return http::finish(&tx, Response::failed(e)).await,
        };
        let beta = effort_messages(&req).is_some();
        let url = format!("{}/messages", self.base);
        let client = self.http.client();
        let resp = http::send(
            || {
                let mut r = client
                    .post(&url)
                    .header("content-type", "application/json")
                    .header("accept", "text/event-stream")
                    .header("x-api-key", &self.key)
                    .header("anthropic-version", API_VERSION)
                    .body(body.clone());
                if beta {
                    r = r.header("anthropic-beta", EFFORT_MESSAGES_BETA);
                }
                for (k, v) in &self.headers {
                    r = r.header(k, v);
                }
                r
            },
            &abort,
        )
        .await;
        let resp = match resp {
            Ok(r) => r,
            Err(SendError::Aborted) => {
                return http::finish(&tx, Acc::default().finish(Some(StopReason::Aborted))).await;
            }
            Err(SendError::Failed(e)) => {
                return http::finish(&tx, Response::failed(e)).await;
            }
        };

        let mut acc = Acc::default();
        // The API's block index to ours.
        let mut blocks: HashMap<u64, usize> = HashMap::new();
        let mut failure = None;
        let end = sse::read(resp, &abort, &tx, |e, deltas| {
            let Ok(v) = serde_json::from_str::<Value>(&e.data) else {
                return true;
            };
            match v["type"].as_str().unwrap_or_default() {
                "message_start" => read_usage(&v["message"]["usage"], &mut acc.usage),
                "content_block_start" => {
                    let b = &v["content_block"];
                    let str_of = |k: &str| b[k].as_str().unwrap_or_default().to_string();
                    let block = match b["type"].as_str() {
                        Some("text") => {
                            let text = str_of("text");
                            if !text.is_empty() {
                                deltas.push(StreamEvent::TextDelta(text.clone()));
                            }
                            Block::Text { text, phase: None }
                        }
                        Some("thinking") => Block::Thinking {
                            text: str_of("thinking"),
                            native: Some(str_of("signature"))
                                .filter(|s| !s.is_empty())
                                .map(Value::from),
                        },
                        Some("redacted_thinking") => Block::Thinking {
                            text: String::new(),
                            native: Some(json!({ "redacted_thinking": str_of("data") })),
                        },
                        Some("tool_use") => {
                            let (id, name) = (str_of("id"), str_of("name"));
                            deltas.push(StreamEvent::ToolCallStarted {
                                id: id.clone(),
                                name: name.clone(),
                            });
                            // The input streams as deltas; a block may arrive with it whole.
                            let args = match &b["input"] {
                                Value::Object(o) if !o.is_empty() => b["input"].to_string(),
                                _ => String::new(),
                            };
                            Block::Tool {
                                id,
                                name,
                                args,
                                text: false,
                            }
                        }
                        _ => return true,
                    };
                    acc.blocks.push(block);
                    if let Some(i) = v["index"].as_u64() {
                        blocks.insert(i, acc.blocks.len() - 1);
                    }
                }
                "content_block_delta" => {
                    let Some(&i) = v["index"].as_u64().and_then(|i| blocks.get(&i)) else {
                        return true;
                    };
                    let d = &v["delta"];
                    let s = |k: &str| d[k].as_str().unwrap_or_default();
                    match (d["type"].as_str().unwrap_or_default(), &mut acc.blocks[i]) {
                        ("text_delta", Block::Text { text, .. }) if !s("text").is_empty() => {
                            text.push_str(s("text"));
                            deltas.push(StreamEvent::TextDelta(s("text").to_string()));
                        }
                        ("thinking_delta", Block::Thinking { text, .. })
                            if !s("thinking").is_empty() =>
                        {
                            text.push_str(s("thinking"));
                            deltas.push(StreamEvent::ReasoningDelta(s("thinking").to_string()));
                        }
                        ("signature_delta", Block::Thinking { native, .. }) => {
                            let sig = native.get_or_insert_with(|| Value::from(""));
                            if let Value::String(sig) = sig {
                                sig.push_str(s("signature"));
                            }
                        }
                        ("input_json_delta", Block::Tool { args, .. }) => {
                            args.push_str(s("partial_json"));
                        }
                        _ => {}
                    }
                }
                "message_delta" => {
                    if let Some(r) = v["delta"]["stop_reason"].as_str() {
                        let details = if v["delta"]["stop_details"].is_object() {
                            &v["delta"]["stop_details"]
                        } else {
                            &v["stop_details"]
                        };
                        acc.stop = Some(stop_of(r, details));
                    }
                    read_usage(&v["usage"], &mut acc.usage);
                }
                "message_stop" => return false,
                "error" => {
                    let err = &v["error"];
                    let ty = err["type"].as_str().unwrap_or_default();
                    let message = err["message"]
                        .as_str()
                        .map(String::from)
                        .unwrap_or_else(|| err.to_string());
                    failure = Some(ProviderError::new(
                        kind_of(ty, &message),
                        if ty.is_empty() {
                            message
                        } else {
                            format!("{ty}: {message}")
                        },
                    ));
                    return false;
                }
                // `ping`, and event types added later.
                _ => {}
            }
            true
        })
        .await;
        let end = match (end, failure) {
            (ReadEnd::Closed, _) => return,
            (_, Some(e)) => Some(StopReason::Error(e)),
            (ReadEnd::Aborted, _) => Some(StopReason::Aborted),
            (ReadEnd::Network(m), _) => {
                Some(StopReason::Error(ProviderError::new(ErrorKind::Network, m)))
            }
            (ReadEnd::Eof | ReadEnd::Stopped, _) => None,
        };
        http::finish(&tx, acc.finish(end)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use manifatura_core::{Native, ToolSpec};

    fn req() -> ModelRequest {
        ModelRequest::new(
            "claude-opus-5-5",
            vec![
                Message::user("hi"),
                Message::new(
                    Role::Assistant,
                    vec![
                        Content::Thinking {
                            text: "t".into(),
                            native: Some(Native::new("sig")),
                        },
                        Content::Thinking {
                            text: String::new(),
                            native: Some(Native::new(json!({ "redacted_thinking": "opaque" }))),
                        },
                        Content::Thinking {
                            text: "from elsewhere".into(),
                            native: None,
                        },
                        Content::ToolCall {
                            id: "c1".into(),
                            name: "read".into(),
                            input: json!({"path": "a"}),
                        },
                    ],
                ),
                Message::new(
                    Role::Tool,
                    vec![Content::ToolResult {
                        call_id: "c1".into(),
                        output: "x".into(),
                        is_error: true,
                        media: vec![],
                    }],
                ),
                Message::system_note("note"),
            ],
        )
        .system("sys")
        .tools(vec![
            ToolSpec::new("read", "Read.", json!({"type": "object"})),
            ToolSpec::text("patch", "Patch.", None),
        ])
        .max_tokens(100)
    }

    #[test]
    fn body_replays_the_conversation() {
        let b = Anthropic::new("k").cache(false).body(&req()).unwrap();
        assert_eq!(b["max_tokens"], 100);
        assert_eq!(b["system"][0]["text"], "sys");
        assert_eq!(b["tools"][1]["input_schema"]["required"][0], "input");
        assert!(b.get("thinking").is_none());
        assert!(b.get("tool_choice").is_none());
        let msgs = b["messages"].as_array().unwrap();
        assert_eq!(
            msgs.len(),
            3,
            "tool results and the note join one user message"
        );
        let a = msgs[1]["content"].as_array().unwrap();
        assert_eq!(
            a[0],
            json!({"type": "thinking", "thinking": "t", "signature": "sig"})
        );
        assert_eq!(a[1], json!({"type": "redacted_thinking", "data": "opaque"}));
        assert_eq!(
            a[2]["type"], "tool_use",
            "thinking without a signature is left out"
        );
        let u = msgs[2]["content"].as_array().unwrap();
        assert_eq!(u[0]["type"], "tool_result");
        assert_eq!(u[0]["is_error"], true);
        assert_eq!(u[1]["text"], system_note_text("note"));
    }

    #[test]
    fn effort_maps_to_adaptive_thinking() {
        let b = Anthropic::new("k")
            .body(&req().reasoning(Effort::High))
            .unwrap();
        assert_eq!(b["thinking"]["type"], "adaptive");
        assert_eq!(b["output_config"]["effort"], "high");
        let b = Anthropic::new("k")
            .body(&req().reasoning(Effort::Ultra))
            .unwrap();
        assert_eq!(b["output_config"]["effort"], "max");
        let b = Anthropic::new("k")
            .body(&req().reasoning(Effort::Off))
            .unwrap();
        assert_eq!(b["thinking"], json!({"type": "disabled"}));
        assert!(b.get("output_config").is_none());
        let b = Anthropic::new("k")
            .body(&req().tool_choice(ToolChoice::Off))
            .unwrap();
        assert_eq!(b["tool_choice"], json!({"type": "none"}));
    }

    #[test]
    fn the_cache_mark_goes_before_the_notes_at_the_end() {
        let marked = |req: &ModelRequest| -> Vec<String> {
            let b = Anthropic::new("k").cache(true).body(req).unwrap();
            let messages = b["messages"].as_array().unwrap().iter();
            messages
                .flat_map(|m| m["content"].as_array().unwrap())
                .filter(|block| block.get("cache_control").is_some())
                .map(|block| block["type"].as_str().unwrap().to_owned())
                .collect()
        };
        // The note and the result before it are blocks of one message.
        let mut req = req();
        assert_eq!(marked(&req), ["tool_result"]);
        req.messages.push(Message::system_note("another"));
        assert_eq!(marked(&req), ["tool_result"]);
        // After a reply they are a message of their own.
        req.messages = vec![
            Message::user("hi"),
            Message::assistant("hello"),
            Message::system_note("note"),
        ];
        assert_eq!(marked(&req), ["text"]);
        let b = Anthropic::new("k").cache(true).body(&req).unwrap();
        assert!(
            b["messages"][1]["content"][0]
                .get("cache_control")
                .is_some()
        );
        // A note the conversation goes on after is a part of it.
        req.messages.push(Message::user("again"));
        let b = Anthropic::new("k").cache(true).body(&req).unwrap();
        assert!(
            b["messages"][2]["content"][1]
                .get("cache_control")
                .is_some()
        );
    }

    /// A conversation at `high` whose effort went to `low` after the first reply.
    fn changed(model: &str, from: Option<Effort>) -> ModelRequest {
        ModelRequest::new(
            model,
            vec![
                Message::user("hi"),
                Message::assistant("hello"),
                Message::new(
                    Role::System,
                    vec![Content::EffortChange {
                        from,
                        to: Some(Effort::Low),
                    }],
                ),
                Message::user("again"),
            ],
        )
        .reasoning(Effort::Low)
    }

    #[test]
    fn an_effort_change_goes_as_a_message_where_the_model_takes_one() {
        let b = Anthropic::new("k")
            .cache(true)
            .body(&changed("claude-opus-5-5", Some(Effort::High)))
            .unwrap();
        assert_eq!(
            b["output_config"]["effort"], "high",
            "the effort it started at"
        );
        let m = b["messages"].as_array().unwrap();
        assert_eq!(m.len(), 4);
        assert_eq!(
            m[2],
            json!({ "role": "system", "content": [], "output_config": { "effort": "low" } })
        );
        assert_eq!(
            m[3]["content"][0]["cache_control"]["type"], "ephemeral",
            "the cache mark skips the effort message"
        );

        // A model without per-message effort, or a change from no effort, asks for the
        // effort in force and drops the marker.
        for req in [
            changed("claude-fable-5", Some(Effort::High)),
            changed("claude-opus-5-5", None),
        ] {
            let b = Anthropic::new("k").body(&req).unwrap();
            assert_eq!(b["output_config"]["effort"], "low");
            assert_eq!(b["messages"].as_array().unwrap().len(), 3);
        }
    }

    #[test]
    fn sonnet_5_5_stops_thinking_between_tools() {
        let mut r = req().reasoning(Effort::Off);
        r.model = "claude-sonnet-5-5".into();
        let b = Anthropic::new("k").body(&r).unwrap();
        assert_eq!(b["thinking"], json!({"type": "between_tools"}));
    }

    #[test]
    fn structured_output_and_media_serialize_and_reject_unsupported() {
        let schema = json!({"type": "object", "properties": {"ok": {"type": "boolean"}}, "required": ["ok"]});
        let closed = json!({"type": "object", "properties": {"ok": {"type": "boolean"}}, "required": ["ok"], "additionalProperties": false});
        let r = ModelRequest::new(
            "claude-sonnet-5-5",
            vec![Message::new(
                Role::User,
                vec![
                    Content::image("image/png", "AAAA"),
                    Content::image_url("image/jpeg", "https://example.com/a.jpg"),
                    Content::media("application/pdf", "JVBERi0="),
                    Content::media_url("application/pdf", "https://example.com/doc.pdf"),
                ],
            )],
        )
        .reasoning(Effort::High)
        .output(OutputFormat::json_schema("check", schema));
        let b = Anthropic::new("k").cache(false).body(&r).unwrap();
        assert_eq!(b["output_config"]["effort"], "high");
        assert_eq!(
            b["output_config"]["format"],
            json!({"type": "json_schema", "schema": closed})
        );
        let content = b["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "image");
        assert_eq!(content[0]["source"]["type"], "base64");
        assert_eq!(content[1]["source"]["type"], "url");
        assert_eq!(content[2]["type"], "document");
        assert_eq!(content[3]["type"], "document");
        assert_eq!(content[3]["source"]["url"], "https://example.com/doc.pdf");

        let map = json!({"type": "object", "additionalProperties": {"type": "string"}});
        let err = Anthropic::new("k")
            .body(
                &ModelRequest::new("claude-sonnet-5-5", vec![])
                    .output(OutputFormat::json_schema("map", map)),
            )
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidRequest);
        let err = Anthropic::new("k")
            .body(&ModelRequest::new("claude-sonnet-5-5", vec![]).output(OutputFormat::JsonObject))
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidRequest);
        let err = Anthropic::new("k")
            .body(&ModelRequest::new(
                "claude-sonnet-5-5",
                vec![Message::new(
                    Role::User,
                    vec![Content::media("audio/wav", "AA")],
                )],
            ))
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidRequest);
    }

    #[test]
    fn a_listed_model_takes_the_known_efforts() {
        let m = listed(
            &json!({ "id": "claude-sonnet-5-5", "display_name": "Claude Sonnet 5.5",
            "max_input_tokens": 1_000_000, "max_tokens": 128_000 }),
        )
        .unwrap();
        assert_eq!(m.name, "Claude Sonnet 5.5");
        assert!(m.reasoning.accepts(Effort::Off));
        let new = listed(&json!({ "id": "claude-next" })).unwrap();
        assert_eq!(new.reasoning, Reasoning::Unknown);
        assert_eq!((new.context_window, new.max_output), (None, None));
    }

    #[test]
    fn debug_leaves_the_key_out() {
        assert!(!format!("{:?}", Anthropic::new("sk-ant-secret")).contains("secret"));
    }

    #[test]
    fn known_models() {
        assert_eq!(
            model_info("claude-opus-5-5").unwrap().context_window,
            Some(1_000_000)
        );
        assert_eq!(
            model_info("claude-haiku-4-5").unwrap().max_output,
            Some(64_000)
        );
        assert!(model_info("claude-3-opus").is_none());
    }

    #[test]
    fn stream_error_kinds() {
        assert_eq!(kind_of("overloaded_error", "Overloaded"), ErrorKind::Server);
        assert_eq!(kind_of("rate_limit_error", ""), ErrorKind::RateLimited);
        assert_eq!(kind_of("authentication_error", ""), ErrorKind::Auth);
        assert_eq!(
            kind_of(
                "invalid_request_error",
                "prompt is too long: 1000001 tokens"
            ),
            ErrorKind::ContextOverflow
        );
    }

    /// A batch of two calls, whose first result holds an image.
    fn with_tool_image(model: &str, is_error: bool) -> ModelRequest {
        let call = |id: &str| Content::ToolCall {
            id: id.into(),
            name: "read".into(),
            input: json!({}),
        };
        let result =
            |id: &str, output: &str, media: Vec<manifatura_core::Media>| Content::ToolResult {
                call_id: id.into(),
                output: output.into(),
                is_error: is_error && !media.is_empty(),
                media,
            };
        let image = manifatura_core::Media::base64("image/png", "iVBO");
        ModelRequest::new(
            model,
            vec![
                Message::user("look"),
                Message::new(Role::Assistant, vec![call("c1"), call("c2")]),
                Message::new(
                    Role::Tool,
                    vec![
                        result("c1", "a.png: PNG image.", vec![image]),
                        result("c2", "text", vec![]),
                    ],
                ),
            ],
        )
    }

    #[test]
    fn an_image_a_tool_returned_goes_in_its_result_unless_it_failed() {
        let image = json!({ "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "iVBO" } });
        let blocks = |is_error| {
            let mut out = Vec::new();
            for m in &with_tool_image("m", is_error).messages {
                push_message(&mut out, m, false).unwrap();
            }
            out[2]["content"].as_array().unwrap().clone()
        };
        let ok = blocks(false);
        assert_eq!(
            ok[0]["content"],
            json!([{ "type": "text", "text": "a.png: PNG image." }, image])
        );
        assert_eq!(ok.len(), 2);
        // The API takes only text in a failed result.
        let failed = blocks(true);
        assert_eq!(failed[0]["content"], "a.png: PNG image.");
        assert_eq!(failed[1]["tool_use_id"], "c2");
        assert_eq!(failed[2], image);
    }
}
